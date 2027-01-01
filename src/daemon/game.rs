//! Finds the game that is being played, so only its window is recorded.
//!
//! Everything here only asks Windows about windows and file names. Nothing touches the game process,
//! which anti-cheat software would object to.

use crate::win::{self, Handle};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicIsize, Ordering::Relaxed},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::Registry::*,
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, PCWSTR, PWSTR, w},
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Window {
    pub hwnd: isize,
    pub pid: u32,
    /// Full path in lower case.
    pub path: String,
    pub title: String,
    pub class: String,
    pub area: i64,
    /// Covers a whole monitor and has no title bar.
    pub fullscreen: bool,
}
impl Window {
    /// File name in lower case, e.g. `cs2.exe`. This is what the settings store.
    pub fn exe(&self) -> &str {
        self.path.rsplit('\\').next().unwrap_or_default()
    }
    pub fn name(&self) -> String {
        let t = self.title.trim();
        if t.is_empty() { self.exe().trim_end_matches(".exe").to_string() } else { t.chars().take(48).collect() }
    }
}

fn text(f: impl FnOnce(&mut [u16]) -> i32) -> String {
    let mut b = [0u16; 256];
    let n = f(&mut b).clamp(0, 256) as usize;
    String::from_utf16_lossy(&b[..n])
}

/// Describe a window, or `None` if it cannot be something a person is playing in.
fn inspect(hwnd: HWND) -> Option<Window> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 || GetAncestor(hwnd, GA_ROOT) != hwnd {
            return None;
        }
        let mut cloaked = 0u32;
        _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
        let mut r = RECT::default();
        if cloaked != 0 || GetClientRect(hwnd, &mut r).is_err() || r.right < 320 || r.bottom < 240 {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let class = text(|b| GetClassNameW(hwnd, b));
        if class == "ApplicationFrameWindow" {
            // Store apps live in a frame that belongs to another process; the app is the window inside.
            if let Ok(inner) = FindWindowExW(Some(hwnd), None, w!("Windows.UI.Core.CoreWindow"), None) {
                GetWindowThreadProcessId(inner, Some(&mut pid));
            }
        }
        if pid == std::process::id() {
            return None;
        }
        let mut frame = RECT::default();
        _ = GetWindowRect(hwnd, &mut frame);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
        let m = mi.rcMonitor;
        let covers = frame.left <= m.left && frame.top <= m.top && frame.right >= m.right && frame.bottom >= m.bottom;
        let caption = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0;
        Some(Window {
            hwnd: hwnd.0 as isize,
            pid,
            path: win::process_path(pid)?.to_lowercase(),
            title: text(|b| GetWindowTextW(hwnd, b)),
            class,
            area: i64::from(r.right) * i64::from(r.bottom),
            fullscreen: covers && !caption,
        })
    }
}

/// Every window that could be recorded, for detection and for the list in Settings.
pub fn windows() -> Vec<Window> {
    unsafe extern "system" fn each(h: HWND, p: LPARAM) -> BOOL {
        let v = unsafe { &mut *(p.0 as *mut Vec<HWND>) };
        v.push(h);
        true.into()
    }
    let mut v: Vec<HWND> = Vec::new();
    unsafe { _ = EnumWindows(Some(each), LPARAM(&raw mut v as isize)) };
    v.into_iter().filter_map(inspect).collect()
}

/// Programs Windows itself has recognised as games (the list behind Game Mode). Undocumented, but it
/// knows games in unusual folders.
fn windows_game_list() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        let path = w!("System\\GameConfigStore\\Children");
        if RegOpenKeyExW(HKEY_CURRENT_USER, path, None, KEY_READ, &mut key).is_err() {
            return out;
        }
        for i in 0.. {
            let (mut name, mut n) = ([0u16; 128], 128);
            if RegEnumKeyExW(key, i, Some(PWSTR(name.as_mut_ptr())), &mut n, None, None, None, None).is_err() {
                break;
            }
            let (mut buf, mut len) = ([0u16; 1024], 2048);
            let value = w!("MatchedExeFullPath");
            let r = RegGetValueW(key, PCWSTR(name.as_ptr()), value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut len));
            if r.is_ok() && len > 2 {
                out.push(String::from_utf16_lossy(&buf[..len as usize / 2 - 1]).to_lowercase());
            }
        }
        _ = RegCloseKey(key);
    }
    out
}

/// Never games, even in full screen or on Windows' list (which contains Discord, for example).
const NOT_GAMES: &[&str] = &[
    "applicationframehost", "battle.net", "brave", "chrome", "clearclip", "code", "devenv", "discord", "discordcanary",
    "discordptb", "dwm", "eadesktop", "epicgameslauncher", "explorer", "firefox", "fthrclips", "galaxyclient", "lockapp",
    "medal", "microsoft.media.player", "mpc-be64", "mpc-hc64", "mpv", "msedge", "msedgewebview2", "nvidia app", "obs64",
    "obsidian", "opera", "photos", "playnite.desktopapp", "playnite.fullscreenapp", "plex", "potplayermini64", "powerpnt",
    "riotclientservices", "riotclientux", "robloxstudiobeta", "screenclippinghost", "searchhost", "shellexperiencehost",
    "slack", "spotify", "startmenuexperiencehost", "steam", "steamwebhelper", "systemsettings", "teams", "textinputhost",
    "ubisoftconnect", "ui32", "upc", "video.ui", "vivaldi", "vlc", "vrmonitor", "wallpaper32", "wallpaper64",
    "windowsterminal", "zoom",
];
const SHELL_CLASSES: &[&str] = &["Progman", "WorkerW", "Shell_TrayWnd", "XamlExplorerHostIslandWindow"];
const GAME_FOLDERS: &[&str] = &[
    "\\steamapps\\common\\", "\\epic games\\", "\\riot games\\", "\\xboxgames\\", "\\gog galaxy\\games\\", "\\gog games\\",
    "\\ubisoft game launcher\\games\\", "\\ea games\\", "\\origin games\\", "\\battle.net\\games\\", "\\roblox\\versions\\",
];

#[derive(Default)]
struct Rules {
    added: Vec<String>,
    ignored: Vec<String>,
    known: Vec<String>,
}
impl Rules {
    /// `focused` also accepts an unknown program that fills the screen the way games do.
    fn is_game(&self, w: &Window, focused: bool) -> bool {
        let exe = w.exe();
        let listed = |l: &[String]| l.iter().any(|e| e.eq_ignore_ascii_case(exe));
        if listed(&self.ignored) {
            return false;
        }
        if listed(&self.added) {
            return true;
        }
        if NOT_GAMES.contains(&exe.trim_end_matches(".exe")) || SHELL_CLASSES.contains(&w.class.as_str()) {
            return false;
        }
        self.known.contains(&w.path)
            || GAME_FOLDERS.iter().any(|f| w.path.contains(f))
            || (exe.starts_with("java") && w.title.starts_with("Minecraft"))
            || (focused && w.fullscreen)
    }
}

/// The window being recorded, shared by the detector, the capture thread and telemetry.
#[derive(Default)]
pub struct Target {
    hwnd: AtomicIsize,
    window: Mutex<Option<Window>>,
}
impl Target {
    /// 0 while no game is running. Cheap enough to ask for on every frame.
    pub fn hwnd(&self) -> isize {
        self.hwnd.load(Relaxed)
    }
    pub fn get(&self) -> Option<Window> {
        self.window.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn set(&self, w: Option<Window>) {
        let hwnd = w.as_ref().map_or(0, |w| w.hwnd);
        *self.window.lock().unwrap_or_else(|e| e.into_inner()) = w;
        self.hwnd.store(hwnd, Relaxed);
    }
}

fn alive(w: &Window) -> bool {
    let h = HWND(w.hwnd as *mut _);
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
        // Store apps report the frame's process here, so only a vanished window counts for them.
        IsWindow(Some(h)).as_bool() && (pid == w.pid || w.class == "ApplicationFrameWindow")
    }
}

/// Look for a game once a second until `stop` is set. A game stays the target while you alt-tab away.
pub fn watch(added: &[String], ignored: &[String], target: &Arc<Target>, stop: &Handle) {
    let mut rules = Rules { added: added.to_vec(), ignored: ignored.to_vec(), known: windows_game_list() };
    let mut round = 0u32;
    loop {
        let current = target.get();
        let held = current.filter(alive);
        let front = unsafe { GetForegroundWindow() };
        let next = if held.as_ref().is_some_and(|w| w.hwnd == front.0 as isize) {
            held
        } else {
            let focused = (!front.is_invalid()).then(|| inspect(front)).flatten().filter(|w| rules.is_game(w, true));
            focused.or(held).or_else(|| windows().into_iter().filter(|w| rules.is_game(w, false)).max_by_key(|w| w.area))
        };
        if next.as_ref().map_or(0, |w| w.hwnd) != target.hwnd() {
            match &next {
                Some(w) => tracing::info!("recording the game window of {} ({})", w.exe(), w.name()),
                None => tracing::info!("the game has closed"),
            }
            target.set(next);
        }
        if stop.wait(1000) {
            return;
        }
        round += 1;
        if round.is_multiple_of(15) {
            rules.known = windows_game_list(); // Windows adds a game when it is first played
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(path: &str, title: &str, fullscreen: bool) -> Window {
        Window { path: path.into(), title: title.into(), fullscreen, ..Default::default() }
    }

    #[test]
    fn games_are_told_apart_from_everything_else() {
        let r = Rules {
            added: vec!["mygame.exe".into(), "chrome.exe".into()],
            ignored: vec!["ue4editor.exe".into()],
            known: vec![r"c:\users\x\turtlestrap\robloxplayerbeta.exe".into(), r"c:\x\discord.exe".into()],
        };
        let yes = |p: &str, t: &str| r.is_game(&win(p, t, false), false);
        assert!(yes(r"e:\steamlibrary\steamapps\common\half-life 2\hl2.exe", "HALF-LIFE 2"));
        assert!(yes(r"c:\users\x\turtlestrap\robloxplayerbeta.exe", "Roblox"), "on Windows' own list");
        assert!(yes(r"d:\mygame.exe", "") && yes(r"c:\chrome.exe", ""), "added by hand wins over everything but ignored");
        assert!(yes(r"c:\java\bin\javaw.exe", "Minecraft 1.21.4") && !yes(r"c:\java\bin\javaw.exe", "Eclipse"));
        assert!(!yes(r"c:\x\discord.exe", "Discord"), "Windows' list contains Discord");
        assert!(!yes(r"e:\steamapps\common\wallpaper_engine\wallpaper64.exe", ""));
        assert!(!yes(r"d:\epic games\ue4editor.exe", ""), "ignored by hand");
        // An unknown program counts only while it is focused and fills the screen.
        let full = win(r"d:\stuff\indie.exe", "Indie", true);
        assert!(r.is_game(&full, true) && !r.is_game(&full, false));
        assert!(!r.is_game(&win(r"c:\vlc.exe", "", true), true));
        let desk = Window { class: "WorkerW".into(), ..win(r"c:\other.exe", "", true) };
        assert!(!r.is_game(&desk, true));
    }

    #[test]
    fn names_are_readable() {
        assert_eq!(win(r"c:\g\cs2.exe", " Counter-Strike 2 ", false).name(), "Counter-Strike 2");
        assert_eq!(win(r"c:\g\cs2.exe", "", false).name(), "cs2");
        assert_eq!(win(r"c:\g\cs2.exe", "", false).exe(), "cs2.exe");
    }
}
