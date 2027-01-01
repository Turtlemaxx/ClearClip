//! The headless daemon: tray icon, hotkey, capture engine, saver and IPC server.

pub mod admin;
pub mod affinity;
pub mod audio;
pub mod ffmpeg_capture;
pub mod game;
pub mod hotkey;
pub mod mkv;
pub mod native_capture;
pub mod ring_buffer;
pub mod saver;
pub mod window_capture;

use crate::{
    config::{CaptureBackend, Config},
    ffmpeg::probe,
    ipc::{self, Event, Request, Subscribers, Telemetry},
    win::{self, Handle, Security, now_100ns},
};
use anyhow::{Context, Result, bail};
use hotkey::{HotkeyEvent, HotkeyThread};
use native_capture::CaptureCtx;
use ring_buffer::RingBuffer;
use std::{
    process::{Child, Command},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    thread::JoinHandle,
};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use windows::{
    Win32::{Foundation::*, System::Threading::*, UI::WindowsAndMessaging::*},
    core::HSTRING,
};

/// Lock-free counters written by the capture threads and read by telemetry.
#[derive(Default)]
pub struct Stats {
    pub encoded: AtomicU64,
    pub skipped: AtomicU64,
    pub dropped: AtomicU64,
    pub wakeups: AtomicU64,
    pub pcore_hits: AtomicU64,
    pub hot_allocs: AtomicU64,
    pub is_static: AtomicBool,
    pub capturing: AtomicBool,
    /// No game is running, and only games are recorded.
    pub waiting: AtomicBool,
    has_error: AtomicBool,
    size: (AtomicU32, AtomicU32),
    text: Mutex<StatText>,
}
#[derive(Default, Clone)]
struct StatText {
    encoder: String,
    audio: String,
    error: String,
}
impl Stats {
    fn text(&self) -> std::sync::MutexGuard<'_, StatText> {
        self.text.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn set_stream(&self, encoder: &str, w: u32, h: u32) {
        self.text().encoder = encoder.to_string();
        self.size.0.store(w, Relaxed);
        self.size.1.store(h, Relaxed);
    }
    pub fn set_error(&self, e: String) {
        self.text().error = e;
        self.has_error.store(true, Relaxed);
    }
    pub fn clear_error(&self) {
        if self.has_error.swap(false, Relaxed) {
            self.text().error.clear();
        }
    }
    pub fn set_audio(&self, a: String) {
        self.text().audio = a;
    }
}

/// The running capture threads and their replay buffer. Dropping it stops and joins everything.
pub struct Engine {
    pub ring: Arc<RingBuffer>,
    pub stats: Arc<Stats>,
    game: Option<Arc<game::Target>>,
    stop: Arc<Handle>,
    threads: Vec<JoinHandle<()>>,
}

impl Engine {
    pub fn start(cfg: &Config) -> Result<Self> {
        let c = &cfg.capture;
        let ring = RingBuffer::for_stream(cfg.capture_bytes_per_sec(), c.buffer_secs, c.fps, cfg.audio.sample_rate)?;
        let stats = Arc::new(Stats::default());
        let stop = Arc::new(Handle::event(true)?);
        let mut threads = Vec::new();
        let game = cfg.records_game_only().then(Arc::<game::Target>::default);
        if let Some(g) = &game {
            let (g, c, stop) = (g.clone(), c.clone(), stop.clone());
            stats.waiting.store(true, Relaxed);
            threads.push(std::thread::Builder::new().name("games".into()).stack_size(256 * 1024).spawn(move || {
                affinity::set_thread_qos(affinity::Qos::Eco);
                game::watch(&c.games, &c.not_games, &g, &stop);
            })?);
        }
        let ctx = CaptureCtx::new(cfg.clone(), ring.clone(), stats.clone(), stop.clone(), game.clone());
        let native = c.backend == CaptureBackend::Native;
        threads.push(std::thread::Builder::new().name("capture".into()).stack_size(1 << 20).spawn(move || {
            if native { native_capture::run(&ctx) } else { ffmpeg_capture::run(&ctx) }
        })?);
        if cfg.audio.system || cfg.audio.mic {
            let (a, pin) = (cfg.audio.clone(), c.ecore_pinning);
            let (ring, stats, stop, game) = (ring.clone(), stats.clone(), stop.clone(), game.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("audio".into())
                    .stack_size(512 * 1024)
                    .spawn(move || audio::run(&a, pin, game.as_deref(), &ring, &stats, &stop))?,
            );
        } else {
            stats.set_audio("Off".into());
        }
        Ok(Self { ring, stats, game, stop, threads })
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.set();
        for t in self.threads.drain(..) {
            _ = t.join();
        }
    }
}

enum Cmd {
    OpenUi,
    Save(i64),
    SetPaused(bool),
    ToggleGameOnly,
    Apply(Box<Config>),
    Record(bool),
    Recorded(crate::keys::Hotkey),
    HotkeyStatus(String),
    Saved(saver::Outcome),
    /// The hotkey, from our own hotkey thread or from the helper with administrator rights.
    Pressed(i64),
    Helper(Handle),
    Shutdown,
}

#[derive(Clone)]
struct Bus {
    tx: mpsc::Sender<Cmd>,
    wake: Arc<Handle>,
}
impl Bus {
    fn send(&self, c: Cmd) {
        _ = self.tx.send(c);
        self.wake.set();
    }
}

fn names() -> (String, String) {
    let s = ipc::instance_suffix();
    (format!("Local\\ClearClipDaemonMutex{s}"), format!("Local\\ClearClipOpenUi{s}"))
}

/// Ask a daemon that is already running to show its window.
fn signal_running_instance() {
    if ipc::request(&Request::OpenUi, 1500).is_ok() {
        return;
    }
    // The pipe may be busy; the event always works.
    unsafe {
        if let Ok(h) = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(names().1)) {
            Handle(h).set();
        }
    }
}

fn acquire_instance() -> Result<Option<Handle>> {
    unsafe {
        match CreateMutexW(None, false, &HSTRING::from(names().0)) {
            Ok(h) => {
                let taken = GetLastError() == ERROR_ALREADY_EXISTS;
                let h = Handle(h);
                Ok((!taken).then_some(h))
            }
            Err(e) if e.code() == E_ACCESSDENIED => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

/// The icon is blue while recording and grey otherwise.
fn icon(active: bool) -> Result<Icon> {
    const N: u32 = 32;
    Ok(Icon::from_rgba(crate::icon::rgba(N, if active { crate::icon::BLUE } else { crate::icon::GREY }), N, N)?)
}

struct Daemon {
    cfg: Arc<Mutex<Config>>,
    engine: Option<Engine>,
    paused: bool,
    subs: Subscribers,
    ui: Option<Child>,
    hotkey: HotkeyThread,
    hotkey_error: String,
    saver: mpsc::Sender<saver::Job>,
    saving: u32,
    tray: TrayIcon,
    pause_item: MenuItem,
    game_item: CheckMenuItem,
    shown: Option<(bool, String)>,
    last_sample: (i64, u64),
    /// Frames per second and P-core share over the last sample period.
    rates: (f32, f32),
    admin: admin::Link,
    last_press: i64,
    last_error: String,
}

impl Daemon {
    fn cfg(&self) -> Config {
        self.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn restart_engine(&mut self) {
        self.engine = None;
        let cfg = self.cfg();
        affinity::apply_process(cfg.capture.ecore_pinning);
        if self.paused || !cfg.capture.replay_enabled {
            return;
        }
        match Engine::start(&cfg) {
            Ok(e) => self.engine = Some(e),
            Err(e) => {
                tracing::error!("{e:#}");
                self.last_error = format!("{e:#}");
            }
        }
        self.last_sample = (now_100ns(), 0);
    }

    fn open_ui(&mut self) {
        if let Some(c) = &mut self.ui
            && matches!(c.try_wait(), Ok(None))
        {
            unsafe { _ = AllowSetForegroundWindow(c.id()) };
            self.subs.broadcast(&Event::Focus);
            return;
        }
        let spawned = std::env::current_exe().and_then(|exe| Command::new(exe).arg("--ui").spawn());
        match spawned {
            Ok(c) => {
                unsafe { _ = AllowSetForegroundWindow(c.id()) };
                self.ui = Some(c);
            }
            Err(e) => tracing::error!("cannot start the window: {e}"),
        }
    }

    fn save_clip(&mut self, trigger: i64) {
        let cfg = self.cfg();
        let Some(e) = &self.engine else {
            self.clip_failed("the replay buffer is off".into());
            return;
        };
        if cfg.hotkey.sound {
            hotkey::play_cue(true);
        }
        self.subs.broadcast(&Event::ClipSaving);
        self.saving += 1;
        _ = self.saver.send(saver::Job { ring: e.ring.clone(), cfg: Box::new(cfg), trigger });
    }

    fn clip_failed(&mut self, error: String) {
        tracing::error!("clip failed: {error}");
        if self.cfg().hotkey.sound {
            hotkey::play_cue(false);
        }
        self.subs.broadcast(&Event::ClipFailed { error });
    }

    fn telemetry(&mut self) -> Telemetry {
        let cfg = self.cfg();
        let (private_bytes, working_set) = win::private_bytes();
        let mut t = Telemetry {
            paused: self.paused || !cfg.capture.replay_enabled,
            buffer_secs: cfg.capture.buffer_secs,
            backend: match cfg.capture.backend {
                CaptureBackend::Native => "Native zero-copy",
                CaptureBackend::Ffmpeg => "Custom FFmpeg",
            }
            .into(),
            private_bytes,
            working_set,
            topology: affinity::describe(cfg.capture.ecore_pinning),
            admin_hotkey: self.admin.active(),
            hotkey: cfg.hotkey.save_clip.to_string(),
            hotkey_error: self.hotkey_error.clone(),
            error: self.last_error.clone(),
            ..Default::default()
        };
        if let Some(e) = &self.engine {
            let s = &e.stats;
            let (now, n) = (now_100ns(), s.encoded.load(Relaxed));
            let dt = (now - self.last_sample.0).max(1);
            if dt > 5_000_000 {
                let (hits, wakeups) = (s.pcore_hits.swap(0, Relaxed), s.wakeups.swap(0, Relaxed).max(1));
                self.rates = (
                    (n.saturating_sub(self.last_sample.1)) as f32 * 1e7 / dt as f32,
                    hits as f32 * 100.0 / wakeups as f32,
                );
                self.last_sample = (now, n);
            }
            (t.fps, t.pcore_percent) = self.rates;
            let r = e.ring.stats();
            let text = s.text().clone();
            t.capturing = s.capturing.load(Relaxed);
            t.static_skip = s.is_static.load(Relaxed);
            t.waiting = s.waiting.load(Relaxed);
            if let Some(g) = e.game.as_ref().and_then(|g| g.get()) {
                (t.game, t.game_exe) = (g.name(), g.exe().to_string());
            }
            t.skipped = s.skipped.load(Relaxed);
            t.dropped = s.dropped.load(Relaxed);
            t.hot_allocs = s.hot_allocs.load(Relaxed);
            t.buffered_secs = (r.span_100ns as f32 / 1e7).min(cfg.capture.buffer_secs as f32);
            (t.arena_used, t.arena_cap) = (r.used as u64, r.capacity as u64);
            (t.width, t.height) = (s.size.0.load(Relaxed), s.size.1.load(Relaxed));
            (t.encoder, t.audio) = (text.encoder, text.audio);
            if !text.error.is_empty() {
                t.error = text.error;
            }
        }
        t
    }

    fn refresh_tray(&mut self) {
        let active = self.engine.as_ref().is_some_and(|e| e.stats.capturing.load(Relaxed));
        let cfg = self.cfg();
        let waiting = self.engine.as_ref().is_some_and(|e| e.stats.waiting.load(Relaxed));
        self.game_item.set_checked(cfg.capture.game_only);
        let tip = if waiting {
            "ClearClip: waiting for a game".into()
        } else if active {
            format!("ClearClip: buffering {} s ({} to save)", cfg.capture.buffer_secs, cfg.hotkey.save_clip)
        } else if self.engine.is_some() {
            "ClearClip: waiting for the screen".into()
        } else {
            "ClearClip: paused".into()
        };
        if self.shown.as_ref() == Some(&(active, tip.clone())) {
            return;
        }
        if let Ok(i) = icon(active) {
            _ = self.tray.set_icon(Some(i));
        }
        _ = self.tray.set_tooltip(Some(&tip));
        self.pause_item.set_text(if self.engine.is_some() { "Pause buffer" } else { "Resume buffer" });
        self.shown = Some((active, tip));
    }

    fn broadcast_status(&mut self) {
        if !self.subs.is_empty() {
            let t = self.telemetry();
            self.subs.broadcast(&Event::Status(Box::new(t)));
        }
    }

    /// Returns false when the daemon should exit.
    fn handle(&mut self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::OpenUi => self.open_ui(),
            Cmd::Save(t) => self.save_clip(t),
            Cmd::Pressed(t) => {
                // In an ordinary window both the daemon and the helper see the same key press.
                if t - self.last_press > 2_000_000 {
                    self.last_press = t;
                    self.save_clip(t);
                }
            }
            Cmd::Helper(h) => self.admin.attach(h),
            Cmd::SetPaused(p) => {
                self.paused = p;
                if !p && !self.cfg().capture.replay_enabled {
                    let mut c = self.cfg.lock().unwrap_or_else(|e| e.into_inner());
                    c.capture.replay_enabled = true;
                    _ = c.save();
                }
                self.last_error.clear();
                self.restart_engine();
            }
            Cmd::ToggleGameOnly => {
                let mut c = self.cfg();
                c.capture.game_only ^= true;
                if let Err(e) = c.save() {
                    self.last_error = format!("{e:#}");
                }
                return self.handle(Cmd::Apply(Box::new(c)));
            }
            Cmd::Apply(new) => {
                let old = std::mem::replace(&mut *self.cfg.lock().unwrap_or_else(|e| e.into_inner()), (*new).clone());
                if old.capture_differs(&new) {
                    self.last_error.clear();
                    self.restart_engine();
                }
                if (old.hotkey.save_clip, old.hotkey.debounce_ms) != (new.hotkey.save_clip, new.hotkey.debounce_ms) {
                    self.admin.stop();
                }
                if old.hotkey != new.hotkey {
                    self.hotkey.apply(new.hotkey.clone());
                }
                if new.general.launch_with_windows != win::autostart_enabled()
                    && let Err(e) = win::set_autostart(new.general.launch_with_windows)
                {
                    self.last_error = format!("{e:#}");
                }
                self.subs.broadcast(&Event::ConfigApplied { config: new });
            }
            Cmd::Record(on) => self.hotkey.record(on),
            Cmd::Recorded(hk) => self.subs.broadcast(&Event::HotkeyRecorded { hotkey: hk }),
            Cmd::HotkeyStatus(e) => self.hotkey_error = e,
            Cmd::Saved(o) => {
                self.saving -= 1;
                match o {
                    saver::Outcome::Saved { path, millis, warning } => {
                        tracing::info!("saved {} in {millis} ms", path.display());
                        self.subs.broadcast(&Event::ClipSaved { path: path.display().to_string(), millis });
                        if let Some(w) = warning {
                            self.clip_failed(w);
                        }
                    }
                    saver::Outcome::Failed(e) => self.clip_failed(e),
                }
            }
            Cmd::Shutdown => return false,
        }
        self.refresh_tray();
        self.broadcast_status();
        true
    }
}

/// Check a candidate configuration. Runs on the IPC thread, so the live engine keeps going.
fn check_config(old: &Config, new: &Config) -> Result<()> {
    let dir = &new.general.output_dir;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot use the clips folder {}", dir.display()))?;
    if new.capture_changed_natively(old) {
        native_capture::validate(new).context("the new capture settings do not work, so the old ones stay active")?;
    }
    if new.capture.backend == CaptureBackend::Ffmpeg && old.capture_differs(new) {
        probe::validate_capture(new).context("the FFmpeg capture command failed, so the old settings stay active")?;
    }
    if new.ffmpeg.post_convert_enabled
        && (!old.ffmpeg.post_convert_enabled || old.ffmpeg.post_convert != new.ffmpeg.post_convert)
    {
        let tools = probe::Tools::discover(&new.general.ffmpeg_dir)?;
        probe::validate_profile(&tools, &new.ffmpeg.post_convert).context("the post-convert profile failed")?;
    }
    Ok(())
}

impl Config {
    fn capture_changed_natively(&self, old: &Config) -> bool {
        self.capture.backend == CaptureBackend::Native
            && self.capture.replay_enabled
            && (self.capture != old.capture || self.native != old.native)
    }
}

pub struct Options {
    pub autostart: bool,
}

pub fn run(opt: &Options) -> Result<()> {
    unsafe {
        use windows::Win32::UI::HiDpi::*;
        _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let Some(_instance) = acquire_instance()? else {
        signal_running_instance();
        return Ok(());
    };
    let first_run = !crate::config::config_path().exists();
    let mut cfg = Config::load();
    cfg.general.launch_with_windows = win::autostart_enabled();
    if first_run {
        cfg.save()?;
    }
    affinity::apply_process(cfg.capture.ecore_pinning);
    tracing::info!("{}", affinity::describe(cfg.capture.ecore_pinning));

    let (tx, rx) = mpsc::channel();
    let bus = Bus { tx, wake: Arc::new(Handle::event(false)?) };
    let sec = Security::from_sddl(&format!("D:P(A;;GA;;;SY)(A;;GA;;;{})", win::current_user_sid()?))?;
    let open_ev = Handle(unsafe { CreateEventW(Some(&sec.sa), false, false, &HSTRING::from(names().1))? });

    let b = bus.clone();
    let hotkey = HotkeyThread::start(
        cfg.hotkey.clone(),
        Arc::new(move |e| {
            b.send(match e {
                HotkeyEvent::Trigger(t) => Cmd::Pressed(t),
                HotkeyEvent::Recorded(h) => Cmd::Recorded(h),
                HotkeyEvent::Registration(e) => Cmd::HotkeyStatus(e),
            });
        }),
    )?;
    let b = bus.clone();
    let saver = saver::start(move |o| b.send(Cmd::Saved(o)))?;

    let menu = Menu::new();
    let open = MenuItem::with_id("open", "Open ClearClip", true, None);
    let save = MenuItem::with_id("save", "Save clip", true, None);
    let pause = MenuItem::with_id("pause", "Pause buffer", true, None);
    let quit = MenuItem::with_id("quit", "Quit", true, None);
    let line = PredefinedMenuItem::separator();
    let game = CheckMenuItem::with_id("game", "Only record my game", true, cfg.capture.game_only, None);
    menu.append_items(&[&open, &save, &pause, &game, &line, &quit])?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_icon(icon(false)?)
        .with_tooltip("ClearClip")
        .build()
        .context("cannot create the tray icon")?;
    let b = Mutex::new(bus.clone());
    TrayIconEvent::set_event_handler(Some(move |e| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            b.lock().unwrap_or_else(|e| e.into_inner()).send(Cmd::OpenUi);
        }
    }));

    let shared = Arc::new(Mutex::new(cfg.clone()));
    let mut d = Daemon {
        cfg: shared.clone(),
        engine: None,
        paused: false,
        subs: Subscribers::default(),
        ui: None,
        hotkey,
        hotkey_error: String::new(),
        saver,
        saving: 0,
        tray,
        pause_item: pause,
        game_item: game,
        shown: None,
        last_sample: (0, 0),
        rates: (0.0, 0.0),
        admin: admin::Link::new()?,
        last_press: i64::MIN / 2,
        last_error: String::new(),
    };
    let status: Arc<Mutex<Telemetry>> = Arc::default();
    serve_ipc(&d.subs, shared, bus.clone(), status.clone())?;
    let paused = Arc::new(AtomicBool::new(false));
    let (b, p2) = (Mutex::new(bus.clone()), paused.clone());
    MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
        b.lock().unwrap_or_else(|e| e.into_inner()).send(match e.id().0.as_str() {
            "open" => Cmd::OpenUi,
            "save" => Cmd::Save(now_100ns()),
            "pause" => Cmd::SetPaused(!p2.load(Relaxed)),
            "game" => Cmd::ToggleGameOnly,
            _ => Cmd::Shutdown,
        });
    })));

    d.restart_engine();
    d.refresh_tray();
    if !opt.autostart && (!cfg.general.start_minimized || first_run) {
        d.open_ui();
    }

    'main: loop {
        // With no window open there is nothing to report, so wake only to keep the tray icon honest.
        let timeout = if d.subs.is_empty() { 5000 } else { 1000 };
        let r = unsafe { MsgWaitForMultipleObjects(Some(&[bus.wake.0, open_ev.0, d.admin.pressed.0]), false, timeout, QS_ALLINPUT) };
        if r == WAIT_FAILED {
            bail!(windows::core::Error::from_thread());
        }
        if r.0 == WAIT_OBJECT_0.0 + 1 {
            d.open_ui();
        } else if r.0 == WAIT_OBJECT_0.0 + 2 {
            d.handle(Cmd::Pressed(now_100ns()));
        }
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'main;
                }
                _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        while let Ok(cmd) = rx.try_recv() {
            if !d.handle(cmd) {
                break 'main;
            }
        }
        paused.store(d.engine.is_none(), Relaxed);
        d.refresh_tray();
        let t = d.telemetry();
        if r == WAIT_TIMEOUT && !d.subs.is_empty() {
            d.subs.broadcast(&Event::Status(Box::new(t.clone())));
        }
        *status.lock().unwrap_or_else(|e| e.into_inner()) = t;
    }

    // Finish clips that are still being written before leaving.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while d.saving > 0 && std::time::Instant::now() < end {
        if let Ok(Cmd::Saved(o)) = rx.recv_timeout(std::time::Duration::from_millis(200)) {
            d.handle(Cmd::Saved(o));
        }
    }
    d.subs.broadcast(&Event::DaemonExiting);
    Ok(())
}

fn serve_ipc(subs: &Subscribers, cfg: Arc<Mutex<Config>>, bus: Bus, status: Arc<Mutex<Telemetry>>) -> Result<()> {
    let bus = Mutex::new(bus);
    let current = move || cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let gate = Mutex::new(());
    let handler = move |req: Request| -> Option<Event> {
        let send = |c| {
            bus.lock().unwrap_or_else(|e| e.into_inner()).send(c);
            Some(Event::Ok)
        };
        let apply = |mut new: Config| {
            let _one_at_a_time = gate.lock().unwrap_or_else(|e| e.into_inner());
            new.sanitize();
            match check_config(&current(), &new).and_then(|()| new.save()) {
                Ok(()) => send(Cmd::Apply(Box::new(new))),
                Err(e) => Some(Event::ConfigRejected { error: format!("{e:#}") }),
            }
        };
        match req {
            Request::Subscribe => None,
            Request::Status => Some(Event::Status(Box::new(status.lock().unwrap_or_else(|e| e.into_inner()).clone()))),
            Request::OpenUi => send(Cmd::OpenUi),
            Request::SaveClip => send(Cmd::Save(now_100ns())),
            Request::SetPaused { paused } => send(Cmd::SetPaused(paused)),
            Request::ApplyConfig { config } => apply(*config),
            Request::ReloadConfig => apply(Config::load()),
            Request::SetHotkey { hotkey } => {
                let mut c = current();
                c.hotkey.save_clip = hotkey;
                apply(c)
            }
            Request::BeginHotkeyRecord => send(Cmd::Record(true)),
            Request::CancelHotkeyRecord => send(Cmd::Record(false)),
            Request::ValidateFfmpeg { profile, config, capture } => {
                Some(match probe::validate(&config, &profile, capture) {
                    Ok(message) => Event::Validation { ok: true, message },
                    Err(e) => Event::Validation { ok: false, message: format!("{e:#}") },
                })
            }
            Request::AllowAdminGames => match admin::start_helper(&current().hotkey) {
                Ok(h) => send(Cmd::Helper(h)),
                Err(e) => Some(Event::Error { message: format!("{e:#}") }),
            },
            Request::Shutdown => send(Cmd::Shutdown),
        }
    };
    ipc::serve(subs.clone(), Arc::new(handler))
}

/// Live tests against this PC's GPU, screen and sound card. Run with `cargo test -- --ignored`.
#[cfg(test)]
mod hardware_tests {
    use super::*;
    use crate::{
        config::{Audio, NativeCodec},
        ffmpeg::probe::{Tools, media, run_limited},
        win::{ComGuard, TempPath, hidden_command},
    };
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Gdi::*;
    use windows::core::w;

    /// A small topmost window that changes colour at ~100 Hz, so the desktop really has motion.
    fn with_motion<T>(f: impl FnOnce() -> T) -> T {
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let t = std::thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("Static"),
                w!("ClearClip test"),
                WS_POPUP | WS_VISIBLE,
                20,
                20,
                160,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let dc = GetDC(Some(hwnd));
            let mut i = 0u32;
            while !s2.load(Relaxed) {
                let b = CreateSolidBrush(COLORREF(i.wrapping_mul(0x0011_2233) & 0xFF_FFFF));
                FillRect(dc, &RECT { left: 0, top: 0, right: 160, bottom: 160 }, b);
                _ = DeleteObject(b.into());
                let mut m = MSG::default();
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&m);
                }
                i += 1;
                std::thread::sleep(Duration::from_millis(8));
            }
            _ = DestroyWindow(hwnd);
        });
        let r = f();
        stop.store(true, Relaxed);
        t.join().unwrap();
        r
    }

    fn base() -> Config {
        unsafe {
            use windows::Win32::UI::HiDpi::*;
            _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let mut c = Config::default();
        c.capture.buffer_secs = 5;
        c.capture.game_only = false;
        c
    }

    /// Mux, then decode every frame and sample. Returns (info, frames, decode errors).
    fn save_and_decode(ring: &RingBuffer, secs: i64) -> (crate::ffmpeg::probe::MediaInfo, usize, String) {
        let tools = Tools::discover(std::path::Path::new("")).unwrap();
        let snap = ring.snapshot(secs * 10_000_000, now_100ns()).unwrap();
        let dir = TempPath::dir("hw").unwrap();
        let out = dir.0.join("clip.mp4");
        let t = Instant::now();
        saver::mux(&tools, &snap, &out).unwrap();
        println!("  muxed {} KB in {:?}", snap.data.len() / 1024, t.elapsed());
        let m = media(&tools, &out).unwrap();
        let mut c = hidden_command(&tools.ffmpeg);
        c.args(["-v", "error", "-i"]).arg(&out).args(["-fps_mode", "passthrough", "-enc_time_base:v", "1:90000", "-f", "null", "NUL"]);
        let err = String::from_utf8_lossy(&run_limited(c, Duration::from_secs(60)).unwrap().stderr).trim().to_string();
        let frames = snap.packets.iter().filter(|p| p.stream_kind == ring_buffer::StreamKind::Video).count();
        (m, frames, err)
    }

    /// A window with a title bar whose picture is only ever blue, and a red one that lies on top of it.
    fn with_game<T>(f: impl FnOnce(isize) -> T) -> T {
        let (stop, (tx, rx)) = (Arc::new(AtomicBool::new(false)), mpsc::channel());
        let s2 = stop.clone();
        let t = std::thread::spawn(move || unsafe {
            let make = |ex: WINDOW_EX_STYLE, style: WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32| {
                let mut r = RECT { left: 0, top: 0, right: w, bottom: h };
                AdjustWindowRectEx(&mut r, style, false, ex).unwrap();
                let ex = ex | WS_EX_NOACTIVATE;
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                CreateWindowExW(ex, w!("Static"), w!("ClearClip test"), style | WS_VISIBLE, x, y, w, h, None, None, None, None).unwrap()
            };
            let game = make(WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, 40, 40, 640, 360);
            let cover = make(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, WS_POPUP, 200, 150, 200, 200);
            tx.send(game.0 as isize).unwrap();
            let (a, b) = (GetDC(Some(game)), GetDC(Some(cover)));
            let red = CreateSolidBrush(COLORREF(0x0000_00FF));
            let mut i = 0u32;
            while !s2.load(Relaxed) {
                let blue = CreateSolidBrush(COLORREF((0x40 + i % 0xB0) << 16));
                FillRect(a, &RECT { left: 0, top: 0, right: 2000, bottom: 2000 }, blue);
                FillRect(b, &RECT { left: 0, top: 0, right: 200, bottom: 200 }, red);
                _ = DeleteObject(blue.into());
                let mut m = MSG::default();
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&m);
                }
                i += 5;
                std::thread::sleep(Duration::from_millis(8));
            }
            _ = (DestroyWindow(cover), DestroyWindow(game));
        });
        let r = f(rx.recv().unwrap());
        stop.store(true, Relaxed);
        t.join().unwrap();
        r
    }

    #[test]
    #[ignore = "needs a GPU, a desktop session and FFmpeg"]
    fn only_the_game_window_is_recorded() {
        let mut c = base();
        c.capture.cursor = false; // the pointer of whoever uses the PC may cross the window
        let ring = RingBuffer::for_stream(c.capture_bytes_per_sec(), 10, 60, 48_000).unwrap();
        let (stats, stop) = (Arc::new(Stats::default()), Arc::new(Handle::event(true).unwrap()));
        let target = Arc::new(game::Target::default());
        let ctx = Arc::new(CaptureCtx::new(c, ring.clone(), stats.clone(), stop.clone(), Some(target.clone())));
        let c2 = ctx.clone();
        let t = std::thread::spawn(move || native_capture::run(&c2));
        let encoded = || stats.encoded.load(Relaxed);
        std::thread::sleep(Duration::from_millis(400));
        assert!(stats.waiting.load(Relaxed) && encoded() == 0, "without a game nothing at all is recorded");
        with_game(|hwnd| {
            let window = game::Window { hwnd, ..Default::default() };
            target.set(Some(window.clone()));
            let t0 = Instant::now();
            while encoded() == 0 && t0.elapsed().as_secs() < 5 {
                std::thread::sleep(Duration::from_millis(5));
            }
            println!("first frame after {} ms", t0.elapsed().as_millis());
            std::thread::sleep(Duration::from_millis(3500));
            assert!(stats.capturing.load(Relaxed) && !stats.waiting.load(Relaxed), "{}", stats.text().error);
            let tools = Tools::discover(std::path::Path::new("")).unwrap();
            let snap = ring.snapshot(3 * 10_000_000, now_100ns()).unwrap();
            let secs = (snap.packets.last().unwrap().pts_100ns - snap.packets[0].pts_100ns) as f64 / 1e7;
            println!("{} frames in {secs:.2} s, hot allocs {}", snap.packets.len(), stats.hot_allocs.load(Relaxed));
            assert!(snap.packets.len() as f64 / secs > 50.0);
            assert_eq!((snap.video[0].width, snap.video[0].height), (640, 360), "title bar and borders are cut off");
            assert_eq!(stats.hot_allocs.load(Relaxed), 0);
            let dir = TempPath::dir("win").unwrap();
            let out = dir.0.join("clip.mp4");
            saver::mux(&tools, &snap, &out).unwrap();
            let mut ff = hidden_command(&tools.ffmpeg);
            ff.args(["-v", "error", "-i"]).arg(&out).args(["-vf", "fps=10", "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"]);
            let o = run_limited(ff, Duration::from_secs(30)).unwrap();
            assert!(o.stderr.is_empty() && o.stdout.len() >= 10 * 640 * 360 * 3);
            // Windows 11 rounds the lower corners of a window, which leaves a few dark pixels there.
            let corner = |i: usize| (i / 640) % 360 >= 350 && !(10..630).contains(&(i % 640));
            let strange = |p: &[u8; 3]| p[0] > 40 || p[1] > 40 || p[2] < 40;
            let pixels = o.stdout.as_chunks::<3>().0.iter().enumerate();
            let stray: Vec<_> = pixels.filter(|(i, p)| strange(p) && !corner(*i)).map(|(i, p)| (i % 640, (i / 640) % 360, p)).collect();
            assert!(stray.is_empty(), "{} pixels leaked in, such as {:?}", stray.len(), &stray[..stray.len().min(20)]);

            // A new window size starts a new stream; the encoder follows.
            unsafe { SetWindowPos(window_capture::handle(hwnd), None, 0, 0, 900, 700, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE).unwrap() };
            std::thread::sleep(Duration::from_millis(1800));
            let size = (stats.size.0.load(Relaxed), stats.size.1.load(Relaxed));
            assert!(size.0 > 800 && size.1 > 600, "{size:?}");

            // Reading an exclusive full-screen game from the screen must stop while it is not in front.
            target.set(None);
            std::thread::sleep(Duration::from_millis(700));
            assert!(stats.waiting.load(Relaxed));
            ctx.exclusive.store(hwnd, Relaxed);
            target.set(Some(window));
            std::thread::sleep(Duration::from_millis(1200));
            let n = encoded();
            std::thread::sleep(Duration::from_millis(800));
            assert!(stats.capturing.load(Relaxed) && encoded() == n, "the desktop was recorded");
        });
        stop.set();
        t.join().unwrap();
    }

    /// Two quiet tones from two programs must end up on two tracks, in time with the mix.
    #[test]
    #[ignore = "plays two quiet tones"]
    fn every_app_gets_its_own_track() {
        let tools = Tools::discover(std::path::Path::new("")).unwrap();
        let dir = TempPath::dir("apps").unwrap();
        let player = tools.ffmpeg.with_file_name("ffplay.exe");
        let start = |name: &str, hz: u32| {
            let exe = dir.0.join(name);
            std::fs::hard_link(&player, &exe).or_else(|_| std::fs::copy(&player, &exe).map(|_| ())).unwrap();
            let mut c = hidden_command(&exe);
            c.args(["-nodisp", "-autoexit", "-loglevel", "quiet", "-f", "lavfi", "-i", &format!("sine={hz}:r=48000:d=20,volume=0.1")]);
            win::spawn_tied(&mut c).unwrap()
        };
        let mut c = base();
        c.capture.buffer_secs = 8;
        let e = Engine::start(&c).unwrap();
        let mut a = start("alpha.exe", 440);
        std::thread::sleep(Duration::from_millis(3500));
        // So high that voices or music playing meanwhile do not blur where the tone starts and ends.
        let mut b = start("beta.exe", 12_000);
        std::thread::sleep(Duration::from_millis(3500));
        println!("{}", e.stats.text().audio);
        _ = (b.kill(), b.wait());
        std::thread::sleep(Duration::from_millis(700));
        let snap = e.ring.snapshot(6 * 10_000_000, now_100ns() - 2_000_000).unwrap();
        _ = (a.kill(), a.wait());
        let out = dir.0.join("clip.mp4");
        saver::mux(&tools, &snap, &out).unwrap();
        let m = media(&tools, &out).unwrap();
        println!("{:?} {:.2} s", m.audio_tracks, m.duration);
        assert!(m.mix_first && m.audio_tracks[0] == "Everything");
        let end = (m.duration - 1.8, m.duration - 0.8);
        let pcm: Vec<_> = (0..m.audio_tracks.len()).map(|t| probe::samples(&tools, &out, t)).collect();
        let level = |t: usize, at, hz| probe::tone(&pcm[t], at, hz);
        let [a, b] = ["alpha", "beta"].map(|n| m.audio_tracks.iter().position(|t| t == n).expect(n));
        for (own, other, hz) in [(a, b, 440.0), (b, a, 12_000.0)] {
            let (x, y, mix) = (level(own, end, hz), level(other, end, hz), level(0, end, hz));
            println!("{hz} Hz: {x:.4} on its own track, {y:.4} on the other, {mix:.4} in the mix");
            // The player's tone has a strength of 0.0125; lost or doubled packets would change it. Whatever
            // else is playing on this PC is in the mix too, so that is only checked roughly.
            assert!((x - 0.0125).abs() < 0.0006 && y < 0.0005 && mix > 0.006);
        }
        // Both tracks must agree on when the second tone ends, and its start must not be missing for long.
        let heard = |t: usize| {
            // The longest unbroken stretch: something else may play a similar tone for a moment.
            let on = |ms: i32| level(t, (f64::from(ms) * 0.001, f64::from(ms + 4) * 0.001), 12_000.0) > 0.006;
            let (mut best, mut start, mut last) = ((0, 0), None, -100);
            for ms in (0..(m.duration * 1000.0) as i32).filter(|ms| on(*ms)) {
                let from = start.filter(|_| ms - last <= 8).unwrap_or(ms);
                (start, last) = (Some(from), ms);
                if ms - from > best.1 - best.0 {
                    best = (from, ms);
                }
            }
            (f64::from(best.0) * 0.001, f64::from(best.1) * 0.001)
        };
        let ((own, own_end), (mix, mix_end)) = (heard(b), heard(0));
        println!("second tone: {own:.3} to {own_end:.3} s alone, {mix:.3} to {mix_end:.3} s in the mix");
        assert!((own_end - mix_end).abs() <= 0.03 && (own - mix).abs() < 0.4);
        let before = pcm[b][..(own * 48_000.0) as usize - 2400].iter().fold(0.0, |m: f64, s| m.max(s.abs()));
        assert!(before < 0.0005, "the track is silent before: {before}");
    }

    /// Stopping used to crash in the NVIDIA driver (1 in 4) or block for 5 s (1 in 30).
    #[test]
    #[ignore = "needs a GPU and a desktop session"]
    fn stopping_capture_is_quick_and_safe() {
        for i in 0..12 {
            let c = base();
            let ring = RingBuffer::for_stream(c.capture_bytes_per_sec(), 5, 60, 48_000).unwrap();
            let stop = Arc::new(Handle::event(true).unwrap());
            let ctx = Arc::new(CaptureCtx::new(c, ring, Arc::new(Stats::default()), stop.clone(), None));
            let t = std::thread::spawn(move || native_capture::run(&ctx));
            std::thread::sleep(Duration::from_millis(700 + 13 * i));
            let t0 = std::time::Instant::now();
            stop.set();
            t.join().unwrap();
            assert!(t0.elapsed() < Duration::from_secs(1), "stop {i} took {:?}", t0.elapsed());
        }
        std::thread::sleep(Duration::from_millis(2500)); // outlive the deferred release
    }

    #[test]
    #[ignore = "changes the affinity of the whole test process"]
    fn pinned_work_stays_off_the_pcores() {
        let spin = || {
            let (t, mut on, mut all) = (std::time::Instant::now(), 0u32, 0u32);
            while t.elapsed() < Duration::from_millis(600) {
                on += u32::from(affinity::on_pcore());
                all += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
            on as f32 / all as f32
        };
        affinity::apply_process(true);
        let pinned = std::thread::spawn(spin).join().unwrap();
        affinity::apply_process(false);
        let free = std::thread::available_parallelism().unwrap().get();
        println!("{:.0}% on P-cores while pinned, {free} CPUs after release", pinned * 100.0);
        assert_eq!(pinned, 0.0);
        assert_eq!(free, std::env::var("NUMBER_OF_PROCESSORS").unwrap().parse::<usize>().unwrap());
    }

    #[test]
    #[ignore = "needs a GPU, a desktop session and FFmpeg"]
    fn native_capture_end_to_end() {
        for codec in [NativeCodec::H264, NativeCodec::Hevc] {
            let mut c = base();
            c.native.codec = codec;
            let (m, frames, err, t) = with_motion(|| {
                let e = Engine::start(&c).unwrap();
                std::thread::sleep(Duration::from_secs(5));
                let r = save_and_decode(&e.ring, 4);
                let s = &e.stats;
                let t = (s.encoded.load(Relaxed), s.dropped.load(Relaxed), s.hot_allocs.load(Relaxed), s.text().clone());
                (r.0, r.1, r.2, t)
            });
            println!("{codec:?}: {m:?}\n  {frames} frames, encoded/dropped/hot allocs {} {} {}, {} | {}", t.0, t.1, t.2, t.3.encoder, t.3.audio);
            assert_eq!(err, "", "the saved clip must decode without a single error");
            assert_eq!(t.3.error, "");
            assert!(m.duration > 1.9 && m.duration <= 4.1, "{}", m.duration);
            assert!(frames as f64 / m.duration > 45.0, "only {frames} frames in {:.2} s", m.duration);
            assert_eq!(t.2, 0, "the steady capture loop must not touch the Rust heap");
            assert!(!m.audio_tracks.is_empty());
        }
    }

    #[test]
    #[ignore = "needs a GPU, a desktop session and FFmpeg"]
    fn recovery_keeps_the_buffer_and_one_stream() {
        let mut c = base();
        c.audio = Audio { system: false, ..c.audio };
        let ring = RingBuffer::for_stream(c.capture_bytes_per_sec(), 8, 60, 48_000).unwrap();
        let (stats, stop) = (Arc::new(Stats::default()), Arc::new(Handle::event(true).unwrap()));
        let ctx = Arc::new(CaptureCtx::new(c, ring.clone(), stats.clone(), stop.clone(), None));
        let c2 = ctx.clone();
        let t = std::thread::spawn(move || native_capture::run(&c2));
        let gap = with_motion(|| {
            std::thread::sleep(Duration::from_millis(2500));
            assert!(stats.capturing.load(Relaxed), "{}", stats.text().error);
            ctx.inject_lost.store(true, Relaxed);
            std::thread::sleep(Duration::from_millis(1500));
            let s = ring.snapshot(8 * 10_000_000, now_100ns()).unwrap();
            s.packets.windows(2).map(|w| w[1].pts_100ns - w[0].pts_100ns).max().unwrap() / 10_000
        });
        let s = ring.snapshot(8 * 10_000_000, now_100ns()).unwrap();
        let (m, frames, err) = save_and_decode(&ring, 8);
        stop.set();
        t.join().unwrap();
        println!("longest gap across the rebuild: {gap} ms; {frames} frames over {:.2} s", m.duration);
        assert!(s.packets.iter().all(|p| p.epoch == s.packets[0].epoch), "a rebuild must not split the stream");
        assert!(gap < 250, "rebuild took {gap} ms");
        assert!(m.duration > 3.0, "the packets from before the loss must survive");
        assert_eq!(err, "");
    }

    #[test]
    #[ignore = "needs a GPU, a desktop session and FFmpeg"]
    fn resolution_change_inside_a_clip_is_joined() {
        let mut c = base();
        c.audio.system = true;
        let ring = RingBuffer::for_stream(c.capture_bytes_per_sec(), 8, 60, 48_000).unwrap();
        let (stats, stop) = (Arc::new(Stats::default()), Arc::new(Handle::event(true).unwrap()));
        let ctx = Arc::new(CaptureCtx::new(c.clone(), ring.clone(), stats.clone(), stop.clone(), None));
        let c2 = ctx.clone();
        let (r2, s2, st2) = (ring.clone(), stats.clone(), stop.clone());
        let a = std::thread::spawn(move || audio::run(&c.audio, true, None, &r2, &s2, &st2));
        let t = std::thread::spawn(move || native_capture::run(&c2));
        with_motion(|| {
            std::thread::sleep(Duration::from_millis(2200));
            ctx.inject_height.store(960, Relaxed);
            ctx.inject_lost.store(true, Relaxed);
            std::thread::sleep(Duration::from_millis(1800));
        });
        let (m, _, err) = save_and_decode(&ring, 8);
        stop.set();
        t.join().unwrap();
        a.join().unwrap();
        println!("{}x{} {:.2} s", m.width, m.height, m.duration);
        assert_eq!(ctx.publish_video(ring_buffer::StreamInfo::default()), 3, "the size change must start a second stream");
        assert!(m.duration > 3.0 && !m.audio_tracks.is_empty(), "both halves must survive");
        assert_eq!(err, "");
    }

    #[test]
    #[ignore = "needs a GPU, a desktop session and FFmpeg"]
    fn ffmpeg_backend_end_to_end() {
        for enc in ["h264_nvenc", "libx264"] {
            let mut c = base();
            c.capture.backend = CaptureBackend::Ffmpeg;
            c.ffmpeg.capture.encoder = enc.into();
            c.ffmpeg.capture.preset = if enc == "libx264" { "ultrafast" } else { "p1" }.into();
            let _com = ComGuard::mta();
            probe::validate_capture(&c).unwrap();
            let (m, frames, err) = with_motion(|| {
                let e = Engine::start(&c).unwrap();
                std::thread::sleep(Duration::from_secs(5));
                assert_eq!(e.stats.text().error, "");
                save_and_decode(&e.ring, 4)
            });
            println!("{enc}: {m:?}, {frames} frames");
            assert_eq!(err, "");
            assert!(m.duration > 1.5 && frames > 60);
        }
    }
}
