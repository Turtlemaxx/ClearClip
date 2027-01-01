//! The clip list: scanned, probed and thumbnailed in the background.

use super::{MUTED, PANEL, RED, fmt_time};
use crate::{
    config::{atomic_write, cache_dir},
    ffmpeg::probe::{self, Tools, run_limited},
    win::{self, hidden_command},
};
use egui::{Align, Align2, Color32, ColorImage, FontId, Layout, Rect, RichText, Sense, TextureHandle, Ui, Vec2, pos2, vec2};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const EXTENSIONS: [&str; 4] = ["mp4", "mkv", "mov", "webm"];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Meta {
    duration: f64,
    width: u32,
    height: u32,
    fps: f64,
}

#[derive(Clone, Debug)]
struct Clip {
    path: PathBuf,
    name: String,
    size: u64,
    modified: SystemTime,
    date: String,
    key: u64,
    meta: Option<Meta>,
}

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Newest,
    Oldest,
    Name,
    Largest,
    Longest,
}
impl Sort {
    const ALL: [(Sort, &'static str); 5] = [
        (Sort::Newest, "Newest"),
        (Sort::Oldest, "Oldest"),
        (Sort::Name, "Name"),
        (Sort::Largest, "Largest"),
        (Sort::Longest, "Longest"),
    ];
}

enum Msg {
    Clips(Vec<Clip>),
    Meta(u64, Meta),
    Thumb(u64, Option<ColorImage>),
}

enum Thumb {
    Loading,
    Ready(TextureHandle, u64),
    Missing,
}

/// Newest-first stack of thumbnail jobs, so what is on screen now is decoded first.
type Jobs = Arc<(Mutex<Vec<(u64, PathBuf)>>, std::sync::Condvar)>;

pub struct Library {
    clips: Vec<Clip>,
    search: String,
    sort: Sort,
    grid: bool,
    thumbs: HashMap<u64, Thumb>,
    jobs: Jobs,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    generation: Arc<AtomicU64>,
    frame: u64,
    confirm: Option<PathBuf>,
    pub error: String,
    loaded: bool,
}

pub enum Action {
    Open(PathBuf),
}

fn key_of(path: &Path, size: u64, modified: SystemTime) -> u64 {
    let mut h = DefaultHasher::new();
    (path, size, modified.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())).hash(&mut h);
    h.finish()
}

fn scan(dir: &Path) -> Vec<Clip> {
    let mut v: Vec<Clip> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let ext = path.extension()?.to_str()?.to_ascii_lowercase();
            let name = path.file_name()?.to_string_lossy().into_owned();
            // Skip files that are still being written.
            if !EXTENSIONS.contains(&ext.as_str()) || name.contains(".partial.") || name.contains(".converting.") {
                return None;
            }
            let m = e.metadata().ok().filter(|m| m.is_file() && m.len() > 0)?;
            let modified = m.modified().ok()?;
            let key = key_of(&path, m.len(), modified);
            Some(Clip { path, name, size: m.len(), modified, date: win::format_local(modified), key, meta: None })
        })
        .collect();
    v.sort_by_key(|c| std::cmp::Reverse(c.modified));
    v
}

fn thumb_path(key: u64) -> PathBuf {
    cache_dir().join("thumbs").join(format!("{key:016x}.jpg"))
}

fn load_thumb(tools: &Tools, key: u64, file: &Path) -> Option<ColorImage> {
    let jpg = thumb_path(key);
    if !jpg.exists() {
        fs::create_dir_all(jpg.parent()?).ok()?;
        for at in ["1", "0"] {
            let mut c = hidden_command(&tools.ffmpeg);
            c.args(["-v", "quiet", "-nostdin", "-y", "-threads", "2", "-ss", at, "-i"]).arg(file).args(["-frames:v", "1"]);
            c.args(["-vf", "scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:-1:-1", "-q:v", "5"]).arg(&jpg);
            _ = run_limited(c, Duration::from_secs(15));
            if jpg.exists() {
                break;
            }
        }
    }
    let img = image::load_from_memory_with_format(&fs::read(&jpg).ok()?, image::ImageFormat::Jpeg).ok()?.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], &img))
}

pub fn human_size(b: u64) -> String {
    let mb = b as f64 / 1_048_576.0;
    if mb >= 1024.0 { format!("{:.2} GB", mb / 1024.0) } else { format!("{mb:.1} MB") }
}

impl Library {
    pub fn new(tools: Option<Tools>, ctx: &egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let jobs: Jobs = Arc::default();
        if let Some(tools) = tools {
            for _ in 0..2 {
                let (jobs, tx, ctx, tools) = (jobs.clone(), tx.clone(), ctx.clone(), tools.clone());
                std::thread::spawn(move || {
                    loop {
                        let mut q = jobs.0.lock().unwrap_or_else(|e| e.into_inner());
                        let (key, path) = loop {
                            match q.pop() {
                                Some(j) => break j,
                                None => q = jobs.1.wait(q).unwrap_or_else(|e| e.into_inner()),
                            }
                        };
                        drop(q);
                        if tx.send(Msg::Thumb(key, load_thumb(&tools, key, &path))).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                });
            }
        }
        Self {
            clips: vec![],
            search: String::new(),
            sort: Sort::Newest,
            grid: false,
            thumbs: HashMap::new(),
            jobs,
            tx,
            rx,
            generation: Arc::default(),
            frame: 0,
            confirm: None,
            error: String::new(),
            loaded: false,
        }
    }

    /// Re-read the folder in the background. Probed details are cached on disk between runs.
    pub fn refresh(&mut self, dir: PathBuf, tools: Option<Tools>, ctx: &egui::Context) {
        let id = self.generation.fetch_add(1, Relaxed) + 1;
        let (tx, ctx, generation) = (self.tx.clone(), ctx.clone(), self.generation.clone());
        std::thread::spawn(move || {
            let index = cache_dir().join("index.json");
            let mut known: HashMap<u64, Meta> =
                fs::read(&index).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            let mut clips = scan(&dir);
            for c in &mut clips {
                c.meta = known.get(&c.key).cloned();
            }
            let missing: Vec<_> = clips.iter().filter(|c| c.meta.is_none()).map(|c| (c.key, c.path.clone())).collect();
            let live: Vec<u64> = clips.iter().map(|c| c.key).collect();
            if tx.send(Msg::Clips(clips)).is_err() {
                return;
            }
            ctx.request_repaint();
            let Some(tools) = tools else { return };
            if missing.is_empty() {
                return;
            }
            for (key, path) in missing {
                if generation.load(Relaxed) != id {
                    break; // a newer scan has taken over
                }
                if let Ok(m) = probe::media(&tools, &path) {
                    let meta = Meta { duration: m.duration, width: m.width, height: m.height, fps: m.fps };
                    known.insert(key, meta.clone());
                    _ = tx.send(Msg::Meta(key, meta));
                    ctx.request_repaint();
                }
            }
            known.retain(|k, _| live.contains(k));
            _ = atomic_write(&index, &serde_json::to_vec(&known).unwrap_or_default());
        });
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Clips(c) => {
                    self.clips = c;
                    self.loaded = true;
                }
                Msg::Meta(k, meta) => {
                    if let Some(c) = self.clips.iter_mut().find(|c| c.key == k) {
                        c.meta = Some(meta);
                    }
                }
                Msg::Thumb(k, img) => {
                    let t = match img {
                        Some(i) => Thumb::Ready(ctx.load_texture(format!("t{k}"), i, egui::TextureOptions::LINEAR), self.frame),
                        None => Thumb::Missing,
                    };
                    self.thumbs.insert(k, t);
                }
            }
        }
    }

    fn visible(&self) -> Vec<usize> {
        let q = self.search.to_lowercase();
        let mut v: Vec<usize> = (0..self.clips.len()).filter(|i| self.clips[*i].name.to_lowercase().contains(&q)).collect();
        let c = &self.clips;
        let dur = |i: &usize| c[*i].meta.as_ref().map_or(0.0, |m| m.duration);
        match self.sort {
            Sort::Newest => {}
            Sort::Oldest => v.reverse(),
            Sort::Name => v.sort_by_key(|i| c[*i].name.to_lowercase()),
            Sort::Largest => v.sort_by_key(|i| std::cmp::Reverse(c[*i].size)),
            Sort::Longest => v.sort_by(|a, b| dur(b).total_cmp(&dur(a))),
        }
        v
    }

    fn paint_thumb(&mut self, ui: &Ui, clip: usize, rect: Rect) {
        let c = &self.clips[clip];
        let p = ui.painter();
        p.rect_filled(rect, 2.0, Color32::BLACK);
        match self.thumbs.get_mut(&c.key) {
            Some(Thumb::Ready(t, used)) => {
                *used = self.frame;
                p.image(t.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            }
            Some(Thumb::Loading) => {}
            Some(Thumb::Missing) => {
                p.text(rect.center(), Align2::CENTER_CENTER, "No preview", FontId::proportional(10.0), MUTED);
            }
            None => {
                self.thumbs.insert(c.key, Thumb::Loading);
                self.jobs.0.lock().unwrap_or_else(|e| e.into_inner()).push((c.key, c.path.clone()));
                self.jobs.1.notify_one();
            }
        }
        if let Some(m) = &self.clips[clip].meta {
            let pos = rect.right_bottom() - vec2(3.0, 2.0);
            let g = p.layout_no_wrap(fmt_time(m.duration, false), FontId::proportional(10.0), Color32::WHITE);
            let r = Align2::RIGHT_BOTTOM.anchor_size(pos, g.size()).expand2(vec2(3.0, 1.0));
            p.rect_filled(r, 2.0, Color32::from_black_alpha(190));
            p.galley(r.min + vec2(3.0, 1.0), g, Color32::WHITE);
        }
    }

    /// Free textures that have not been on screen for a while.
    fn evict(&mut self) {
        let now = self.frame;
        self.thumbs.retain(|_, t| !matches!(t, Thumb::Ready(_, used) if now - *used > 30));
    }

    pub fn show(&mut self, ui: &mut Ui, dir: &Path) -> Option<Action> {
        self.frame += 1;
        self.receive(ui.ctx());
        let mut action = None;
        let mut rescan = false;
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search clips").desired_width(220.0));
            let label = Sort::ALL.iter().find(|s| s.0 == self.sort).map_or("", |s| s.1);
            egui::ComboBox::from_id_salt("sort").selected_text(label).width(90.0).show_ui(ui, |ui| {
                for (s, l) in Sort::ALL {
                    ui.selectable_value(&mut self.sort, s, l);
                }
            });
            ui.selectable_value(&mut self.grid, false, "List");
            ui.selectable_value(&mut self.grid, true, "Grid");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Open folder").clicked() {
                    _ = fs::create_dir_all(dir);
                    _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
                }
                rescan = ui.button("Refresh").clicked();
                let total: u64 = self.clips.iter().map(|c| c.size).sum();
                ui.label(RichText::new(format!("{} clips, {}", self.clips.len(), human_size(total))).color(MUTED));
            });
        });
        if !self.error.is_empty() {
            ui.colored_label(RED, &self.error);
        }
        ui.add_space(4.0);
        let list = self.visible();
        if list.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(match (self.loaded, self.clips.is_empty()) {
                        (false, _) => "Loading clips...",
                        (true, true) => "No clips yet. Press your hotkey while the buffer is running to save one.",
                        (true, false) => "No clips match your search.",
                    })
                    .color(MUTED),
                );
            });
        } else if self.grid {
            self.show_grid(ui, &list, &mut action);
        } else {
            self.show_list(ui, &list, &mut action);
        }
        self.evict();
        self.confirm_dialog(ui.ctx(), &mut rescan);
        if rescan {
            self.loaded = false;
        }
        action
    }

    pub fn needs_scan(&mut self) -> bool {
        !std::mem::replace(&mut self.loaded, true)
    }

    fn details(c: &Clip) -> String {
        let m = c.meta.as_ref().map_or(String::new(), |m| format!("{}x{}   {:.0} fps   ", m.width, m.height, m.fps));
        format!("{m}{}   {}", human_size(c.size), c.date)
    }

    fn buttons(&mut self, ui: &mut Ui, i: usize) {
        if ui.small_button(RichText::new("Delete").color(RED)).clicked() {
            self.confirm = Some(self.clips[i].path.clone());
        }
        if ui.small_button("Reveal").clicked() {
            win::reveal_in_explorer(&self.clips[i].path);
        }
    }

    fn show_list(&mut self, ui: &mut Ui, list: &[usize], action: &mut Option<Action>) {
        let h = 52.0;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, h, list.len(), |ui, rows| {
            for &i in &list[rows] {
                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
                let fill = if resp.hovered() { Color32::from_rgb(0x22, 0x22, 0x28) } else { PANEL };
                ui.painter().rect_filled(rect, 3.0, fill);
                self.paint_thumb(ui, i, Rect::from_min_size(rect.min + vec2(4.0, 3.0), vec2(82.0, 46.0)));
                let c = &self.clips[i];
                let x = rect.left() + 96.0;
                let p = ui.painter().with_clip_rect(Rect::from_min_max(rect.min, pos2(rect.right() - 130.0, rect.bottom())));
                p.text(pos2(x, rect.top() + 9.0), Align2::LEFT_TOP, &c.name, FontId::proportional(13.0), super::TEXT);
                p.text(pos2(x, rect.top() + 29.0), Align2::LEFT_TOP, Self::details(c), FontId::proportional(11.5), MUTED);
                let area = Rect::from_min_max(pos2(rect.right() - 130.0, rect.top()), rect.max - vec2(8.0, 0.0));
                let path = c.path.clone();
                ui.scope_builder(egui::UiBuilder::new().max_rect(area).layout(Layout::right_to_left(Align::Center)), |ui| {
                    self.buttons(ui, i);
                });
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    *action = Some(Action::Open(path));
                }
            }
        });
    }

    fn show_grid(&mut self, ui: &mut Ui, list: &[usize], action: &mut Option<Action>) {
        let gap = ui.spacing().item_spacing.x;
        let cols = ((ui.available_width() + gap) / (200.0 + gap)).floor().max(1.0);
        let w = (ui.available_width() - 12.0 - gap * (cols - 1.0)) / cols;
        let (th, cols) = ((w - 8.0) * 9.0 / 16.0, cols as usize);
        let h = th + 62.0;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, h, list.len().div_ceil(cols), |ui, rows| {
            for row in rows {
                ui.horizontal(|ui| {
                    for &i in list.iter().skip(row * cols).take(cols) {
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
                        let fill = if resp.hovered() { Color32::from_rgb(0x22, 0x22, 0x28) } else { PANEL };
                        ui.painter().rect_filled(rect, 3.0, fill);
                        self.paint_thumb(ui, i, Rect::from_min_size(rect.min + vec2(4.0, 4.0), vec2(w - 8.0, th)));
                        let c = &self.clips[i];
                        let p = ui.painter().with_clip_rect(rect.shrink(6.0));
                        let y = rect.top() + th + 9.0;
                        p.text(pos2(rect.left() + 6.0, y), Align2::LEFT_TOP, &c.name, FontId::proportional(12.0), super::TEXT);
                        let info = format!("{}   {}", human_size(c.size), c.date);
                        p.text(pos2(rect.left() + 6.0, y + 16.0), Align2::LEFT_TOP, info, FontId::proportional(10.5), MUTED);
                        let path = c.path.clone();
                        let area = Rect::from_min_max(pos2(rect.left() + 4.0, rect.bottom() - 22.0), rect.max - vec2(4.0, 2.0));
                        ui.scope_builder(egui::UiBuilder::new().max_rect(area).layout(Layout::right_to_left(Align::Center)), |ui| {
                            self.buttons(ui, i);
                        });
                        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            *action = Some(Action::Open(path));
                        }
                    }
                });
            }
        });
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context, rescan: &mut bool) {
        let Some(path) = self.confirm.clone() else { return };
        let r = egui::Modal::new(egui::Id::unique("delete")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.label(RichText::new("Delete this clip?").strong());
            ui.label(RichText::new(path.file_name().unwrap_or_default().to_string_lossy()).color(MUTED));
            ui.label(RichText::new("It is moved to the Recycle Bin.").color(MUTED));
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let del = ui.add(egui::Button::new(RichText::new("Delete").color(Color32::WHITE)).fill(RED)).clicked();
                let cancel = ui.button("Cancel").clicked();
                (del, cancel)
            })
            .inner
        });
        let (del, cancel) = r.inner;
        if del {
            self.error = win::recycle(&path).err().map(|e| format!("{e:#}")).unwrap_or_default();
            *rescan = true;
        }
        if del || cancel || r.should_close() {
            self.confirm = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_lists_finished_clips_newest_first() {
        let d = win::TempPath::dir("lib").unwrap();
        for (i, n) in ["a.mp4", "b.MKV", "c.txt", "d.partial.mp4", "e.webm"].iter().enumerate() {
            let f = fs::File::create(d.0.join(n)).unwrap();
            std::io::Write::write_all(&mut &f, b"x").unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(100 - i as u64)).unwrap();
        }
        fs::File::create(d.0.join("empty.mp4")).unwrap();
        let v: Vec<_> = scan(&d.0).into_iter().map(|c| c.name).collect();
        assert_eq!(v, ["e.webm", "b.MKV", "a.mp4"]);
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(human_size(19 * 1_048_576 + 524_288), "19.5 MB");
        assert_eq!(human_size(3 << 30), "3.00 GB");
    }
}
