//! Newline-delimited JSON over a local named pipe: the only link between the daemon and the UI.
//!
//! Handles are opened overlapped because a synchronous duplex pipe handle serialises I/O, so a
//! blocked read would stall every write on the same handle.

use crate::{
    config::{Config, EncodeProfile},
    keys::Hotkey,
    win::{Handle, Security, current_user_sid},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::sync::{Arc, Mutex};
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{IO::*, Pipes::*, Threading::*},
    },
    core::HSTRING,
};

const PIPE: &str = r"\\.\pipe\clearclip_ipc_v1";
const MAX_LINE: usize = 1 << 20;

/// `CLEARCLIP_INSTANCE` gives tests and portable copies a private pipe and mutex.
pub fn instance_suffix() -> String {
    std::env::var("CLEARCLIP_INSTANCE").map(|s| format!("_{s}")).unwrap_or_default()
}
fn pipe_name() -> String {
    format!("{PIPE}{}", instance_suffix())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Telemetry {
    pub capturing: bool,
    pub paused: bool,
    pub backend: String,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    /// Frames encoded during the last second.
    pub fps: f32,
    /// True while nothing on screen is changing and encoding is being skipped.
    pub static_skip: bool,
    /// Only games are recorded and none is running.
    pub waiting: bool,
    /// Name and program file of the game being recorded.
    pub game: String,
    pub game_exe: String,
    pub skipped: u64,
    pub dropped: u64,
    pub buffered_secs: f32,
    pub buffer_secs: u32,
    pub arena_used: u64,
    pub arena_cap: u64,
    pub private_bytes: u64,
    pub working_set: u64,
    pub topology: String,
    /// Share of capture-loop wake-ups that Windows placed on a P-core (CPU sets are a soft pin).
    pub pcore_percent: f32,
    /// Rust heap allocations made by the capture thread since the stream became steady.
    pub hot_allocs: u64,
    /// The hotkey also works in games that run as administrator.
    pub admin_hotkey: bool,
    pub hotkey: String,
    pub hotkey_error: String,
    pub audio: String,
    pub error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Receive every event from now on.
    Subscribe,
    Status,
    OpenUi,
    SaveClip,
    SetPaused { paused: bool },
    /// Validate, persist and apply a new configuration.
    ApplyConfig { config: Box<Config> },
    /// Re-read config.toml from disk.
    ReloadConfig,
    SetHotkey { hotkey: Hotkey },
    BeginHotkeyRecord,
    CancelHotkeyRecord,
    /// Dry-run a profile, or the whole custom capture command when `capture` is set.
    ValidateFfmpeg { profile: Box<EncodeProfile>, config: Box<Config>, capture: bool },
    /// Ask for the rights to see the hotkey in games that run as administrator.
    AllowAdminGames,
    Shutdown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Ok,
    Error { message: String },
    Status(Box<Telemetry>),
    ClipSaving,
    ClipSaved { path: String, millis: u64 },
    ClipFailed { error: String },
    ConfigApplied { config: Box<Config> },
    ConfigRejected { error: String },
    HotkeyRecorded { hotkey: Hotkey },
    Validation { ok: bool, message: String },
    Focus,
    DaemonExiting,
}

struct Pipe {
    h: Handle,
    server: bool,
}
impl Drop for Pipe {
    fn drop(&mut self) {
        if self.server {
            unsafe { _ = DisconnectNamedPipe(self.h.0) };
        }
    }
}

/// Finish an overlapped call. Returns `None` on timeout, after cancelling the request.
unsafe fn finish(h: HANDLE, ov: &OVERLAPPED, started: windows::core::Result<()>, ms: u32) -> Result<Option<u32>> {
    unsafe {
        if let Err(e) = started
            && e.code() != ERROR_IO_PENDING.to_hresult()
        {
            return Err(e.into());
        }
        let mut n = 0;
        if WaitForSingleObject(ov.hEvent, ms) != WAIT_OBJECT_0 {
            _ = CancelIoEx(h, Some(ov));
            // The kernel owns `ov` until the cancelled request completes, so wait for it here.
            return match GetOverlappedResult(h, ov, &mut n, true) {
                Ok(()) => Ok(Some(n)),
                Err(_) => Ok(None),
            };
        }
        GetOverlappedResult(h, ov, &mut n, false)?;
        Ok(Some(n))
    }
}

/// The sending half. Cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct Sender {
    pipe: Arc<Pipe>,
    ev: Arc<Mutex<Handle>>,
}
impl Sender {
    pub fn send<T: Serialize>(&self, msg: &T) -> Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        let ev = self.ev.lock().unwrap_or_else(|e| e.into_inner());
        let mut rest = &line[..];
        while !rest.is_empty() {
            let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
            let n = unsafe {
                let r = WriteFile(self.pipe.h.0, Some(rest), None, Some(&mut ov));
                finish(self.pipe.h.0, &ov, r, 2000)?
            };
            match n {
                Some(n) if n > 0 => rest = &rest[n as usize..],
                _ => bail!("the other side of the pipe is not reading"),
            }
        }
        Ok(())
    }
    fn same(&self, o: &Sender) -> bool {
        Arc::ptr_eq(&self.pipe, &o.pipe)
    }
}

/// The receiving half.
pub struct Receiver {
    pipe: Arc<Pipe>,
    ev: Handle,
    buf: Vec<u8>,
}
impl Receiver {
    /// Block until a full message arrives. `Ok(None)` means the timeout passed.
    pub fn recv<T: DeserializeOwned>(&mut self, ms: u32) -> Result<Option<T>> {
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                let msg = serde_json::from_slice(&self.buf[..i]).context("malformed IPC message");
                self.buf.drain(..=i);
                return msg.map(Some);
            }
            if self.buf.len() > MAX_LINE {
                bail!("IPC message too long");
            }
            let mut chunk = [0u8; 4096];
            let mut ov = OVERLAPPED { hEvent: self.ev.0, ..Default::default() };
            let n = unsafe {
                let r = ReadFile(self.pipe.h.0, Some(&mut chunk), None, Some(&mut ov));
                finish(self.pipe.h.0, &ov, r, ms)?
            };
            match n {
                None => return Ok(None),
                Some(0) => bail!("pipe closed"),
                Some(n) => self.buf.extend_from_slice(&chunk[..n as usize]),
            }
        }
    }
}

fn split(h: Handle, server: bool) -> Result<(Sender, Receiver)> {
    let pipe = Arc::new(Pipe { h, server });
    Ok((
        Sender { pipe: pipe.clone(), ev: Arc::new(Mutex::new(Handle::event(true)?)) },
        Receiver { pipe, ev: Handle::event(true)?, buf: Vec::new() },
    ))
}

/// Connect to the daemon, waiting up to `ms` for a free pipe instance.
pub fn connect(ms: u32) -> Result<(Sender, Receiver)> {
    let name = HSTRING::from(pipe_name());
    let end = std::time::Instant::now() + std::time::Duration::from_millis(u64::from(ms));
    loop {
        // SECURITY_IDENTIFICATION stops a rogue server from impersonating us.
        let r = unsafe {
            CreateFileW(
                &name,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match r {
            Ok(h) => return split(Handle(h), false),
            Err(e) if std::time::Instant::now() >= end => return Err(e).context("the ClearClip daemon is not reachable"),
            Err(_) => unsafe {
                if !WaitNamedPipeW(&name, 50).as_bool() {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            },
        }
    }
}

/// Send one request and wait for its direct reply.
pub fn request(req: &Request, ms: u32) -> Result<Event> {
    let (tx, mut rx) = connect(ms)?;
    tx.send(req)?;
    rx.recv(ms.max(3000))?.context("the daemon did not answer")
}

/// Every connected client that asked for events.
#[derive(Clone, Default)]
pub struct Subscribers(Arc<Mutex<Vec<Sender>>>);
impl Subscribers {
    pub fn broadcast(&self, ev: &Event) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| c.send(ev).is_ok());
    }
    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }
    fn add(&self, s: Sender) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(s);
    }
    fn remove(&self, s: &Sender) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| !c.same(s));
    }
}

/// Accept clients until the process exits. `handler` runs on the client's own thread.
pub fn serve(subs: Subscribers, handler: Arc<dyn Fn(Request) -> Option<Event> + Send + Sync>) -> Result<()> {
    // Only this user and SYSTEM may connect; remote clients are rejected outright.
    let sec = Security::from_sddl(&format!("D:P(A;;GA;;;SY)(A;;GA;;;{})", current_user_sid()?))?;
    let name = HSTRING::from(pipe_name());
    let create = move |first: bool| -> Result<Handle> {
        // Capture all of `sec`. Naming only `sec.sa` below would copy that one field into the closure and
        // free the descriptor it points to as soon as this function returns.
        let sec = &sec;
        let mut mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let h = unsafe {
            CreateNamedPipeW(
                &name,
                mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                16 * 1024,
                16 * 1024,
                0,
                Some(&sec.sa),
            )
        };
        if h.is_invalid() {
            return Err(windows::core::Error::from_thread()).context("cannot create the IPC pipe");
        }
        Ok(Handle(h))
    };
    struct SendIt<T>(T);
    // SAFETY: the security descriptor captured by `create` is only read.
    unsafe impl<T> Send for SendIt<T> {}
    impl<T: Fn(bool) -> Result<Handle>> SendIt<T> {
        fn call(&self, first: bool) -> Result<Handle> {
            (self.0)(first)
        }
    }
    let create = SendIt(create);
    let mut next = create.call(true)?;
    std::thread::Builder::new().name("ipc-accept".into()).stack_size(128 * 1024).spawn(move || {
        crate::daemon::affinity::set_thread_qos(crate::daemon::affinity::Qos::Eco);
        loop {
            let connected = (|| -> Result<()> {
                let ev = Handle::event(true)?;
                let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
                unsafe {
                    match ConnectNamedPipe(next.0, Some(&mut ov)) {
                        Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
                        r => {
                            finish(next.0, &ov, r, INFINITE)?;
                        }
                    }
                }
                Ok(())
            })();
            let fresh = loop {
                match create.call(false) {
                    Ok(h) => break h,
                    Err(e) => {
                        tracing::error!("{e:#}");
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                }
            };
            let client = std::mem::replace(&mut next, fresh);
            if connected.is_err() {
                continue;
            }
            let (subs, handler) = (subs.clone(), handler.clone());
            let _ = std::thread::Builder::new().name("ipc-client".into()).stack_size(512 * 1024).spawn(move || {
                crate::daemon::affinity::set_thread_qos(crate::daemon::affinity::Qos::Eco);
                let Ok((tx, mut rx)) = split(client, true) else { return };
                loop {
                    match rx.recv::<Request>(INFINITE) {
                        Ok(Some(Request::Subscribe)) => {
                            subs.add(tx.clone());
                            if tx.send(&Event::Ok).is_err() {
                                break;
                            }
                        }
                        Ok(Some(req)) => {
                            if let Some(ev) = handler(req)
                                && tx.send(&ev).is_err()
                            {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::debug!("ipc client left: {e:#}");
                            break;
                        }
                    }
                }
                subs.remove(&tx);
            });
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_protocol_is_single_line_and_round_trips() {
        let req = Request::ApplyConfig { config: Box::default() };
        let s = serde_json::to_string(&req).unwrap();
        assert!(!s.contains('\n'));
        assert!(matches!(serde_json::from_str(&s).unwrap(), Request::ApplyConfig { config } if *config == Config::default()));
        let t = Telemetry { fps: 59.9, capturing: true, ..Default::default() };
        let s = serde_json::to_string(&Event::Status(Box::new(t.clone()))).unwrap();
        assert!(matches!(serde_json::from_str(&s).unwrap(), Event::Status(x) if *x == t));
    }

    #[test]
    fn pipe_serves_requests_and_broadcasts() {
        // SAFETY: set before any other thread in this test reads it; no other test uses the pipe.
        unsafe { std::env::set_var("CLEARCLIP_INSTANCE", format!("test{}", std::process::id())) };
        let subs = Subscribers::default();
        serve(
            subs.clone(),
            Arc::new(|r| match r {
                Request::Status => Some(Event::Status(Box::default())),
                _ => Some(Event::Error { message: "no".into() }),
            }),
        )
        .unwrap();
        assert!(matches!(request(&Request::Status, 2000).unwrap(), Event::Status(_)));
        let (tx, mut rx) = connect(2000).unwrap();
        tx.send(&Request::Subscribe).unwrap();
        assert!(matches!(rx.recv(2000).unwrap(), Some(Event::Ok)));
        // A blocked read must not stop a write on the same pipe.
        assert!(rx.recv::<Event>(50).unwrap().is_none());
        subs.broadcast(&Event::ClipSaved { path: r"C:\a b\ü.mp4".into(), millis: 5 });
        assert!(matches!(rx.recv(2000).unwrap(), Some(Event::ClipSaved { path, .. }) if path.ends_with("ü.mp4")));
        tx.send(&Request::Status).unwrap();
        assert!(matches!(rx.recv(2000).unwrap(), Some(Event::Status(_))));
        drop((tx, rx));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(subs.is_empty());
    }
}
