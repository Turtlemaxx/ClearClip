//! ClearClip: one executable, two processes.
//!
//! Without arguments it is the headless capture and tray daemon. `--ui` is the window, started by the
//! daemon and gone from memory the moment it closes.

#![windows_subsystem = "windows"]

mod alloc_meter;
mod config;
mod daemon;
mod ffmpeg;
mod icon;
mod ipc;
mod keys;
mod ui;
mod win;

use ipc::{Event, Request};

#[global_allocator]
static ALLOC: alloc_meter::Meter = alloc_meter::Meter;

const HELP: &str = "\
ClearClip - instant replay for Windows

  clearclip.exe             start the tray daemon (or show the window if it already runs)
  clearclip.exe --save      save a clip now
  clearclip.exe --pause     pause the replay buffer
  clearclip.exe --resume    resume the replay buffer
  clearclip.exe --status    print live telemetry as JSON
  clearclip.exe --quit      stop the daemon
";

fn init_log(name: &str) {
    use tracing_subscriber::{filter::LevelFilter, fmt};
    let dir = config::app_dir();
    _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{name}.log"));
    // Start over at 1 MB: the daemon logs a few lines per day, so this never needs rotation.
    let big = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20);
    let file = std::fs::OpenOptions::new().create(true).append(!big).write(true).truncate(big).open(&path);
    let level = if std::env::var_os("CLEARCLIP_DEBUG").is_some() { LevelFilter::DEBUG } else { LevelFilter::INFO };
    if let Ok(f) = file {
        _ = fmt().with_writer(std::sync::Mutex::new(f)).with_ansi(false).with_max_level(level).try_init();
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        tracing::error!("panic: {p}");
        hook(p);
    }));
}

fn remote(req: &Request) -> i32 {
    match ipc::request(req, 2000) {
        Ok(Event::Error { message }) => {
            eprintln!("{message}");
            1
        }
        Ok(Event::Status(t)) => {
            println!("{}", serde_json::to_string_pretty(&*t).unwrap_or_default());
            0
        }
        Ok(_) => 0,
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |s: &str| args.iter().any(|a| a == s);
    let simple = [
        ("--save", Request::SaveClip),
        ("--pause", Request::SetPaused { paused: true }),
        ("--resume", Request::SetPaused { paused: false }),
        ("--status", Request::Status),
        ("--quit", Request::Shutdown),
    ];
    if has("--help") || has("-h") {
        print!("{HELP}");
        return;
    }
    if let Some((_, req)) = simple.iter().find(|(f, _)| has(f)) {
        crate::win::exit(remote(req));
    }
    let result = if has("--ui") {
        init_log("ui");
        ui::run()
    } else {
        init_log("daemon");
        daemon::run(&daemon::Options { autostart: has("--autostart"), takeover: has("--takeover") })
    };
    if let Err(e) = result {
        tracing::error!("{e:#}");
        win::error_box(&format!("{e:#}"));
        crate::win::exit(1);
    }
    // Skip destructors on purpose: exiting now returns every byte to Windows at once.
    crate::win::exit(0);
}
