//! Typed configuration, persisted atomically to `%APPDATA%\ClearClip\config.toml`.

use crate::keys::Hotkey;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureBackend {
    Native,
    Ffmpeg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeCodec {
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateControl {
    /// Constant quality: CRF / CQ / CQP, whichever the encoder calls it.
    Quality,
    Vbr,
    Cbr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyBackend {
    RawInput,
    RegisterHotKey,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub output_dir: PathBuf,
    /// Folder that holds ffmpeg.exe and ffprobe.exe. Empty means auto-discover.
    pub ffmpeg_dir: PathBuf,
    pub start_minimized: bool,
    pub launch_with_windows: bool,
    /// Whether the settings page shows the technical options.
    pub show_advanced: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capture {
    /// Record only the window of the game that is running, never the desktop.
    pub game_only: bool,
    /// Programs the user calls games, and programs that were mistaken for one (`name.exe`, lower case).
    pub games: Vec<String>,
    pub not_games: Vec<String>,
    pub replay_enabled: bool,
    pub buffer_secs: u32,
    /// GDI device name such as `\\.\DISPLAY1`. Empty means the primary monitor.
    pub monitor: String,
    pub backend: CaptureBackend,
    pub fps: u32,
    /// 0 x 0 means "native monitor resolution".
    pub width: u32,
    pub height: u32,
    pub cursor: bool,
    pub ecore_pinning: bool,
    pub static_skip: bool,
}

/// Settings for the in-process Media Foundation hardware encoder.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NativeEncoder {
    pub codec: NativeCodec,
    pub rate_control: RateControl,
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    /// 1-100, used when `rate_control` is `quality`.
    pub quality: u32,
    pub gop_secs: f32,
    pub low_latency: bool,
    /// `high`, `main` or `baseline`. HEVC always uses Main.
    pub profile: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub save_clip: Hotkey,
    pub backend: HotkeyBackend,
    pub debounce_ms: u32,
    pub sound: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Audio {
    /// Keep every app and the microphone on a track of its own, next to the finished mix.
    pub separate: bool,
    pub system: bool,
    /// WASAPI endpoint id. Empty follows the Windows default device.
    pub system_device: String,
    pub system_gain_db: f32,
    pub mic: bool,
    pub mic_device: String,
    pub mic_gain_db: f32,
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
}

/// One full set of FFmpeg encode options. Used three times: capture, post-convert and editor export.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EncodeProfile {
    pub encoder: String,
    pub rate_control: RateControl,
    pub quality: u32,
    pub bitrate_kbps: u32,
    pub maxrate_kbps: u32,
    pub bufsize_kbps: u32,
    /// Empty means the encoder's default.
    pub preset: String,
    pub profile: String,
    pub pix_fmt: String,
    pub gop: u32,
    pub container: String,
    pub audio_codec: String,
    pub audio_bitrate_kbps: u32,
    pub extra_input_args: String,
    pub extra_output_args: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Ffmpeg {
    pub capture: EncodeProfile,
    pub post_convert_enabled: bool,
    pub post_convert: EncodeProfile,
    pub export: EncodeProfile,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Discord {
    pub target_mb: f64,
    pub preset: String,
    pub min_audio_kbps: u32,
    pub max_audio_kbps: u32,
    pub auto_downscale: bool,
}

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub capture: Capture,
    pub native: NativeEncoder,
    pub hotkey: HotkeyConfig,
    pub audio: Audio,
    pub ffmpeg: Ffmpeg,
    pub discord: Discord,
}

impl Default for General {
    fn default() -> Self {
        let videos = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        Self {
            output_dir: videos.join("Videos").join("ClearClip"),
            ffmpeg_dir: PathBuf::new(),
            start_minimized: false,
            launch_with_windows: false,
            show_advanced: false,
        }
    }
}
impl Default for Capture {
    fn default() -> Self {
        Self {
            game_only: true,
            games: vec![],
            not_games: vec![],
            replay_enabled: true,
            buffer_secs: 30,
            monitor: String::new(),
            backend: CaptureBackend::Native,
            fps: 60,
            width: 0,
            height: 0,
            cursor: true,
            ecore_pinning: true,
            static_skip: true,
        }
    }
}
impl Default for NativeEncoder {
    fn default() -> Self {
        Self {
            codec: NativeCodec::H264,
            rate_control: RateControl::Vbr,
            bitrate_kbps: 12_000,
            max_bitrate_kbps: 18_000,
            quality: 70,
            gop_secs: 2.0,
            low_latency: true,
            profile: "high".into(),
        }
    }
}
impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            save_clip: Hotkey { ctrl: true, key: 0x77, ..Hotkey::default() },
            backend: HotkeyBackend::RawInput,
            debounce_ms: 500,
            sound: true,
        }
    }
}
impl Default for Audio {
    fn default() -> Self {
        Self {
            separate: true,
            system: true,
            system_device: String::new(),
            system_gain_db: 0.0,
            mic: false,
            mic_device: String::new(),
            mic_gain_db: 0.0,
            bitrate_kbps: 160,
            sample_rate: 48_000,
        }
    }
}
impl Default for EncodeProfile {
    fn default() -> Self {
        Self {
            encoder: "libx264".into(),
            rate_control: RateControl::Quality,
            quality: 20,
            bitrate_kbps: 12_000,
            maxrate_kbps: 18_000,
            bufsize_kbps: 24_000,
            preset: "medium".into(),
            profile: "high".into(),
            pix_fmt: "yuv420p".into(),
            gop: 120,
            container: "mp4".into(),
            audio_codec: "aac".into(),
            audio_bitrate_kbps: 160,
            extra_input_args: String::new(),
            extra_output_args: String::new(),
        }
    }
}
impl Default for Discord {
    fn default() -> Self {
        Self {
            target_mb: 19.2,
            preset: "slow".into(),
            min_audio_kbps: 64,
            max_audio_kbps: 128,
            auto_downscale: true,
        }
    }
}

pub fn app_dir() -> PathBuf {
    // CLEARCLIP_HOME lets tests and portable installs keep their state out of the real profile.
    if let Some(p) = std::env::var_os("CLEARCLIP_HOME") {
        return PathBuf::from(p);
    }
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_else(|| ".".into())).join("ClearClip")
}

pub fn cache_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join("clearclip-test-cache");
    }
    if let Some(p) = std::env::var_os("CLEARCLIP_HOME") {
        return PathBuf::from(p).join("cache");
    }
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into())).join("ClearClip")
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.toml")
}

/// Write to a sibling temp file, flush it to disk, then rename over the target.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut f = fs::File::create(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))
}

impl Config {
    pub fn load() -> Self {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        match toml::from_str::<Config>(&text) {
            Ok(mut c) => {
                c.sanitize();
                c
            }
            Err(e) => {
                tracing::error!("config.toml is invalid, using defaults: {e}");
                // Keep the user's broken file so a typo never costs them their settings.
                let _ = fs::copy(path, path.with_extension("toml.bad"));
                Self::default()
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        atomic_write(path, toml::to_string_pretty(self)?.as_bytes())
    }

    /// Clamp every numeric field into a range the engines can work with.
    pub fn sanitize(&mut self) {
        let c = &mut self.capture;
        c.buffer_secs = c.buffer_secs.clamp(5, 300);
        c.fps = c.fps.clamp(1, 360);
        if c.width == 0 || c.height == 0 {
            (c.width, c.height) = (0, 0);
        } else {
            c.width = c.width.clamp(160, 7680) & !1;
            c.height = c.height.clamp(120, 4320) & !1;
        }
        let n = &mut self.native;
        n.bitrate_kbps = n.bitrate_kbps.clamp(500, 200_000);
        n.max_bitrate_kbps = n.max_bitrate_kbps.clamp(n.bitrate_kbps, 300_000);
        n.quality = n.quality.clamp(1, 100);
        n.gop_secs = if n.gop_secs.is_finite() { n.gop_secs.clamp(0.25, 10.0) } else { 2.0 };
        self.hotkey.debounce_ms = self.hotkey.debounce_ms.min(10_000);
        let a = &mut self.audio;
        a.sample_rate = if a.sample_rate == 44_100 { 44_100 } else { 48_000 };
        a.bitrate_kbps = a.bitrate_kbps.clamp(32, 512);
        for g in [&mut a.system_gain_db, &mut a.mic_gain_db] {
            *g = if g.is_finite() { g.clamp(-60.0, 30.0) } else { 0.0 };
        }
        for p in [&mut self.ffmpeg.capture, &mut self.ffmpeg.post_convert, &mut self.ffmpeg.export] {
            p.quality = p.quality.min(63);
            p.bitrate_kbps = p.bitrate_kbps.clamp(50, 500_000);
            p.audio_bitrate_kbps = p.audio_bitrate_kbps.clamp(16, 512);
            if !matches!(p.container.as_str(), "mp4" | "mkv" | "mov") {
                p.container = "mp4".into();
            }
        }
        let d = &mut self.discord;
        d.target_mb = if d.target_mb.is_finite() { d.target_mb.clamp(1.0, 19.8) } else { 19.2 };
        d.min_audio_kbps = d.min_audio_kbps.clamp(32, 320);
        d.max_audio_kbps = d.max_audio_kbps.clamp(d.min_audio_kbps, 320);
        if !matches!(d.preset.as_str(), "slow" | "medium") {
            d.preset = "slow".into();
        }
    }

    /// True when switching from `self` to `other` needs the capture engine rebuilt.
    pub fn capture_differs(&self, other: &Config) -> bool {
        self.capture != other.capture
            || self.native != other.native
            || self.audio != other.audio
            || (other.capture.backend == CaptureBackend::Ffmpeg
                && (self.ffmpeg.capture != other.ffmpeg.capture || self.general.ffmpeg_dir != other.general.ffmpeg_dir))
    }

    /// The custom FFmpeg backend can only record whole monitors.
    pub fn records_game_only(&self) -> bool {
        self.capture.game_only && self.capture.backend == CaptureBackend::Native
    }

    /// Nominal capture bitrate, used to size the replay arena.
    pub fn capture_bytes_per_sec(&self) -> u64 {
        let video = match (self.capture.backend, self.native.rate_control) {
            (CaptureBackend::Native, _) => self.native.bitrate_kbps,
            (CaptureBackend::Ffmpeg, _) => self.ffmpeg.capture.bitrate_kbps,
        };
        // Silent tracks cost nothing, so this allows for the mix and four sources talking at once.
        let tracks = if self.audio.separate { 5 } else { 1 };
        let audio = if self.audio.system || self.audio.mic { self.audio.bitrate_kbps * tracks } else { 0 };
        u64::from(video + audio) * 1000 / 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_round_trip_and_partial_files() {
        let mut c = Config::default();
        c.capture.buffer_secs = 45;
        c.ffmpeg.export.extra_output_args = "-tune film -metadata title=\"a b\"".into();
        let s = toml::to_string_pretty(&c).unwrap();
        assert_eq!(toml::from_str::<Config>(&s).unwrap(), c);
        let p: Config = toml::from_str("[capture]\nfps = 120\n").unwrap();
        assert_eq!(p.capture.fps, 120);
        assert_eq!(p.capture.buffer_secs, 30);
    }

    #[test]
    fn sanitize_clamps() {
        let mut c = Config::default();
        c.capture.buffer_secs = 9999;
        c.capture.fps = 0;
        c.capture.width = 1281;
        c.capture.height = 721;
        c.discord.target_mb = f64::NAN;
        c.native.gop_secs = f32::INFINITY;
        c.sanitize();
        assert_eq!((c.capture.buffer_secs, c.capture.fps), (300, 1));
        assert_eq!((c.capture.width, c.capture.height), (1280, 720));
        assert_eq!(c.discord.target_mb, 19.2);
        assert_eq!(c.native.gop_secs, 2.0);
    }

    #[test]
    fn atomic_save_load_and_corrupt_backup() {
        let dir = std::env::temp_dir().join(format!("clearclip-cfg-{}", std::process::id()));
        let p = dir.join("config.toml");
        let mut c = Config::default();
        c.capture.fps = 120;
        c.save_to(&p).unwrap();
        c.save_to(&p).unwrap();
        assert_eq!(Config::load_from(&p), c);
        fs::write(&p, "not [ valid").unwrap();
        assert_eq!(Config::load_from(&p), Config::default());
        assert!(p.with_extension("toml.bad").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
