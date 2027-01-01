//! Turns a ring-buffer snapshot into an MP4, off the capture threads.

use super::{
    affinity, mkv,
    ring_buffer::{RingBuffer, Snapshot, StreamInfo, StreamKind},
};
use crate::{
    config::Config,
    ffmpeg::{builder, probe::Tools},
    win::{self, TempPath, hidden_command, spawn_tied, now_100ns},
};
use anyhow::{Context, Result, bail};
use std::{
    fs,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Arc, mpsc},
    time::Instant,
};

pub struct Job {
    pub ring: Arc<RingBuffer>,
    pub cfg: Box<Config>,
    pub trigger: i64,
}

pub enum Outcome {
    Saved { path: PathBuf, millis: u64, warning: Option<String> },
    Failed(String),
}

pub fn start(done: impl Fn(Outcome) + Send + 'static) -> Result<mpsc::Sender<Job>> {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::Builder::new().name("saver".into()).stack_size(512 * 1024).spawn(move || {
        affinity::set_thread_qos(affinity::Qos::Eco);
        for job in rx {
            // Audio is mixed with a fixed latency and the encoder holds a frame or two, so give the
            // last moments before the key press time to reach the buffer.
            let wait = (job.trigger + 1_800_000 - now_100ns()).clamp(0, 2_000_000);
            std::thread::sleep(std::time::Duration::from_micros(wait as u64 / 10));
            done(match save(&job) {
                Ok(o) => o,
                Err(e) => Outcome::Failed(format!("{e:#}")),
            });
        }
    })?;
    Ok(tx)
}

fn save(job: &Job) -> Result<Outcome> {
    let t = Instant::now();
    let length = i64::from(job.cfg.capture.buffer_secs) * 10_000_000;
    let mut end = job.trigger;
    if job.cfg.records_game_only() {
        // Once the game has closed, a clip ends with its last picture, not with minutes of a still.
        let last = job.ring.video_end().filter(|e| job.trigger - e < length);
        let Some(last) = last else {
            bail!("No game is running, so there was nothing to save. Turn off \"Only record my game\" to record the whole screen.");
        };
        if job.trigger - last > 20_000_000 {
            end = last;
        }
    }
    let snap = job.ring.snapshot(length, end)?;
    let dir = &job.cfg.general.output_dir;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let base = unique(dir, &format!("Replay_{}", win::local_timestamp()));
    let tools = Tools::discover(&job.cfg.general.ffmpeg_dir);

    let path = base.with_extension("mp4");
    let muxed = tools.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).and_then(|t| mux(t, &snap, &path));
    if let Err(e) = muxed {
        // Never lose a clip: the intermediate stream is itself a playable file.
        let _ = fs::remove_file(&path);
        let raw = base.with_extension("mkv");
        let info = main_stream(&snap).context("the buffer holds no video")?;
        mkv::write(&snap, info, snap.end_100ns, &mut BufWriter::new(fs::File::create(&raw)?))?;
        return Ok(Outcome::Saved {
            path: raw,
            millis: t.elapsed().as_millis() as u64,
            warning: Some(format!("saved as MKV because FFmpeg could not write the MP4: {e:#}")),
        });
    }
    drop(snap);
    let millis = t.elapsed().as_millis() as u64;

    if job.cfg.ffmpeg.post_convert_enabled {
        let p = &job.cfg.ffmpeg.post_convert;
        let out = base.with_file_name(format!(
            "{}.converting.{}",
            base.file_name().unwrap_or_default().to_string_lossy(),
            p.container
        ));
        let converted = (|| -> Result<PathBuf> {
            let tools = tools?;
            let mut c = hidden_command(&tools.ffmpeg);
            c.args(builder::convert_args(p, &path, &out)?);
            run(c, None::<fn(&mut dyn Write) -> std::io::Result<()>>)?;
            let fin = base.with_extension(&p.container);
            fs::rename(&out, &fin)?;
            if fin != path {
                let _ = fs::remove_file(&path);
            }
            Ok(fin)
        })();
        return Ok(match converted {
            Ok(path) => Outcome::Saved { path, millis, warning: None },
            Err(e) => {
                let _ = fs::remove_file(&out);
                Outcome::Saved { path, millis, warning: Some(format!("clip saved, but the convert profile failed: {e:#}")) }
            }
        });
    }
    Ok(Outcome::Saved { path, millis, warning: None })
}

fn unique(dir: &Path, name: &str) -> PathBuf {
    let taken = |p: &Path| ["mp4", "mkv", "mov"].iter().any(|e| p.with_extension(e).exists());
    (1..)
        .map(|i| dir.join(if i == 1 { name.to_string() } else { format!("{name}_{i}") }))
        .find(|p| !taken(p))
        .unwrap_or_else(|| dir.join(name))
}

/// Stream epochs present in the snapshot, in time order.
fn epochs(snap: &Snapshot) -> Vec<(&StreamInfo, i64, i64)> {
    let mut v: Vec<(&StreamInfo, i64, i64)> = Vec::new();
    for p in snap.packets.iter().filter(|p| p.stream_kind == StreamKind::Video) {
        if v.last().is_none_or(|l| l.0.epoch != p.epoch)
            && let Some(i) = snap.video.iter().find(|i| i.epoch == p.epoch)
        {
            if let Some(l) = v.last_mut() {
                l.2 = p.pts_100ns;
            }
            v.push((i, p.pts_100ns, snap.end_100ns));
        }
    }
    v
}

fn main_stream(snap: &Snapshot) -> Option<&StreamInfo> {
    epochs(snap).into_iter().max_by_key(|(_, a, b)| b - a).map(|e| e.0)
}

fn run(mut c: std::process::Command, feed: Option<impl FnOnce(&mut dyn Write) -> std::io::Result<()>>) -> Result<()> {
    c.stdin(if feed.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child: Child = spawn_tied(&mut c).context("cannot start FFmpeg")?;
    affinity::pin_child(&child);
    let mut err = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = &mut err {
            let mut b = Vec::new();
            _ = e.read_to_end(&mut b);
            s = String::from_utf8_lossy(&b).trim().to_string();
        }
        s
    });
    let fed = match (feed, child.stdin.take()) {
        (Some(f), Some(stdin)) => {
            let mut w = BufWriter::with_capacity(1 << 20, stdin);
            f(&mut w).and_then(|()| w.flush())
        }
        _ => Ok(()),
    };
    let status = child.wait()?;
    let err = reader.join().unwrap_or_default();
    if !status.success() {
        bail!("FFmpeg: {}", if err.is_empty() { status.to_string() } else { err });
    }
    fed.context("FFmpeg closed the pipe early")
}

/// Names for the audio tracks. Players and the editor show them; only the full mix plays by default.
fn track_args(snap: &Snapshot) -> Vec<String> {
    let names = snap.audio.iter().flat_map(|a| a.tracks.iter().map(|t| t.1.as_str()));
    let mut v = Vec::new();
    for (i, n) in std::iter::once("Everything").chain(names).enumerate() {
        v.extend([format!("-metadata:s:a:{i}"), format!("handler_name={n}"), format!("-metadata:s:a:{i}"), format!("title={n}")]);
        v.extend([format!("-disposition:a:{i}"), if i == 0 { "default" } else { "0" }.to_string()]);
    }
    if snap.audio.is_some() { v } else { vec![] }
}

/// Remux without touching a single encoded byte.
pub fn mux(tools: &Tools, snap: &Snapshot, out: &Path) -> Result<()> {
    let eps = epochs(snap);
    match eps[..] {
        [] => bail!("the buffer holds no video"),
        [(info, ..)] => {
            let mut c = hidden_command(&tools.ffmpeg);
            c.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "matroska", "-i", "pipe:0", "-map", "0", "-c", "copy"]);
            if info.codec_id.contains("HEVC") {
                c.args(["-tag:v", "hvc1"]);
            }
            // The tag lets the editor recover the nominal rate of a variable-frame-rate clip.
            c.args(["-video_track_timescale", "90000", "-metadata", &format!("comment=ClearClip fps={}", info.fps)]);
            c.args(track_args(snap)).args(["-movflags", "+faststart"]).arg(out);
            run(c, Some(|w: &mut dyn Write| mkv::write(snap, info, snap.end_100ns, &mut &mut *w)))
        }
        _ => join_epochs(tools, snap, &eps, out),
    }
}

/// The resolution or codec changed inside the clip (a game switched display mode). One MP4 track cannot
/// hold both, so this rare case is re-encoded to the size that covers most of the clip.
fn join_epochs(tools: &Tools, snap: &Snapshot, eps: &[(&StreamInfo, i64, i64)], out: &Path) -> Result<()> {
    let main = main_stream(snap).context("no video")?;
    let tmp = TempPath::dir("join")?;
    let mut c = hidden_command(&tools.ffmpeg);
    c.args(["-hide_banner", "-loglevel", "error", "-y"]);
    let (mut graph, mut pads) = (String::new(), String::new());
    let tracks = snap.audio.as_ref().map_or(0, |a| 1 + a.tracks.len());
    for (i, (info, _, until)) in eps.iter().enumerate() {
        let f = tmp.0.join(format!("{i}.mkv"));
        mkv::write(snap, info, *until, &mut BufWriter::new(fs::File::create(&f)?))?;
        c.arg("-i").arg(&f);
        let (w, h, fps) = (main.width, main.height, main.fps);
        graph += &format!(
            "[{i}:v]scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:-1:-1,setsar=1,fps={fps}:start_time=0,format=yuv420p[v{i}];"
        );
        pads += &format!("[v{i}]");
        for t in 0..tracks {
            graph += &format!("[{i}:a:{t}]aresample=async=1:first_pts=0[a{i}_{t}];");
            pads += &format!("[a{i}_{t}]");
        }
    }
    let outs: Vec<String> = (0..tracks).map(|t| format!("[a{t}]")).collect();
    graph += &format!("{pads}concat=n={}:v=1:a={tracks}[v]{}", eps.len(), outs.concat());
    c.args(["-filter_complex", &graph, "-map", "[v]"]);
    for o in &outs {
        c.args(["-map", o]);
    }
    c.args(["-c:a", "aac", "-b:a", "160k"]).args(track_args(snap));
    c.args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-movflags", "+faststart"]);
    c.args(["-metadata", &format!("comment=ClearClip fps={}", main.fps)]).arg(out);
    run(c, None::<fn(&mut dyn Write) -> std::io::Result<()>>)
}
