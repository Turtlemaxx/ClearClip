//! Everything that turns an edit into FFmpeg command lines, and runs them.
//!
//! The planners at the top are pure functions with unit tests; the runners at the bottom execute them.

use super::probe::{self, MediaInfo, Tools, run_limited, stderr_text};
use crate::{
    config::{Discord, EncodeProfile, RateControl},
    win::{TempPath, hidden_command, spawn_tied},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    fmt::Write as _,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::Duration,
};

pub type Segment = (f64, f64);
const MIN_SEGMENT: f64 = 0.02;

// ---------------------------------------------------------------------------------------- the edit

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Edit {
    pub trim_in: f64,
    pub trim_out: f64,
    pub deleted: Vec<Segment>,
    pub crop: Option<Crop>,
    pub stretch: Option<(u32, u32)>,
    pub speed: f64,
    /// Audio tracks that were switched off, by their position in the file.
    #[serde(default)]
    pub muted: Vec<usize>,
}

impl Edit {
    pub fn new(duration: f64) -> Self {
        Self { trim_in: 0.0, trim_out: duration, deleted: vec![], crop: None, stretch: None, speed: 1.0, muted: vec![] }
    }
    /// An untouched edit of a file. Recordings of other programs may have several complete soundtracks,
    /// of which players use the first.
    pub fn of(m: &MediaInfo) -> Self {
        let muted = if m.mix_first { vec![] } else { (1..m.audio_tracks.len()).collect() };
        Self { muted, ..Self::new(m.duration) }
    }
    /// The audio tracks that make up the sound of the result.
    pub fn audio(&self, m: &MediaInfo) -> Vec<usize> {
        let lines = m.audio_lines();
        if m.mix_first && !lines.clone().any(|i| self.muted.contains(&i)) {
            return vec![0]; // everything is on: that is exactly what the mix contains
        }
        lines.filter(|i| !self.muted.contains(i)).collect()
    }
    pub fn kept(&self) -> Vec<Segment> {
        kept_segments(self.trim_in, self.trim_out, &self.deleted)
    }
    /// Length of the finished video.
    pub fn output_secs(&self) -> f64 {
        effective_secs(&self.kept(), self.speed)
    }
    /// True when only cuts are active, so nothing needs re-encoding except around the cuts.
    pub fn is_lossless(&self) -> bool {
        self.crop.is_none() && self.stretch.is_none() && (self.speed - 1.0).abs() < 1e-6
    }
    pub fn output_size(&self, m: &MediaInfo) -> (u32, u32) {
        let (w, h) = self.stretch.or(self.crop.map(|c| (c.w, c.h))).unwrap_or((m.width, m.height));
        ((w & !1).max(2), (h & !1).max(2))
    }
    pub fn output_fps(&self, m: &MediaInfo) -> f64 {
        m.fps * self.speed.min(1.0)
    }
}

/// Trim range minus the deleted ranges, which may overlap, touch, or stick out of the trim range.
pub fn kept_segments(trim_in: f64, trim_out: f64, deleted: &[Segment]) -> Vec<Segment> {
    let mut del: Vec<Segment> = deleted
        .iter()
        .map(|&(a, b)| (a.min(b).max(trim_in), a.max(b).min(trim_out)))
        .filter(|(a, b)| b > a)
        .collect();
    del.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut out, mut at) = (Vec::new(), trim_in);
    for (a, b) in del {
        if a - at >= MIN_SEGMENT {
            out.push((at, a));
        }
        at = at.max(b);
    }
    if trim_out - at >= MIN_SEGMENT {
        out.push((at, trim_out));
    }
    out
}

pub fn effective_secs(segments: &[Segment], speed: f64) -> f64 {
    (segments.iter().map(|(a, b)| b - a).sum::<f64>() / speed).max(0.1)
}

// ------------------------------------------------------------------------------------- filtergraph

/// Split a speed factor into `atempo` stages inside [0.5, 2.0]; above 2 a single stage drops samples.
pub fn atempo_chain(speed: f64) -> Vec<f64> {
    let (mut s, mut v) = (speed.clamp(0.0625, 64.0), Vec::new());
    while s > 2.0 + 1e-9 {
        v.push(2.0);
        s /= 2.0;
    }
    while s < 0.5 - 1e-9 {
        v.push(0.5);
        s /= 0.5;
    }
    if (s - 1.0).abs() > 1e-9 || v.is_empty() {
        v.push(s);
    }
    v
}

#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// Downscale after crop and stretch.
    pub scale: Option<(u32, u32)>,
    pub fps: Option<f64>,
    pub pix_fmt: String,
    pub audio: bool,
}
impl Output {
    pub fn plain(audio: bool) -> Self {
        Self { scale: None, fps: None, pix_fmt: "yuv420p".into(), audio }
    }
}

fn num(v: f64) -> String {
    let s = format!("{v:.6}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Start of an audio chain that merges `tracks` of input `input`, with every gap filled with silence.
pub fn audio_source(input: usize, tracks: &[usize]) -> String {
    let one = |t: &usize| format!("[{input}:a:{t}]aresample=async=1:first_pts=0");
    if let [t] = tracks {
        return one(t);
    }
    let parts: String = tracks.iter().enumerate().map(|(i, t)| format!("{}[m{i}];", one(t))).collect();
    let pads: String = (0..tracks.len()).map(|i| format!("[m{i}]")).collect();
    // Without `normalize=0` every further track would make the others quieter.
    format!("{parts}{pads}amix=inputs={}:duration=longest:normalize=0", tracks.len())
}

/// Cut `[aN]` out of an audio chain for every kept segment.
fn audio_segments(g: &mut String, input: usize, tracks: &[usize], segs: &[Segment]) -> Result<()> {
    let k = segs.len();
    *g += &audio_source(input, tracks);
    if k > 1 {
        write!(g, ",asplit={k}{};", (0..k).map(|i| format!("[t{i}]")).collect::<String>())?;
    }
    for (i, (a, b)) in segs.iter().enumerate() {
        *g += &if k > 1 { format!("[t{i}]") } else { ",".into() };
        write!(g, "atrim=start={a:.6}:end={b:.6},asetpts=PTS-STARTPTS[a{i}];")?;
    }
    Ok(())
}

/// Build the complete `filter_complex`. The results are labelled `[vout]` and, with audio, `[aout]`.
pub fn filter_graph(e: &Edit, m: &MediaInfo, out: &Output) -> Result<String> {
    let segs = e.kept();
    if segs.is_empty() {
        bail!("every part of the clip is deleted");
    }
    let tracks = e.audio(m);
    let audio = out.audio && !tracks.is_empty();
    let k = segs.len();
    let mut g = String::new();
    // Clips have a variable frame rate. Normalising first puts a frame at every cut point; otherwise
    // `setpts=PTS-STARTPTS` would pull a static scene's next frame forward and desync the audio.
    write!(g, "[0:v]fps={}:start_time=0", num(m.fps))?;
    let labels = |p: char| (0..k).map(|i| format!("[{p}{i}]")).collect::<String>();
    if k > 1 {
        write!(g, ",split={k}{};", labels('s'))?;
    }
    for (i, (a, b)) in segs.iter().enumerate() {
        g += &if k > 1 { format!("[s{i}]") } else { ",".into() };
        write!(g, "trim=start={a:.6}:end={b:.6},setpts=PTS-STARTPTS[v{i}];")?;
    }
    if audio {
        audio_segments(&mut g, 0, &tracks, &segs)?;
    }
    for i in 0..k {
        write!(g, "[v{i}]")?;
        if audio {
            write!(g, "[a{i}]")?;
        }
    }
    write!(g, "concat=n={k}:v=1:a={}[vc]{};[vc]", u8::from(audio), if audio { "[ac]" } else { "" })?;

    let changed = (e.speed - 1.0).abs() > 1e-6;
    let mut v: Vec<String> = Vec::new();
    if changed {
        v.push(format!("setpts=PTS/{:.6}", e.speed));
    }
    if let Some(c) = e.crop {
        v.push(format!("crop={}:{}:{}:{}", c.w, c.h, c.x, c.y));
    }
    if let Some((w, h)) = e.stretch {
        v.push(format!("scale={w}:{h}:flags=lanczos,setsar=1"));
    }
    if let Some((w, h)) = out.scale {
        v.push(format!("scale={w}:{h}:flags=lanczos,setsar=1"));
    }
    if let Some(f) = out.fps {
        v.push(format!("fps={}", num(f)));
    } else if e.speed > 1.0 + 1e-6 {
        // 60 fps played 4x faster would otherwise become a 240 fps file.
        v.push(format!("fps={}", num(m.fps)));
    }
    v.push(format!("scale=trunc(iw/2)*2:trunc(ih/2)*2,format={}", out.pix_fmt));
    write!(g, "{}[vout]", v.join(","))?;
    if audio {
        let chain = if changed {
            atempo_chain(e.speed).iter().map(|s| format!("atempo={}", num(*s))).collect::<Vec<_>>().join(",")
        } else {
            "anull".into()
        };
        write!(g, ";[ac]{chain}[aout]")?;
    }
    Ok(g)
}

// --------------------------------------------------------------------------------- encoder settings

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Nvenc,
    Amf,
    Qsv,
    X26x,
    Svt,
    Other,
}

pub fn family(encoder: &str) -> Family {
    match encoder {
        e if e.ends_with("_nvenc") => Family::Nvenc,
        e if e.ends_with("_amf") => Family::Amf,
        e if e.ends_with("_qsv") => Family::Qsv,
        "libx264" | "libx265" => Family::X26x,
        "libsvtav1" => Family::Svt,
        _ => Family::Other,
    }
}

pub fn presets(encoder: &str) -> &'static [&'static str] {
    match family(encoder) {
        Family::Nvenc => &["p1", "p2", "p3", "p4", "p5", "p6", "p7"],
        Family::Amf | Family::Qsv => &["speed", "balanced", "quality"],
        Family::X26x => {
            &["ultrafast", "superfast", "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow"]
        }
        Family::Svt => &["12", "10", "8", "6", "4", "2"],
        Family::Other => &[],
    }
}

pub fn default_preset(encoder: &str) -> &'static str {
    match family(encoder) {
        Family::Nvenc => "p5",
        Family::Amf | Family::Qsv => "balanced",
        Family::X26x => "medium",
        Family::Svt => "8",
        Family::Other => "",
    }
}

pub fn profiles(encoder: &str) -> &'static [&'static str] {
    if encoder.contains("264") {
        &["high", "main", "baseline"]
    } else if encoder.contains("265") || encoder.contains("hevc") {
        &["main", "main10"]
    } else if encoder.contains("av1") {
        &["main"]
    } else {
        &["high", "main", "baseline", "main10"]
    }
}

pub fn muxer(container: &str) -> &'static str {
    match container {
        "mkv" => "matroska",
        "mov" => "mov",
        _ => "mp4",
    }
}

/// Split a command-line fragment, honouring single and double quotes. Backslashes stay literal so
/// Windows paths survive.
pub fn split_args(s: &str) -> Result<Vec<String>> {
    let (mut out, mut cur, mut quote, mut started) = (Vec::new(), String::new(), None, false);
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if std::mem::take(&mut started) {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (_, c) => {
                cur.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        bail!("unclosed quote in the extra FFmpeg arguments: {s}");
    }
    if started {
        out.push(cur);
    }
    Ok(out)
}

/// Video encoder options. `gpu_frames` means the encoder is fed D3D11 surfaces directly.
pub fn video_args(p: &EncodeProfile, gpu_frames: bool) -> Result<Vec<String>> {
    if p.encoder.trim().is_empty() {
        bail!("no video encoder is selected");
    }
    let fam = family(&p.encoder);
    let mut a: Vec<String> = vec!["-c:v".into(), p.encoder.trim().into()];
    if p.encoder == "copy" {
        return Ok(a);
    }
    let mut add = |k: &str, v: String| a.extend([k.to_string(), v]);
    let preset = if p.preset.is_empty() || presets(&p.encoder).contains(&p.preset.as_str()) || fam == Family::Other {
        p.preset.as_str()
    } else {
        // Left over from another encoder family, e.g. `medium` after switching x264 to NVENC.
        default_preset(&p.encoder)
    };
    if !preset.is_empty() {
        match fam {
            Family::Amf => add("-quality", preset.into()),
            Family::Qsv => add(
                "-preset",
                match preset {
                    "speed" => "veryfast",
                    "quality" => "veryslow",
                    _ => "medium",
                }
                .into(),
            ),
            _ => add("-preset", preset.into()),
        }
    }
    let (rate, max, buf) =
        (format!("{}k", p.bitrate_kbps), format!("{}k", p.maxrate_kbps.max(p.bitrate_kbps)), format!("{}k", p.bufsize_kbps));
    let q = p.quality.to_string();
    match (p.rate_control, fam) {
        (RateControl::Quality, Family::Nvenc) => {
            add("-rc", "vbr".into());
            add("-cq", q);
            add("-b:v", "0".into());
        }
        (RateControl::Quality, Family::Amf) => {
            add("-rc", "cqp".into());
            add("-qp_i", q.clone());
            add("-qp_p", q);
        }
        (RateControl::Quality, Family::Qsv) => add("-global_quality", q),
        (RateControl::Quality, Family::X26x | Family::Svt) => add("-crf", q),
        (RateControl::Quality, Family::Other) => add("-q:v", q),
        (RateControl::Vbr, _) => {
            match fam {
                Family::Nvenc => add("-rc", "vbr".into()),
                Family::Amf => add("-rc", "vbr_peak".into()),
                _ => {}
            }
            add("-b:v", rate);
            if fam != Family::Svt {
                add("-maxrate", max);
                if p.bufsize_kbps > 0 {
                    add("-bufsize", buf);
                }
            }
        }
        (RateControl::Cbr, _) => {
            if matches!(fam, Family::Nvenc | Family::Amf) {
                add("-rc", "cbr".into());
            }
            add("-b:v", rate.clone());
            if fam != Family::Svt {
                add("-maxrate", rate.clone());
                if fam == Family::X26x {
                    add("-minrate", rate);
                }
                if p.bufsize_kbps > 0 {
                    add("-bufsize", buf);
                }
            }
        }
    }
    if !p.profile.is_empty() && profiles(&p.encoder).contains(&p.profile.as_str()) && fam != Family::Svt {
        let profile = match (p.profile.as_str(), fam) {
            ("baseline", Family::Amf) => "constrained_baseline",
            (x, _) => x,
        };
        add("-profile:v", profile.into());
    }
    if p.gop > 0 {
        add("-g", p.gop.to_string());
    }
    if !gpu_frames && !p.pix_fmt.is_empty() {
        add("-pix_fmt", p.pix_fmt.clone());
    }
    if p.container != "mkv" && (p.encoder.contains("265") || p.encoder.contains("hevc")) {
        add("-tag:v", "hvc1".into()); // required by Apple players
    }
    Ok(a)
}

pub fn audio_args(p: &EncodeProfile) -> Vec<String> {
    let mut a = vec!["-c:a".to_string(), p.audio_codec.clone()];
    if p.audio_codec != "copy" {
        a.extend(["-b:a".into(), format!("{}k", p.audio_bitrate_kbps)]);
    }
    a
}

fn container_args(p: &EncodeProfile) -> Vec<String> {
    let mut a = vec!["-f".to_string(), muxer(&p.container).into()];
    if p.container != "mkv" {
        a.extend(["-movflags".into(), "+faststart".into()]);
    }
    a
}

/// Re-encode a whole file (the post-capture convert profile).
pub fn convert_args(p: &EncodeProfile, input: &Path, output: &Path) -> Result<Vec<String>> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostdin", "-y"].map(Into::into).to_vec();
    a.extend(split_args(&p.extra_input_args)?);
    a.extend(["-i".into(), input.display().to_string(), "-map".into(), "0:v:0".into(), "-map".into(), "0:a?".into()]);
    a.extend(video_args(p, false)?);
    a.extend(audio_args(p));
    a.extend(split_args(&p.extra_output_args)?);
    a.extend(container_args(p));
    a.push(output.display().to_string());
    Ok(a)
}

/// Full custom re-encode of an edit.
pub fn export_args(p: &EncodeProfile, e: &Edit, m: &MediaInfo, input: &Path, output: &Path) -> Result<Vec<String>> {
    let pix = if p.pix_fmt.is_empty() { "yuv420p" } else { &p.pix_fmt };
    let g = filter_graph(e, m, &Output { pix_fmt: pix.into(), ..Output::plain(true) })?;
    let mut a: Vec<String> = vec!["-y".into()];
    a.extend(split_args(&p.extra_input_args)?);
    a.extend(["-i".into(), input.display().to_string(), "-filter_complex".into(), g, "-map".into(), "[vout]".into()]);
    // Filtered frames cannot be stream-copied, so `copy` falls back to the software default here.
    let mut p = p.clone();
    if p.encoder == "copy" {
        p = EncodeProfile { encoder: "libx264".into(), ..p };
    }
    if p.audio_codec == "copy" {
        p.audio_codec = "aac".into();
    }
    a.extend(video_args(&p, false)?);
    if !e.audio(m).is_empty() {
        a.extend(["-map".into(), "[aout]".into()]);
        a.extend(audio_args(&p));
    }
    a.extend(split_args(&p.extra_output_args)?);
    a.extend(container_args(&p));
    a.push(output.display().to_string());
    Ok(a)
}

/// Render arguments the way a user would type them.
pub fn command_line(args: &[String]) -> String {
    let quote = |a: &String| {
        if a.is_empty() || a.contains(|c: char| c.is_whitespace() || "&|<>^;()[]'".contains(c)) { format!("\"{a}\"") } else { a.clone() }
    };
    std::iter::once("ffmpeg".to_string()).chain(args.iter().map(quote)).collect::<Vec<_>>().join(" ")
}

// --------------------------------------------------------------------------------------- smart cut

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Piece {
    /// Copied bit for bit. `start` is a keyframe.
    Copy { start: f64, end: f64 },
    /// Re-encoded, because it starts between keyframes.
    Encode { start: f64, end: f64 },
}
impl Piece {
    pub fn range(&self) -> Segment {
        match *self {
            Piece::Copy { start, end } | Piece::Encode { start, end } => (start, end),
        }
    }
}

/// For every kept segment: re-encode only up to the first keyframe, then copy the rest.
pub fn plan_smart_cut(segments: &[Segment], keyframes: &[f64], frame: f64) -> Vec<Vec<Piece>> {
    segments
        .iter()
        .map(|&(s, e)| {
            let kf = keyframes.iter().copied().find(|k| *k >= s - frame && *k < e - frame);
            match kf {
                None => vec![Piece::Encode { start: s, end: e }],
                Some(k) if (k - s).abs() <= frame => vec![Piece::Copy { start: k, end: e }],
                Some(k) => vec![Piece::Encode { start: s, end: k }, Piece::Copy { start: k, end: e }],
            }
        })
        .collect()
}

/// Share of the output that stays bit-identical, 0 to 1.
pub fn copied_share(plan: &[Vec<Piece>]) -> f64 {
    let (mut copied, mut total) = (0.0, 0.0);
    for p in plan.iter().flatten() {
        let (a, b) = p.range();
        total += b - a;
        if matches!(p, Piece::Copy { .. }) {
            copied += b - a;
        }
    }
    if total > 0.0 { copied / total } else { 0.0 }
}

/// Encoder settings that make a lead-in splice cleanly into the source stream.
fn matching_encoder(m: &MediaInfo) -> Result<Vec<String>> {
    let (enc, profile) = match (m.codec.as_str(), m.profile.as_str()) {
        ("h264", "High") => ("libx264", "high"),
        ("h264", "Main") => ("libx264", "main"),
        ("h264", "Baseline" | "Constrained Baseline") => ("libx264", "baseline"),
        ("h264", "High 10") => ("libx264", "high10"),
        ("hevc", "Main") => ("libx265", "main"),
        ("hevc", "Main 10") => ("libx265", "main10"),
        (c, p) => bail!("Smart Cut does not support {c} {p}"),
    };
    if m.rotation != 0 {
        bail!("Smart Cut does not support rotated video");
    }
    let mut a: Vec<String> = ["-c:v", enc, "-preset", "veryfast", "-profile:v", profile].map(Into::into).to_vec();
    a.extend(["-pix_fmt".into(), m.pix_fmt.clone(), "-bf".into(), "0".into(), "-g".into(), "9999".into()]);
    if enc == "libx264" {
        // A distinct parameter-set id keeps the two SPS/PPS pairs from overwriting each other.
        a.extend(["-crf", "14", "-x264-params", "sps-id=1:scenecut=0"].map(Into::into));
    } else {
        a.extend(["-crf", "16", "-x265-params", "repeat-headers=1:scenecut=0:log-level=error"].map(Into::into));
    }
    for (k, v) in ["-color_range", "-colorspace", "-color_trc", "-color_primaries"].iter().zip(&m.color) {
        if !v.is_empty() && v != "unknown" {
            a.extend([(*k).to_string(), v.clone()]);
        }
    }
    Ok(a)
}

// ----------------------------------------------------------------------------------- discord (<20 MB)

/// 20 MiB minus a little headroom. The finished file is always checked against this.
pub const DISCORD_LIMIT: u64 = 20 * 1024 * 1024 - 4096;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiscordPlan {
    pub secs: f64,
    pub video_kbps: f64,
    pub audio_kbps: u32,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub downscaled: bool,
    pub fps_capped: bool,
}

pub fn plan_discord(secs: f64, size: (u32, u32), fps: f64, audio: bool, cfg: &Discord) -> DiscordPlan {
    let secs = secs.max(0.1);
    let total = cfg.target_mb * 1024.0 * 1024.0 * 8.0 / 1000.0 / secs;
    let audio_kbps = if audio {
        let a = if total >= 3000.0 {
            128
        } else if total >= 1200.0 {
            96
        } else {
            64
        };
        a.clamp(cfg.min_audio_kbps, cfg.max_audio_kbps)
    } else {
        0
    };
    // 50 Mbit/s is already transparent, and keeps very short clips inside what decoders accept.
    let video_kbps = (total - f64::from(audio_kbps)).clamp(150.0, 50_000.0);
    let (mut w, mut h, mut f) = (size.0.max(2), size.1.max(2), fps.max(1.0));
    let bpp = |w: u32, h: u32, f: f64| video_kbps * 1000.0 / (f64::from(w) * f64::from(h) * f);
    let (mut fps_capped, mut downscaled) = (false, false);
    if cfg.auto_downscale {
        if bpp(w, h, f) < 0.075 && f > 30.0 {
            f = 30.0;
            fps_capped = true;
        }
        for step in [1080, 720, 540, 480] {
            if bpp(w, h, f) >= 0.065 || h <= 480 {
                break;
            }
            if step < h {
                let exact = f64::from(size.0) * f64::from(step) / f64::from(size.1);
                (w, h) = (((exact / 2.0).round() as u32 * 2).max(2), step);
                downscaled = true;
            }
        }
    }
    DiscordPlan { secs, video_kbps, audio_kbps, width: w, height: h, fps: f, downscaled, fps_capped }
}

/// Smallest common H.264 level for the picture. 4.2 is enough up to 1080p60.
pub fn h264_level(w: u32, h: u32, fps: f64) -> &'static str {
    let mbs = f64::from(w.div_ceil(16) * h.div_ceil(16));
    match (mbs, mbs * fps) {
        (m, r) if m <= 8704.0 && r <= 522_240.0 => "4.2",
        (m, r) if m <= 36_864.0 && r <= 983_040.0 => "5.1",
        _ => "5.2",
    }
}

/// Arguments for pass 1 or 2 of the Discord encode.
#[allow(clippy::too_many_arguments)]
pub fn discord_args(
    pass: u8,
    e: &Edit,
    m: &MediaInfo,
    plan: &DiscordPlan,
    preset: &str,
    input: &Path,
    log: &Path,
    output: &Path,
) -> Result<Vec<String>> {
    let out = Output {
        scale: plan.downscaled.then_some((plan.width, plan.height)),
        fps: plan.fps_capped.then_some(plan.fps),
        pix_fmt: "yuv420p".into(),
        audio: pass == 2,
    };
    let v = plan.video_kbps;
    let mut a: Vec<String> = vec!["-y".into(), "-i".into(), input.display().to_string()];
    a.extend(["-filter_complex".into(), filter_graph(e, m, &out)?, "-map".into(), "[vout]".into()]);
    if pass == 2 && !e.audio(m).is_empty() {
        a.extend(["-map", "[aout]", "-c:a", "aac", "-b:a", &format!("{}k", plan.audio_kbps)].map(Into::into));
    }
    let level = h264_level(plan.width, plan.height, plan.fps);
    a.extend(["-c:v", "libx264", "-preset", preset, "-profile:v", "high", "-level", level].map(Into::into));
    a.extend(["-pix_fmt".into(), "yuv420p".into(), "-b:v".into(), format!("{v:.0}k")]);
    a.extend(["-maxrate".into(), format!("{:.0}k", v * 1.5), "-bufsize".into(), format!("{:.0}k", v * 2.0)]);
    a.extend(["-pass".into(), pass.to_string(), "-passlogfile".into(), log.display().to_string()]);
    if pass == 1 {
        a.extend(["-an", "-f", "null", "NUL"].map(Into::into));
    } else {
        a.extend(["-movflags".into(), "+faststart".into(), output.display().to_string()]);
    }
    Ok(a)
}

// ----------------------------------------------------------------------------------------- running

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Progress {
    pub fraction: f32,
    pub stage: String,
}

/// Seconds encoded so far, from one line of `-progress` output.
pub fn parse_progress(line: &str) -> Option<f64> {
    // `out_time_ms` is also in microseconds, for historical reasons; `out_time_us` says what it means.
    line.strip_prefix("out_time_us=")?.trim().parse::<f64>().ok().map(|us| us / 1e6)
}

pub struct Runner<'a> {
    pub tools: &'a Tools,
    pub cancel: &'a AtomicBool,
    pub report: &'a dyn Fn(Progress),
}

impl Runner<'_> {
    /// Run FFmpeg, reporting progress between `from` and `to`.
    fn ffmpeg(&self, args: &[String], secs: f64, stage: &str, from: f32, to: f32) -> Result<()> {
        if self.cancel.load(Relaxed) {
            bail!("cancelled");
        }
        tracing::debug!("{}", command_line(args));
        let mut c = hidden_command(&self.tools.ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-nostats", "-stats_period", "0.2", "-progress", "pipe:1"]);
        c.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn_tied(&mut c).context("cannot start FFmpeg")?;
        let mut err = child.stderr.take().context("no stderr")?;
        let err = std::thread::spawn(move || {
            let mut b = Vec::new();
            _ = err.read_to_end(&mut b);
            String::from_utf8_lossy(&b).trim().to_string()
        });
        (self.report)(Progress { fraction: from, stage: stage.into() });
        for line in BufReader::new(child.stdout.take().context("no stdout")?).lines().map_while(Result::ok) {
            if self.cancel.load(Relaxed) {
                _ = child.kill();
                break;
            }
            if let Some(t) = parse_progress(&line) {
                let f = (t / secs.max(0.01)).clamp(0.0, 1.0) as f32;
                (self.report)(Progress { fraction: from + (to - from) * f, stage: stage.into() });
            }
        }
        let status = child.wait()?;
        let err = err.join().unwrap_or_default();
        if self.cancel.load(Relaxed) {
            bail!("cancelled");
        }
        if !status.success() {
            bail!("{}", if err.is_empty() { format!("FFmpeg exited with {status}") } else { err });
        }
        Ok(())
    }

    fn quick(&self, args: &[String]) -> Result<std::process::Output> {
        if self.cancel.load(Relaxed) {
            bail!("cancelled");
        }
        let mut c = hidden_command(&self.tools.ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]).args(args);
        let o = run_limited(c, Duration::from_secs(300))?;
        if !o.status.success() {
            bail!("{}", stderr_text(&o));
        }
        Ok(o)
    }

    pub fn custom(&self, p: &EncodeProfile, e: &Edit, m: &MediaInfo, input: &Path, out: &Path) -> Result<()> {
        self.ffmpeg(&export_args(p, e, m, input, out)?, e.output_secs(), "Encoding", 0.0, 1.0)
    }

    pub fn smart_cut(&self, e: &Edit, m: &MediaInfo, input: &Path, out: &Path) -> Result<f64> {
        let enc = matching_encoder(m)?;
        let report = |f: f32, s: &str| (self.report)(Progress { fraction: f, stage: s.into() });
        report(0.0, "Finding keyframes");
        let segs = e.kept();
        if segs.is_empty() {
            bail!("every part of the clip is deleted");
        }
        // A single track can be cut without touching it. Leaving lines out means mixing the rest anew.
        let tracks = e.audio(m);
        let copy_audio = tracks == [0];
        let plan = plan_smart_cut(&segs, &probe::keyframes(self.tools, input, m.start_time)?, 1.0 / m.fps);
        let tmp = TempPath::dir("smartcut")?;
        let (mut vlist, mut alist) = (String::from("ffconcat version 1.0\n"), String::from("ffconcat version 1.0\n"));
        let input_s = input.display().to_string();
        let total = plan.iter().flatten().count() as f32 + 1.0;
        let mut joins = Vec::new();
        let (mut done, mut at) = (0.0, 0.0);
        for (i, pieces) in plan.iter().enumerate() {
            for (j, piece) in pieces.iter().enumerate() {
                let (a, b) = piece.range();
                let f = format!("v{i}_{j}.ts");
                let mut args: Vec<String> = Vec::new();
                match piece {
                    Piece::Copy { .. } => {
                        report(done / total, "Copying");
                        // Seek a hair past the keyframe, so rounding can never select the one before it.
                        let eps = 0.002;
                        args.extend(["-ss".into(), format!("{:.6}", a + eps), "-i".into(), input_s.clone()]);
                        args.extend(["-map", "0:v:0", "-c", "copy", "-t"].map(Into::into));
                        // ... and stop a hair early, so the frame that starts exactly at the end stays out.
                        args.push(format!("{:.6}", b - a - eps - 0.001));
                    }
                    Piece::Encode { .. } => {
                        report(done / total, "Re-encoding the cut point");
                        args.extend(["-ss".into(), format!("{a:.6}"), "-i".into(), input_s.clone()]);
                        args.extend(["-map", "0:v:0", "-an", "-vf"].map(Into::into));
                        args.push(format!("fps={}:start_time=0", num(m.fps)));
                        args.extend(enc.iter().cloned());
                        args.extend(["-t".into(), format!("{:.6}", b - a)]);
                    }
                }
                args.extend(["-f", "mpegts", "-muxdelay", "0", "-muxpreload", "0"].map(Into::into));
                args.push(tmp.0.join(&f).display().to_string());
                self.quick(&args)?;
                // Explicit durations stop rounding errors from adding up across cuts.
                writeln!(vlist, "file '{f}'\nduration {:.6}", b - a)?;
                done += 1.0;
                at += b - a;
                joins.push(at);
            }
            if copy_audio {
                let (a, b) = segs[i];
                let f = format!("a{i}.mkv");
                let mut args: Vec<String> = vec!["-ss".into(), format!("{a:.6}"), "-i".into(), input_s.clone()];
                // Without this, stream copy keeps every packet back to the previous video keyframe.
                args.extend(["-map", "0:a:0", "-c", "copy", "-copypriorss", "0"].map(Into::into));
                args.extend(["-t".into(), format!("{:.6}", b - a)]);
                args.push(tmp.0.join(&f).display().to_string());
                self.quick(&args)?;
                // `inpoint 0` keeps the sub-frame offset of the first packet instead of shifting it away.
                writeln!(alist, "file '{f}'\ninpoint 0\nduration {:.6}", b - a)?;
            }
        }
        report(done / total, "Joining");
        let mut args: Vec<String> = Vec::new();
        for (name, text, on) in [("v.txt", &vlist, true), ("a.txt", &alist, copy_audio)] {
            if on {
                let p = tmp.0.join(name);
                std::fs::write(&p, text)?;
                args.extend(["-f", "concat", "-safe", "0", "-i", &p.display().to_string()].map(Into::into));
            }
        }
        if copy_audio {
            args.extend(["-map", "0:v", "-map", "1:a", "-c", "copy"].map(Into::into));
        } else if tracks.is_empty() {
            args.extend(["-map", "0:v", "-c", "copy"].map(Into::into));
        } else {
            let mut g = String::new();
            audio_segments(&mut g, 1, &tracks, &segs)?;
            g += &(0..segs.len()).map(|i| format!("[a{i}]")).collect::<String>();
            write!(g, "concat=n={}:v=0:a=1[aout]", segs.len())?;
            args.extend(["-i".into(), input_s, "-filter_complex".into(), g]);
            args.extend(["-map", "0:v", "-map", "[aout]", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k"].map(Into::into));
        }
        args.extend(["-video_track_timescale", "90000"].map(Into::into));
        if m.codec == "hevc" {
            // The MP4 muxer strips in-band parameter sets from `hvc1`. A re-encoded lead-in has its own
            // set, so such a file must be `hev1` or everything after the splice fails to decode.
            let mixed = plan.iter().flatten().any(|p| matches!(p, Piece::Encode { .. }));
            args.extend(["-tag:v", if mixed { "hev1" } else { "hvc1" }].map(Into::into));
        }
        args.extend(["-metadata".into(), format!("comment=ClearClip fps={}", num(m.fps))]);
        args.extend(["-movflags".into(), "+faststart".into(), out.display().to_string()]);
        self.quick(&args)?;
        joins.pop();
        self.verify(out, at, &joins)?;
        report(1.0, "Done");
        Ok(copied_share(&plan))
    }

    /// Trust nothing: check the length, and decode across every splice.
    fn verify(&self, out: &Path, want: f64, joins: &[f64]) -> Result<()> {
        let got = probe::media(self.tools, out)?.duration;
        if (got - want).abs() > 0.35 {
            bail!("the joined file is {got:.2} s long instead of {want:.2} s");
        }
        for j in joins.iter().take(12) {
            let o = self.quick(
                &["-ss", &format!("{:.3}", (j - 0.25).max(0.0)), "-i", &out.display().to_string(), "-map", "0:v:0", "-t", "0.6",
                    // Keep variable-rate timestamps exact, or the null muxer reports rounding as errors.
                    "-fps_mode", "passthrough", "-enc_time_base:v", "1:90000", "-f", "null", "NUL"]
                    .map(String::from),
            )?;
            let e = String::from_utf8_lossy(&o.stderr);
            if !e.trim().is_empty() {
                bail!("the splice at {j:.2} s does not decode cleanly: {}", e.lines().next().unwrap_or_default());
            }
        }
        Ok(())
    }

    pub fn discord(&self, cfg: &Discord, e: &Edit, m: &MediaInfo, input: &Path, out: &Path) -> Result<DiscordPlan> {
        let mut plan = plan_discord(e.output_secs(), e.output_size(m), e.output_fps(m), !e.audio(m).is_empty(), cfg);
        let tmp = TempPath::dir("discord")?;
        let log = tmp.0.join("pass");
        for attempt in 0..8 {
            let tag = if attempt == 0 { String::new() } else { format!(" (retry {attempt})") };
            for pass in [1u8, 2] {
                let args = discord_args(pass, e, m, &plan, &cfg.preset, input, &log, out)?;
                // Pass 1 uses faster analysis, so it takes roughly a third of the time.
                let (a, b) = if pass == 1 { (0.0, 0.35) } else { (0.35, 1.0) };
                self.ffmpeg(&args, plan.secs, &format!("Pass {pass}/2{tag}"), a, b)?;
            }
            let size = std::fs::metadata(out)?.len();
            if size < DISCORD_LIMIT {
                return Ok(plan);
            }
            tracing::warn!("Discord export is {size} bytes, retrying with a lower bitrate");
            // At least 10 % less, or more if the overshoot says so. May go below the planning floor.
            plan.video_kbps = (plan.video_kbps * 0.90_f64.min(DISCORD_LIMIT as f64 / size as f64 * 0.95)).max(8.0);
        }
        bail!("this clip is too long to fit under 20 MB; trim it or increase the speed")
    }
}

pub enum Kind {
    SmartCut { fallback: Box<EncodeProfile> },
    Custom(Box<EncodeProfile>),
    Discord(Discord),
}

pub struct Finished {
    pub path: PathBuf,
    pub note: String,
}

/// Run an export into a temporary name and move it into place only when it is complete.
pub fn export(r: &Runner, kind: &Kind, e: &Edit, m: &MediaInfo, input: &Path, out: &Path) -> Result<Finished> {
    let ext = out.extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_string();
    let part = TempPath(out.with_extension(format!("partial.{ext}")));
    let mb = |p: &Path| std::fs::metadata(p).map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0);
    let note = match kind {
        Kind::Custom(p) => {
            r.custom(p, e, m, input, &part.0)?;
            format!("Encoded with {}", p.encoder)
        }
        Kind::SmartCut { fallback } => match r.smart_cut(e, m, input, &part.0) {
            Ok(share) => format!("Smart Cut: {:.1}% copied losslessly", share * 100.0),
            Err(_) if r.cancel.load(Relaxed) => bail!("cancelled"),
            Err(why) => {
                tracing::warn!("Smart Cut failed, re-encoding: {why:#}");
                r.custom(fallback, e, m, input, &part.0)?;
                format!("Smart Cut was not possible ({why:#}), so the clip was re-encoded with {}", fallback.encoder)
            }
        },
        Kind::Discord(d) => {
            let p = r.discord(d, e, m, input, &part.0)?;
            format!("{}x{} at {:.0} fps, {:.0} kbps, {:.2} MB", p.width, p.height, p.fps, p.video_kbps, mb(&part.0))
        }
    };
    std::fs::rename(&part.0, out).with_context(|| format!("cannot write {}", out.display()))?;
    Ok(Finished { path: out.to_path_buf(), note })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media() -> MediaInfo {
        MediaInfo {
            duration: 30.0,
            width: 1920,
            height: 1080,
            fps: 60.0,
            codec: "h264".into(),
            profile: "High".into(),
            pix_fmt: "yuv420p".into(),
            audio_tracks: vec!["Sound".into()],
            ..Default::default()
        }
    }

    #[test]
    fn kept_segments_handles_overlap_adjacency_and_bounds() {
        assert_eq!(kept_segments(0.0, 10.0, &[]), [(0.0, 10.0)]);
        // Overlapping, adjacent, reversed, and sticking out of the trim range.
        let d = [(4.0, 5.0), (3.0, 4.5), (5.0, 6.0), (9.5, 99.0), (-5.0, 1.0), (8.0, 7.0)];
        assert_eq!(kept_segments(0.5, 10.0, &d), [(1.0, 3.0), (6.0, 7.0), (8.0, 9.5)]);
        assert!(kept_segments(2.0, 4.0, &[(0.0, 9.0)]).is_empty());
        // Slivers shorter than a frame are not worth a segment.
        assert_eq!(kept_segments(0.0, 5.0, &[(0.005, 2.0)]), [(2.0, 5.0)]);
    }

    #[test]
    fn atempo_stages_stay_in_range_and_multiply_back() {
        assert_eq!(atempo_chain(4.0), [2.0, 2.0]);
        assert_eq!(atempo_chain(0.25), [0.5, 0.5]);
        assert_eq!(atempo_chain(0.5), [0.5]);
        assert_eq!(atempo_chain(1.5), [1.5]);
        assert_eq!(atempo_chain(2.0), [2.0]);
        assert_eq!(atempo_chain(6.0), [2.0, 2.0, 1.5]);
        for i in 1..=320 {
            let s = f64::from(i) * 0.025;
            let c = atempo_chain(s.max(0.25));
            assert!(c.iter().all(|x| (0.5..=2.0).contains(x)), "{s}: {c:?}");
            assert!((c.iter().product::<f64>() - s.max(0.25)).abs() < 1e-9);
        }
    }

    #[test]
    fn smart_cut_plans_around_keyframes() {
        let kf = [0.0, 2.0, 4.0, 6.0, 8.0];
        let fr = 1.0 / 60.0;
        // Starts on a keyframe, exactly and within one frame.
        assert_eq!(plan_smart_cut(&[(2.0, 5.0)], &kf, fr), [[Piece::Copy { start: 2.0, end: 5.0 }]]);
        assert_eq!(plan_smart_cut(&[(2.01, 5.0)], &kf, fr), [[Piece::Copy { start: 2.0, end: 5.0 }]]);
        assert_eq!(plan_smart_cut(&[(1.99, 5.0)], &kf, fr), [[Piece::Copy { start: 2.0, end: 5.0 }]]);
        // Between keyframes: a short lead-in, then a copy.
        let p = plan_smart_cut(&[(2.5, 7.0), (7.2, 7.8)], &kf, fr);
        assert_eq!(p[0], [Piece::Encode { start: 2.5, end: 4.0 }, Piece::Copy { start: 4.0, end: 7.0 }]);
        // No keyframe inside at all.
        assert_eq!(p[1], [Piece::Encode { start: 7.2, end: 7.8 }]);
        assert!((copied_share(&p) - 3.0 / 5.1).abs() < 1e-9);
        // A keyframe on the very last frame is not worth a copy of zero frames.
        assert_eq!(plan_smart_cut(&[(5.0, 6.0)], &kf, fr), [[Piece::Encode { start: 5.0, end: 6.0 }]]);
    }

    #[test]
    fn graph_single_segment_without_edits() {
        let g = filter_graph(&Edit::new(30.0), &media(), &Output::plain(true)).unwrap();
        assert_eq!(
            g,
            "[0:v]fps=60:start_time=0,trim=start=0.000000:end=30.000000,setpts=PTS-STARTPTS[v0];\
             [0:a:0]aresample=async=1:first_pts=0,atrim=start=0.000000:end=30.000000,asetpts=PTS-STARTPTS[a0];\
             [v0][a0]concat=n=1:v=1:a=1[vc][ac];[vc]scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p[vout];\
             [ac]anull[aout]"
        );
    }

    #[test]
    fn graph_applies_filters_in_the_specified_order() {
        let mut e = Edit::new(30.0);
        e.deleted = vec![(10.0, 20.0)];
        e.speed = 4.0;
        e.crop = Some(Crop { x: 240, y: 0, w: 1440, h: 1080 });
        e.stretch = Some((1920, 1080));
        let o = Output { scale: Some((1280, 720)), fps: Some(30.0), ..Output::plain(true) };
        let g = filter_graph(&e, &media(), &o).unwrap();
        let order = [
            "split=2[s0][s1]",
            "concat=n=2:v=1:a=1",
            "setpts=PTS/4.000000",
            "crop=1440:1080:240:0",
            "scale=1920:1080:flags=lanczos,setsar=1",
            "scale=1280:720:flags=lanczos,setsar=1",
            "fps=30,",
            "format=yuv420p[vout]",
            "atempo=2,atempo=2[aout]",
        ];
        let mut at = 0;
        for needle in order {
            at += g[at..].find(needle).unwrap_or_else(|| panic!("{needle} missing or out of order in {g}"));
        }
    }

    #[test]
    fn audio_lines_can_be_left_out() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let m = MediaInfo { audio_tracks: names(&["Everything", "Microphone", "Discord", "Game"]), mix_first: true, ..media() };
        let mut e = Edit::of(&m);
        assert_eq!(e.audio(&m), [0], "all lines on is the untouched mix");
        e.muted = vec![2];
        assert_eq!(e.audio(&m), [1, 3]);
        let g = filter_graph(&e, &m, &Output::plain(true)).unwrap();
        assert!(g.contains(
            "[0:a:1]aresample=async=1:first_pts=0[m0];[0:a:3]aresample=async=1:first_pts=0[m1];\
             [m0][m1]amix=inputs=2:duration=longest:normalize=0,atrim="
        ), "{g}");
        e.muted = vec![1, 2, 3];
        assert!(!filter_graph(&e, &m, &Output::plain(true)).unwrap().contains("[aout]"));
        // A recording of another program: only its first track plays until another one is switched on.
        let other = MediaInfo { mix_first: false, ..m };
        assert_eq!(Edit::of(&other).audio(&other), [0]);
        let old: Edit = serde_json::from_str(r#"{"trim_in":0.0,"trim_out":1.0,"deleted":[],"crop":null,"stretch":null,"speed":1.0}"#).unwrap();
        assert!(old.muted.is_empty());
    }

    #[test]
    fn graph_without_audio_has_no_audio_filters() {
        let m = MediaInfo { audio_tracks: vec![], ..media() };
        let mut e = Edit::new(30.0);
        e.speed = 2.0;
        let g = filter_graph(&e, &m, &Output::plain(true)).unwrap();
        assert!(!g.contains("atrim") && !g.contains("[aout]") && g.contains(":a=0[vc];"));
        assert!(g.contains("setpts=PTS/2.000000,fps=60,"), "fast playback must not inflate the frame rate");
        assert_eq!(filter_graph(&e, &media(), &Output::plain(false)).unwrap(), g);
        e.deleted = vec![(0.0, 30.0)];
        assert!(filter_graph(&e, &m, &Output::plain(true)).is_err());
    }

    #[test]
    fn discord_plan_fits_the_limit_and_keeps_aspect() {
        let d = Discord::default();
        for (w, h) in [(1920, 1080), (1440, 1080), (2560, 1440), (608, 1080), (1080, 1920), (2164, 1080), (1280, 960)] {
            for secs in [3.0, 10.0, 30.0, 60.0, 180.0, 300.0] {
                let p = plan_discord(secs, (w, h), 60.0, true, &d);
                let bytes = (p.video_kbps + f64::from(p.audio_kbps)) * 1000.0 / 8.0 * p.secs;
                assert!(bytes < DISCORD_LIMIT as f64 - 700_000.0, "{w}x{h} {secs}s: {bytes}");
                let (a, b) = (f64::from(w) / f64::from(h), f64::from(p.width) / f64::from(p.height));
                assert!((a - b).abs() / a < 0.005, "{w}x{h} became {}x{}", p.width, p.height);
                assert!(p.width.is_multiple_of(2) && p.height.is_multiple_of(2));
                let bpp = p.video_kbps * 1000.0 / (f64::from(p.width) * f64::from(p.height) * p.fps);
                assert!(bpp >= 0.065 || p.height <= 480, "{w}x{h} {secs}s: bpp {bpp}");
            }
        }
    }

    #[test]
    fn discord_short_clips_stay_sharp_and_long_ones_adapt() {
        let d = Discord::default();
        let p = plan_discord(10.0, (1920, 1080), 60.0, true, &d);
        assert_eq!((p.width, p.height, p.fps, p.audio_kbps), (1920, 1080, 60.0, 128));
        let p = plan_discord(30.0, (1920, 1080), 60.0, true, &d);
        assert_eq!((p.height, p.fps), (1080, 30.0));
        let p = plan_discord(60.0, (1920, 1080), 60.0, true, &d);
        assert_eq!((p.width, p.height, p.fps, p.audio_kbps), (1280, 720, 30.0, 96));
        let p = plan_discord(180.0, (1920, 1080), 60.0, true, &d);
        assert_eq!((p.height, p.fps, p.audio_kbps), (480, 30.0, 64));
        let p = plan_discord(180.0, (1920, 1080), 60.0, false, &Discord { auto_downscale: false, ..d });
        assert_eq!((p.width, p.fps, p.audio_kbps), (1920, 60.0, 0));
    }

    #[test]
    fn discord_passes_match_the_documented_command() {
        let (e, m) = (Edit::new(10.0), media());
        let p = plan_discord(10.0, (1920, 1080), 60.0, true, &Discord::default());
        let (i, l, o) = (Path::new("in.mp4"), Path::new("log"), Path::new("out.mp4"));
        let one = discord_args(1, &e, &m, &p, "slow", i, l, o).unwrap().join(" ");
        let two = discord_args(2, &e, &m, &p, "slow", i, l, o).unwrap().join(" ");
        assert!(one.ends_with("-pass 1 -passlogfile log -an -f null NUL"));
        assert!(!one.contains("[aout]"));
        assert!(two.contains("-map [aout] -c:a aac -b:a 128k"));
        assert!(two.contains("-c:v libx264 -preset slow -profile:v high -level 4.2 -pix_fmt yuv420p -b:v 15978k"));
        assert!(two.ends_with("-pass 2 -passlogfile log -movflags +faststart out.mp4"));
        assert_eq!(h264_level(2164, 1080, 60.0), "5.1");
    }

    #[test]
    fn extra_args_split_like_a_shell() {
        assert_eq!(split_args(r#"-vf "scale=1:2, x" -i C:\a\b 'q r' """#).unwrap(), ["-vf", "scale=1:2, x", "-i", r"C:\a\b", "q r", ""]);
        assert!(split_args("  ").unwrap().is_empty());
        assert!(split_args("\"oops").is_err());
    }

    #[test]
    fn stale_presets_are_replaced_per_encoder_family() {
        let p = |e: &str| EncodeProfile { encoder: e.into(), ..Default::default() };
        let s = |e: &str| video_args(&p(e), false).unwrap().join(" ");
        assert!(s("h264_nvenc").contains("-preset p5 -rc vbr -cq 20 -b:v 0"));
        assert!(s("h264_amf").contains("-quality balanced -rc cqp -qp_i 20 -qp_p 20"));
        assert!(s("h264_qsv").contains("-preset medium -global_quality 20"));
        assert!(s("libx264").contains("-preset medium -crf 20 -profile:v high"));
        assert!(s("libx265").contains("-tag:v hvc1") && !s("libx265").contains("-profile:v high"));
        assert!(video_args(&p(" "), false).is_err());
    }

    #[test]
    fn progress_lines_parse() {
        assert_eq!(parse_progress("out_time_us=2500000"), Some(2.5));
        assert_eq!(parse_progress("out_time_us=N/A"), None);
        assert_eq!(parse_progress("progress=continue"), None);
    }
}

/// Runs the real FFmpeg on generated clips. Skipped when FFmpeg is not installed.
#[cfg(test)]
mod ffmpeg_tests {
    use super::*;
    use crate::ffmpeg::probe::{keyframes, media};

    fn source(dir: &Path, name: &str, secs: u32, codec: &[&str]) -> Option<(Tools, PathBuf, MediaInfo)> {
        let tools = Tools::discover(Path::new("")).ok()?;
        let f = dir.join(name);
        let mut c = hidden_command(&tools.ffmpeg);
        c.args(["-v", "error", "-f", "lavfi", "-i", &format!("testsrc2=s=1280x720:r=60:d={secs}")]);
        c.args(["-f", "lavfi", "-i", &format!("sine=r=48000:d={secs}"), "-pix_fmt", "yuv420p"]);
        c.args(codec).args(["-g", "120", "-bf", "0", "-c:a", "aac"]).arg(&f);
        let o = run_limited(c, Duration::from_secs(60)).unwrap();
        assert!(o.status.success(), "{}", stderr_text(&o));
        let m = media(&tools, &f).unwrap();
        Some((tools, f, m))
    }

    fn hashes(tools: &Tools, f: &Path) -> Vec<String> {
        let mut c = hidden_command(&tools.ffmpeg);
        c.args(["-v", "error", "-i"]).arg(f).args(["-map", "0:v", "-fps_mode", "passthrough", "-f", "framemd5", "-"]);
        let o = run_limited(c, Duration::from_secs(60)).unwrap();
        assert!(o.stderr.is_empty(), "decode errors: {}", stderr_text(&o));
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.rsplit(',').next().unwrap().trim().to_string())
            .collect()
    }

    fn smart_cut_is_lossless(name: &str, codec: &[&str]) {
        let dir = TempPath::dir(name).unwrap();
        let Some((tools, f, m)) = source(&dir.0, "src.mp4", 10, codec) else { return };
        let mut e = Edit::new(m.duration);
        // Starts between keyframes, loses a middle section, resumes between keyframes again.
        (e.trim_in, e.trim_out) = (1.5, 9.0);
        e.deleted = vec![(4.0, 5.25)];
        let out = dir.0.join("out.mp4");
        let no = AtomicBool::new(false);
        let r = Runner { tools: &tools, cancel: &no, report: &|_| {} };
        let t = std::time::Instant::now();
        let share = r.smart_cut(&e, &m, &f, &out).unwrap();
        println!("{name}: {:.1}% copied in {:?}", share * 100.0, t.elapsed());
        let (src, got) = (hashes(&tools, &f), hashes(&tools, &out));
        let want = (e.output_secs() * 60.0).round() as i64;
        assert!((got.len() as i64 - want).abs() <= 3, "{} frames instead of {want}", got.len());
        // Frames 2.0-4.0 s and 6.0-9.0 s must be bit-identical to the source, in order.
        let same = got.iter().filter(|h| src.contains(h)).count();
        assert!(same >= 290, "only {same} of {} frames are bit-identical", got.len());
        let kf = keyframes(&tools, &out, 0.0).unwrap();
        assert!(kf.iter().any(|k| (k - 0.5).abs() < 0.03), "the copied part starts 0.5 s in: {kf:?}");
        let o = media(&tools, &out).unwrap();
        assert!((o.duration - e.output_secs()).abs() < 0.1 && o.audio_tracks.len() == 1, "{o:?}");
    }

    #[test]
    fn smart_cut_h264() {
        smart_cut_is_lossless("sc264", &["-c:v", "libx264", "-preset", "ultrafast", "-profile:v", "high"]);
    }

    #[test]
    fn smart_cut_hevc() {
        smart_cut_is_lossless("sc265", &["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=error"]);
    }

    #[test]
    fn smart_cut_falls_back_when_the_codec_is_unsupported() {
        let dir = TempPath::dir("fallback").unwrap();
        let Some((tools, f, m)) = source(&dir.0, "src.mkv", 2, &["-c:v", "mpeg4"]) else { return };
        let mut e = Edit::new(m.duration);
        e.trim_in = 0.5;
        let no = AtomicBool::new(false);
        let r = Runner { tools: &tools, cancel: &no, report: &|_| {} };
        let p = EncodeProfile { preset: "ultrafast".into(), ..Default::default() };
        let out = dir.0.join("out.mp4");
        let d = export(&r, &Kind::SmartCut { fallback: Box::new(p) }, &e, &m, &f, &out).unwrap();
        assert!(d.note.contains("re-encoded"), "{}", d.note);
        assert!((media(&tools, &out).unwrap().duration - 1.5).abs() < 0.1);
    }

    #[test]
    fn full_edit_exports_with_the_right_shape() {
        let dir = TempPath::dir("edit").unwrap();
        let Some((tools, f, m)) = source(&dir.0, "src.mp4", 6, &["-c:v", "libx264", "-preset", "ultrafast"]) else { return };
        let mut e = Edit::new(m.duration);
        e.deleted = vec![(1.0, 3.0)];
        e.crop = Some(Crop { x: 160, y: 0, w: 960, h: 720 });
        e.stretch = Some((1280, 1024));
        e.speed = 2.0;
        let no = AtomicBool::new(false);
        let last = std::cell::Cell::new(0.0);
        let report = |p: Progress| last.set(p.fraction);
        let r = Runner { tools: &tools, cancel: &no, report: &report };
        let p = EncodeProfile { preset: "ultrafast".into(), ..Default::default() };
        let out = dir.0.join("out.mp4");
        export(&r, &Kind::Custom(Box::new(p)), &e, &m, &f, &out).unwrap();
        let o = media(&tools, &out).unwrap();
        assert_eq!((o.width, o.height, o.fps), (1280, 1024, 60.0));
        assert!((o.duration - 2.0).abs() < 0.1, "{}", o.duration);
        assert!(last.get() > 0.5, "progress was reported");
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 2, "no partial file is left behind");
    }

    #[test]
    fn discord_export_retries_until_it_fits() {
        let dir = TempPath::dir("discord-t").unwrap();
        // Noise is the worst case for rate control.
        let Some((tools, f, m)) =
            source(&dir.0, "src.mp4", 3, &["-vf", "noise=alls=60:allf=t", "-c:v", "libx264", "-preset", "ultrafast"])
        else {
            return;
        };
        let no = AtomicBool::new(false);
        let r = Runner { tools: &tools, cancel: &no, report: &|_| {} };
        let out = dir.0.join("out.mp4");
        let d = export(&r, &Kind::Discord(Discord { preset: "medium".into(), ..Default::default() }), &Edit::new(3.0), &m, &f, &out)
            .unwrap();
        let size = std::fs::metadata(&out).unwrap().len();
        println!("{} -> {size} bytes", d.note);
        assert!(size < DISCORD_LIMIT);
        let o = media(&tools, &out).unwrap();
        assert_eq!((o.codec.as_str(), o.pix_fmt.as_str(), o.audio_codec.as_str()), ("h264", "yuv420p", "aac"));
    }

    #[test]
    fn cancelling_stops_the_export() {
        let dir = TempPath::dir("cancel").unwrap();
        let Some((tools, f, m)) = source(&dir.0, "src.mp4", 2, &["-c:v", "libx264", "-preset", "ultrafast"]) else { return };
        let yes = AtomicBool::new(true);
        let r = Runner { tools: &tools, cancel: &yes, report: &|_| {} };
        let out = dir.0.join("out.mp4");
        assert!(export(&r, &Kind::Custom(Box::default()), &Edit::new(2.0), &m, &f, &out).is_err());
        assert!(!out.exists());
    }
}
