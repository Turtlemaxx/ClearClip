//! Preview playback with strictly bounded memory.
//!
//! FFmpeg decodes and scales; we keep at most two finished frames and recycle their buffers. Each kept
//! section has its own decoder, and the next one is started early, so playback jumps over deleted
//! sections without a pause. Audio is the master clock when there is any.

use crate::{
    ffmpeg::{
        builder::{Segment, atempo_chain, audio_source},
        probe::{MediaInfo, Tools},
    },
    win::{hidden_command, spawn_tied},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    collections::VecDeque,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

const RING: usize = 2;

pub struct Frame {
    pub rgba: Vec<u8>,
    /// Position in the edited video, in seconds.
    pub at: f64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Largest even size that fits the preview box.
pub fn preview_size(m: &MediaInfo) -> (usize, usize) {
    let k = (1280.0 / f64::from(m.width)).min(720.0 / f64::from(m.height)).min(1.0);
    let even = |v: u32| (((f64::from(v) * k / 2.0).round() as usize) * 2).max(2);
    (even(m.width), even(m.height))
}

#[derive(Default)]
struct VideoRing {
    ready: VecDeque<Frame>,
    free: Vec<Vec<u8>>,
    done: bool,
}
#[derive(Default)]
struct AudioRing {
    samples: VecDeque<f32>,
    done: bool,
    /// Output frames really played, and when that number was last updated.
    played: u64,
    stamp: Option<Instant>,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    started: AtomicBool,
    volume: AtomicU32,
    video: Mutex<VideoRing>,
    video_cv: Condvar,
    audio: Mutex<AudioRing>,
    audio_cv: Condvar,
    children: Mutex<Vec<Child>>,
}

impl Shared {
    /// Start a decoder, unless playback has already been stopped.
    fn spawn(&self, tools: &Tools, args: &[String]) -> Option<ChildStdout> {
        let mut kids = lock(&self.children);
        kids.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        if self.stop.load(Relaxed) {
            return None;
        }
        let mut c = hidden_command(&tools.ffmpeg);
        c.args(["-v", "quiet", "-nostdin"]).args(args);
        let mut c = spawn_tied(c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())).ok()?;
        let out = c.stdout.take();
        kids.push(c);
        out
    }
}

pub struct Player {
    shared: Arc<Shared>,
    _stream: Option<cpal::Stream>,
    rate: f64,
    segments: Vec<Segment>,
    speed: f64,
    total: f64,
    wall: Option<Instant>,
}

/// The part of the edit that lies after `from`.
pub fn remaining(kept: &[Segment], from: f64) -> Vec<Segment> {
    kept.iter().filter(|s| s.1 - from > 0.02).map(|s| (s.0.max(from), s.1)).collect()
}

fn num(v: f64) -> String {
    format!("{v:.6}")
}

impl Player {
    /// `sound` is the audio tracks to play, and the volume.
    pub fn start(
        tools: &Tools,
        file: &Path,
        m: &MediaInfo,
        segments: Vec<Segment>,
        speed: f64,
        (audio, volume): (&[usize], f32),
        ctx: &egui::Context,
    ) -> Option<Self> {
        if segments.is_empty() {
            return None;
        }
        let shared = Arc::new(Shared::default());
        shared.volume.store(volume.to_bits(), Relaxed);
        let (stream, rate) = match (!audio.is_empty()).then(|| open_output(&shared)).flatten() {
            Some((s, r)) => (Some(s), r),
            None => (None, 48_000),
        };
        let has_audio = stream.is_some();

        let (w, h) = preview_size(m);
        let fps = (m.fps * speed.min(1.0)).clamp(5.0, 60.0);
        let big = m.width * m.height > 2560 * 1440;
        let (sh, t, f, segs, ctx) = (shared.clone(), tools.clone(), file.to_path_buf(), segments.clone(), ctx.clone());
        std::thread::spawn(move || {
            let args = |s: &Segment| {
                let mut a: Vec<String> = Vec::new();
                a.extend(if big { ["-hwaccel", "auto"] } else { ["-threads", "4"] }.map(Into::into));
                a.extend(["-ss".into(), num(s.0), "-t".into(), num(s.1 - s.0), "-i".into(), f.display().to_string()]);
                a.extend(["-map".into(), "0:v:0".into(), "-vf".into()]);
                a.push(format!("setpts=PTS/{speed:.6},fps={fps:.6}:start_time=0,scale={w}:{h}:flags=fast_bilinear"));
                a.extend(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"].map(Into::into));
                a
            };
            video_worker(&sh, &t, &segs, speed, fps, w * h * 4, &args, &ctx);
            lock(&sh.video).done = true;
            ctx.request_repaint();
        });
        if has_audio {
            let (sh, t, f, segs) = (shared.clone(), tools.clone(), file.to_path_buf(), segments.clone());
            let tracks = audio.to_vec();
            std::thread::spawn(move || {
                audio_worker(&sh, &t, &f, &tracks, &segs, speed, rate);
                lock(&sh.audio).done = true;
            });
        }
        let total = segments.iter().map(|s| s.1 - s.0).sum::<f64>() / speed;
        Some(Self { shared, _stream: stream, rate: f64::from(rate), segments, speed, total, wall: None })
    }

    pub fn set_volume(&self, v: f32) {
        self.shared.volume.store(v.to_bits(), Relaxed);
    }

    /// Seconds of edited video played so far.
    fn clock(&mut self) -> f64 {
        if !self.shared.started.load(Relaxed) {
            return 0.0;
        }
        let wall = *self.wall.get_or_insert_with(Instant::now);
        if self._stream.is_none() {
            return wall.elapsed().as_secs_f64();
        }
        let a = lock(&self.shared.audio);
        let since = a.stamp.map_or(0.0, |s| s.elapsed().as_secs_f64().min(0.05));
        a.played as f64 / self.rate + since
    }

    /// Where the playhead is in the source file, or `None` once the edit has finished.
    pub fn position(&mut self) -> Option<f64> {
        let mut t = self.clock();
        if t >= self.total {
            return None;
        }
        for s in &self.segments {
            let len = (s.1 - s.0) / self.speed;
            if t < len {
                return Some(s.0 + t * self.speed);
            }
            t -= len;
        }
        None
    }

    /// Hand over the newest frame that is due, and say how long until the next one.
    pub fn poll(&mut self, mut show: impl FnMut(&[u8])) -> Duration {
        let now = self.clock();
        let mut v = lock(&self.shared.video);
        let mut due = None;
        while v.ready.front().is_some_and(|f| f.at <= now + 0.002) {
            if let Some(old) = due.replace(v.ready.pop_front()) {
                v.free.extend(old.map(|f: Frame| f.rgba));
            }
        }
        let wait = v.ready.front().map_or(0.008, |f| (f.at - now).clamp(0.001, 0.1));
        drop(v);
        self.shared.video_cv.notify_all();
        if let Some(f) = due.flatten() {
            show(&f.rgba);
            lock(&self.shared.video).free.push(f.rgba);
        }
        Duration::from_secs_f64(wait)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        for c in lock(&self.shared.children).iter_mut() {
            _ = c.kill();
            _ = c.wait();
        }
        self.shared.video_cv.notify_all();
        self.shared.audio_cv.notify_all();
    }
}

#[allow(clippy::too_many_arguments)]
fn video_worker(
    sh: &Shared,
    tools: &Tools,
    segs: &[Segment],
    speed: f64,
    fps: f64,
    bytes: usize,
    args: &dyn Fn(&Segment) -> Vec<String>,
    ctx: &egui::Context,
) {
    let mut next = segs.first().and_then(|s| sh.spawn(tools, &args(s)));
    let mut base = 0.0;
    for (i, s) in segs.iter().enumerate() {
        let Some(mut out) = next.take() else { return };
        // The next decoder fills its pipe and then waits, so the jump is seamless and costs no memory.
        next = segs.get(i + 1).and_then(|s| sh.spawn(tools, &args(s)));
        let len = (s.1 - s.0) / speed;
        for k in 0.. {
            let mut buf = {
                let mut v = lock(&sh.video);
                while v.ready.len() >= RING && !sh.stop.load(Relaxed) {
                    v = sh.video_cv.wait_timeout(v, Duration::from_millis(200)).map_or_else(|e| e.into_inner().0, |r| r.0);
                }
                v.free.pop().unwrap_or_default()
            };
            if sh.stop.load(Relaxed) {
                return;
            }
            buf.resize(bytes, 0);
            let t = f64::from(k) / fps;
            if t >= len || out.read_exact(&mut buf).is_err() {
                lock(&sh.video).free.push(buf);
                break;
            }
            lock(&sh.video).ready.push_back(Frame { rgba: buf, at: base + t });
            if !sh.started.swap(true, Relaxed) {
                ctx.request_repaint();
            }
        }
        base += len;
    }
}

fn audio_worker(sh: &Shared, tools: &Tools, file: &Path, tracks: &[usize], segs: &[Segment], speed: f64, rate: u32) {
    let args = |s: &Segment| {
        let tempo: String = atempo_chain(speed).iter().map(|t| format!(",atempo={t:.6}")).collect();
        let mut a: Vec<String> = vec!["-ss".into(), num(s.0), "-t".into(), num(s.1 - s.0), "-i".into()];
        a.extend([file.display().to_string(), "-filter_complex".into()]);
        a.push(format!("{}{}[out]", audio_source(0, tracks), if speed == 1.0 { "" } else { &tempo }));
        a.extend(["-map".into(), "[out]".into()]);
        a.extend(["-ac", "2", "-ar", &rate.to_string(), "-f", "f32le", "pipe:1"].map(Into::into));
        a
    };
    let cap = rate as usize * 2 / 4; // 250 ms
    let mut next = segs.first().and_then(|s| sh.spawn(tools, &args(s)));
    for (i, s) in segs.iter().enumerate() {
        let Some(mut out) = next.take() else { return };
        next = segs.get(i + 1).and_then(|s| sh.spawn(tools, &args(s)));
        // Exactly as many samples as the section lasts, so audio can never drift from the video.
        let mut left = ((s.1 - s.0) / speed * f64::from(rate)).round() as usize * 2;
        let mut ended = false;
        let mut raw = [0u8; 4096];
        while left > 0 {
            let want = raw.len().min(left * 4);
            if !ended && out.read_exact(&mut raw[..want]).is_err() {
                ended = true;
            }
            if ended {
                raw.fill(0);
            }
            let mut a = lock(&sh.audio);
            while a.samples.len() > cap && !sh.stop.load(Relaxed) {
                a = sh.audio_cv.wait_timeout(a, Duration::from_millis(200)).map_or_else(|e| e.into_inner().0, |r| r.0);
            }
            if sh.stop.load(Relaxed) {
                return;
            }
            a.samples.extend(raw[..want].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
            left -= want / 4;
        }
    }
}

/// Open the default output. Any failure simply means a silent preview.
fn open_output(shared: &Arc<Shared>) -> Option<(cpal::Stream, u32)> {
    let dev = cpal::default_host().default_output_device()?;
    let cfg = dev.default_output_config().ok()?;
    if cfg.sample_format() != cpal::SampleFormat::F32 {
        return None;
    }
    let (rate, ch) = (cfg.sample_rate(), usize::from(cfg.channels()).max(1));
    let sh = shared.clone();
    let stream = dev
        .build_output_stream(
            cfg.config(),
            move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                out.fill(0.0);
                if !sh.started.load(Relaxed) {
                    return;
                }
                let vol = f32::from_bits(sh.volume.load(Relaxed));
                let mut a = lock(&sh.audio);
                let mut n = 0;
                for f in out.chunks_exact_mut(ch) {
                    if a.samples.len() < 2 && !a.done {
                        break; // underrun: hold the clock instead of skipping
                    }
                    let (l, r) = (a.samples.pop_front().unwrap_or(0.0) * vol, a.samples.pop_front().unwrap_or(0.0) * vol);
                    if ch == 1 {
                        f[0] = (l + r) * 0.5;
                    } else {
                        (f[0], f[1]) = (l, r);
                    }
                    n += 1;
                }
                a.played += n;
                a.stamp = Some(Instant::now());
                drop(a);
                sh.audio_cv.notify_all();
            },
            |e| tracing::warn!("preview audio: {e}"),
            None,
        )
        .ok()?;
    stream.play().ok()?;
    Some((stream, rate))
}

/// Decodes single frames for scrubbing. Only the most recent request matters.
pub struct Still {
    shared: Arc<(Mutex<StillState>, Condvar)>,
}
#[derive(Default)]
struct StillState {
    want: Option<f64>,
    got: Option<Vec<u8>>,
    quit: bool,
}

impl Still {
    pub fn new(tools: Tools, file: PathBuf, m: &MediaInfo, ctx: egui::Context) -> Self {
        let shared = Arc::new((Mutex::new(StillState::default()), Condvar::new()));
        let (sh, (w, h), dur, fps) = (shared.clone(), preview_size(m), m.duration, m.fps);
        std::thread::spawn(move || {
            loop {
                let mut s = lock(&sh.0);
                let t = loop {
                    if s.quit {
                        return;
                    }
                    if let Some(t) = s.want.take() {
                        break t;
                    }
                    s = sh.1.wait(s).unwrap_or_else(|e| e.into_inner());
                };
                drop(s);
                let t = t.clamp(0.0, (dur - 1.0 / fps).max(0.0));
                // Near the end there may be no later frame to land on, so step back until one appears.
                let px = [0.0, 0.1, 1.2].iter().find_map(|back| grab(&tools, &file, (t - back).max(0.0), w, h));
                if let Some(px) = px {
                    lock(&sh.0).got = Some(px);
                    ctx.request_repaint();
                }
            }
        });
        Self { shared }
    }
    pub fn request(&self, t: f64) {
        lock(&self.shared.0).want = Some(t);
        self.shared.1.notify_all();
    }
    pub fn take(&self) -> Option<Vec<u8>> {
        lock(&self.shared.0).got.take()
    }
}
impl Drop for Still {
    fn drop(&mut self) {
        lock(&self.shared.0).quit = true;
        self.shared.1.notify_all();
    }
}

fn grab(tools: &Tools, file: &Path, t: f64, w: usize, h: usize) -> Option<Vec<u8>> {
    let mut c = hidden_command(&tools.ffmpeg);
    c.args(["-v", "quiet", "-nostdin", "-threads", "4", "-ss", &num(t), "-i"]).arg(file);
    c.args(["-map", "0:v:0", "-frames:v", "1", "-vf", &format!("scale={w}:{h}:flags=bilinear")]);
    c.args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"]);
    let o = crate::ffmpeg::probe::run_limited(c, Duration::from_secs(10)).ok()?;
    (o.stdout.len() == w * h * 4).then_some(o.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_skips_deleted_parts() {
        let kept = [(1.0, 3.0), (5.0, 8.0)];
        assert_eq!(remaining(&kept, 0.0), kept);
        assert_eq!(remaining(&kept, 2.0), [(2.0, 3.0), (5.0, 8.0)]);
        assert_eq!(remaining(&kept, 4.0), [(5.0, 8.0)]);
        assert!(remaining(&kept, 7.99).is_empty());
    }

    #[test]
    fn preview_fits_the_box_and_stays_even() {
        let m = |width, height| MediaInfo { width, height, ..Default::default() };
        assert_eq!(preview_size(&m(1920, 1080)), (1280, 720));
        assert_eq!(preview_size(&m(1080, 1920)), (406, 720));
        assert_eq!(preview_size(&m(640, 360)), (640, 360));
    }

    /// Play an edit with a hole in it and check timing, order and the memory bound.
    #[test]
    fn plays_across_a_cut_in_real_time() {
        let Ok(tools) = Tools::discover(Path::new("")) else { return };
        let dir = crate::win::TempPath::dir("play").unwrap();
        let f = dir.0.join("a.mp4");
        let mut c = hidden_command(&tools.ffmpeg);
        c.args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=320x180:r=30:d=6", "-c:v", "libx264", "-preset", "ultrafast"]);
        c.arg(&f);
        assert!(crate::ffmpeg::probe::run_limited(c, Duration::from_secs(30)).unwrap().status.success());
        let m = crate::ffmpeg::probe::media(&tools, &f).unwrap();
        let ctx = egui::Context::default();
        let mut p = Player::start(&tools, &f, &m, vec![(1.0, 2.0), (4.0, 6.0)], 2.0, (&[], 1.0), &ctx).unwrap();
        let (mut frames, mut seen, t0) = (0, Vec::new(), Instant::now());
        while p.wall.is_none() && t0.elapsed() < Duration::from_secs(5) {
            p.clock();
            std::thread::sleep(Duration::from_millis(2));
        }
        let t = Instant::now();
        while let Some(pos) = p.position() {
            seen.push(pos);
            p.poll(|_| frames += 1);
            let v = lock(&p.shared.video);
            assert!(v.ready.len() <= RING && v.ready.len() + v.free.len() <= RING + 2, "the ring must stay bounded");
            drop(v);
            std::thread::sleep(Duration::from_millis(3));
        }
        let took = t.elapsed().as_secs_f64();
        assert!((took - 1.5).abs() < 0.1, "3 s at 2x should play for 1.5 s, not {took:.2}");
        assert!(seen.iter().all(|p| (1.0..=2.0).contains(p) || (4.0..=6.0).contains(p)), "a deleted part was played");
        assert!(frames >= 35, "only {frames} of 45 frames were shown");
    }
}
