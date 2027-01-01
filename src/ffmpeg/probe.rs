//! Finding FFmpeg, asking it about files and encoders, and dry-running settings before they are used.

use super::builder;
use crate::{
    config::{Config, EncodeProfile},
    daemon::{affinity, ffmpeg_capture},
    win::{hidden_command, spawn_tied},
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl Tools {
    /// Look in the configured folder, then next to our own executable, then in `PATH`.
    pub fn discover(custom: &Path) -> Result<Self> {
        let in_dir = |d: &Path| {
            let t = Tools { ffmpeg: d.join("ffmpeg.exe"), ffprobe: d.join("ffprobe.exe") };
            (t.ffmpeg.is_file() && t.ffprobe.is_file()).then_some(t)
        };
        if !custom.as_os_str().is_empty() {
            // Accept the folder, its bin subfolder, or a path to ffmpeg.exe itself.
            let found = [Some(custom.to_path_buf()), Some(custom.join("bin")), custom.parent().map(Path::to_path_buf)];
            if let Some(t) = found.iter().flatten().find_map(|d| in_dir(d)) {
                return Ok(t);
            }
        }
        let exe = std::env::current_exe().ok().and_then(|e| e.parent().and_then(in_dir));
        exe.or_else(|| std::env::split_paths(&std::env::var_os("PATH")?).find_map(|d| in_dir(&d)))
            .context("ffmpeg.exe and ffprobe.exe were not found; put them next to clearclip.exe or set the folder in Settings")
    }
}

/// Run a command to completion with a hard time limit, returning its output.
pub fn run_limited(mut c: Command, limit: Duration) -> Result<Output> {
    let mut child = spawn_tied(c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()))
        .with_context(|| format!("cannot start {}", c.get_program().to_string_lossy()))?;
    affinity::pin_child(&child);
    let drain = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut r) = r {
                _ = r.read_to_end(&mut v);
            }
            v
        })
    };
    let out = drain(child.stdout.take().map(|s| Box::new(s) as _));
    let err = drain(child.stderr.take().map(|s| Box::new(s) as _));
    let end = Instant::now() + limit;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() > end {
            _ = child.kill();
            _ = child.wait();
            bail!("timed out after {} s", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(4));
    };
    Ok(Output { status, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

pub fn stderr_text(o: &Output) -> String {
    let s = String::from_utf8_lossy(&o.stderr);
    let s = s.trim();
    if s.is_empty() { format!("FFmpeg exited with {}", o.status) } else { s.to_string() }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    pub duration: f64,
    pub start_time: f64,
    /// Display size, after any rotation flag.
    pub width: u32,
    pub height: u32,
    pub rotation: i64,
    pub fps: f64,
    pub codec: String,
    pub profile: String,
    pub pix_fmt: String,
    pub time_base: String,
    pub color: [String; 4],
    /// Name of every audio track. Clips of ours start with the full mix, followed by single sources.
    pub audio_tracks: Vec<String>,
    pub mix_first: bool,
    pub audio_codec: String,
    pub audio_rate: u32,
    pub size: u64,
}

impl MediaInfo {
    /// The tracks that are single sources and can be switched on and off.
    pub fn audio_lines(&self) -> std::ops::Range<usize> {
        usize::from(self.mix_first)..self.audio_tracks.len()
    }
}

fn ratio(s: &str) -> f64 {
    let (a, b) = s.split_once('/').unwrap_or((s, "1"));
    let (a, b) = (a.parse().unwrap_or(0.0), b.parse().unwrap_or(0.0));
    if b > 0.0 { a / b } else { 0.0 }
}

/// Nominal frame rate. Variable-rate clips report a misleading average, so our own clips carry a tag.
fn nominal_fps(tag: &str, r_rate: f64, avg: f64) -> f64 {
    if let Some(f) = tag.strip_prefix("ClearClip fps=").and_then(|f| f.trim().parse::<f64>().ok())
        && (1.0..=1000.0).contains(&f)
    {
        return f;
    }
    let sane = |f: &f64| (1.0..=480.0).contains(f);
    [r_rate, avg].into_iter().find(sane).unwrap_or(30.0)
}

pub fn parse_media(v: &Value) -> Result<MediaInfo> {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let n = |v: &Value, k: &str| v[k].as_str().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    let streams = v["streams"].as_array().context("FFprobe found no streams")?;
    let video = streams
        .iter()
        .find(|x| x["codec_type"] == "video" && x["disposition"]["attached_pic"] != 1)
        .context("the file has no video stream")?;
    let all: Vec<&Value> = streams.iter().filter(|x| x["codec_type"] == "audio").collect();
    let audio = all.first();
    let name = |(i, a): (usize, &&Value)| {
        let t = &a["tags"];
        // FFmpeg and most recorders fill in a generic handler name when there is nothing to say.
        let given = [s(t, "title"), s(t, "handler_name")].into_iter().find(|n| !n.is_empty() && !n.contains("Handler"));
        given.unwrap_or_else(|| if all.len() == 1 { "Sound".into() } else { format!("Track {}", i + 1) })
    };
    let f = &v["format"];
    let rotation = video["side_data_list"]
        .as_array()
        .and_then(|l| l.iter().find_map(|d| d["rotation"].as_f64()))
        .unwrap_or(0.0)
        .round() as i64;
    let (mut w, mut h) = (video["width"].as_u64().unwrap_or(0) as u32, video["height"].as_u64().unwrap_or(0) as u32);
    if rotation.rem_euclid(180) == 90 {
        (w, h) = (h, w);
    }
    if w == 0 || h == 0 {
        bail!("the video stream has no dimensions");
    }
    let duration = [n(f, "duration"), n(video, "duration")].into_iter().find(|d| *d > 0.0).unwrap_or(0.0);
    Ok(MediaInfo {
        duration,
        start_time: n(f, "start_time"),
        width: w,
        height: h,
        rotation,
        fps: nominal_fps(&s(&f["tags"], "comment"), ratio(&s(video, "r_frame_rate")), ratio(&s(video, "avg_frame_rate"))),
        codec: s(video, "codec_name"),
        profile: s(video, "profile"),
        pix_fmt: s(video, "pix_fmt"),
        time_base: s(video, "time_base"),
        color: ["color_range", "color_space", "color_transfer", "color_primaries"].map(|k| s(video, k)),
        audio_tracks: all.iter().enumerate().map(name).collect(),
        mix_first: s(&v["format"]["tags"], "comment").starts_with("ClearClip ") && all.len() > 1,
        audio_codec: audio.map(|a| s(a, "codec_name")).unwrap_or_default(),
        audio_rate: audio.map(|a| n(a, "sample_rate") as u32).unwrap_or(0),
        size: n(f, "size") as u64,
    })
}

pub fn media(tools: &Tools, path: &Path) -> Result<MediaInfo> {
    let mut c = hidden_command(&tools.ffprobe);
    c.args(["-v", "error", "-show_format", "-show_streams", "-of", "json"]).arg(path);
    let o = run_limited(c, Duration::from_secs(20))?;
    if !o.status.success() {
        bail!("{}", stderr_text(&o));
    }
    parse_media(&serde_json::from_slice(&o.stdout).context("unreadable FFprobe output")?)
}

/// Keyframe times in seconds, relative to the start of the file.
pub fn keyframes(tools: &Tools, path: &Path, start_time: f64) -> Result<Vec<f64>> {
    let mut c = hidden_command(&tools.ffprobe);
    c.args(["-v", "error", "-select_streams", "v:0", "-skip_frame", "nokey"]);
    c.args(["-show_entries", "frame=pts_time", "-of", "csv=p=0"]).arg(path);
    let o = run_limited(c, Duration::from_secs(60))?;
    if !o.status.success() {
        bail!("{}", stderr_text(&o));
    }
    Ok(parse_keyframes(&String::from_utf8_lossy(&o.stdout), start_time))
}

fn parse_keyframes(csv: &str, start_time: f64) -> Vec<f64> {
    // Frames with side data get extra empty columns.
    let mut v: Vec<f64> =
        csv.lines().filter_map(|l| l.split(',').next()?.trim().parse::<f64>().ok()).map(|t| t - start_time).collect();
    v.sort_by(f64::total_cmp);
    v
}

#[derive(Clone, Debug, PartialEq)]
pub struct EncoderProbe {
    pub name: String,
    pub works: bool,
    pub detail: String,
}

pub const SOFTWARE: [&str; 3] = ["libx264", "libx265", "libsvtav1"];
pub const HARDWARE: [&str; 9] = [
    "h264_nvenc", "hevc_nvenc", "av1_nvenc", "h264_amf", "hevc_amf", "av1_amf", "h264_qsv", "hevc_qsv", "av1_qsv",
];

/// List what this FFmpeg build offers, then really encode a frame with each hardware candidate.
pub fn encoders(tools: &Tools) -> Result<Vec<EncoderProbe>> {
    let mut c = hidden_command(&tools.ffmpeg);
    c.args(["-hide_banner", "-encoders"]);
    let o = run_limited(c, Duration::from_secs(10))?;
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    let listed = |n: &str| text.lines().any(|l| l.split_whitespace().nth(1) == Some(n));
    let probes: Vec<_> = HARDWARE
        .into_iter()
        .filter(|n| listed(n))
        .map(|name| {
            let ff = tools.ffmpeg.clone();
            std::thread::spawn(move || {
                let mut c = hidden_command(&ff);
                c.args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=black:s=640x360:r=30:d=1"]);
                c.args(["-frames:v", "1", "-c:v", name, "-f", "null", "NUL"]);
                let r = run_limited(c, Duration::from_secs(15));
                let (works, detail) = match r {
                    Ok(o) if o.status.success() => (true, String::new()),
                    Ok(o) => (false, stderr_text(&o).lines().next().unwrap_or_default().to_string()),
                    Err(e) => (false, e.to_string()),
                };
                EncoderProbe { name: name.into(), works, detail }
            })
        })
        .collect();
    let mut v: Vec<_> = SOFTWARE
        .into_iter()
        .filter(|n| listed(n))
        .map(|n| EncoderProbe { name: n.into(), works: true, detail: String::new() })
        .collect();
    v.extend(probes.into_iter().filter_map(|p| p.join().ok()));
    Ok(v)
}

/// Encode one second of test picture and tone to `NUL` with exactly these settings.
pub fn validate_profile(tools: &Tools, p: &EncodeProfile) -> Result<String> {
    let mut c = hidden_command(&tools.ffmpeg);
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    // The user's input arguments describe a file, so they are applied to a file-like lavfi input.
    c.args(builder::split_args(&p.extra_input_args)?);
    c.args(["-f", "lavfi", "-i", "testsrc2=s=1280x720:r=60:d=1", "-f", "lavfi", "-i", "sine=r=48000:d=1"]);
    c.args(["-map", "0:v", "-map", "1:a"]);
    c.args(builder::video_args(p, false)?);
    let mut audio = p.clone();
    if audio.audio_codec == "copy" {
        audio.audio_codec = "aac".into(); // the test tone is raw PCM and cannot be copied
    }
    c.args(builder::audio_args(&audio));
    c.args(builder::split_args(&p.extra_output_args)?);
    c.args(["-t", "1", "-f", builder::muxer(&p.container), "NUL"]);
    let t = Instant::now();
    let o = run_limited(c, Duration::from_secs(30)).context("validation run")?;
    if !o.status.success() {
        bail!("{}", stderr_text(&o));
    }
    let warn = String::from_utf8_lossy(&o.stderr).trim().to_string();
    let speed = format!("{} works: 1 s of 720p60 encoded in {:.2} s", p.encoder, t.elapsed().as_secs_f32());
    Ok(if warn.is_empty() { speed } else { format!("{speed}\n{warn}") })
}

/// What the "Test / Validate" button runs.
pub fn validate(cfg: &Config, p: &EncodeProfile, capture: bool) -> Result<String> {
    if capture {
        let t = Instant::now();
        validate_capture(cfg)?;
        return Ok(format!("The capture command works: 1 s captured in {:.2} s", t.elapsed().as_secs_f32()));
    }
    validate_profile(&Tools::discover(&cfg.general.ffmpeg_dir)?, p)
}

/// Dry-run the custom capture command for one second.
pub fn validate_capture(cfg: &Config) -> Result<()> {
    let tools = Tools::discover(&cfg.general.ffmpeg_dir)?;
    let mut c = hidden_command(&tools.ffmpeg);
    c.args(ffmpeg_capture::args(cfg, Some(1))?);
    let o = run_limited(c, Duration::from_secs(20))?;
    if !o.status.success() {
        bail!("{}", stderr_text(&o));
    }
    Ok(())
}

/// An audio track as 48 kHz mono. Test helper.
#[cfg(test)]
pub fn samples(tools: &Tools, file: &Path, track: usize) -> Vec<f64> {
    let mut c = hidden_command(&tools.ffmpeg);
    c.args(["-v", "error", "-i"]).arg(file).args(["-map", &format!("0:a:{track}"), "-af", "aresample=async=1:first_pts=0"]);
    c.args(["-ac", "1", "-ar", "48000", "-f", "f32le", "pipe:1"]);
    let o = run_limited(c, Duration::from_secs(30)).unwrap();
    o.stdout.as_chunks::<4>().0.iter().map(|b| f64::from(f32::from_le_bytes(*b))).collect()
}

/// Strength of a tone between two times, where a full-scale sine is 1. Test helper.
#[cfg(test)]
pub fn tone(pcm: &[f64], (from, to): (f64, f64), hz: f64) -> f64 {
    let at = |t: f64| ((t * 48_000.0) as usize).min(pcm.len());
    let part = &pcm[at(from)..at(to)];
    let (mut re, mut im) = (0.0, 0.0);
    for (i, s) in part.iter().enumerate() {
        let a = i as f64 * hz * std::f64::consts::TAU / 48_000.0;
        (re, im) = (re + s * a.cos(), im + s * a.sin());
    }
    re.hypot(im) * 2.0 / part.len().max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn media_json_is_parsed() {
        let v = json!({
            "streams": [
                {"codec_type": "audio", "codec_name": "aac", "sample_rate": "48000"},
                {"codec_type": "video", "codec_name": "h264", "profile": "High", "width": 1920, "height": 1080,
                 "pix_fmt": "yuv420p", "r_frame_rate": "90000/1", "avg_frame_rate": "412/10", "time_base": "1/90000",
                 "side_data_list": [{"rotation": -90}]}
            ],
            "format": {"duration": "12.5", "start_time": "0.1", "size": "1000", "tags": {"comment": "ClearClip fps=60"}}
        });
        let m = parse_media(&v).unwrap();
        assert_eq!((m.width, m.height, m.fps, m.duration), (1080, 1920, 60.0, 12.5));
        assert_eq!((m.audio_tracks.as_slice(), m.mix_first), (&["Sound".to_string()][..], false));
        assert!(parse_media(&json!({"streams": []})).is_err());
    }

    #[test]
    fn audio_tracks_are_named() {
        let a = |h: &str| json!({"codec_type": "audio", "tags": {"handler_name": h}});
        let v = |comment: &str| json!({
            "streams": [{"codec_type": "video", "width": 2, "height": 2}, a("Everything"), a("Discord"), a("SoundHandler")],
            "format": {"tags": {"comment": comment}}
        });
        let m = parse_media(&v("ClearClip fps=60")).unwrap();
        assert_eq!(m.audio_tracks, ["Everything", "Discord", "Track 3"]);
        assert!(m.mix_first && !parse_media(&v("")).unwrap().mix_first);
    }

    #[test]
    fn fps_falls_back_sensibly() {
        assert_eq!(nominal_fps("", 90_000.0, 41.2), 41.2);
        assert!((nominal_fps("", 60_000.0 / 1001.0, 50.0) - 59.94).abs() < 0.01);
        assert_eq!(nominal_fps("ClearClip fps=120", 60.0, 60.0), 120.0);
        assert_eq!(nominal_fps("", 0.0, 0.0), 30.0);
    }

    #[test]
    fn keyframe_csv_tolerates_side_data_columns() {
        assert_eq!(parse_keyframes("0.000000,\n2.000000\nN/A\n4.000000,,\n", 0.0), [0.0, 2.0, 4.0]);
    }
}
