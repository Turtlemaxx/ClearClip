//! Global hotkeys through Raw Input (`RIDEV_INPUTSINK`), with `RegisterHotKey` as a fallback.
//!
//! The thread sleeps in `GetMessageW`. No hook is installed, so there is nothing for an anti-cheat to
//! object to. The mouse is registered only if the hotkey needs it: a 1000 Hz gaming mouse would
//! otherwise wake this thread a thousand times a second.

use super::affinity;
use crate::{
    config::{HotkeyBackend, HotkeyConfig},
    keys::{
        Hotkey, NUMPAD_ENTER, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MBUTTON, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
        VK_XBUTTON1, VK_XBUTTON2, is_modifier,
    },
    win::now_100ns,
};
use anyhow::{Context, Result};
use std::{
    cell::RefCell,
    sync::{Arc, Mutex, OnceLock, mpsc},
};
use windows::{
    Win32::{
        Foundation::*,
        Media::Audio::*,
        System::{LibraryLoader::GetModuleHandleW, Threading::*},
        UI::{
            Input::{KeyboardAndMouse::*, *},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

pub enum HotkeyEvent {
    /// Time of the key press on the capture timeline.
    Trigger(i64),
    Recorded(Hotkey),
    /// Empty when registration succeeded.
    Registration(String),
}
pub type Callback = Arc<dyn Fn(HotkeyEvent) + Send + Sync>;

const WM_APPLY: u32 = WM_APP + 1;
const WM_RECORD: u32 = WM_APP + 2;
const HOTKEY_ID: i32 = 1;

/// Turn what the keyboard reports into one unambiguous key code.
pub fn normalize(vkey: u16, make_code: u16, flags: u16) -> Option<u16> {
    let e0 = flags & RI_KEY_E0 as u16 != 0;
    Some(match vkey {
        // 0xFF marks the fake half of an escaped sequence; 0 is an unmapped key.
        0 | 0xFF.. => return None,
        0x10 => {
            if make_code == 0x36 {
                VK_RSHIFT
            } else {
                VK_LSHIFT
            }
        }
        0x11 => {
            if e0 {
                VK_RCONTROL
            } else {
                VK_LCONTROL
            }
        }
        0x12 => {
            if e0 {
                VK_RMENU
            } else {
                VK_LMENU
            }
        }
        0x0D if e0 => NUMPAD_ENTER,
        // With NumLock off the numpad reports navigation keys, but without the E0 prefix that the real
        // ones carry. Map them back so a Num5 hotkey works either way.
        0x21 if !e0 => 0x69,
        0x22 if !e0 => 0x63,
        0x23 if !e0 => 0x61,
        0x24 if !e0 => 0x67,
        0x25 if !e0 => 0x64,
        0x26 if !e0 => 0x68,
        0x27 if !e0 => 0x66,
        0x28 if !e0 => 0x62,
        0x0C if !e0 => 0x65,
        0x2D if !e0 => 0x60,
        0x2E if !e0 => 0x6E,
        k => k,
    })
}

/// Pressed-key state plus matching, debounce and recording. Free of Win32, so it is unit tested.
#[derive(Default)]
struct Tracker {
    down: [u64; 8],
    last_event_ms: Vec<(u16, u64)>,
    fired_at: Option<u64>,
    recording: bool,
    /// The modifier that would become the hotkey if it is released on its own.
    lone_modifier: Option<u16>,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Nothing,
    Trigger,
    Recorded(Hotkey),
}

impl Tracker {
    fn is_down(&self, k: u16) -> bool {
        self.down[k as usize / 64] >> (k % 64) & 1 == 1
    }
    fn any(&self, a: u16, b: u16) -> bool {
        self.is_down(a) || self.is_down(b)
    }
    fn mods(&self, key: u16) -> Hotkey {
        Hotkey {
            ctrl: self.any(VK_LCONTROL, VK_RCONTROL),
            alt: self.any(VK_LMENU, VK_RMENU),
            shift: self.any(VK_LSHIFT, VK_RSHIFT),
            win: self.any(VK_LWIN, VK_RWIN),
            key,
        }
    }

    fn on_key(&mut self, key: u16, pressed: bool, t_ms: u64, hk: &Hotkey, debounce_ms: u32) -> Outcome {
        let was = self.is_down(key);
        let (word, bit) = (key as usize / 64, 1u64 << (key % 64));
        if pressed {
            self.down[word] |= bit;
        } else {
            self.down[word] &= !bit;
        }
        // A key-up can be lost (UAC prompt, lock screen). Auto-repeat never pauses for a whole second,
        // so a "repeat" after a longer silence is really a new press.
        let last = match self.last_event_ms.iter_mut().find(|(k, _)| *k == key) {
            Some(e) => std::mem::replace(&mut e.1, t_ms),
            None => {
                self.last_event_ms.push((key, t_ms));
                0
            }
        };
        let fresh = pressed && (!was || t_ms.saturating_sub(last) > 1100);

        if self.recording {
            if fresh && is_modifier(key) {
                self.lone_modifier = Some(key);
            } else if fresh {
                self.recording = false;
                return Outcome::Recorded(self.mods(key));
            } else if !pressed && self.lone_modifier == Some(key) {
                self.recording = false;
                return Outcome::Recorded(Hotkey { key, ..self.mods(key) });
            }
            return Outcome::Nothing;
        }
        if !fresh || key != hk.key {
            return Outcome::Nothing;
        }
        // Extra modifiers are allowed on purpose: players hold Shift or Ctrl while they clip.
        let m = self.mods(key);
        if (hk.ctrl && !m.ctrl) || (hk.alt && !m.alt) || (hk.shift && !m.shift) || (hk.win && !m.win) {
            return Outcome::Nothing;
        }
        if self.fired_at.is_some_and(|f| t_ms.saturating_sub(f) < u64::from(debounce_ms)) {
            return Outcome::Nothing;
        }
        self.fired_at = Some(t_ms);
        Outcome::Trigger
    }
}

struct State {
    cfg: Arc<Mutex<HotkeyConfig>>,
    live: HotkeyConfig,
    tracker: Tracker,
    cb: Callback,
}
thread_local!(static STATE: RefCell<Option<State>> = const { RefCell::new(None) });

fn raw_device(usage: u16, flags: RAWINPUTDEVICE_FLAGS, hwnd: HWND) -> RAWINPUTDEVICE {
    RAWINPUTDEVICE { usUsagePage: 1, usUsage: usage, dwFlags: flags, hwndTarget: hwnd }
}
const MOUSE: u16 = 2;
const KEYBOARD: u16 = 6;

fn set_raw(hwnd: HWND, usage: u16, on: bool) -> windows::core::Result<()> {
    // RIDEV_REMOVE requires a null target window.
    let d = if on { raw_device(usage, RIDEV_INPUTSINK, hwnd) } else { raw_device(usage, RIDEV_REMOVE, HWND::default()) };
    unsafe { RegisterRawInputDevices(&[d], size_of::<RAWINPUTDEVICE>() as u32) }
}

impl State {
    fn apply(&mut self, hwnd: HWND) {
        let old = std::mem::replace(&mut self.live, self.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone());
        unsafe { _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID) };
        let hk = self.live.save_clip;
        let raw = self.live.backend == HotkeyBackend::RawInput || self.tracker.recording;
        let mut r;
        if raw {
            r = set_raw(hwnd, KEYBOARD, true).context("Raw Input registration failed");
            if hk.is_mouse() || self.tracker.recording {
                r = r.and(set_raw(hwnd, MOUSE, true).context("Raw Input mouse registration failed"));
            } else {
                _ = set_raw(hwnd, MOUSE, false);
            }
        } else {
            _ = set_raw(hwnd, KEYBOARD, false);
            _ = set_raw(hwnd, MOUSE, false);
            if hk.is_mouse() {
                r = Err(anyhow::anyhow!("RegisterHotKey cannot use mouse buttons; switch to Raw Input"));
            } else {
                let mut m = MOD_NOREPEAT;
                for (on, f) in [(hk.ctrl, MOD_CONTROL), (hk.alt, MOD_ALT), (hk.shift, MOD_SHIFT), (hk.win, MOD_WIN)] {
                    if on {
                        m |= f;
                    }
                }
                r = unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, m, u32::from(hk.key & 0xFF)) }
                    .with_context(|| format!("another program already owns {hk}"));
            }
        }
        if old.save_clip != self.live.save_clip {
            self.tracker.fired_at = None;
        }
        (self.cb)(HotkeyEvent::Registration(r.err().map(|e| format!("{e:#}")).unwrap_or_default()));
    }

    fn key(&mut self, hwnd: HWND, key: u16, down: bool) {
        let now = now_100ns();
        // With RegisterHotKey active, raw input only runs while a hotkey is being recorded.
        if self.live.backend != HotkeyBackend::RawInput && !self.tracker.recording {
            return;
        }
        match self.tracker.on_key(key, down, (now / 10_000) as u64, &self.live.save_clip, self.live.debounce_ms) {
            Outcome::Nothing => {}
            Outcome::Trigger => (self.cb)(HotkeyEvent::Trigger(now)),
            Outcome::Recorded(hk) => {
                self.tracker.fired_at = Some((now / 10_000) as u64);
                self.apply(hwnd);
                (self.cb)(HotkeyEvent::Recorded(hk));
            }
        }
    }

    fn raw_input(&mut self, hwnd: HWND, l: LPARAM) {
        let mut ri = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        let n = unsafe {
            GetRawInputData(
                HRAWINPUT(l.0 as *mut _),
                RID_INPUT,
                Some((&raw mut ri).cast()),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if n == u32::MAX || n == 0 {
            return;
        }
        unsafe {
            if ri.header.dwType == RIM_TYPEKEYBOARD.0 {
                let k = ri.data.keyboard;
                if let Some(key) = normalize(k.VKey, k.MakeCode, k.Flags) {
                    self.key(hwnd, key, k.Flags & RI_KEY_BREAK as u16 == 0);
                }
            } else if ri.header.dwType == RIM_TYPEMOUSE.0 {
                let f = u32::from(ri.data.mouse.Anonymous.Anonymous.usButtonFlags);
                for (d, u, key) in [
                    (RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP, VK_MBUTTON),
                    (RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, VK_XBUTTON1),
                    (RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP, VK_XBUTTON2),
                ] {
                    if f & d != 0 {
                        self.key(hwnd, key, true);
                    }
                    if f & u != 0 {
                        self.key(hwnd, key, false);
                    }
                }
            }
        }
    }
}

extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let with = |f: &mut dyn FnMut(&mut State)| {
        STATE.with(|s| {
            if let Ok(mut s) = s.try_borrow_mut()
                && let Some(s) = s.as_mut()
            {
                f(s);
            }
        });
    };
    match msg {
        WM_INPUT => with(&mut |s| s.raw_input(hwnd, lp)),
        WM_HOTKEY => with(&mut |s| {
            let now = now_100ns();
            let t = (now / 10_000) as u64;
            if s.tracker.fired_at.is_none_or(|f| t.saturating_sub(f) >= u64::from(s.live.debounce_ms)) {
                s.tracker.fired_at = Some(t);
                (s.cb)(HotkeyEvent::Trigger(now));
            }
        }),
        WM_APPLY => with(&mut |s| s.apply(hwnd)),
        WM_RECORD => with(&mut |s| {
            s.tracker = Tracker { recording: wp.0 != 0, ..Default::default() };
            s.apply(hwnd);
        }),
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => {}
    }
    // WM_INPUT must reach DefWindowProc so Windows can free the input buffer.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

pub struct HotkeyThread {
    hwnd: isize,
    cfg: Arc<Mutex<HotkeyConfig>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl HotkeyThread {
    pub fn start(cfg: HotkeyConfig, cb: Callback) -> Result<Self> {
        let shared = Arc::new(Mutex::new(cfg.clone()));
        let (tx, rx) = mpsc::channel();
        let s2 = shared.clone();
        let join = std::thread::Builder::new().name("hotkey".into()).stack_size(256 * 1024).spawn(move || {
            affinity::set_thread_qos(affinity::Qos::High);
            unsafe { _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            let make = || -> Result<HWND> {
                unsafe {
                    let inst = GetModuleHandleW(None)?;
                    let class = w!("ClearClipHotkey");
                    RegisterClassW(&WNDCLASSW {
                        lpfnWndProc: Some(wnd_proc),
                        hInstance: inst.into(),
                        lpszClassName: class,
                        ..Default::default()
                    });
                    Ok(CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        class,
                        PCWSTR::null(),
                        WINDOW_STYLE(0),
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        Some(inst.into()),
                        None,
                    )?)
                }
            };
            let hwnd = match make() {
                Ok(h) => h,
                Err(e) => {
                    _ = tx.send(Err(e));
                    return;
                }
            };
            let mut st = State { cfg: s2, live: cfg, tracker: Tracker::default(), cb };
            st.apply(hwnd);
            STATE.set(Some(st));
            _ = tx.send(Ok(hwnd.0 as isize));
            let mut msg = MSG::default();
            unsafe {
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
            }
            STATE.set(None);
        })?;
        let hwnd = rx.recv().context("the hotkey thread died")??;
        Ok(Self { hwnd, cfg: shared, join: Some(join) })
    }

    fn post(&self, msg: u32, w: usize) {
        unsafe { _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), msg, WPARAM(w), LPARAM(0)) };
    }
    pub fn apply(&self, cfg: HotkeyConfig) {
        *self.cfg.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
        self.post(WM_APPLY, 0);
    }
    pub fn record(&self, on: bool) {
        self.post(WM_RECORD, usize::from(on));
    }
}
impl Drop for HotkeyThread {
    fn drop(&mut self) {
        // WM_CLOSE reaches DefWindowProc, which destroys the window and ends the loop.
        self.post(WM_CLOSE, 0);
        if let Some(j) = self.join.take() {
            _ = j.join();
        }
    }
}

/// A two-note chime, synthesised once into an in-memory WAV. `ok == false` gives a low, falling one.
fn chime(ok: bool) -> &'static [u8] {
    static C: [OnceLock<Vec<u8>>; 2] = [OnceLock::new(), OnceLock::new()];
    C[usize::from(ok)].get_or_init(|| {
        const RATE: u32 = 44_100;
        let notes: [f32; 2] = if ok { [880.0, 1318.5] } else { [330.0, 220.0] };
        let len = RATE as usize * 70 / 1000;
        let mut pcm = Vec::new();
        for f in notes {
            for i in 0..len {
                let t = i as f32 / RATE as f32;
                let env = (i as f32 / 200.0).min(1.0) * (1.0 - i as f32 / len as f32);
                let s = (t * f * std::f32::consts::TAU).sin() * env * 0.22;
                pcm.extend_from_slice(&((s * 32767.0) as i16).to_le_bytes());
            }
        }
        let mut w = Vec::with_capacity(44 + pcm.len());
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        for (v, n) in [(16, 4), (1, 2), (1, 2), (RATE, 4), (RATE * 2, 4), (2, 2), (16, 2)] {
            w.extend_from_slice(&u32::to_le_bytes(v)[..n]);
        }
        w.extend_from_slice(b"data");
        w.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        w.extend_from_slice(&pcm);
        w
    })
}

pub fn play_cue(ok: bool) {
    // SND_ASYNC needs the memory to outlive the call, which a static does.
    unsafe { _ = PlaySoundW(PCWSTR(chime(ok).as_ptr().cast()), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const F8: u16 = 0x77;
    fn hk(s: &str) -> Hotkey {
        s.parse().unwrap()
    }

    #[test]
    fn raw_keys_normalise() {
        let e0 = RI_KEY_E0 as u16;
        assert_eq!(normalize(0x10, 0x36, 0), Some(VK_RSHIFT));
        assert_eq!(normalize(0x10, 0x2A, 0), Some(VK_LSHIFT));
        assert_eq!(normalize(0x11, 0x1D, e0), Some(VK_RCONTROL));
        assert_eq!(normalize(0x12, 0x38, 0), Some(VK_LMENU));
        assert_eq!(normalize(0x0D, 0x1C, e0), Some(NUMPAD_ENTER));
        assert_eq!(normalize(0x0D, 0x1C, 0), Some(0x0D));
        assert_eq!(normalize(0x24, 0x47, 0), Some(0x67)); // numpad 7 with NumLock off
        assert_eq!(normalize(0x24, 0x47, e0), Some(0x24)); // the real Home key
        assert_eq!(normalize(0xFF, 0x2A, e0), None);
    }

    #[test]
    fn combo_needs_its_modifiers_and_tolerates_extra_ones() {
        let mut t = Tracker::default();
        let h = hk("Ctrl+F8");
        assert_eq!(t.on_key(F8, true, 1000, &h, 500), Outcome::Nothing);
        t.on_key(F8, false, 1010, &h, 500);
        t.on_key(VK_LSHIFT, true, 1020, &h, 500);
        t.on_key(VK_RCONTROL, true, 1030, &h, 500);
        assert_eq!(t.on_key(F8, true, 1040, &h, 500), Outcome::Trigger);
    }

    #[test]
    fn auto_repeat_debounce_and_lost_key_up() {
        let mut t = Tracker::default();
        let h = hk("F8");
        assert_eq!(t.on_key(F8, true, 1000, &h, 500), Outcome::Trigger);
        for i in 1..100 {
            assert_eq!(t.on_key(F8, true, 1000 + i * 33, &h, 500), Outcome::Nothing, "auto-repeat must not retrigger");
        }
        t.on_key(F8, false, 4300, &h, 500);
        assert_eq!(t.on_key(F8, true, 4310, &h, 500), Outcome::Trigger);
        t.on_key(F8, false, 4320, &h, 500);
        assert_eq!(t.on_key(F8, true, 4600, &h, 500), Outcome::Nothing, "inside the debounce window");
        // The key-up never arrived. The next real press must still work.
        assert_eq!(t.on_key(F8, true, 9000, &h, 500), Outcome::Trigger);
    }

    #[test]
    fn recorder_captures_combos_mouse_buttons_and_lone_modifiers() {
        let rec = || Tracker { recording: true, ..Default::default() };
        let h = hk("F8");
        let mut t = rec();
        t.on_key(VK_LCONTROL, true, 1, &h, 0);
        t.on_key(VK_LMENU, true, 2, &h, 0);
        assert_eq!(t.on_key(0x82, true, 3, &h, 0), Outcome::Recorded(hk("Ctrl+Alt+F19")));
        assert_eq!(rec().on_key(VK_XBUTTON2, true, 1, &h, 0), Outcome::Recorded(hk("MouseX2")));
        let mut t = rec();
        t.on_key(VK_RCONTROL, true, 1, &h, 0);
        assert_eq!(t.on_key(VK_RCONTROL, false, 2, &h, 0), Outcome::Recorded(hk("RCtrl")));
    }

    #[test]
    fn chime_is_a_valid_wav() {
        for ok in [true, false] {
            let w = chime(ok);
            assert_eq!(&w[..4], b"RIFF");
            assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()) as usize, w.len() - 8);
            assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()) as usize, w.len() - 44);
        }
    }
}
