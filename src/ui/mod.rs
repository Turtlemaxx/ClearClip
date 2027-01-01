//! The window. It lives in its own process, so closing it frees every byte of UI memory.

mod editor;
mod library;
mod player;
mod settings;
#[cfg(test)]
mod sim;

use crate::{
    config::Config,
    ffmpeg::probe::Tools,
    ipc::{self, Event, Request, Telemetry},
};
use anyhow::{Result, anyhow};
use egui::{Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Layout, RichText, Stroke, ViewportCommand};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    time::{Duration, Instant},
};

pub const CANVAS: Color32 = Color32::from_rgb(0x12, 0x12, 0x14);
pub const PANEL: Color32 = Color32::from_rgb(0x1A, 0x1A, 0x1E);
pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x30);
pub const TEXT: Color32 = Color32::from_rgb(0xE6, 0xE6, 0xEA);
pub const MUTED: Color32 = Color32::from_rgb(0x8A, 0x8A, 0x94);
pub const ACCENT: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);
pub const RED: Color32 = Color32::from_rgb(0xDC, 0x26, 0x26);
/// Only for "this test passed" text, so success never looks like an error.
pub const GREEN: Color32 = Color32::from_rgb(0x6E, 0xB5, 0x8A);

/// `1:05`, or `1:05.25` with hundredths.
pub fn fmt_time(t: f64, fine: bool) -> String {
    let c = (t.max(0.0) * 100.0).round() as u64;
    let (m, s) = (c / 6000, c / 100 % 60);
    if fine { format!("{m}:{s:02}.{:02}", c % 100) } else { format!("{m}:{s:02}") }
}

pub fn paint_switch(p: &egui::Painter, r: egui::Rect, on: bool) {
    let round = r.height() / 2.0;
    p.rect_filled(r, round, if on { ACCENT } else { Color32::from_rgb(0x3A, 0x3A, 0x42) });
    let x = if on { r.right() - round } else { r.left() + round };
    p.circle_filled(egui::pos2(x, r.center().y), round - 2.0, Color32::WHITE);
}

fn theme(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    // The system UI font looks native and is already in the Windows font cache.
    let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_default().join("Fonts");
    if let Ok(b) = std::fs::read(dir.join("segoeui.ttf")) {
        fonts.font_data.insert("segoe".into(), Arc::new(FontData::from_owned(b)));
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    ctx.set_fonts(fonts);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|s| {
        let v = &mut s.visuals;
        v.panel_fill = CANVAS;
        v.window_fill = PANEL;
        v.extreme_bg_color = Color32::from_rgb(0x0D, 0x0D, 0x0F);
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.window_shadow = egui::Shadow::NONE;
        v.popup_shadow = egui::Shadow::NONE;
        v.window_corner_radius = CornerRadius::same(4);
        v.menu_corner_radius = CornerRadius::same(3);
        let w = &mut v.widgets;
        for (st, bg, line, fg) in [
            (&mut w.noninteractive, CANVAS, BORDER, TEXT),
            (&mut w.inactive, Color32::from_rgb(0x24, 0x24, 0x2A), BORDER, TEXT),
            (&mut w.hovered, Color32::from_rgb(0x2E, 0x2E, 0x36), Color32::from_rgb(0x3C, 0x3C, 0x46), Color32::WHITE),
            (&mut w.active, Color32::from_rgb(0x36, 0x36, 0x40), ACCENT, Color32::WHITE),
            (&mut w.open, Color32::from_rgb(0x2E, 0x2E, 0x36), BORDER, TEXT),
        ] {
            st.bg_fill = bg;
            st.weak_bg_fill = bg;
            st.bg_stroke = Stroke::new(1.0, line);
            st.fg_stroke = Stroke::new(1.0, fg);
            st.corner_radius = CornerRadius::same(3);
            st.expansion = 0.0;
        }
        s.spacing.item_spacing = egui::vec2(6.0, 4.0);
        s.spacing.button_padding = egui::vec2(8.0, 2.0);
        s.spacing.interact_size.y = 20.0;
        s.animation_time = 0.0;
        s.spacing.scroll.fade.strength = 0.0;
        s.text_styles.insert(egui::TextStyle::Small, egui::FontId::proportional(11.0));
    });
}

#[derive(Clone, Copy, PartialEq)]
enum View {
    Library,
    Editor,
    Settings,
}

type Link = Arc<Mutex<Option<ipc::Sender>>>;

struct App {
    view: View,
    cfg: Config,
    tools: Option<Tools>,
    library: library::Library,
    editor: editor::Editor,
    settings: settings::Settings,
    link: Link,
    events: mpsc::Receiver<Event>,
    local: mpsc::Sender<Event>,
    status: Option<Telemetry>,
    watching: Arc<AtomicBool>,
    toast: Option<(String, bool, Instant)>,
    saving: bool,
    ask_close: bool,
    focused: bool,
}

/// What the top bar shows. A new telemetry packet repaints only if this changes.
fn status_line(t: Option<&Telemetry>) -> (String, bool) {
    let Some(t) = t else { return ("Not recording: ClearClip is not running".into(), false) };
    if t.paused {
        return ("Paused".into(), false);
    }
    if t.waiting {
        return ("Waiting for a game".into(), false);
    }
    if !t.error.is_empty() && !t.capturing {
        return (t.error.clone(), false);
    }
    let what = if t.game.is_empty() { "Full desktop" } else { &t.game };
    (format!("{what}  |  last {} s ready", t.buffered_secs.round().max(0.0)), t.capturing)
}

/// Keep a connection to the daemon and forward its events.
fn ipc_thread(link: Link, tx: mpsc::Sender<Event>, watching: Arc<AtomicBool>, ctx: egui::Context) {
    let mut shown = (String::new(), false);
    loop {
        if let Ok((s, mut r)) = ipc::connect(1000)
            && s.send(&Request::Subscribe).is_ok()
        {
            _ = s.send(&Request::Status);
            *link.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
            while let Ok(ev) = r.recv::<Event>(u32::MAX) {
                let Some(ev) = ev else { continue };
                let repaint = match &ev {
                    Event::Status(t) => {
                        let now = status_line(Some(t));
                        let changed = now != shown;
                        shown = now;
                        changed || watching.load(Relaxed)
                    }
                    Event::Ok => false,
                    _ => true,
                };
                if tx.send(ev).is_err() {
                    return;
                }
                if repaint {
                    ctx.request_repaint();
                }
            }
            *link.lock().unwrap_or_else(|e| e.into_inner()) = None;
            shown = (String::new(), false);
            if tx.send(Event::Error { message: String::new() }).is_err() {
                return;
            }
            ctx.request_repaint();
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        theme(ctx);
        let cfg = Config::load();
        let tools = Tools::discover(&cfg.general.ffmpeg_dir).ok();
        let (link, watching): (Link, _) = (Arc::default(), Arc::new(AtomicBool::new(false)));
        let (tx, events) = mpsc::channel();
        let (l, t, w, c) = (link.clone(), tx.clone(), watching.clone(), ctx.clone());
        std::thread::spawn(move || ipc_thread(l, t, w, c));
        let mut app = Self {
            view: View::Library,
            library: library::Library::new(tools.clone(), ctx),
            editor: editor::Editor::new(),
            settings: settings::Settings::new(cfg.clone()),
            cfg,
            tools,
            link,
            events,
            local: tx,
            status: None,
            watching,
            toast: None,
            saving: false,
            ask_close: false,
            focused: true,
        };
        // `--open <file>` and `--view <name>` go straight to a page.
        let args: Vec<String> = std::env::args().collect();
        let value = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1));
        if let Some(f) = value("--open") {
            app.open_clip(f.into(), ctx);
        }
        if value("--view").is_some_and(|v| v == "settings") {
            app.view = View::Settings;
        }
        app
    }

    fn open_clip(&mut self, path: std::path::PathBuf, ctx: &egui::Context) {
        self.view = View::Editor;
        self.editor.open(path, self.tools.clone(), ctx);
    }

    fn toast(&mut self, text: String, ok: bool) {
        self.toast = Some((text, ok, Instant::now()));
    }

    fn rescan(&mut self, ctx: &egui::Context) {
        self.library.needs_scan();
        self.library.refresh(self.cfg.general.output_dir.clone(), self.tools.clone(), ctx);
    }

    /// Send to the daemon, or do the work here if it is not running.
    fn send(&mut self, req: Request, ctx: &egui::Context) {
        let sent = match &*self.link.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(s) => s.send(&req).is_ok(),
            None => false,
        };
        if sent {
            return;
        }
        let (tx, ctx) = (self.local.clone(), ctx.clone());
        std::thread::spawn(move || {
            let ev = match req {
                Request::ApplyConfig { config } => match config.save() {
                    Ok(()) => Event::ConfigApplied { config },
                    Err(e) => Event::ConfigRejected { error: format!("{e:#}") },
                },
                Request::ValidateFfmpeg { profile, config, capture } => {
                    match crate::ffmpeg::probe::validate(&config, &profile, capture) {
                        Ok(message) => Event::Validation { ok: true, message },
                        Err(e) => Event::Validation { ok: false, message: format!("{e:#}") },
                    }
                }
                _ => Event::Error { message: "ClearClip is not running in the tray. Start clearclip.exe.".into() },
            };
            _ = tx.send(ev);
            ctx.request_repaint();
        });
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                Event::Status(t) => self.status = Some(*t),
                Event::ClipSaving => self.saving = true,
                Event::ClipSaved { path, millis } => {
                    self.saving = false;
                    let name = std::path::Path::new(&path).file_name().unwrap_or_default().to_string_lossy().into_owned();
                    self.toast(format!("Saved {name} in {millis} ms"), true);
                    self.rescan(ctx);
                }
                Event::ClipFailed { error } => {
                    self.saving = false;
                    self.toast(error, false);
                }
                Event::ConfigApplied { config } => {
                    let moved = self.cfg.general.output_dir != config.general.output_dir;
                    self.cfg = (*config).clone();
                    self.tools = Tools::discover(&self.cfg.general.ffmpeg_dir).ok();
                    if self.settings.busy {
                        self.settings.notice = Some((true, "Applied".into()));
                    }
                    self.settings.applied(*config);
                    self.settings.busy = false;
                    if moved {
                        self.rescan(ctx);
                    }
                }
                Event::ConfigRejected { error } => {
                    self.settings.busy = false;
                    self.settings.notice = Some((false, error));
                }
                Event::Validation { ok, message } => {
                    self.settings.busy = false;
                    self.settings.notice = Some((ok, message));
                }
                Event::HotkeyRecorded { hotkey } => {
                    self.settings.recording = false;
                    self.send(Request::SetHotkey { hotkey }, ctx);
                }
                Event::Focus => {
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                Event::DaemonExiting => {
                    if !self.editor.exporting() {
                        crate::win::exit(0);
                    }
                }
                Event::Error { message } if message.is_empty() => {
                    self.status = None;
                    self.settings.busy = false;
                }
                Event::Error { message } => self.toast(message, false),
                Event::Ok => {}
            }
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal_centered(|ui| {
            for (v, l) in [(View::Library, "Library"), (View::Editor, "Editor"), (View::Settings, "Settings")] {
                if ui.add_sized([68.0, 24.0], egui::Button::selectable(self.view == v, l)).clicked() && self.view != v {
                    self.view = v;
                    if v != View::Editor {
                        self.editor.pause();
                    }
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let paused = self.status.as_ref().is_none_or(|t| t.paused);
                let on = self.status.is_some();
                if ui.add_enabled(on, egui::Button::new(if paused { "Resume" } else { "Pause" })).clicked() {
                    self.send(Request::SetPaused { paused: !paused }, &ctx);
                }
                let save = egui::Button::new(if self.saving { "Saving..." } else { "Save clip" });
                if ui.add_enabled(on && !paused && !self.saving, save).clicked() {
                    self.send(Request::SaveClip, &ctx);
                }
                let (text, live) = status_line(self.status.as_ref());
                let label = egui::Label::new(RichText::new(&text).color(if live { TEXT } else { MUTED })).truncate();
                ui.add(label).on_hover_text(&text);
                let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, if live { RED } else { MUTED });
                if let Some((t, ok, _)) = &self.toast {
                    let l = egui::Label::new(RichText::new(t).color(if *ok { MUTED } else { RED })).truncate();
                    ui.add(l).on_hover_text(t);
                }
            });
        });
    }

    fn close_dialog(&mut self, ctx: &egui::Context) {
        let (close, minimized) = ctx.input(|i| (i.viewport().close_requested(), i.viewport().minimized == Some(true)));
        if (close || minimized) && !self.editor.exporting() {
            // Gone to the tray: the daemon keeps running, and this process gives everything back.
            crate::win::exit(0);
        }
        if close {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.ask_close = true;
        }
        if !self.ask_close {
            return;
        }
        let r = egui::Modal::new(egui::Id::unique("close")).show(ctx, |ui| {
            ui.set_width(300.0);
            ui.label(RichText::new("An export is still running.").strong());
            ui.add_space(8.0);
            ui.horizontal(|ui| (ui.button("Keep exporting").clicked(), ui.button(RichText::new("Cancel it and close").color(RED)).clicked()))
                .inner
        });
        if r.inner.1 {
            self.editor.cancel_export();
            self.ask_close = false;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        } else if r.inner.0 || r.should_close() || !self.editor.exporting() {
            self.ask_close = false;
        }
    }
}

impl eframe::App for App {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        CANVAS.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.receive(&ctx);
        self.close_dialog(&ctx);
        self.watching.store(self.view == View::Settings, Relaxed);
        let focused = ctx.input(|i| i.focused);
        let regained = focused && !std::mem::replace(&mut self.focused, focused);
        if regained || self.library.needs_scan() || std::mem::take(&mut self.editor.produced) {
            self.rescan(&ctx);
        }
        if let Some((_, _, at)) = &self.toast {
            let left = Duration::from_secs(6).saturating_sub(at.elapsed());
            if left.is_zero() { self.toast = None } else { ctx.request_repaint_after(left) }
        }

        let bar = egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(8, 0));
        egui::Panel::top("bar").exact_size(36.0).frame(bar).show(ui, |ui| self.top_bar(ui));
        let body = egui::Frame::new().fill(CANVAS).inner_margin(8);
        egui::CentralPanel::default().frame(body).show(ui, |ui| match self.view {
            View::Library => {
                let dir = self.cfg.general.output_dir.clone();
                if let Some(library::Action::Open(p)) = self.library.show(ui, &dir) {
                    self.open_clip(p, &ctx);
                }
            }
            View::Editor => self.editor.show(ui, &self.cfg, self.tools.as_ref()),
            View::Settings => {
                let mut out = Vec::new();
                self.settings.show(ui, self.status.as_ref(), &mut |r| out.push(r));
                for r in out {
                    self.send(r, &ctx);
                }
            }
        });
    }
}

fn window_icon() -> egui::IconData {
    const N: u32 = 64;
    egui::IconData { rgba: crate::icon::rgba(N, crate::icon::BLUE), width: N, height: N }
}

pub fn run() -> Result<()> {
    // The daemon's E-core mask is inherited, but playback and exports should use the whole CPU.
    crate::daemon::affinity::apply_process(false);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ClearClip")
            .with_inner_size([1060.0, 700.0])
            .with_min_inner_size([760.0, 480.0])
            .with_icon(window_icon()),
        renderer: eframe::Renderer::Glow,
        multisampling: 0,
        centered: true,
        ..Default::default()
    };
    eframe::run_native("ClearClip", options, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))))
        .map_err(|e| anyhow!("cannot open the window: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_formatted() {
        assert_eq!(fmt_time(65.254, false), "1:05");
        assert_eq!(fmt_time(65.254, true), "1:05.25");
        assert_eq!(fmt_time(59.999, true), "1:00.00");
    }

    #[test]
    fn status_line_reflects_state() {
        let mut t = Telemetry { capturing: true, buffer_secs: 30, buffered_secs: 29.8, ..Default::default() };
        assert_eq!(status_line(Some(&t)), ("Full desktop  |  last 30 s ready".into(), true));
        t.game = "Roblox".into();
        assert!(status_line(Some(&t)).0.starts_with("Roblox"));
        (t.waiting, t.capturing) = (true, false);
        assert_eq!(status_line(Some(&t)), ("Waiting for a game".into(), false));
        t.paused = true;
        assert_eq!(status_line(Some(&t)).0, "Paused");
        assert!(!status_line(None).1);
    }
}
