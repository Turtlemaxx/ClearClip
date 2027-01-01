//! Settings. Edits go into a draft; the daemon validates it and only then makes it live.
//!
//! The page starts with what everybody needs, in plain words. Everything technical appears only after
//! "Show advanced settings" has been switched on.

use super::{ACCENT, GREEN, MUTED, PANEL, RED, library::human_size, paint_switch};
use crate::{
    config::{CaptureBackend, Config, EncodeProfile, HotkeyBackend, NativeCodec, RateControl},
    daemon::{affinity, audio, ffmpeg_capture, game, native_capture},
    ffmpeg::{
        builder::{self, Edit},
        probe::{self, EncoderProbe, MediaInfo, Tools},
    },
    ipc::{Request, Telemetry},
    win,
};
use egui::{Align, Color32, Layout, RichText, Sense, Ui, vec2};
use std::{path::Path, sync::mpsc, time::Instant};

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Capture,
    Convert,
    Export,
}

struct Hardware {
    monitors: Vec<native_capture::Monitor>,
    outputs: Vec<audio::Device>,
    mics: Vec<audio::Device>,
    mfts: Vec<String>,
    encoders: Vec<EncoderProbe>,
    tools: Result<Tools, String>,
}

pub struct Settings {
    pub draft: Config,
    saved: Config,
    tab: Tab,
    hw: Option<Hardware>,
    hw_rx: Option<mpsc::Receiver<Hardware>>,
    pub recording: bool,
    /// Outcome of the last Apply or Test: success flag and message.
    pub notice: Option<(bool, String)>,
    pub busy: bool,
    preview: (Option<(Config, Tab)>, String),
    /// Open programs for "Add a game", and when the list was made.
    open: (Option<Instant>, Vec<game::Window>),
    /// Scroll to the advanced options, which have just been switched on below the fold.
    jump: bool,
}

const LABEL: f32 = 150.0;

fn row<R>(ui: &mut Ui, label: &str, f: impl FnOnce(&mut Ui) -> R) -> R {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(egui::vec2(LABEL, 20.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_width(LABEL);
            ui.label(RichText::new(label).color(MUTED));
        });
        f(ui)
    })
    .inner
}

fn section(ui: &mut Ui, title: &str, f: impl FnOnce(&mut Ui)) {
    egui::Frame::new().fill(PANEL).inner_margin(10).corner_radius(3).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).strong());
        ui.add_space(4.0);
        f(ui);
    });
    ui.add_space(6.0);
}

fn combo<T: PartialEq + Clone>(ui: &mut Ui, id: &str, value: &mut T, items: &[(T, String)], width: f32) {
    let cur = items.iter().find(|i| i.0 == *value).map_or("(unavailable)", |i| i.1.as_str()).to_string();
    egui::ComboBox::from_id_salt(id).selected_text(cur).width(width).show_ui(ui, |ui| {
        for (v, l) in items {
            ui.selectable_value(value, v.clone(), l);
        }
    });
}

fn strings(ui: &mut Ui, id: &str, value: &mut String, items: &[&str], empty: &str) {
    let mut v: Vec<(String, String)> = items.iter().map(|s| ((*s).to_string(), (*s).to_string())).collect();
    if !empty.is_empty() {
        v.insert(0, (String::new(), empty.to_string()));
    }
    if !v.iter().any(|i| i.0 == *value) {
        v.push((value.clone(), value.clone()));
    }
    combo(ui, id, value, &v, 120.0);
}

fn number<T: egui::emath::Numeric>(ui: &mut Ui, v: &mut T, range: std::ops::RangeInclusive<T>, suffix: &str) {
    ui.add(egui::DragValue::new(v).range(range).suffix(suffix));
}

/// A switch with a title and an explanation. The whole row can be clicked.
fn toggle(ui: &mut Ui, on: &mut bool, title: &str, hint: &str) -> bool {
    let r = ui
        .horizontal(|ui| {
            let (sw, _) = ui.allocate_exact_size(vec2(34.0, 30.0), Sense::hover());
            paint_switch(ui.painter(), egui::Rect::from_center_size(sw.center(), vec2(32.0, 18.0)), *on);
            ui.add_space(4.0);
            words(ui, title, hint);
        })
        .response;
    let r = ui.interact(r.rect, ui.scope_id().with(title), Sense::click());
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    *on ^= r.clicked();
    r.clicked()
}

fn words(ui: &mut Ui, title: &str, hint: &str) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        if hint.is_empty() {
            ui.add_space(6.0);
        }
        ui.add(egui::Label::new(title).selectable(false));
        if !hint.is_empty() {
            ui.add(egui::Label::new(RichText::new(hint).color(MUTED).small()).selectable(false).wrap());
        }
    });
}

/// A title and explanation on the left, and something to choose on the right.
fn choice(ui: &mut Ui, title: &str, hint: &str, f: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(vec2(310.0, 30.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_width(310.0);
            words(ui, title, hint);
        });
        f(ui);
    });
    ui.add_space(4.0);
}

fn pick<T: PartialEq>(ui: &mut Ui, value: &mut T, item: T, label: &str) -> bool {
    let on = *value == item;
    let clicked = ui.add(egui::Button::selectable(on, label).min_size(vec2(44.0, 24.0))).clicked();
    if clicked {
        *value = item;
    }
    clicked
}

/// Name, bitrate and highest bitrate in kbps.
const QUALITY: [(&str, u32, u32); 4] =
    [("Small files", 6_000, 9_000), ("Normal", 12_000, 18_000), ("High", 25_000, 37_500), ("Best", 50_000, 75_000)];

const RATES: [(RateControl, &str); 3] =
    [(RateControl::Quality, "Constant quality"), (RateControl::Vbr, "VBR"), (RateControl::Cbr, "CBR")];

fn rate_items() -> Vec<(RateControl, String)> {
    RATES.iter().map(|r| (r.0, r.1.to_string())).collect()
}

impl Settings {
    pub fn new(cfg: Config) -> Self {
        Self {
            draft: cfg.clone(),
            saved: cfg,
            tab: Tab::Export,
            hw: None,
            hw_rx: None,
            recording: false,
            notice: None,
            busy: false,
            preview: (None, String::new()),
            open: (None, vec![]),
            jump: false,
        }
    }

    /// The daemon accepted a configuration. Keep unrelated edits that are still in progress.
    pub fn applied(&mut self, cfg: Config) {
        if self.draft == self.saved || self.busy {
            self.draft = cfg.clone();
        } else {
            self.draft.hotkey.save_clip = cfg.hotkey.save_clip;
        }
        self.saved = cfg;
    }

    fn probe(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let (dir, ctx) = (self.draft.general.ffmpeg_dir.clone(), ctx.clone());
        std::thread::spawn(move || {
            let tools = Tools::discover(&dir).map_err(|e| format!("{e:#}"));
            let encoders = tools.as_ref().ok().and_then(|t| probe::encoders(t).ok()).unwrap_or_default();
            _ = tx.send(Hardware {
                monitors: native_capture::monitors(),
                outputs: audio::devices(false),
                mics: audio::devices(true),
                mfts: native_capture::list_hardware_encoders(),
                encoders,
                tools,
            });
            ctx.request_repaint();
        });
        self.hw_rx = Some(rx);
    }

    pub fn show(&mut self, ui: &mut Ui, t: Option<&Telemetry>, send: &mut dyn FnMut(Request)) {
        if let Some(rx) = &self.hw_rx
            && let Ok(h) = rx.try_recv()
        {
            self.hw = Some(h);
            self.hw_rx = None;
        }
        if self.hw.is_none() && self.hw_rx.is_none() {
            self.probe(ui.ctx());
        }
        egui::Panel::top("head").show_separator_line(false).show(ui, |ui| self.head(ui, send));
        egui::Panel::bottom("apply").show_separator_line(false).show(ui, |ui| self.apply_bar(ui, send));
        egui::CentralPanel::default().frame(egui::Frame::new()).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(860.0) - 8.0);
                self.recording_basics(ui, t);
                self.sound_basics(ui, t);
                self.hotkey_basics(ui, t, send);
                self.clips_basics(ui);
                if self.draft.general.show_advanced {
                    if std::mem::take(&mut self.jump) {
                        ui.scroll_to_cursor(Some(Align::TOP));
                    }
                    self.capture(ui, t);
                    self.advanced_input(ui);
                    self.ffmpeg(ui, send);
                    self.discord(ui);
                }
            });
        });
    }

    fn head(&mut self, ui: &mut Ui, send: &mut dyn FnMut(Request)) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Settings").size(17.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(12.0);
                let mut on = self.draft.general.show_advanced;
                let (sw, a) = ui.allocate_exact_size(vec2(32.0, 18.0), Sense::click());
                paint_switch(ui.painter(), sw, on);
                let b = ui.add(egui::Label::new("Show advanced settings").selectable(false).sense(Sense::click()));
                if a.clicked() || b.clicked() {
                    on = !on;
                    // Remembered at once; it is a matter of taste, not a setting to apply.
                    self.draft.general.show_advanced = on;
                    self.jump = on;
                    self.saved.general.show_advanced = on;
                    send(Request::ApplyConfig { config: Box::new(self.saved.clone()) });
                }
            });
        });
        ui.add_space(6.0);
    }

    fn apply_bar(&mut self, ui: &mut Ui, send: &mut dyn FnMut(Request)) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let dirty = self.draft != self.saved;
            let b = egui::Button::new(RichText::new("Apply").color(Color32::WHITE)).fill(ACCENT);
            if ui.add_enabled(dirty && !self.busy, b).clicked() {
                self.draft.sanitize();
                self.busy = true;
                self.notice = None;
                send(Request::ApplyConfig { config: Box::new(self.draft.clone()) });
            }
            if ui.add_enabled(dirty && !self.busy, egui::Button::new("Undo changes")).clicked() {
                self.draft = self.saved.clone();
                self.notice = None;
            }
            if ui.button("Reset to defaults").on_hover_text("Fill in the defaults. Nothing changes until you press Apply.").clicked() {
                let general = self.draft.general.clone();
                self.draft = Config { general, ..Config::default() };
            }
            if self.busy {
                ui.label(RichText::new("Testing the settings...").color(MUTED));
            } else if let Some((ok, m)) = &self.notice {
                let first = m.lines().next().unwrap_or_default();
                ui.add(egui::Label::new(RichText::new(first).color(if *ok { GREEN } else { RED })).truncate()).on_hover_text(m);
            } else if dirty {
                ui.label(RichText::new("Unsaved changes").color(MUTED));
            }
        });
        ui.add_space(4.0);
    }

    // ------------------------------------------------------------------------------- everyday options

    fn recording_basics(&mut self, ui: &mut Ui, t: Option<&Telemetry>) {
        let monitors: Vec<_> = self.hw.iter().flat_map(|h| &h.monitors).map(|m| (m.device.clone(), m.label())).collect();
        section(ui, "What to record", |ui| {
            let custom = self.draft.capture.backend == CaptureBackend::Ffmpeg;
            let c = &mut self.draft.capture;
            let hint = "Finds the game you are playing and records only its window. Turn this off to record the full desktop.";
            toggle(ui, &mut c.game_only, "Only record my game", hint);
            if c.game_only && custom {
                ui.colored_label(RED, "The FFmpeg recorder chosen in the advanced settings always records the full desktop.");
            }
            ui.add_space(4.0);
            if c.game_only && !custom {
                ui.indent("game", |ui| Self::games(ui, c, &mut self.open, t));
            } else {
                choice(ui, "Screen", "", |ui| {
                    let mut items = vec![(String::new(), "Main screen".to_string())];
                    items.extend(monitors);
                    combo(ui, "monitor", &mut c.monitor, &items, 330.0);
                });
            }
            ui.separator();
            choice(ui, "Clip length", "How far back a clip reaches when you press the hotkey.", |ui| {
                for (s, l) in [(15, "15 s"), (30, "30 s"), (60, "1 min"), (120, "2 min"), (300, "5 min")] {
                    pick(ui, &mut c.buffer_secs, s, l);
                }
            });
            choice(ui, "Smoothness", "Frames per second. 60 suits most games.", |ui| {
                for f in [30, 60, 120] {
                    pick(ui, &mut c.fps, f, &f.to_string());
                }
            });
            let secs = self.draft.capture.buffer_secs;
            let n = &mut self.draft.native;
            let size = n.bitrate_kbps / 8 * secs / 1000;
            let hint = format!("A clip takes up to about {size} MB.");
            choice(ui, "Quality", &hint, |ui| {
                let vbr = n.rate_control == RateControl::Vbr;
                let mut now = QUALITY.iter().position(|q| vbr && (q.1, q.2) == (n.bitrate_kbps, n.max_bitrate_kbps));
                for (i, q) in QUALITY.iter().enumerate() {
                    if pick(ui, &mut now, Some(i), q.0) {
                        (n.rate_control, n.bitrate_kbps, n.max_bitrate_kbps) = (RateControl::Vbr, q.1, q.2);
                    }
                }
                if now.is_none() {
                    ui.label(RichText::new("Custom").color(MUTED));
                }
            });
            toggle(ui, &mut self.draft.capture.cursor, "Show the mouse pointer", "");
        });
    }

    /// What was detected, and the two ways to correct it.
    fn games(ui: &mut Ui, c: &mut crate::config::Capture, open: &mut (Option<Instant>, Vec<game::Window>), t: Option<&Telemetry>) {
        let add = |l: &mut Vec<String>, e: &str| {
            if !l.iter().any(|x| x == e) {
                l.push(e.to_string());
            }
        };
        ui.horizontal(|ui| match t {
            Some(t) if !t.game.is_empty() => {
                ui.label(RichText::new(format!("Recording {}", t.game)).color(GREEN));
                if !c.not_games.contains(&t.game_exe) && ui.button("This is not a game").clicked() {
                    c.games.retain(|e| *e != t.game_exe);
                    add(&mut c.not_games, &t.game_exe);
                }
            }
            Some(t) if t.waiting => _ = ui.label(RichText::new("No game is running. Recording starts by itself.").color(MUTED)),
            _ => {}
        });
        ui.horizontal(|ui| {
            ui.label("Is your game not found?");
            egui::ComboBox::from_id_salt("addgame").selected_text("Add a running program").width(200.0).show_ui(ui, |ui| {
                if open.0.is_none_or(|at| at.elapsed().as_secs() >= 2) {
                    *open = (Some(Instant::now()), game::windows());
                }
                if open.1.is_empty() {
                    ui.label(RichText::new("Start the game first.").color(MUTED));
                }
                for w in &open.1 {
                    if ui.selectable_label(false, format!("{}  ({})", w.name(), w.exe())).clicked() {
                        c.not_games.retain(|e| e != w.exe());
                        add(&mut c.games, w.exe());
                    }
                }
            });
        });
        for (label, list) in [("Always record:", &mut c.games), ("Never record:", &mut c.not_games)] {
            if !list.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(label).color(MUTED));
                    list.retain(|e| !ui.button(format!("{e}   x")).on_hover_text("Remove from this list").clicked());
                });
            }
        }
    }

    fn sound_basics(&mut self, ui: &mut Ui, t: Option<&Telemetry>) {
        let mut mics = vec![(String::new(), "Windows default".to_string())];
        mics.extend(self.hw.iter().flat_map(|h| &h.mics).map(|d| (d.id.clone(), d.name.clone())));
        section(ui, "Sound", |ui| {
            let a = &mut self.draft.audio;
            toggle(ui, &mut a.system, "Game and app sound", "Everything you hear, including voice chat.");
            toggle(ui, &mut a.mic, "My microphone", "");
            if a.mic {
                ui.indent("mic", |ui| combo(ui, "micdev", &mut a.mic_device, &mics, 330.0));
            }
            let hint = "Gives the game, Discord, your microphone and every other app a line in the editor that you can switch off.";
            toggle(ui, &mut a.separate, "Keep sounds apart", hint);
            if let Some(t) = t.filter(|t| !t.audio.is_empty()) {
                ui.label(RichText::new(format!("Now: {}", t.audio)).color(MUTED).small());
            }
        });
    }

    fn hotkey_basics(&mut self, ui: &mut Ui, t: Option<&Telemetry>, send: &mut dyn FnMut(Request)) {
        section(ui, "Hotkey", |ui| {
            choice(ui, "Save a clip", "Click, then press any key, combination or mouse side button.", |ui| {
                let hk = self.draft.hotkey.save_clip.to_string();
                let text = if self.recording { "Press a key..." } else { &hk };
                if ui.add_sized([180.0, 26.0], egui::Button::new(text).selected(self.recording)).clicked() && t.is_some() {
                    self.recording = !self.recording;
                    send(if self.recording { Request::BeginHotkeyRecord } else { Request::CancelHotkeyRecord });
                }
            });
            toggle(ui, &mut self.draft.hotkey.sound, "Play a sound when a clip is saved", "");
            let Some(t) = t else { return };
            if !t.hotkey_error.is_empty() {
                ui.colored_label(RED, &t.hotkey_error);
            }
            if t.admin_hotkey {
                ui.label(RichText::new("The hotkey also works in games that run as administrator.").color(MUTED).small());
            } else {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("The hotkey does nothing in one game? It probably runs as administrator.").color(MUTED).small());
                    let hint = "Windows asks for permission. It lasts until ClearClip is closed or the hotkey is changed.";
                    if ui.button("Allow it there").on_hover_text(hint).clicked() {
                        send(Request::AllowAdminGames);
                    }
                });
            }
        });
    }

    fn clips_basics(&mut self, ui: &mut Ui) {
        section(ui, "Clips and startup", |ui| {
            let g = &mut self.draft.general;
            choice(ui, "Save clips in", "", |ui| {
                if ui.button("Change").clicked()
                    && let Some(p) = win::pick_folder()
                {
                    g.output_dir = p;
                }
                ui.add(egui::Label::new(RichText::new(g.output_dir.display().to_string()).color(MUTED)).truncate());
            });
            toggle(ui, &mut g.launch_with_windows, "Start with Windows", "Then you never forget to turn it on.");
            toggle(ui, &mut g.start_minimized, "Start hidden", "Opens no window, only the icon next to the clock.");
            if let (false, Some(Err(e))) = (g.show_advanced, self.hw.as_ref().map(|h| &h.tools)) {
                ui.colored_label(RED, e);
                if ui.button("Choose the FFmpeg folder").clicked()
                    && let Some(p) = win::pick_folder()
                {
                    g.ffmpeg_dir = p;
                    self.hw = None;
                }
            }
        });
    }

    // ------------------------------------------------------------------------------- advanced options

    fn capture(&mut self, ui: &mut Ui, t: Option<&Telemetry>) {
        let hw = self.hw.as_ref();
        section(ui, "Advanced: recording", |ui| {
            let d = &mut self.draft;
            let c = &mut d.capture;
            row(ui, "Replay buffer", |ui| {
                ui.checkbox(&mut c.replay_enabled, "On");
                number(ui, &mut c.buffer_secs, 5..=300, " s");
            });
            row(ui, "Backend", |ui| {
                let items = [
                    (CaptureBackend::Native, "Native zero-copy (default)".to_string()),
                    (CaptureBackend::Ffmpeg, "Custom FFmpeg (ddagrab)".to_string()),
                ];
                combo(ui, "backend", &mut c.backend, &items, 200.0);
            });
            row(ui, "Frame rate", |ui| number(ui, &mut c.fps, 1..=360, " fps"));
            row(ui, "Resolution", |ui| {
                let mut native = c.width == 0;
                if ui.checkbox(&mut native, "Same as the source").changed() {
                    (c.width, c.height) = if native { (0, 0) } else { (1920, 1080) };
                }
                if !native {
                    number(ui, &mut c.width, 160..=7680, "");
                    ui.label("x");
                    number(ui, &mut c.height, 120..=4320, "");
                }
            });
            if c.backend == CaptureBackend::Native {
                let n = &mut d.native;
                row(ui, "Encoder", |ui| {
                    let items = [(NativeCodec::H264, "H.264".to_string()), (NativeCodec::Hevc, "HEVC".to_string())];
                    combo(ui, "codec", &mut n.codec, &items, 80.0);
                    if n.codec == NativeCodec::H264 {
                        strings(ui, "nprofile", &mut n.profile, &["high", "main", "baseline"], "");
                    }
                    if let Some(h) = hw {
                        ui.add(egui::Label::new(RichText::new(h.mfts.join(", ")).color(MUTED).small()).truncate());
                    }
                });
                row(ui, "Rate control", |ui| {
                    combo(ui, "nrc", &mut n.rate_control, &rate_items(), 130.0);
                    if n.rate_control == RateControl::Quality {
                        number(ui, &mut n.quality, 1..=100, " / 100");
                        ui.label(RichText::new("arena size still follows").color(MUTED));
                    }
                    number(ui, &mut n.bitrate_kbps, 500..=200_000, " kbps");
                    if n.rate_control == RateControl::Vbr {
                        number(ui, &mut n.max_bitrate_kbps, 500..=300_000, " kbps max");
                    }
                });
                row(ui, "Keyframe every", |ui| {
                    number(ui, &mut n.gop_secs, 0.25..=10.0, " s");
                    ui.checkbox(&mut n.low_latency, "Low latency");
                });
            } else {
                ui.label(RichText::new("The encoder is set under FFmpeg, Capture.").color(MUTED));
            }
            ui.checkbox(&mut c.ecore_pinning, "Pin capture daemon to E-Cores / EcoQoS");
            ui.checkbox(&mut c.static_skip, "Skip encoding while the picture is static");
            ui.add_space(4.0);
            let secs = d.capture.buffer_secs;
            let arena = crate::daemon::ring_buffer::arena_bytes(d.capture_bytes_per_sec(), secs) as u64;
            let mut lines = vec![format!("Replay arena: {} for {secs} s", human_size(arena))];
            if let Some(t) = t {
                lines.push(t.topology.clone());
                lines.push(format!(
                    "Daemon: {} private memory (arena holds {}), {}",
                    human_size(t.private_bytes),
                    human_size(t.arena_used),
                    if t.encoder.is_empty() { "idle".into() } else { format!("{} {}x{}", t.encoder, t.width, t.height) }
                ));
                lines.push(format!(
                    "{:.0} fps now{}, {} skipped, {} dropped, {} heap allocations in the capture loop, {:.1}% of wake-ups on P-cores",
                    t.fps,
                    if t.static_skip { " (static)" } else { "" },
                    t.skipped,
                    t.dropped,
                    t.hot_allocs,
                    t.pcore_percent
                ));
            } else {
                lines.push(affinity::describe(d.capture.ecore_pinning));
            }
            for l in lines {
                ui.label(RichText::new(l).color(MUTED).small());
            }
        });
    }

    fn advanced_input(&mut self, ui: &mut Ui) {
        let mut outputs = vec![(String::new(), "Windows default".to_string())];
        outputs.extend(self.hw.iter().flat_map(|h| &h.outputs).map(|d| (d.id.clone(), d.name.clone())));
        section(ui, "Advanced: sound and hotkey", |ui| {
            let a = &mut self.draft.audio;
            row(ui, "Playback device", |ui| combo(ui, "sysdev", &mut a.system_device, &outputs, 330.0));
            row(ui, "Volume change", |ui| {
                ui.label("Apps");
                number(ui, &mut a.system_gain_db, -60.0..=30.0, " dB");
                ui.label("Microphone");
                number(ui, &mut a.mic_gain_db, -60.0..=30.0, " dB");
            });
            row(ui, "Capture quality", |ui| {
                let rates = [96, 128, 160, 192].map(|b| (b, format!("AAC {b} kbps")));
                a.bitrate_kbps = audio::aac_bytes_per_sec(a.bitrate_kbps) * 8 / 1000;
                combo(ui, "abr", &mut a.bitrate_kbps, &rates, 110.0);
                combo(ui, "asr", &mut a.sample_rate, &[(48_000, "48 kHz".into()), (44_100, "44.1 kHz".into())], 80.0);
            });
            let h = &mut self.draft.hotkey;
            row(ui, "Hotkey input", |ui| {
                let items = [
                    (HotkeyBackend::RawInput, "Raw Input (default)".to_string()),
                    (HotkeyBackend::RegisterHotKey, "RegisterHotKey".to_string()),
                ];
                combo(ui, "hkb", &mut h.backend, &items, 180.0);
            });
            row(ui, "Debounce", |ui| number(ui, &mut h.debounce_ms, 0..=10_000, " ms"));
        });
    }

    fn ffmpeg(&mut self, ui: &mut Ui, send: &mut dyn FnMut(Request)) {
        let encoders: Vec<(String, String)> = match &self.hw {
            Some(h) => h
                .encoders
                .iter()
                .map(|e| (e.name.clone(), if e.works { e.name.clone() } else { format!("{} (not on this PC)", e.name) }))
                .collect(),
            None => vec![],
        };
        section(ui, "Advanced: FFmpeg", |ui| {
            row(ui, "FFmpeg folder", |ui| {
                let mut s = self.draft.general.ffmpeg_dir.display().to_string();
                if ui.add(egui::TextEdit::singleline(&mut s).hint_text("Found automatically").desired_width(360.0)).changed() {
                    self.draft.general.ffmpeg_dir = s.into();
                }
                if ui.button("Browse").clicked()
                    && let Some(p) = win::pick_folder()
                {
                    self.draft.general.ffmpeg_dir = p;
                    self.hw = None;
                }
                if ui.button("Detect").clicked() {
                    self.hw = None;
                }
            });
            match self.hw.as_ref().map(|h| &h.tools) {
                Some(Ok(t)) => {
                    let path = RichText::new(t.ffmpeg.display().to_string()).color(MUTED).small();
                    ui.add(egui::Label::new(path).truncate());
                }
                Some(Err(e)) => _ = ui.colored_label(RED, e),
                None => _ = ui.label(RichText::new("Testing encoders...").color(MUTED).small()),
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for (t, l) in [(Tab::Export, "Editor export"), (Tab::Convert, "Post-capture convert"), (Tab::Capture, "Capture")] {
                    ui.selectable_value(&mut self.tab, t, l);
                }
            });
            ui.add_space(4.0);
            let f = &mut self.draft.ffmpeg;
            let note = match self.tab {
                Tab::Export => "Used by Export in the editor when the clip has to be re-encoded.",
                Tab::Convert => "Runs after a clip is saved. Gaming overhead stays the same.",
                Tab::Capture => "Used only when the backend above is Custom FFmpeg. Audio always comes from WASAPI.",
            };
            ui.label(RichText::new(note).color(MUTED).small());
            if self.tab == Tab::Convert {
                ui.checkbox(&mut f.post_convert_enabled, "Convert every clip after saving");
            }
            let p = match self.tab {
                Tab::Export => &mut f.export,
                Tab::Convert => &mut f.post_convert,
                Tab::Capture => &mut f.capture,
            };
            profile_form(ui, p, &encoders, self.tab != Tab::Capture);
            ui.add_space(4.0);

            let key = (self.draft.clone(), self.tab);
            if self.preview.0.as_ref() != Some(&key) {
                self.preview = (Some(key), command_preview(&self.draft, self.tab));
            }
            ui.add(
                egui::TextEdit::multiline(&mut self.preview.1.as_str())
                    .font(egui::TextStyle::Monospace)
                    .desired_width(f32::INFINITY)
                    .desired_rows(3),
            );
            if ui.add_enabled(!self.busy, egui::Button::new("Test / Validate settings")).clicked() {
                self.busy = true;
                self.notice = None;
                let f = &self.draft.ffmpeg;
                let p = match self.tab {
                    Tab::Export => &f.export,
                    Tab::Convert => &f.post_convert,
                    Tab::Capture => &f.capture,
                };
                send(Request::ValidateFfmpeg {
                    profile: Box::new(p.clone()),
                    config: Box::new(self.draft.clone()),
                    capture: self.tab == Tab::Capture,
                });
            }
            if let Some((ok, m)) = &self.notice {
                ui.add(egui::Label::new(RichText::new(m).color(if *ok { GREEN } else { RED }).monospace().small()).wrap());
            }
        });
    }

    fn discord(&mut self, ui: &mut Ui) {
        section(ui, "Advanced: Discord export", |ui| {
            let d = &mut self.draft.discord;
            row(ui, "Target size", |ui| {
                number(ui, &mut d.target_mb, 1.0..=19.8, " MB");
                ui.label(RichText::new("The finished file is always checked and stays below 20 MB.").color(MUTED).small());
            });
            row(ui, "x264 preset", |ui| strings(ui, "dpre", &mut d.preset, &["slow", "medium"], ""));
            row(ui, "Audio bitrate", |ui| {
                number(ui, &mut d.min_audio_kbps, 32..=320, " kbps min");
                number(ui, &mut d.max_audio_kbps, 32..=320, " kbps max");
            });
            ui.checkbox(&mut d.auto_downscale, "Lower resolution and frame rate when the bitrate gets too thin");
        });
    }
}

fn profile_form(ui: &mut Ui, p: &mut EncodeProfile, encoders: &[(String, String)], full: bool) {
    row(ui, "Video encoder", |ui| {
        let before = p.encoder.clone();
        let mut items = encoders.to_vec();
        if !items.iter().any(|i| i.0 == p.encoder) {
            items.push((p.encoder.clone(), p.encoder.clone()));
        }
        combo(ui, "enc", &mut p.encoder, &items, 190.0);
        ui.add(egui::TextEdit::singleline(&mut p.encoder).desired_width(110.0)).on_hover_text("Or type any encoder name");
        if p.encoder != before && !builder::presets(&p.encoder).contains(&p.preset.as_str()) {
            p.preset = builder::default_preset(&p.encoder).into();
        }
        if p.encoder != before && !builder::profiles(&p.encoder).contains(&p.profile.as_str()) {
            p.profile = builder::profiles(&p.encoder)[0].into();
        }
    });
    row(ui, "Preset", |ui| {
        strings(ui, "pre", &mut p.preset, builder::presets(&p.encoder), "encoder default");
        strings(ui, "prof", &mut p.profile, builder::profiles(&p.encoder), "auto profile");
        strings(ui, "pix", &mut p.pix_fmt, &["yuv420p", "nv12", "p010le"], "");
    });
    row(ui, "Rate control", |ui| {
        combo(ui, "rc", &mut p.rate_control, &rate_items(), 130.0);
        if p.rate_control == RateControl::Quality {
            number(ui, &mut p.quality, 0..=63, "");
            ui.label(RichText::new("lower is better").color(MUTED).small());
        } else {
            number(ui, &mut p.bitrate_kbps, 50..=500_000, " kbps");
            if p.rate_control == RateControl::Vbr {
                number(ui, &mut p.maxrate_kbps, 50..=500_000, " max");
            }
            number(ui, &mut p.bufsize_kbps, 0..=1_000_000, " buffer");
        }
    });
    row(ui, "Keyframe interval", |ui| {
        number(ui, &mut p.gop, 0..=1000, " frames");
        if full {
            strings(ui, "cont", &mut p.container, &["mp4", "mkv", "mov"], "");
        }
    });
    if full {
        row(ui, "Audio codec", |ui| {
            strings(ui, "ac", &mut p.audio_codec, &["aac", "libopus", "copy"], "");
            number(ui, &mut p.audio_bitrate_kbps, 16..=512, " kbps");
        });
    }
    row(ui, "Extra input args", |ui| ui.add(egui::TextEdit::singleline(&mut p.extra_input_args).desired_width(420.0)));
    row(ui, "Extra output args", |ui| ui.add(egui::TextEdit::singleline(&mut p.extra_output_args).desired_width(420.0)));
}

fn command_preview(cfg: &Config, tab: Tab) -> String {
    let (i, f) = (Path::new("input.mp4"), &cfg.ffmpeg);
    let r = match tab {
        Tab::Capture => ffmpeg_capture::args(cfg, None),
        Tab::Convert => builder::convert_args(&f.post_convert, i, Path::new(&format!("output.{}", f.post_convert.container))),
        Tab::Export => {
            let m = MediaInfo { width: 1920, height: 1080, fps: 60.0, duration: 30.0, audio_tracks: vec!["Sound".into()], ..Default::default() };
            builder::export_args(&f.export, &Edit::new(30.0), &m, i, Path::new(&format!("output.{}", f.export.container)))
        }
    };
    r.map_or_else(|e| format!("{e:#}"), |a| builder::command_line(&a))
}
