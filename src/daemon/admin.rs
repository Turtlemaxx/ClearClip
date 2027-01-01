//! Hotkeys in games that run as administrator.
//!
//! Windows hides the keys pressed in such a game from ordinary programs. Running the whole recorder as
//! administrator would solve that, but it starts FFmpeg from a folder that any program may write to and
//! takes orders over a pipe, so every program on the PC could become administrator through it.
//!
//! Instead, a second copy of ClearClip gets the rights, and all it does is watch for one hotkey and set an
//! event. It reads no files, writes none, and accepts nothing but the command line that the user has
//! confirmed in the UAC prompt.

use super::hotkey::{HotkeyEvent, HotkeyThread};
use crate::{
    config::{HotkeyBackend, HotkeyConfig},
    win::{self, Handle, Security},
};
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use windows::{
    Win32::System::{LibraryLoader::*, Threading::*},
    core::HSTRING,
};

pub const FLAG: &str = "--hotkey-helper";

fn event_name(daemon: u32, what: &str) -> HSTRING {
    HSTRING::from(format!("Local\\ClearClipHotkey{daemon}{what}"))
}

/// The daemon's side.
pub struct Link {
    /// Set by the helper on every key press.
    pub pressed: Handle,
    stop: Handle,
    helper: Option<Handle>,
}

impl Link {
    pub fn new() -> Result<Self> {
        let me = std::process::id();
        let sec = Security::from_sddl(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{})", win::current_user_sid()?))?;
        unsafe {
            Ok(Self {
                pressed: Handle(CreateEventW(Some(&sec.sa), false, false, &event_name(me, "Pressed"))?),
                stop: Handle(CreateEventW(Some(&sec.sa), true, false, &event_name(me, "Stop"))?),
                helper: None,
            })
        }
    }
    pub fn active(&self) -> bool {
        self.helper.as_ref().is_some_and(|h| !h.wait(0))
    }
    pub fn attach(&mut self, helper: Handle) {
        self.helper = Some(helper);
    }
    /// A helper knows only the hotkey it was started with, so a new hotkey ends it.
    pub fn stop(&mut self) {
        if let Some(h) = self.helper.take() {
            self.stop.set();
            h.wait(2000);
            unsafe { _ = ResetEvent(self.stop.0) };
        }
    }
}

/// Shows the UAC prompt and returns the running helper.
pub fn start_helper(hk: &HotkeyConfig) -> Result<Handle> {
    win::run_elevated(&arguments(std::process::id(), hk))
}

fn arguments(daemon: u32, hk: &HotkeyConfig) -> String {
    format!("{FLAG} {daemon} {} {}", hk.debounce_ms, hk.save_clip)
}

fn parse(args: &[String]) -> Result<(u32, HotkeyConfig)> {
    let [flag, daemon, debounce, key @ ..] = args else { bail!("incomplete command line") };
    if flag != FLAG {
        bail!("not a helper");
    }
    let save_clip = key.join(" ").parse().ok().context("unknown hotkey")?;
    let cfg = HotkeyConfig { save_clip, debounce_ms: debounce.parse()?, backend: HotkeyBackend::RawInput, sound: false };
    Ok((daemon.parse()?, cfg))
}

/// The helper itself. Ends together with the daemon that asked for it.
pub fn run_helper(args: &[String]) -> Result<()> {
    // The same for DLLs that Windows loads later on; see build.rs for the others.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)? };
    let (daemon, cfg) = parse(args)?;
    let (parent, pressed, stop) = unsafe {
        (
            Handle(OpenProcess(PROCESS_SYNCHRONIZE, false, daemon)?),
            Handle(OpenEventW(EVENT_MODIFY_STATE, false, &event_name(daemon, "Pressed"))?),
            Handle(OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &event_name(daemon, "Stop"))?),
        )
    };
    let _keys = HotkeyThread::start(
        cfg,
        Arc::new(move |e| {
            if let HotkeyEvent::Trigger(_) = e {
                pressed.set();
            }
        }),
    )?;
    unsafe { WaitForMultipleObjects(&[parent.0, stop.0], false, INFINITE) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_arguments_survive_the_command_line() {
        for key in ["Ctrl+F8", "F24", "Ctrl+Alt+Shift+Num 5"] {
            let Ok(save_clip) = key.parse() else { continue };
            let hk = HotkeyConfig { save_clip, debounce_ms: 250, ..Default::default() };
            let args: Vec<String> = arguments(42, &hk).split_whitespace().map(str::to_string).collect();
            let (daemon, back) = parse(&args).unwrap();
            assert_eq!((daemon, back.save_clip, back.debounce_ms), (42, hk.save_clip, 250));
        }
        assert!(parse(&[FLAG.into(), "x".into(), "1".into(), "F8".into()]).is_err());
    }

    #[test]
    fn helper_ends_when_told_to() {
        let mut link = Link::new().unwrap();
        let args: Vec<String> = arguments(std::process::id(), &HotkeyConfig::default()).split(' ').map(str::to_string).collect();
        let t = std::thread::spawn(move || run_helper(&args).is_ok());
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(!t.is_finished(), "it stays while the daemon runs");
        link.stop.set();
        assert!(t.join().unwrap());
        link.stop();
        assert!(!link.active());
    }
}
