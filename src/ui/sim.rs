//! Drives the real views without a window: simulated mouse and keyboard in, painted text out.

use super::{editor::Editor, library::{Action, Library}, settings::Settings};
use crate::{
    config::Config,
    ffmpeg::probe::{self, Tools, run_limited},
    ipc::Request,
    win::{TempPath, hidden_command},
};
use egui::{Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape, Ui, pos2, vec2};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

struct Sim {
    ctx: egui::Context,
    t0: Instant,
    texts: Vec<(String, Rect)>,
}

fn collect(s: &Shape, out: &mut Vec<(String, Rect)>) {
    match s {
        Shape::Text(t) => out.push((t.galley.text().to_string(), t.galley.rect.translate(t.pos.to_vec2()))),
        Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
        _ => {}
    }
}

impl Sim {
    fn new() -> Self {
        let ctx = egui::Context::default();
        super::theme(&ctx);
        Self { ctx, t0: Instant::now(), texts: vec![] }
    }
    fn frame(&mut self, mut events: Vec<Event>, modifiers: Modifiers, ui: &mut dyn FnMut(&mut Ui)) {
        events.insert(0, Event::ModifiersChanged(modifiers));
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1060.0, 660.0))),
            time: Some(self.t0.elapsed().as_secs_f64()),
            events,
            ..Default::default()
        };
        let mut out = self.ctx.run_ui(input, &mut *ui);
        out.textures_delta.clear(); // nothing is drawn here
        self.texts.clear();
        for s in &out.shapes {
            collect(&s.shape, &mut self.texts);
        }
    }
    fn find(&self, text: &str) -> Option<Pos2> {
        self.texts.iter().find(|t| t.0 == text).map(|t| t.1.center())
    }
    fn shows(&self, part: &str) -> bool {
        self.texts.iter().any(|t| t.0.contains(part))
    }
    fn button(p: Pos2, pressed: bool, m: Modifiers) -> Event {
        Event::PointerButton { pos: p, button: PointerButton::Primary, pressed, modifiers: m }
    }
    fn drag(&mut self, a: Pos2, b: Pos2, m: Modifiers, ui: &mut dyn FnMut(&mut Ui)) {
        self.frame(vec![Event::PointerMoved(a)], m, ui);
        self.frame(vec![Self::button(a, true, m)], m, ui);
        if a != b {
            for i in 1..=8 {
                self.frame(vec![Event::PointerMoved(a + (b - a) * (i as f32 / 8.0))], m, ui);
            }
        }
        self.frame(vec![Self::button(b, false, m)], m, ui);
        self.frame(vec![], m, ui);
    }
    fn click_at(&mut self, p: Pos2, ui: &mut dyn FnMut(&mut Ui)) {
        self.drag(p, p, Modifiers::NONE, ui);
    }
    fn click(&mut self, text: &str, ui: &mut dyn FnMut(&mut Ui)) {
        let p = self.find(text).unwrap_or_else(|| panic!("no '{text}' on screen: {:?}", self.texts));
        self.click_at(p, ui);
    }
    fn key(&mut self, key: Key, m: Modifiers, ui: &mut dyn FnMut(&mut Ui)) {
        for pressed in [true, false] {
            self.frame(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: m }], m, ui);
        }
    }
    fn wait(&mut self, secs: u64, what: &str, ui: &mut dyn FnMut(&mut Ui), mut done: impl FnMut(&Self) -> bool) {
        let t = Instant::now();
        loop {
            self.frame(vec![], Modifiers::NONE, ui);
            if done(self) {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}: {:?}", self.texts);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn clip(tools: &Tools, dir: &Path, name: &str, secs: u32) -> PathBuf {
    let f = dir.join(name);
    let mut c = hidden_command(&tools.ffmpeg);
    c.args(["-v", "error", "-f", "lavfi", "-i", &format!("testsrc2=s=640x360:r=30:d={secs}")]);
    c.args(["-f", "lavfi", "-i", &format!("sine=r=48000:d={secs}"), "-c:v", "libx264", "-preset", "ultrafast", "-g", "60"]);
    c.args(["-pix_fmt", "yuv420p", "-c:a", "aac"]).arg(&f);
    assert!(run_limited(c, Duration::from_secs(30)).unwrap().status.success());
    f
}

#[test]
fn ui_sim_editor_session() {
    let Ok(tools) = Tools::discover(Path::new("")) else { return };
    let dir = TempPath::dir("sim-edit").unwrap();
    let file = clip(&tools, &dir.0, "a.mp4", 10);
    let (mut sim, cfg, cell) = (Sim::new(), Config::default(), std::cell::RefCell::new(Editor::new()));
    cell.borrow_mut().set_silent();
    cell.borrow_mut().open(file, Some(tools.clone()), &sim.ctx);
    let ui = &mut |ui: &mut Ui| cell.borrow_mut().show(ui, &cfg, Some(&tools));
    let doc = || cell.borrow().doc().clone();
    sim.wait(10, "the clip to open", ui, |s| s.find("Play").is_some());
    sim.frame(vec![], Modifiers::NONE, ui);

    let track = cell.borrow().track();
    let at = |t: f64| pos2(track.left() + (t / 10.0) as f32 * track.width(), track.center().y);
    let near = |a: f64, b: f64| (a - b).abs() < 0.03;

    // Cut 2..5 s out with two splits and a delete.
    for t in [2.0, 5.0] {
        sim.click_at(at(t), ui);
        sim.key(Key::S, Modifiers::NONE, ui);
    }
    sim.click_at(at(3.0), ui);
    sim.key(Key::X, Modifiers::NONE, ui);
    let d = doc().edit.deleted;
    assert!(d.len() == 1 && near(d[0].0, 2.0) && near(d[0].1, 5.0), "{d:?}");
    assert!(sim.shows("/ 0:07.0") && sim.shows("Smart Cut \u{2014} Lossless"), "{:?}", sim.texts);

    // Playback must jump over the hole.
    sim.click_at(at(1.5), ui);
    sim.key(Key::Space, Modifiers::NONE, ui);
    let mut seen = vec![];
    sim.wait(8, "playback to pass the cut", ui, |_| {
        let t = cell.borrow().playhead();
        seen.push(t);
        t > 5.5
    });
    assert!(seen.iter().all(|t| *t < 2.05 || *t > 4.95), "a deleted frame was shown");
    assert!(seen.iter().any(|t| (1.6..2.0).contains(t)));
    sim.key(Key::Space, Modifiers::NONE, ui);

    // One click restores a red range; undo and redo move through it.
    sim.click_at(at(3.5), ui);
    assert!(doc().edit.deleted.is_empty());
    sim.key(Key::Z, Modifiers::COMMAND, ui);
    assert_eq!(doc().edit.deleted.len(), 1);
    sim.key(Key::Y, Modifiers::COMMAND, ui);
    assert!(doc().edit.deleted.is_empty());
    sim.key(Key::Z, Modifiers::COMMAND, ui);

    // Mark a range with Shift + drag and delete it, then trim by dragging both handles.
    sim.drag(at(6.0), at(7.0), Modifiers::SHIFT, ui);
    sim.key(Key::Delete, Modifiers::NONE, ui);
    assert_eq!(doc().edit.deleted.len(), 2);
    sim.drag(at(0.0), at(1.0), Modifiers::NONE, ui);
    sim.drag(at(10.0), at(9.0), Modifiers::NONE, ui);
    let e = doc().edit;
    assert!(near(e.trim_in, 1.0) && near(e.trim_out, 9.0), "{e:?}");

    // Smart Cut export.
    sim.click("Export", ui);
    sim.wait(30, "Smart Cut", ui, |s| s.shows("Saved a_cut.mp4"));
    let m = probe::media(&tools, &dir.0.join("a_cut.mp4")).unwrap();
    assert!((m.duration - 4.0).abs() < 0.1, "{m:?}");

    // Crop, lock to 1:1, and pull the top-left corner inwards.
    sim.click("Crop", ui);
    sim.click("1:1", ui);
    assert_eq!(doc().edit.crop.map(|c| (c.x, c.y, c.w, c.h)), Some((140, 0, 360, 360)));
    let r = cell.borrow().crop_box().unwrap();
    sim.drag(r.min, r.min + vec2(80.0, 80.0), Modifiers::NONE, ui);
    let c = doc().edit.crop.unwrap();
    assert!(c.w == c.h && c.w < 330 && c.x + c.w == 500 && c.y + c.h == 360, "{c:?}");
    assert!(sim.shows("Re-encode with"), "a crop is not lossless");

    // Discord export, with both passes visible.
    sim.click("Export for Discord (< 20 MB)", ui);
    let (mut one, mut two) = (false, false);
    sim.wait(60, "the Discord export", ui, |s| {
        one |= s.shows("Pass 1");
        two |= s.shows("Pass 2");
        s.shows("Saved a_discord.mp4")
    });
    assert!(one && two, "both passes should be reported");
    let m = probe::media(&tools, &dir.0.join("a_discord.mp4")).unwrap();
    assert!(m.width == m.height && m.size < 20 << 20 && (m.duration - 4.0).abs() < 0.1, "{m:?}");
}

#[test]
fn ui_sim_audio_lines() {
    let Ok(tools) = Tools::discover(Path::new("")) else { return };
    let dir = TempPath::dir("sim-lines").unwrap();
    let file = dir.0.join("a.mp4");
    // Like a recording of ours: the mix, then the microphone (300 Hz) and Discord (1000 Hz) alone.
    let mut c = hidden_command(&tools.ffmpeg);
    c.args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30:d=6"]);
    c.args(["-f", "lavfi", "-i", "sine=300:r=48000:d=6", "-f", "lavfi", "-i", "sine=1000:r=48000:d=6"]);
    c.args(["-filter_complex", "[1:a][2:a]amix=inputs=2:normalize=0[m]", "-map", "0:v", "-map", "[m]", "-map", "1:a", "-map", "2:a"]);
    for (i, n) in ["Everything", "Microphone", "Discord"].iter().enumerate() {
        c.args([format!("-metadata:s:a:{i}"), format!("handler_name={n}")]);
    }
    c.args(["-metadata", "comment=ClearClip fps=30", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-pix_fmt", "yuv420p"]);
    c.args(["-c:a", "aac"]).arg(&file);
    assert!(run_limited(c, Duration::from_secs(30)).unwrap().status.success());

    let (mut sim, cfg, cell) = (Sim::new(), Config::default(), std::cell::RefCell::new(Editor::new()));
    cell.borrow_mut().set_silent();
    cell.borrow_mut().open(file, Some(tools.clone()), &sim.ctx);
    let ui = &mut |ui: &mut Ui| cell.borrow_mut().show(ui, &cfg, Some(&tools));
    sim.wait(10, "the clip to open", ui, |s| s.find("Discord").is_some());
    assert!(sim.find("Microphone").is_some() && sim.find("Everything").is_none(), "the mix is not a line of its own");

    let cut = |sim: &mut Sim, ui: &mut dyn FnMut(&mut Ui), name: &str| {
        sim.click("Export", ui);
        sim.wait(30, "the export", ui, |s| s.shows(&format!("Saved {name}")));
        let f = dir.0.join(name);
        let m = probe::media(&tools, &f).unwrap();
        assert!((m.duration - cell.borrow().doc().edit.output_secs()).abs() < 0.1, "{m:?}");
        let pcm = if m.audio_tracks.is_empty() { vec![] } else { probe::samples(&tools, &f, 0) };
        let strength = |hz| probe::tone(&pcm, (0.5, 2.5), hz);
        (m.audio_tracks.len(), strength(300.0) > 0.05, strength(1000.0) > 0.05)
    };
    sim.key(Key::I, Modifiers::NONE, ui);
    assert_eq!(cut(&mut sim, ui, "a_cut.mp4"), (1, true, true));
    sim.click("Discord", ui);
    assert_eq!(cell.borrow().doc().edit.muted, [2]);
    assert!(sim.shows("Lossless video"), "only the sound is encoded again");
    assert_eq!(cut(&mut sim, ui, "a_cut_2.mp4"), (1, true, false));
    sim.click("Microphone", ui);
    assert_eq!(cut(&mut sim, ui, "a_cut_3.mp4"), (0, false, false));
    sim.key(Key::Z, Modifiers::COMMAND, ui);
    sim.click("Discord", ui);
    sim.click("Microphone", ui);
    assert_eq!(cell.borrow().doc().edit.muted, [1]);
    // A full re-encode obeys the switches too.
    sim.click("Crop", ui);
    sim.click("1:1", ui);
    sim.click("Export", ui);
    sim.wait(30, "the export", ui, |s| s.shows("Saved a_edit.mp4"));
    let f = dir.0.join("a_edit.mp4");
    let pcm = probe::samples(&tools, &f, 0);
    assert!(probe::tone(&pcm, (0.5, 2.5), 300.0) < 0.01 && probe::tone(&pcm, (0.5, 2.5), 1000.0) > 0.05);
}

#[test]
fn ui_sim_library() {
    let Ok(tools) = Tools::discover(Path::new("")) else { return };
    let dir = TempPath::dir("sim-lib").unwrap();
    let a = clip(&tools, &dir.0, "alpha.mp4", 2);
    clip(&tools, &dir.0, "beta.mp4", 3);
    let (mut sim, action) = (Sim::new(), std::cell::RefCell::new(None));
    let mut lib = Library::new(Some(tools.clone()), &sim.ctx);
    lib.refresh(dir.0.clone(), Some(tools), &sim.ctx);
    let ui = &mut |ui: &mut Ui| {
        if let Some(Action::Open(p)) = lib.show(ui, &dir.0) {
            *action.borrow_mut() = Some(p);
        }
    };
    sim.wait(15, "details", ui, |s| s.texts.iter().filter(|t| t.0.starts_with("640x360   30 fps")).count() == 2);
    assert!(sim.find("0:02").is_some() && sim.find("0:03").is_some(), "durations are shown on the thumbnails");

    sim.click("Delete", ui);
    assert!(sim.shows("Delete this clip?"));
    sim.click("Cancel", ui);
    assert!(!sim.shows("Delete this clip?") && a.exists());

    sim.click("Grid", ui);
    sim.click("List", ui);
    sim.click("Search clips", ui);
    sim.frame(vec![Event::Text("ALPH".into())], Modifiers::NONE, ui);
    sim.frame(vec![], Modifiers::NONE, ui);
    assert!(sim.shows("alpha.mp4") && !sim.shows("beta.mp4"));
    sim.click("alpha.mp4", ui);
    assert_eq!(action.borrow().as_deref(), Some(a.as_path()));
}

#[test]
fn ui_sim_settings() {
    let (mut sim, sent) = (Sim::new(), std::cell::RefCell::new(Vec::new()));
    let cell = std::cell::RefCell::new(Settings::new(Config::default()));
    let has = |s: &Sim, t: &str| s.find(t).is_some();
    let ui = &mut |ui: &mut Ui| cell.borrow_mut().show(ui, None, &mut |r| sent.borrow_mut().push(r));
    sim.frame(vec![], Modifiers::NONE, ui);
    sim.frame(vec![], Modifiers::NONE, ui);
    sim.click("Apply", ui);
    assert!(sent.borrow().is_empty(), "nothing to apply yet");
    sim.click("120", ui);
    assert!(sim.shows("Unsaved changes"));
    sim.click("Apply", ui);
    assert!(matches!(&sent.borrow()[..], [Request::ApplyConfig { config }] if config.capture.fps == 120));
    let c = cell.borrow().draft.clone();
    cell.borrow_mut().applied(c);
    cell.borrow_mut().busy = false;

    // Everyday options: the full desktop instead of the game, and a better picture.
    assert!(!has(&sim, "Main screen"), "a screen is only asked for when the desktop is recorded");
    sim.click("Only record my game", ui);
    assert!(has(&sim, "Main screen") && !cell.borrow().draft.capture.game_only);
    sim.click("High", ui);
    assert_eq!(cell.borrow().draft.native.bitrate_kbps, 25_000);

    // The technical part is hidden until asked for, and the switch is remembered without touching the draft.
    assert!(!sim.shows("Advanced:") && !sim.shows("FFmpeg") && !sim.shows("zero-copy"));
    sim.click("Show advanced settings", ui);
    sim.frame(vec![], Modifiers::NONE, ui);
    assert!(matches!(sent.borrow().last(), Some(Request::ApplyConfig { config })
        if config.general.show_advanced && config.native.bitrate_kbps == 12_000));
    assert!(cell.borrow().draft.general.show_advanced && cell.borrow().draft.native.bitrate_kbps == 25_000);

    // Scroll down to the FFmpeg section, whose preview follows the chosen tab.
    sim.frame(vec![Event::PointerMoved(pos2(400.0, 300.0))], Modifiers::NONE, ui);
    for _ in 0..80 {
        if sim.find("Test / Validate settings").is_some_and(|p| p.y < 560.0) {
            break;
        }
        let wheel = Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -60.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: Modifiers::NONE,
        };
        sim.frame(vec![wheel], Modifiers::NONE, ui);
        std::thread::sleep(Duration::from_millis(20));
    }
    for _ in 0..30 {
        sim.frame(vec![], Modifiers::NONE, ui); // let smooth scrolling settle
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(sim.shows("output.mp4"), "{:?}", sim.texts);
    sim.click("Test / Validate settings", ui);
    assert!(matches!(sent.borrow().last(), Some(Request::ValidateFfmpeg { capture: false, .. })));
}
