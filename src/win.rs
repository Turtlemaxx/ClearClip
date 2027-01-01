//! Thin Win32 helpers shared by the daemon and the UI.

use anyhow::{Context, Result, bail};
use std::{
    ffi::OsStr,
    os::windows::{ffi::OsStrExt, io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::OnceLock,
};
use windows::{
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        System::{
            Com::*, JobObjects::*, Performance::*, ProcessStatus::*, Registry::*, Threading::*,
        },
        Storage::FileSystem::*,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// An owned kernel handle that may cross threads (events, pipes, jobs, timers).
pub struct Handle(pub HANDLE);
// SAFETY: kernel handles are process-wide and every API we call on them is thread-safe.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe { _ = CloseHandle(self.0) };
        }
    }
}

impl Handle {
    pub fn event(manual_reset: bool) -> Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null())? }))
    }
    pub fn set(&self) {
        unsafe { _ = SetEvent(self.0) };
    }
    pub fn is_set(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
    /// Returns true if the handle was signalled before the timeout.
    pub fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

fn qpc_freq() -> i64 {
    static F: OnceLock<i64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0;
        unsafe { _ = QueryPerformanceFrequency(&mut f) };
        f.max(1)
    })
}

/// Convert raw QPC ticks to the 100 ns units that Media Foundation and WASAPI use.
pub fn ticks_to_100ns(t: i64) -> i64 {
    (i128::from(t) * 10_000_000 / i128::from(qpc_freq())) as i64
}

pub fn now_100ns() -> i64 {
    let mut t = 0;
    unsafe { _ = QueryPerformanceCounter(&mut t) };
    ticks_to_100ns(t)
}

/// Security attributes built from an SDDL string, freed on drop.
pub struct Security {
    sd: PSECURITY_DESCRIPTOR,
    pub sa: SECURITY_ATTRIBUTES,
}
impl Security {
    pub fn from_sddl(sddl: &str) -> Result<Self> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(sddl), SDDL_REVISION_1, &mut sd, None)?;
        }
        Ok(Self {
            sd,
            sa: SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            },
        })
    }
}
impl Drop for Security {
    fn drop(&mut self) {
        unsafe { _ = LocalFree(Some(HLOCAL(self.sd.0))) };
    }
}

pub fn current_user_sid() -> Result<String> {
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok)?;
        let tok = Handle(tok);
        let mut len = 0;
        _ = GetTokenInformation(tok.0, TokenUser, None, 0, &mut len);
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        GetTokenInformation(tok.0, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len)?;
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut s)?;
        let out = s.to_string();
        _ = LocalFree(Some(HLOCAL(s.0.cast())));
        Ok(out?)
    }
}

/// Start another copy of this executable through the UAC prompt.
pub fn run_elevated(args: &str) -> Result<Handle> {
    let (exe, args) = (wide(std::env::current_exe()?), wide(args));
    let mut i = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut i) }.ok().context("Windows did not grant administrator rights")?;
    if i.hProcess.is_invalid() {
        bail!("Windows did not report the started program");
    }
    Ok(Handle(i.hProcess))
}

/// Whether this process runs as administrator although the user's other programs do not.
pub fn has_extra_rights() -> bool {
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let (tok, mut kind, mut len) = (Handle(tok), TOKEN_ELEVATION_TYPE::default(), 0);
        let size = size_of::<TOKEN_ELEVATION_TYPE>() as u32;
        // Without UAC everything is an administrator, and there is nothing to protect.
        GetTokenInformation(tok.0, TokenElevationType, Some((&raw mut kind).cast()), size, &mut len).is_ok()
            && kind == TokenElevationTypeFull
    }
}

/// Start this executable again with the ordinary rights of the desktop.
pub fn run_as_desktop_user(args: &str) -> Result<()> {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetShellWindow(), Some(&mut pid));
        let shell = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).context("the desktop is not running")?);
        let (mut tok, mut own) = (HANDLE::default(), HANDLE::default());
        OpenProcessToken(shell.0, TOKEN_DUPLICATE | TOKEN_QUERY, &mut tok)?;
        let tok = Handle(tok);
        let access = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
        DuplicateTokenEx(tok.0, access, None, SecurityImpersonation, TokenPrimary, &mut own)?;
        let own = Handle(own);
        let exe = std::env::current_exe()?;
        let mut line = wide(format!("\"{}\" {args}", exe.display()));
        let (si, mut pi) = (STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() }, PROCESS_INFORMATION::default());
        let exe = wide(&exe);
        CreateProcessWithTokenW(
            own.0,
            CREATE_PROCESS_LOGON_FLAGS(0),
            PCWSTR(exe.as_ptr()),
            Some(PWSTR(line.as_mut_ptr())),
            PROCESS_CREATION_FLAGS(0),
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )?;
        drop((Handle(pi.hProcess), Handle(pi.hThread)));
    }
    Ok(())
}

/// Private bytes of a process, which is what the process actually costs the system.
pub fn private_bytes() -> (u64, u64) {
    let mut c = PROCESS_MEMORY_COUNTERS_EX::default();
    unsafe {
        _ = GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut c).cast(),
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        );
    }
    (c.PrivateUsage as u64, c.WorkingSetSize as u64)
}

/// Full path of a running program. Needs no rights beyond what every user has.
pub fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let h = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?);
        let (mut b, mut n) = ([0u16; 1024], 1024);
        QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n).ok()?;
        Some(String::from_utf16_lossy(&b[..n as usize]))
    }
}

/// When a process started, in 100 ns units.
pub fn process_started(pid: u32) -> Option<u64> {
    unsafe {
        let h = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?);
        let mut t = [FILETIME::default(); 4];
        let [a, b, c, d] = &mut t;
        GetProcessTimes(h.0, a, b, c, d).ok()?;
        Some(u64::from(t[0].dwHighDateTime) << 32 | u64::from(t[0].dwLowDateTime))
    }
}

/// The name a program gives itself, e.g. `Discord` or `Google Chrome`.
pub fn program_name(path: &str) -> String {
    let described = || unsafe {
        let p = HSTRING::from(path);
        let n = GetFileVersionInfoSizeW(&p, None);
        if n == 0 {
            return None;
        }
        let mut data = vec![0u32; (n as usize).div_ceil(4)];
        GetFileVersionInfoW(&p, None, n, data.as_mut_ptr().cast()).ok()?;
        let (mut q, mut len) = (std::ptr::null_mut(), 0);
        let lang = VerQueryValueW(data.as_ptr().cast(), w!("\\VarFileInfo\\Translation"), &mut q, &mut len);
        let (l, c) = if lang.as_bool() && len >= 4 { *q.cast::<(u16, u16)>() } else { (0x409, 1200) };
        let key = HSTRING::from(format!("\\StringFileInfo\\{l:04x}{c:04x}\\FileDescription"));
        if !VerQueryValueW(data.as_ptr().cast(), &key, &mut q, &mut len).as_bool() || len == 0 {
            return None;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(q.cast::<u16>(), len as usize));
        let s = s.trim_end_matches('\0').trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    described().unwrap_or_else(|| Path::new(path).file_stem().unwrap_or_default().to_string_lossy().into_owned())
}

/// A job object that kills every assigned child when this process ends, however it ends.
struct KillJob(Handle);
impl KillJob {
    fn new() -> Result<Self> {
        unsafe {
            let h = Handle(CreateJobObjectW(None, PCWSTR::null())?);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                h.0,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
            Ok(Self(h))
        }
    }
    fn assign(&self, child: &Child) {
        unsafe { _ = AssignProcessToJobObject(self.0.0, HANDLE(child.as_raw_handle())) };
    }
}

static SPAWNING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Start a child that Windows kills together with this process.
pub fn spawn_tied(c: &mut Command) -> std::io::Result<Child> {
    static JOB: OnceLock<Option<KillJob>> = OnceLock::new();
    let _busy = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
    let child = c.spawn()?;
    if let Some(j) = JOB.get_or_init(|| KillJob::new().ok()) {
        j.assign(&child);
    }
    Ok(child)
}

/// Exit at once, but never between starting a child and tying it to this process.
pub fn exit(code: i32) -> ! {
    let _idle = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
    std::process::exit(code)
}

/// A `Command` that never flashes a console window.
pub fn hidden_command(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("ClearClip");

pub fn set_autostart(on: bool) -> Result<()> {
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None)
            .ok()?;
        let r = if on {
            let v = wide(format!("\"{}\" --autostart", std::env::current_exe()?.display()));
            let bytes = std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), v.len() * 2);
            RegSetValueExW(key, RUN_VALUE, None, REG_SZ, Some(bytes)).ok()
        } else {
            match RegDeleteValueW(key, RUN_VALUE) {
                ERROR_FILE_NOT_FOUND => Ok(()),
                e => e.ok(),
            }
        };
        _ = RegCloseKey(key);
        r.context("cannot update the Windows startup entry")
    }
}

pub fn autostart_enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

/// COM for the current thread, balanced on drop.
pub struct ComGuard(bool);
impl ComGuard {
    pub fn mta() -> Self {
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() })
    }
    pub fn sta() -> Self {
        Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok() })
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Native folder picker. Runs on its own STA thread so the UI's event loop is never re-entered.
pub fn pick_folder() -> Option<PathBuf> {
    std::thread::spawn(|| unsafe {
        let _com = ComGuard::sta();
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dlg.SetOptions(dlg.GetOptions().ok()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        dlg.Show(None).ok()?;
        let name = dlg.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0.cast()));
        path
    })
    .join()
    .ok()
    .flatten()
}

pub fn reveal_in_explorer(path: &Path) {
    // Explorer parses its own command line, so the quoting has to be written out by hand.
    let _ = Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
}

/// Move a file to the Recycle Bin.
pub fn recycle(path: &Path) -> Result<()> {
    let mut from = wide(path);
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted.as_bool() {
        bail!("Windows could not delete the file (code {r:#x}); it may be open in another program");
    }
    Ok(())
}

/// Local time as `2027-01-31_21-05-09`, used in clip file names.
pub fn local_timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// Format a file time as local `2027-01-31 21:05`.
pub fn format_local(t: std::time::SystemTime) -> String {
    use windows::Win32::System::Time::*;
    let ticks = t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() / 100).unwrap_or(0) as u64;
    let ft = ticks + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc).is_err() {
            return String::new();
        }
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}", loc.wYear, loc.wMonth, loc.wDay, loc.wHour, loc.wMinute)
}

/// A file or folder that is removed when the guard goes out of scope.
pub struct TempPath(pub PathBuf);
impl TempPath {
    pub fn dir(tag: &str) -> Result<Self> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "clearclip-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).with_context(|| format!("cannot create {}", p.display()))?;
        Ok(Self(p))
    }
}
impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = if self.0.is_dir() { std::fs::remove_dir_all(&self.0) } else { std::fs::remove_file(&self.0) };
    }
}

/// Last-resort message for errors that happen before any window exists.
pub fn error_box(text: &str) {
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("ClearClip"), MB_ICONERROR | MB_SETFOREGROUND);
    }
}
