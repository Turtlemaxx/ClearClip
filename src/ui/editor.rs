//! Mini editor: preview, crop, stretch, speed, multi-cut timeline and export.

use super::{
    ACCENT, BORDER, MUTED, PANEL, RED, TEXT, fmt_time, paint_switch,
    player::{Player, Still, preview_size, remaining},
};
use crate::{
    config::{Config, atomic_write, cache_dir},
    ffmpeg::{
        builder::{self, Crop, Edit, Finished, Kind, Progress, Runner, Segment},
        probe::{self, MediaInfo, Tools},
    },
    win::{self, hidden_command, spawn_tied},
};
use anyhow::{Result, anyhow};
use egui::{Align2, Color32, ColorImage, CursorIcon, FontId, Key, Modifiers, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, TextureHandle, Ui, pos2, vec2};
use serde::{Deserialize, Serialize};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
};

/// Width of the column with the names of the audio lines.
const LINE_NAMES: f32 = 150.0;
const SPEEDS: [f64; 8] = [0.25, 0.5, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];
const STRETCHES: [(u32, u32); 5] = [(1920, 1080), (1440, 1080), (1280, 960), (1280, 1024), (1600, 900)];
const ASPECTS: [(&str, Option<f64>); 5] =
    [("Free", None), ("16:9", Some(16.0 / 9.0)), ("4:3", Some(4.0 / 3.0)), ("1:1", Some(1.0)), ("9:16", Some(9.0 / 16.0))];

/// Everything undo and redo restore.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub edit: Edit,
    pub splits: Vec<f64>,
}

#[derive(Default)]
struct History {
    undo: Vec<Document>,
    redo: Vec<Document>,
}
impl History {
    fn push(&mut self, d: &Document) {
        if self.undo.last() != Some(d) {
            self.undo.push(d.clone());
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
    }
    fn step(&mut self, d: &mut Document, back: bool) -> bool {
        let (from, to) = if back { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
        let Some(prev) = from.pop() else { return false };
        to.push(std::mem::replace(d, prev));
        true
    }
}

impl Document {
    /// The stretch between two neighbouring cut points that contains `t`.
    fn section_at(&self, t: f64) -> Option<Segment> {
        let (a, b) = self.edit.kept().into_iter().find(|s| t >= s.0 && t < s.1)?;
        let lo = self.splits.iter().copied().filter(|s| *s > a && *s <= t).fold(a, f64::max);
        let hi = self.splits.iter().copied().filter(|s| *s < b && *s > t).fold(b, f64::min);
        Some((lo, hi))
    }
    /// Delete a range unless that would leave nothing.
    fn delete(&mut self, r: Segment) -> bool {
        let mut e = self.edit.clone();
        e.deleted.push((r.0.min(r.1), r.0.max(r.1)));
        // Merge, so that one click on a red range restores all of it.
        let gone = merge(&e.deleted);
        e.deleted = gone;
        if e.kept().is_empty() {
            return false;
        }
        self.edit = e;
        true
    }
}

fn merge(d: &[Segment]) -> Vec<Segment> {
    let mut v = d.to_vec();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<Segment> = Vec::new();
    for s in v {
        match out.last_mut() {
            Some(l) if s.0 <= l.1 + 1e-6 => l.1 = l.1.max(s.1),
            _ => out.push(s),
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    TrimIn,
    TrimOut,
    Playhead,
    Mark(f64),
}

/// Loudness of each audio track over time, measured in the background.
struct Waves {
    /// Peaks from 0 to 1, `PER_SEC` of them per second, by track.
    peaks: Arc<Mutex<Vec<Vec<f32>>>>,
    quit: Arc<AtomicBool>,
}
impl Waves {
    const PER_SEC: usize = 50;
    const RATE: usize = 4000;

    fn new(tools: &Tools, file: &Path, m: &MediaInfo, ctx: &egui::Context) -> Self {
        let w = Self { peaks: Arc::new(Mutex::new(vec![vec![]; m.audio_tracks.len()])), quit: Arc::default() };
        let (peaks, quit, lines) = (w.peaks.clone(), w.quit.clone(), m.audio_lines());
        let (ff, file, ctx) = (tools.ffmpeg.clone(), file.to_path_buf(), ctx.clone());
        std::thread::spawn(move || {
            for i in lines {
                let mut c = hidden_command(&ff);
                c.args(["-v", "quiet", "-nostdin", "-i"]).arg(&file).args(["-map", &format!("0:a:{i}")]);
                c.args(["-af", "aresample=async=1:first_pts=0", "-ac", "1", "-ar", &Self::RATE.to_string(), "-f", "s16le", "pipe:1"]);
                let Ok(mut kid) = spawn_tied(c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())) else { return };
                let Some(mut out) = kid.stdout.take() else { return };
                let mut buf = [0u8; Waves::RATE / Waves::PER_SEC * 2];
                let mut v = Vec::new();
                while !quit.load(Relaxed) && out.read_exact(&mut buf).is_ok() {
                    let top = buf.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b).unsigned_abs()).max().unwrap_or(0);
                    // The square root keeps quiet speech visible next to loud game sound.
                    v.push((f32::from(top) / 32768.0).sqrt());
                }
                _ = kid.kill();
                _ = kid.wait();
                if quit.load(Relaxed) {
                    return;
                }
                peaks.lock().unwrap_or_else(|e| e.into_inner())[i] = v;
                ctx.request_repaint();
            }
        });
        w
    }
}
impl Drop for Waves {
    fn drop(&mut self) {
        self.quit.store(true, Relaxed);
    }
}

struct Clip {
    path: PathBuf,
    media: MediaInfo,
    doc: Document,
    history: History,
    playhead: f64,
    player: Option<Player>,
    still: Still,
    waves: Waves,
    texture: TextureHandle,
    drag: Option<Drag>,
    mark: Option<Segment>,
    view: Segment,
    crop_mode: bool,
    aspect: usize,
    crop_drag: Option<(u8, Crop, Pos2)>,
    #[cfg(test)]
    crop_box: Rect,
    #[cfg(test)]
    track: Rect,
    custom_stretch: bool,
}

pub struct ExportJob {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<Finished>>,
}

pub struct Editor {
    clip: Option<Clip>,
    loading: Option<mpsc::Receiver<Result<(PathBuf, MediaInfo)>>>,
    error: String,
    volume: f32,
    muted: bool,
    smart: bool,
    export: Option<ExportJob>,
    finished: Option<Result<Finished>>,
    /// Set when an export has produced a file, so the library can pick it up.
    pub produced: bool,
}

fn session_file(p: &Path) -> PathBuf {
    let mut h = DefaultHasher::new();
    p.hash(&mut h);
    cache_dir().join("edits").join(format!("{:016x}.json", h.finish()))
}

impl Clip {
    fn new(path: PathBuf, media: MediaInfo, tools: &Tools, ctx: &egui::Context) -> Self {
        let dur = media.duration;
        // Closing to the tray ends this process, so unfinished edits are remembered per clip.
        let doc = std::fs::read(session_file(&path))
            .ok()
            .and_then(|b| serde_json::from_slice::<Document>(&b).ok())
            .filter(|d| d.edit.trim_out <= dur + 0.05)
            .unwrap_or_else(|| Document { edit: Edit::of(&media), splits: vec![] });
        let (w, h) = preview_size(&media);
        let still = Still::new(tools.clone(), path.clone(), &media, ctx.clone());
        let playhead = doc.edit.trim_in;
        still.request(playhead);
        Self {
            texture: ctx.load_texture("preview", ColorImage::filled([w, h], Color32::BLACK), egui::TextureOptions::LINEAR),
            waves: Waves::new(tools, &path, &media, ctx),
            path,
            media,
            doc,
            history: History::default(),
            playhead,
            player: None,
            still,
            drag: None,
            mark: None,
            view: (0.0, dur),
            crop_mode: false,
            aspect: 0,
            crop_drag: None,
            #[cfg(test)]
            crop_box: Rect::NOTHING,
            #[cfg(test)]
            track: Rect::NOTHING,
            custom_stretch: false,
        }
    }

    fn save_session(&self) {
        let f = session_file(&self.path);
        if self.doc.edit == Edit::of(&self.media) && self.doc.splits.is_empty() {
            _ = std::fs::remove_file(f);
        } else if let Ok(j) = serde_json::to_vec(&self.doc) {
            _ = atomic_write(&f, &j);
        }
    }

    fn frame(&self) -> f64 {
        1.0 / self.media.fps
    }

    fn upload(texture: &mut TextureHandle, size: (usize, usize), px: &[u8]) {
        texture.set(ColorImage::from_rgba_premultiplied([size.0, size.1], px), egui::TextureOptions::LINEAR);
    }

    fn seek(&mut self, t: f64) {
        self.player = None;
        self.playhead = t.clamp(0.0, self.media.duration);
        self.still.request(self.playhead);
    }

    fn play(&mut self, tools: &Tools, volume: f32, ctx: &egui::Context) {
        let kept = self.doc.edit.kept();
        let mut segs = remaining(&kept, self.playhead);
        if segs.is_empty() {
            segs = kept;
        }
        let sound = self.doc.edit.audio(&self.media);
        self.player = Player::start(tools, &self.path, &self.media, segs, self.doc.edit.speed, (&sound, volume), ctx);
    }

    /// Change the edit with undo, and keep playing if we were.
    fn change(&mut self, tools: &Tools, volume: f32, ctx: &egui::Context, f: impl FnOnce(&mut Document)) {
        let before = self.doc.clone();
        f(&mut self.doc);
        if self.doc != before {
            self.history.push(&before);
            self.after_change(tools, volume, ctx);
        }
    }

    fn after_change(&mut self, tools: &Tools, volume: f32, ctx: &egui::Context) {
        self.save_session();
        if self.player.is_some() {
            self.play(tools, volume, ctx);
        }
    }

    fn advance(&mut self, ctx: &egui::Context) {
        let size = preview_size(&self.media);
        if let Some(px) = self.still.take()
            && self.player.is_none()
        {
            Self::upload(&mut self.texture, size, &px);
        }
        let Some(p) = &mut self.player else { return };
        let texture = &mut self.texture;
        let wait = p.poll(|px| Self::upload(texture, size, px));
        match p.position() {
            Some(t) => {
                self.playhead = t;
                ctx.request_repaint_after(wait);
            }
            None => {
                let end = self.doc.edit.kept().last().map_or(0.0, |s| s.1);
                self.seek((end - self.frame()).max(0.0));
            }
        }
    }
}

/// Round a crop to whole even pixels inside the frame.
pub fn sane_crop(x: f64, y: f64, w: f64, h: f64, m: &MediaInfo) -> Crop {
    let (fw, fh) = (f64::from(m.width & !1), f64::from(m.height & !1));
    let w = ((w.clamp(16.0, fw) / 2.0).round() * 2.0).min(fw);
    let h = ((h.clamp(16.0, fh) / 2.0).round() * 2.0).min(fh);
    Crop { x: x.round().clamp(0.0, fw - w) as u32, y: y.round().clamp(0.0, fh - h) as u32, w: w as u32, h: h as u32 }
}

/// The largest centred crop with the given aspect ratio.
fn centred(aspect: f64, m: &MediaInfo) -> Crop {
    let (fw, fh) = (f64::from(m.width), f64::from(m.height));
    let (w, h) = if fw / fh > aspect { (fh * aspect, fh) } else { (fw, fw / aspect) };
    sane_crop((fw - w) / 2.0, (fh - h) / 2.0, w, h, m)
}

/// Move the dragged edges of a crop. Bits: 1 left, 2 right, 4 top, 8 bottom, 0 moves the whole box.
pub fn drag_crop(edges: u8, c: Crop, dx: f64, dy: f64, aspect: Option<f64>, m: &MediaInfo) -> Crop {
    let (fw, fh) = (f64::from(m.width & !1), f64::from(m.height & !1));
    let (mut l, mut t) = (f64::from(c.x), f64::from(c.y));
    let (mut r, mut b) = (l + f64::from(c.w), t + f64::from(c.h));
    if edges == 0 {
        return sane_crop(l + dx, t + dy, r - l, b - t, m);
    }
    if edges & 1 != 0 {
        l = (l + dx).clamp(0.0, r - 16.0);
    }
    if edges & 2 != 0 {
        r = (r + dx).clamp(l + 16.0, fw);
    }
    if edges & 4 != 0 {
        t = (t + dy).clamp(0.0, b - 16.0);
    }
    if edges & 8 != 0 {
        b = (b + dy).clamp(t + 16.0, fh);
    }
    if let Some(a) = aspect {
        // The opposite side stays put; the other dimension follows, limited by the frame.
        let (mut w, mut h) = (r - l, b - t);
        if edges & 3 != 0 { h = w / a } else { w = h * a }
        let room_w = if edges & 1 != 0 { r } else { fw - l };
        let room_h = if edges & 4 != 0 { b } else { fh - t };
        let k = (room_w / w).min(room_h / h).min(1.0);
        (w, h) = (w * k, h * k);
        if edges & 1 != 0 { l = r - w } else { r = l + w }
        if edges & 4 != 0 { t = b - h } else { b = t + h }
    }
    sane_crop(l, t, r - l, b - t, m)
}

fn fit(area: Rect, aspect: f32) -> Rect {
    let (w, h) = if area.width() / area.height() > aspect {
        (area.height() * aspect, area.height())
    } else {
        (area.width(), area.width() / aspect)
    };
    Rect::from_center_size(area.center(), vec2(w, h))
}

/// `clip_edit.mp4`, `clip_edit_2.mp4`, ...
fn free_name(src: &Path, tag: &str, ext: &str) -> PathBuf {
    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
    (1..10_000)
        .map(|i| src.with_file_name(if i == 1 { format!("{stem}_{tag}.{ext}") } else { format!("{stem}_{tag}_{i}.{ext}") }))
        .find(|p| !p.exists())
        .unwrap_or_else(|| src.with_file_name(format!("{stem}_{tag}.{ext}")))
}

impl Editor {
    pub fn new() -> Self {
        Self {
            clip: None,
            loading: None,
            error: String::new(),
            volume: 0.8,
            muted: false,
            smart: true,
            export: None,
            finished: None,
            produced: false,
        }
    }

    #[cfg(test)]
    pub fn set_silent(&mut self) {
        self.muted = true;
    }
    #[cfg(test)]
    pub fn doc(&self) -> &Document {
        &self.clip.as_ref().unwrap().doc
    }
    #[cfg(test)]
    pub fn playhead(&self) -> f64 {
        self.clip.as_ref().unwrap().playhead
    }
    #[cfg(test)]
    pub fn crop_box(&self) -> Option<Rect> {
        self.clip.as_ref().map(|c| c.crop_box)
    }

    #[cfg(test)]
    pub fn track(&self) -> Rect {
        self.clip.as_ref().unwrap().track
    }

    pub fn exporting(&self) -> bool {
        self.export.is_some()
    }
    pub fn cancel_export(&self) {
        if let Some(e) = &self.export {
            e.cancel.store(true, Relaxed);
        }
    }

    pub fn open(&mut self, path: PathBuf, tools: Option<Tools>, ctx: &egui::Context) {
        self.clip = None;
        self.finished = None;
        self.error.clear();
        let Some(tools) = tools else {
            self.error = "FFmpeg was not found. Set its folder in Settings.".into();
            return;
        };
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            _ = tx.send(probe::media(&tools, &path).map(|m| (path, m)));
            ctx.request_repaint();
        });
        self.loading = Some(rx);
    }

    /// Stop decoding when the editor is not on screen.
    pub fn pause(&mut self) {
        if let Some(c) = &mut self.clip
            && c.player.take().is_some()
        {
            c.still.request(c.playhead);
        }
    }

    fn vol(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }

    pub fn show(&mut self, ui: &mut Ui, cfg: &Config, tools: Option<&Tools>) {
        if let Some(rx) = &self.loading
            && let Ok(r) = rx.try_recv()
        {
            self.loading = None;
            match (r, tools) {
                (Ok((p, m)), Some(t)) if m.duration > 0.0 => self.clip = Some(Clip::new(p, m, t, ui.ctx())),
                (Ok(_), _) => self.error = "This file has no readable duration.".into(),
                (Err(e), _) => self.error = format!("Cannot open this clip: {e:#}"),
            }
        }
        self.poll_export();
        let (Some(tools), true) = (tools, self.clip.is_some()) else {
            ui.centered_and_justified(|ui| {
                let (text, color) = if !self.error.is_empty() {
                    (self.error.as_str(), RED)
                } else if self.loading.is_some() {
                    ("Opening...", MUTED)
                } else {
                    ("Pick a clip in the Library to edit it.", MUTED)
                };
                ui.label(RichText::new(text).color(color));
            });
            return;
        };
        if let Some(c) = &mut self.clip {
            c.advance(ui.ctx());
        }
        self.shortcuts(ui.ctx(), tools);

        egui::Panel::bottom("export").show_separator_line(false).show(ui, |ui| self.export_bar(ui, cfg, tools));
        egui::Panel::bottom("timeline").show_separator_line(false).show(ui, |ui| {
            self.transport(ui, tools);
            self.timeline(ui, tools);
        });
        egui::Panel::top("tools").show_separator_line(false).show(ui, |ui| self.picture_bar(ui, tools));
        egui::CentralPanel::default().frame(egui::Frame::new()).show(ui, |ui| self.canvas(ui, tools));
    }

    // ------------------------------------------------------------------------------------ actions

    fn toggle_play(&mut self, tools: &Tools, ctx: &egui::Context) {
        self.error.clear();
        let vol = self.vol();
        if let Some(c) = &mut self.clip {
            if c.player.is_some() { c.seek(c.playhead) } else { c.play(tools, vol, ctx) }
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context, tools: &Tools) {
        if ctx.text_edit_focused() {
            return;
        }
        let hit = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
        if hit(Modifiers::NONE, Key::Space) {
            self.toggle_play(tools, ctx);
        }
        let vol = self.vol();
        let Some(c) = &mut self.clip else { return };
        let (t, f) = (c.playhead, c.frame());
        if hit(Modifiers::NONE, Key::Comma) {
            c.seek(t - f);
        }
        if hit(Modifiers::NONE, Key::Period) {
            c.seek(t + f);
        }
        if hit(Modifiers::NONE, Key::I) {
            c.change(tools, vol, ctx, |d| d.edit.trim_in = t.min(d.edit.trim_out - 0.05).max(0.0));
        }
        if hit(Modifiers::NONE, Key::O) {
            c.change(tools, vol, ctx, |d| d.edit.trim_out = t.max(d.edit.trim_in + 0.05));
        }
        if hit(Modifiers::NONE, Key::S) {
            c.change(tools, vol, ctx, |d| split(d, t));
        }
        if hit(Modifiers::NONE, Key::X) || hit(Modifiers::NONE, Key::Delete) {
            self.delete_section(tools, ctx);
        }
        let redo = hit(Modifiers::COMMAND, Key::Y) || hit(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
        let undo = hit(Modifiers::COMMAND, Key::Z);
        if (undo || redo)
            && let Some(c) = &mut self.clip
            && c.history.step(&mut c.doc, undo)
        {
            c.after_change(tools, vol, ctx);
        }
    }

    fn delete_section(&mut self, tools: &Tools, ctx: &egui::Context) {
        let vol = self.vol();
        let Some(c) = &mut self.clip else { return };
        let Some(r) = c.mark.take().or_else(|| c.doc.section_at(c.playhead)) else { return };
        let mut ok = true;
        c.change(tools, vol, ctx, |d| ok = d.delete(r));
        self.error = if ok { String::new() } else { "That would delete the whole clip. Split it first (S).".into() };
    }

    // ------------------------------------------------------------------------------- picture tools

    fn picture_bar(&mut self, ui: &mut Ui, tools: &Tools) {
        let vol = self.vol();
        let Some(c) = &mut self.clip else { return };
        let ctx = ui.ctx().clone();
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(c.path.file_name().unwrap_or_default().to_string_lossy()).strong());
            ui.label(RichText::new(format!("{}x{}  {:.0} fps", c.media.width, c.media.height, c.media.fps)).color(MUTED));
            ui.separator();

            if ui.selectable_label(c.crop_mode, "Crop").clicked() {
                c.crop_mode = !c.crop_mode;
                if c.crop_mode && c.doc.edit.crop.is_none() {
                    let m = c.media.clone();
                    c.change(tools, vol, &ctx, |d| d.edit.crop = Some(sane_crop(0.0, 0.0, 1e9, 1e9, &m)));
                }
            }
            if c.crop_mode {
                for (i, (name, a)) in ASPECTS.iter().enumerate() {
                    if ui.selectable_label(c.aspect == i, *name).clicked() {
                        c.aspect = i;
                        if let Some(a) = a {
                            let crop = centred(*a, &c.media);
                            c.change(tools, vol, &ctx, |d| d.edit.crop = Some(crop));
                        }
                    }
                }
                if let Some(old) = c.doc.edit.crop {
                    let (mut x, mut y, mut w, mut h) = (old.x, old.y, old.w, old.h);
                    for (l, v) in [("X", &mut x), ("Y", &mut y), ("W", &mut w), ("H", &mut h)] {
                        ui.add(egui::DragValue::new(v).prefix(format!("{l} ")).update_while_editing(false));
                    }
                    if (x, y, w, h) != (old.x, old.y, old.w, old.h) {
                        let n = sane_crop(x.into(), y.into(), w.into(), h.into(), &c.media);
                        c.change(tools, vol, &ctx, |d| d.edit.crop = Some(n));
                    }
                }
            }
            if c.doc.edit.crop.is_some() && ui.button("Reset").clicked() {
                c.crop_mode = false;
                c.aspect = 0;
                c.change(tools, vol, &ctx, |d| d.edit.crop = None);
            }
            ui.separator();

            ui.label(RichText::new("Stretch").color(MUTED));
            let cur = c.doc.edit.stretch;
            let preset = cur.is_none_or(|s| STRETCHES.contains(&s)) && !c.custom_stretch;
            let label = match cur {
                None => "Off".to_string(),
                Some((w, h)) if preset => format!("{w}x{h}"),
                Some(_) => "Custom".into(),
            };
            let mut pick = cur;
            egui::ComboBox::from_id_salt("stretch").selected_text(label).width(92.0).show_ui(ui, |ui| {
                if ui.selectable_label(cur.is_none(), "Off").clicked() {
                    (pick, c.custom_stretch) = (None, false);
                }
                for s in STRETCHES {
                    if ui.selectable_label(preset && cur == Some(s), format!("{}x{}", s.0, s.1)).clicked() {
                        (pick, c.custom_stretch) = (Some(s), false);
                    }
                }
                if ui.selectable_label(!preset, "Custom").clicked() {
                    (pick, c.custom_stretch) = (cur.or(Some((c.media.width & !1, c.media.height & !1))), true);
                }
            });
            if let (false, Some((w, h))) = (preset, &mut pick) {
                let dv = |v| egui::DragValue::new(v).range(16..=7680).update_while_editing(false);
                ui.add(dv(w));
                ui.label("x");
                ui.add(dv(h));
                (*w, *h) = (*w & !1, *h & !1);
            }
            if pick != cur {
                c.change(tools, vol, &ctx, |d| d.edit.stretch = pick);
            }
        });
        ui.add_space(4.0);
    }

    // -------------------------------------------------------------------------------------- canvas

    fn canvas(&mut self, ui: &mut Ui, tools: &Tools) {
        let area = ui.available_rect_before_wrap();
        ui.painter().rect_filled(area, 0.0, Color32::BLACK);
        let Some(c) = &mut self.clip else { return };
        let (fw, fh) = (c.media.width as f32, c.media.height as f32);
        if c.crop_mode {
            let r = fit(area.shrink(8.0), fw / fh);
            ui.painter().image(c.texture.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            Self::crop_overlay(c, ui, r);
            return;
        }
        // Without crop mode the canvas shows exactly what an export would look like: the cropped region,
        // stretched to the target shape.
        let e = &c.doc.edit;
        let crop = e.crop.unwrap_or(Crop { x: 0, y: 0, w: c.media.width, h: c.media.height });
        let (w, h) = e.stretch.unwrap_or((crop.w, crop.h));
        let r = fit(area.shrink(4.0), w as f32 / h as f32);
        let uv = Rect::from_min_max(
            pos2(crop.x as f32 / fw, crop.y as f32 / fh),
            pos2((crop.x + crop.w) as f32 / fw, (crop.y + crop.h) as f32 / fh),
        );
        ui.painter().image(c.texture.id(), r, uv, Color32::WHITE);
        if ui.allocate_rect(area, Sense::click()).clicked() {
            self.toggle_play(tools, ui.ctx());
        }
    }

    fn crop_overlay(c: &mut Clip, ui: &mut Ui, r: Rect) {
        let Some(crop) = c.doc.edit.crop else { return };
        let k = r.width() / c.media.width as f32;
        let b = Rect::from_min_size(r.min + vec2(crop.x as f32, crop.y as f32) * k, vec2(crop.w as f32, crop.h as f32) * k);
        #[cfg(test)]
        (c.crop_box = b);
        let p = ui.painter().clone();
        let shade = Color32::from_black_alpha(160);
        for s in [
            Rect::from_min_max(r.min, pos2(r.right(), b.top())),
            Rect::from_min_max(pos2(r.left(), b.bottom()), r.max),
            Rect::from_min_max(pos2(r.left(), b.top()), b.left_bottom()),
            Rect::from_min_max(b.right_top(), pos2(r.right(), b.bottom())),
        ] {
            p.rect_filled(s, 0.0, shade);
        }
        p.rect_stroke(b, 0.0, Stroke::new(1.0, Color32::WHITE), StrokeKind::Inside);
        for i in 1..3 {
            let (fx, fy) = (b.width() * i as f32 / 3.0, b.height() * i as f32 / 3.0);
            let thin = Stroke::new(1.0, Color32::from_white_alpha(50));
            p.line_segment([b.left_top() + vec2(fx, 0.0), b.left_bottom() + vec2(fx, 0.0)], thin);
            p.line_segment([b.left_top() + vec2(0.0, fy), b.right_top() + vec2(0.0, fy)], thin);
        }
        for q in [b.left_top(), b.right_top(), b.left_bottom(), b.right_bottom()] {
            p.rect_filled(Rect::from_center_size(q, vec2(9.0, 9.0)), 1.0, Color32::WHITE);
        }

        let resp = ui.allocate_rect(r.expand(8.0), Sense::drag());
        let edges = |q: Pos2| {
            let near = |a: f32, b: f32| (a - b).abs() < 9.0;
            let (ix, iy) = (q.x > b.left() - 9.0 && q.x < b.right() + 9.0, q.y > b.top() - 9.0 && q.y < b.bottom() + 9.0);
            let mut e = 0;
            e |= u8::from(iy && near(q.x, b.left()));
            e |= u8::from(iy && near(q.x, b.right()) && e & 1 == 0) * 2;
            e |= u8::from(ix && near(q.y, b.top())) * 4;
            e |= u8::from(ix && near(q.y, b.bottom()) && e & 4 == 0) * 8;
            (e != 0 || b.contains(q)).then_some(e)
        };
        if resp.drag_started()
            && let Some(q) = ui.input(|i| i.pointer.press_origin())
            && let Some(e) = edges(q)
        {
            let d = c.doc.clone();
            c.history.push(&d);
            c.crop_drag = Some((e, crop, q));
        }
        if let (Some((e, start, from)), Some(q)) = (c.crop_drag, resp.interact_pointer_pos()) {
            let d = (q - from) / k;
            c.doc.edit.crop = Some(drag_crop(e, start, d.x.into(), d.y.into(), ASPECTS[c.aspect].1, &c.media));
        }
        if resp.drag_stopped() && c.crop_drag.take().is_some() {
            c.save_session();
        }
        if let Some(e) = resp.hover_pos().and_then(edges) {
            ui.ctx().set_cursor_icon(match e {
                0 => CursorIcon::Move,
                1 | 2 => CursorIcon::ResizeHorizontal,
                4 | 8 => CursorIcon::ResizeVertical,
                5 | 10 => CursorIcon::ResizeNwSe,
                _ => CursorIcon::ResizeNeSw,
            });
        }
    }

    // ----------------------------------------------------------------------------------- transport

    fn transport(&mut self, ui: &mut Ui, tools: &Tools) {
        ui.add_space(4.0);
        let ctx = ui.ctx().clone();
        let mut toggle = false;
        let mut delete = false;
        let vol = self.vol();
        ui.horizontal_wrapped(|ui| {
            let Some(c) = &mut self.clip else { return };
            let (t, f) = (c.playhead, c.frame());
            if ui.button("-1f").on_hover_text("Previous frame (,)").clicked() {
                c.seek(t - f);
            }
            let label = if c.player.is_some() { "Pause" } else { "Play" };
            toggle = ui.add_sized([52.0, 20.0], egui::Button::new(label)).on_hover_text("Space").clicked();
            if ui.button("+1f").on_hover_text("Next frame (.)").clicked() {
                c.seek(t + f);
            }
            let e = &c.doc.edit;
            let done = e.kept().iter().map(|s| (t.min(s.1) - s.0).max(0.0)).sum::<f64>() / e.speed;
            ui.label(RichText::new(format!("{} / {}", fmt_time(done, true), fmt_time(e.output_secs(), true))).monospace());
            ui.separator();

            ui.label(RichText::new("Speed").color(MUTED));
            let mut speed = e.speed;
            egui::ComboBox::from_id_salt("speed").selected_text(format!("{speed}x")).width(64.0).show_ui(ui, |ui| {
                for s in SPEEDS {
                    ui.selectable_value(&mut speed, s, format!("{s}x"));
                }
            });
            ui.add(egui::DragValue::new(&mut speed).range(0.25..=8.0).speed(0.05).max_decimals(2).update_while_editing(false));
            if speed != c.doc.edit.speed {
                c.change(tools, vol, &ctx, |d| d.edit.speed = (speed * 100.0).round() / 100.0);
            }
            ui.separator();

            if ui.button("In").on_hover_text("Trim start to here (I)").clicked() {
                c.change(tools, vol, &ctx, |d| d.edit.trim_in = t.min(d.edit.trim_out - 0.05).max(0.0));
            }
            if ui.button("Out").on_hover_text("Trim end to here (O)").clicked() {
                c.change(tools, vol, &ctx, |d| d.edit.trim_out = t.max(d.edit.trim_in + 0.05));
            }
            if ui.button("Split").on_hover_text("Split at the playhead (S)").clicked() {
                c.change(tools, vol, &ctx, |d| split(d, t));
            }
            let hint = "Delete the marked range (Shift + drag), or the section under the playhead (X or Del)";
            delete = ui.button(RichText::new("Delete section").color(RED)).on_hover_text(hint).clicked();
            let (u, r) = (!c.history.undo.is_empty(), !c.history.redo.is_empty());
            let undo = ui.add_enabled(u, egui::Button::new("Undo")).on_hover_text("Ctrl+Z").clicked();
            let redo = ui.add_enabled(r, egui::Button::new("Redo")).on_hover_text("Ctrl+Y").clicked();
            if (undo || redo) && c.history.step(&mut c.doc, undo) {
                c.after_change(tools, vol, &ctx);
            }
            ui.separator();

            let mute = ui.selectable_label(self.muted, "Mute").on_hover_text("Only the preview. To leave sound out of the clip, use the switches below.");
            let mut changed = mute.clicked();
            self.muted ^= changed;
            ui.spacing_mut().slider_width = 70.0;
            changed |= ui.add(egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false)).changed();
            if changed && let Some(p) = &c.player {
                p.set_volume(if self.muted { 0.0 } else { self.volume });
            }
            if c.media.audio_tracks.is_empty() {
                ui.label(RichText::new("no audio").color(MUTED));
            }
        });
        if toggle {
            self.toggle_play(tools, &ctx);
        }
        if delete {
            self.delete_section(tools, &ctx);
        }
    }

    // ------------------------------------------------------------------------------------ timeline

    fn timeline(&mut self, ui: &mut Ui, tools: &Tools) {
        let vol = self.vol();
        let Some(c) = &mut self.clip else { return };
        let dur = c.media.duration;
        let lines: Vec<usize> = c.media.audio_lines().collect();
        let row = if lines.len() > 5 { 18.0 } else { 24.0 };
        let names = if lines.is_empty() { 0.0 } else { LINE_NAMES };
        let (_, whole) = ui.allocate_space(vec2(ui.available_width(), 58.0 + row * lines.len() as f32));
        let rect = Rect::from_min_max(whole.min + vec2(names, 0.0), whole.max);
        let resp = ui.interact(rect, ui.scope_id().with("timeline"), Sense::click_and_drag());
        let track = Rect::from_min_max(rect.min + vec2(8.0, 14.0), pos2(rect.right() - 8.0, rect.top() + 52.0));
        #[cfg(test)]
        (c.track = track);

        // Wheel zooms around the pointer; Shift + wheel pans.
        if let Some(p) = resp.hover_pos() {
            let (wheel, shift) = ui.input(|i| (i.smooth_scroll_delta, i.modifiers.shift));
            let span = c.view.1 - c.view.0;
            if wheel.x != 0.0 || (shift && wheel.y != 0.0) {
                let d = -f64::from(wheel.x + if shift { wheel.y } else { 0.0 }) / f64::from(track.width()) * span;
                let a = (c.view.0 + d).clamp(0.0, dur - span);
                c.view = (a, a + span);
            } else if wheel.y != 0.0 {
                let at = f64::from((p.x - track.left()) / track.width());
                let n = (span * (-f64::from(wheel.y) * 0.004).exp()).clamp((c.frame() * 30.0).min(dur), dur);
                let a = (c.view.0 + at * (span - n)).clamp(0.0, dur - n);
                c.view = (a, a + n);
            }
        }
        let (v0, v1) = c.view;
        let x = |t: f64| track.left() + ((t - v0) / (v1 - v0)) as f32 * track.width();
        let time = |px: f32| (v0 + f64::from((px - track.left()) / track.width()) * (v1 - v0)).clamp(0.0, dur);

        let p = ui.painter().with_clip_rect(rect);
        p.rect(track, 2.0, PANEL, Stroke::new(1.0, BORDER), StrokeKind::Inside);
        let step = [0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0]
            .into_iter()
            .find(|s| s / (v1 - v0) * f64::from(track.width()) > 64.0)
            .unwrap_or(1800.0);
        let mut k = (v0 / step).ceil();
        while k * step <= v1 {
            let t = k * step;
            p.line_segment([pos2(x(t), track.top() - 4.0), pos2(x(t), track.top())], Stroke::new(1.0, BORDER));
            if x(t) + 30.0 < track.right() {
                p.text(pos2(x(t) + 2.0, rect.top()), Align2::LEFT_TOP, fmt_time(t, step < 1.0), FontId::proportional(10.0), MUTED);
            }
            k += 1.0;
        }
        let e = &c.doc.edit;
        for (a, b) in e.kept() {
            p.rect_filled(Rect::from_x_y_ranges(x(a)..=x(b), track.y_range()), 0.0, Color32::from_rgb(0x2B, 0x35, 0x48));
        }
        for &(a, b) in &e.deleted {
            let (a, b) = (a.max(e.trim_in), b.min(e.trim_out));
            if b > a {
                hatch(&p, Rect::from_x_y_ranges(x(a)..=x(b), track.y_range()));
            }
        }
        for &s in &c.doc.splits {
            p.line_segment([pos2(x(s), track.top()), pos2(x(s), track.bottom())], Stroke::new(1.0, TEXT));
        }
        if let Some((a, b)) = c.mark {
            let m = Rect::from_x_y_ranges(x(a.min(b))..=x(a.max(b)), track.y_range());
            p.rect(m, 0.0, ACCENT.gamma_multiply(0.35), Stroke::new(1.0, ACCENT), StrokeKind::Inside);
        }
        for (t, dir) in [(e.trim_in, 1.0), (e.trim_out, -1.0)] {
            let s = Stroke::new(3.0, TEXT);
            p.line_segment([pos2(x(t), track.top()), pos2(x(t), track.bottom())], s);
            for y in [track.top() + 1.0, track.bottom() - 1.0] {
                p.line_segment([pos2(x(t), y), pos2(x(t) + 6.0 * dir, y)], s);
            }
        }
        let toggled = Self::audio_lines(c, ui, &lines, whole, track, row);
        let (trim_in, trim_out) = (c.doc.edit.trim_in, c.doc.edit.trim_out);
        let px = x(c.playhead);
        p.line_segment([pos2(px, rect.top() + 4.0), pos2(px, whole.bottom())], Stroke::new(2.0, ACCENT));
        p.circle_filled(pos2(px, rect.top() + 6.0), 4.5, ACCENT);

        let near = |q: Pos2, t: f64| (q.x - x(t)).abs() < 7.0 && q.y > track.top() && q.y < track.bottom();
        if let Some(q) = resp.hover_pos()
            && (near(q, trim_in) || near(q, trim_out))
        {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        let ctx = ui.ctx().clone();
        if let Some(i) = toggled {
            c.change(tools, vol, &ctx, |d| {
                let m = &mut d.edit.muted;
                if m.contains(&i) { m.retain(|k| *k != i) } else { m.push(i) }
                m.sort_unstable();
            });
        }
        if resp.drag_started()
            && let Some(q) = ui.input(|i| i.pointer.press_origin())
        {
            c.drag = Some(if ui.input(|i| i.modifiers.shift) {
                Drag::Mark(time(q.x))
            } else if near(q, trim_in) {
                Drag::TrimIn
            } else if near(q, trim_out) {
                Drag::TrimOut
            } else {
                Drag::Playhead
            });
            if matches!(c.drag, Some(Drag::TrimIn | Drag::TrimOut)) {
                let d = c.doc.clone();
                c.history.push(&d);
            }
        }
        if let (Some(d), Some(q)) = (c.drag, resp.interact_pointer_pos())
            && resp.dragged()
        {
            let t = time(q.x);
            match d {
                Drag::TrimIn => c.doc.edit.trim_in = t.min(c.doc.edit.trim_out - 0.05).max(0.0),
                Drag::TrimOut => c.doc.edit.trim_out = t.max(c.doc.edit.trim_in + 0.05),
                Drag::Playhead => {}
                Drag::Mark(a) => c.mark = Some((a, t)),
            }
            if t != c.playhead {
                c.seek(t);
            }
        }
        if resp.drag_stopped() {
            if matches!(c.drag.take(), Some(Drag::TrimIn | Drag::TrimOut)) {
                c.save_session();
            }
        } else if resp.clicked()
            && let Some(q) = resp.interact_pointer_pos()
        {
            let t = time(q.x);
            c.mark = None;
            let red = |s: &Segment| t >= s.0 && t <= s.1;
            if q.y > track.top() && q.y < track.bottom() && c.doc.edit.deleted.iter().any(red) {
                c.change(tools, vol, &ctx, |d| d.edit.deleted.retain(|s| !red(s)));
            } else {
                let playing = c.player.is_some();
                c.seek(t);
                if playing {
                    c.play(tools, vol, &ctx);
                }
            }
        }
        ui.add_space(2.0);
    }

    /// One row per sound source, lined up with the timeline. Returns the track whose switch was clicked.
    fn audio_lines(c: &Clip, ui: &mut Ui, lines: &[usize], whole: Rect, track: Rect, row: f32) -> Option<usize> {
        let mut clicked = None;
        let (v0, v1) = c.view;
        let per_px = (v1 - v0) / f64::from(track.width());
        let x = |t: f64| track.left() + ((t - v0) / (v1 - v0)) as f32 * track.width();
        let kept = c.doc.edit.kept();
        let peaks = c.waves.peaks.lock().unwrap_or_else(|e| e.into_inner());
        if !lines.is_empty() {
            ui.painter().text(pos2(whole.left() + 40.0, track.center().y), Align2::LEFT_CENTER, "Video", FontId::proportional(12.5), MUTED);
        }
        for (k, &i) in lines.iter().enumerate() {
            let top = track.bottom() + 6.0 + k as f32 * row;
            let on = !c.doc.edit.muted.contains(&i);
            let name = Rect::from_min_max(pos2(whole.left(), top), pos2(whole.left() + LINE_NAMES, top + row - 3.0));
            let hint = if on { "Click to leave this sound out" } else { "Click to bring this sound back" };
            let r = ui.interact(name, ui.scope_id().with(("line", i)), Sense::click()).on_hover_text(hint);
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if r.clicked() {
                clicked = Some(i);
            }
            paint_switch(ui.painter(), Rect::from_center_size(pos2(name.left() + 20.0, name.center().y), vec2(26.0, 14.0)), on);
            let color = if on { TEXT } else { MUTED };
            let mut job = egui::text::LayoutJob::simple_singleline(c.media.audio_tracks[i].clone(), FontId::proportional(12.5), color);
            job.wrap = egui::text::TextWrapping::truncate_at_width(LINE_NAMES - 44.0);
            let text = ui.painter().layout_job(job);
            ui.painter().galley(pos2(name.left() + 40.0, name.center().y - text.size().y / 2.0), text, color);

            let lane = Rect::from_x_y_ranges(track.x_range(), name.y_range());
            let p = ui.painter().with_clip_rect(lane);
            p.rect_filled(lane, 2.0, PANEL);
            let wave = &peaks[i];
            let strong = if on { Color32::from_rgb(0x5B, 0x8D, 0xD9) } else { Color32::from_rgb(0x3A, 0x3A, 0x42) };
            let mid = lane.center().y;
            for col in 0..lane.width() as usize {
                let t = v0 + col as f64 * per_px;
                let (a, b) = ((t * Waves::PER_SEC as f64) as usize, ((t + per_px) * Waves::PER_SEC as f64).ceil() as usize);
                let Some(part) = wave.get(a..b.min(wave.len())).filter(|p| !p.is_empty()) else { continue };
                let h = part.iter().copied().fold(0.0, f32::max) * (row - 5.0) / 2.0;
                let inside = kept.iter().any(|s| t >= s.0 && t < s.1);
                let px = lane.left() + col as f32 + 0.5;
                let ink = if inside { strong } else { strong.gamma_multiply(0.3) };
                p.line_segment([pos2(px, mid - h.max(0.5)), pos2(px, mid + h.max(0.5))], Stroke::new(1.0, ink));
            }
            for &s in &c.doc.splits {
                p.line_segment([pos2(x(s), lane.top()), pos2(x(s), lane.bottom())], Stroke::new(1.0, BORDER));
            }
        }
        clicked
    }

    // -------------------------------------------------------------------------------------- export

    fn poll_export(&mut self) {
        let Some(j) = &self.export else { return };
        if let Ok(r) = j.rx.try_recv() {
            self.produced |= r.is_ok();
            self.finished = Some(r);
            self.export = None;
        }
    }

    fn start_export(&mut self, kind: Kind, tag: &str, ext: &str, tools: &Tools, ctx: &egui::Context) {
        self.pause();
        let Some(c) = &self.clip else { return };
        let (progress, cancel) = (Arc::new(Mutex::new(Progress::default())), Arc::new(AtomicBool::new(false)));
        let (tx, rx) = mpsc::channel();
        let (edit, media, input, tools) = (c.doc.edit.clone(), c.media.clone(), c.path.clone(), tools.clone());
        let out = free_name(&c.path, tag, ext);
        let (p2, c2, ctx) = (progress.clone(), cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let report = |p: Progress| {
                *p2.lock().unwrap_or_else(|e| e.into_inner()) = p;
                ctx.request_repaint();
            };
            let r = Runner { tools: &tools, cancel: &c2, report: &report };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| builder::export(&r, &kind, &edit, &media, &input, &out)))
                .unwrap_or_else(|_| Err(anyhow!("the export crashed; see ui.log")));
            _ = tx.send(result);
            ctx.request_repaint();
        });
        self.finished = None;
        self.export = Some(ExportJob { progress, cancel, rx });
    }

    fn export_bar(&mut self, ui: &mut Ui, cfg: &Config, tools: &Tools) {
        ui.add_space(4.0);
        if let Some(j) = &self.export {
            let p = j.progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let cancel = ui
                .horizontal(|ui| {
                    let w = ui.available_width() - 70.0;
                    let text = format!("{}  {:.0}%", p.stage, p.fraction * 100.0);
                    ui.add(egui::ProgressBar::new(p.fraction).desired_width(w).text(text).fill(ACCENT));
                    ui.button("Cancel").clicked()
                })
                .inner;
            if cancel {
                self.cancel_export();
            }
            ui.add_space(28.0);
            return;
        }
        // This row is always there, so nothing below the pointer moves when a message appears.
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 20.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            let red = |ui: &mut Ui, text: String| {
                ui.add(egui::Label::new(RichText::new(&text).color(RED)).truncate()).on_hover_text(text);
            };
            match &self.finished {
                _ if !self.error.is_empty() => red(ui, self.error.clone()),
                Some(Ok(f)) => {
                    if ui.button("Open folder").clicked() {
                        win::reveal_in_explorer(&f.path);
                    }
                    ui.label(format!("Saved {}", f.path.file_name().unwrap_or_default().to_string_lossy()));
                    ui.add(egui::Label::new(RichText::new(&f.note).color(MUTED)).truncate());
                }
                Some(Err(e)) => red(ui, format!("Export: {e:#}")),
                None => {
                    let hint = "Space play   , . step   I O trim   S split   X delete   Shift+drag mark   click red to restore   wheel zoom   switches: sound on/off";
                    ui.add(egui::Label::new(RichText::new(hint).color(MUTED).small()).truncate());
                }
            }
        });
        let Some(c) = &self.clip else { return };
        let e = &c.doc.edit;
        let plan = builder::plan_discord(e.output_secs(), e.output_size(&c.media), e.output_fps(&c.media), !e.audio(&c.media).is_empty(), &cfg.discord);
        let lossless = e.is_lossless();
        let mut go: Option<(Kind, &str, String)> = None;
        ui.horizontal_wrapped(|ui| {
            let blue = egui::Button::new(RichText::new("Export for Discord (< 20 MB)").color(Color32::WHITE)).fill(ACCENT);
            if ui.add(blue).clicked() {
                go = Some((Kind::Discord(cfg.discord.clone()), "discord", "mp4".into()));
            }
            let est = format!(
                "{:.1} s, {:.0} kbps, {}x{} at {:.0} fps, guaranteed < 20 MB",
                plan.secs, plan.video_kbps, plan.width, plan.height, plan.fps
            );
            ui.label(RichText::new(est).color(MUTED));
            ui.separator();
            let p = &cfg.ffmpeg.export;
            if lossless {
                ui.checkbox(&mut self.smart, "Smart Cut").on_hover_text("Only re-encodes the moments around a cut");
            }
            if lossless && self.smart {
                if ui.button("Export").clicked() {
                    go = Some((Kind::SmartCut { fallback: Box::new(p.clone()) }, "cut", "mp4".into()));
                }
                // With a line switched off the remaining sound is mixed again; the picture stays untouched.
                let sound = e.audio(&c.media);
                let text = if sound.is_empty() || sound == [0] { "Smart Cut \u{2014} Lossless" } else { "Smart Cut \u{2014} Lossless video" };
                ui.label(RichText::new(text).color(ACCENT));
            } else {
                if ui.button("Export").clicked() {
                    go = Some((Kind::Custom(Box::new(p.clone())), "edit", p.container.clone()));
                }
                ui.label(RichText::new(format!("Re-encode with {}", p.encoder)).color(MUTED));
            }
        });
        if let Some((k, tag, ext)) = go {
            self.error.clear();
            self.start_export(k, tag, &ext, tools, &ui.ctx().clone());
        }
        ui.add_space(4.0);
    }
}

fn split(d: &mut Document, t: f64) {
    let inside = d.edit.kept().iter().any(|s| t > s.0 + 0.01 && t < s.1 - 0.01);
    if inside && d.splits.iter().all(|s| (s - t).abs() > 0.01) {
        d.splits.push(t);
        d.splits.sort_by(f64::total_cmp);
    }
}

fn hatch(p: &egui::Painter, r: Rect) {
    p.rect_filled(r, 0.0, Color32::from_rgb(0x3A, 0x18, 0x1A));
    let p = p.with_clip_rect(r);
    let s = Stroke::new(1.0, RED.gamma_multiply(0.7));
    // Start on a fixed grid so the pattern does not crawl while zooming, and never draw off screen.
    let mut x = (r.left().max(p.clip_rect().left()) / 7.0).floor() * 7.0 - r.height();
    let end = r.right().min(p.clip_rect().right());
    while x < end {
        p.line_segment([pos2(x, r.bottom()), pos2(x + r.height(), r.top())], s);
        x += 7.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> Document {
        Document { edit: Edit::new(10.0), splits: vec![] }
    }
    fn media() -> MediaInfo {
        MediaInfo { width: 1920, height: 1080, duration: 10.0, fps: 60.0, ..Default::default() }
    }

    #[test]
    fn split_and_delete_sections() {
        let mut d = doc();
        assert!(!d.delete((0.0, 10.0)), "the last section cannot be deleted");
        for t in [6.0, 3.0, 3.005, 0.0] {
            split(&mut d, t);
        }
        assert_eq!(d.splits, [3.0, 6.0]);
        assert_eq!(d.section_at(4.0), Some((3.0, 6.0)));
        assert!(d.delete((3.0, 6.0)));
        assert_eq!(d.section_at(4.0), None);
        assert_eq!(d.edit.kept(), [(0.0, 3.0), (6.0, 10.0)]);
        // A backwards mark that overlaps merges into one red range.
        assert!(d.delete((7.0, 5.0)));
        assert_eq!(d.edit.deleted, [(3.0, 7.0)]);
    }

    #[test]
    fn undo_and_redo_cover_every_property() {
        let (mut d, mut h) = (doc(), History::default());
        let first = d.clone();
        h.push(&d);
        d.edit.speed = 2.0;
        d.edit.stretch = Some((1440, 1080));
        h.push(&d);
        d.edit.crop = Some(Crop { x: 0, y: 0, w: 100, h: 100 });
        let last = d.clone();
        assert!(h.step(&mut d, true) && h.step(&mut d, true) && !h.step(&mut d, true));
        assert_eq!(d, first);
        assert!(h.step(&mut d, false) && h.step(&mut d, false) && !h.step(&mut d, false));
        assert_eq!(d, last);
        h.step(&mut d, true);
        h.push(&d);
        assert!(!h.step(&mut d, false), "a new edit clears redo");
    }

    #[test]
    fn crop_stays_even_inside_the_frame_and_on_aspect() {
        let m = media();
        let c = centred(9.0 / 16.0, &m);
        assert_eq!((c.w, c.h, c.x), (608, 1080, 656));
        for edges in 0..=10u8 {
            if edges & 3 == 3 || edges & 12 == 12 {
                continue;
            }
            for (dx, dy) in [(-5000.0, -5000.0), (5000.0, 5000.0), (37.0, -23.0)] {
                for a in [None, Some(1.0), Some(16.0 / 9.0)] {
                    let n = drag_crop(edges, Crop { x: 400, y: 200, w: 600, h: 600 }, dx, dy, a, &m);
                    assert!(n.w.is_multiple_of(2) && n.h.is_multiple_of(2) && n.w >= 16 && n.h >= 16, "{n:?}");
                    assert!(n.x + n.w <= 1920 && n.y + n.h <= 1080, "{n:?}");
                    if let (Some(a), true) = (a, edges != 0 && n.w > 64) {
                        assert!((f64::from(n.w) / f64::from(n.h) - a).abs() < 0.06, "{edges} {n:?}");
                    }
                }
            }
        }
    }
}
