//! Optional power-user backend: FFmpeg's `ddagrab` with the user's own encoder arguments.
//!
//! FFmpeg writes Matroska to stdout; we unwrap the packets and put them in the same replay arena, so
//! the hotkey, audio and saving work exactly as they do with the native backend.

use super::{affinity, mkv, native_capture::CaptureCtx, native_capture::pick_monitor, ring_buffer::{StreamInfo, StreamKind}};
use crate::{
    config::Config,
    ffmpeg::{builder, probe::Tools},
    win::{hidden_command, spawn_tied, now_100ns},
};
use anyhow::{Context, Result, bail};
use std::{
    io::{BufReader, Read},
    process::Stdio,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
};

/// The full command line, also shown in Settings. `seconds` limits it for a dry run to `NUL`.
pub fn args(cfg: &Config, seconds: Option<u32>) -> Result<Vec<String>> {
    let p = &cfg.ffmpeg.capture;
    let c = &cfg.capture;
    let m = pick_monitor(&c.monitor).context("no monitor is attached")?;
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostdin", "-y"].map(Into::into).to_vec();
    a.extend(["-init_hw_device".into(), format!("d3d11va=dx:{}", m.adapter_index), "-filter_hw_device".into(), "dx".into()]);
    a.extend(builder::split_args(&p.extra_input_args)?);
    let mut graph =
        format!("ddagrab=output_idx={}:framerate={}:draw_mouse={}", m.output_index, c.fps, u8::from(c.cursor));
    // NVENC and AMF read D3D11 surfaces directly; every other encoder needs the frames in RAM.
    let gpu_direct = (p.encoder.ends_with("_nvenc") || p.encoder.ends_with("_amf")) && c.width == 0;
    if !gpu_direct {
        graph += ",hwdownload,format=bgra";
        if c.width != 0 {
            graph += &format!(",scale={}:{}:flags=bicubic", c.width, c.height);
        }
        graph += &format!(",scale=trunc(iw/2)*2:trunc(ih/2)*2:out_color_matrix=bt709:out_range=tv,format={}", p.pix_fmt);
    }
    a.extend(["-filter_complex".into(), format!("{graph}[v]"), "-map".into(), "[v]".into(), "-an".into()]);
    a.extend(builder::video_args(p, gpu_direct)?);
    // Clips can only start on a keyframe, so keep them coming even if the GOP setting is huge.
    a.extend(["-force_key_frames".into(), format!("expr:gte(t,n_forced*{})", cfg.native.gop_secs), "-bf".into(), "0".into()]);
    a.extend(builder::split_args(&p.extra_output_args)?);
    if let Some(s) = seconds {
        a.extend(["-t", &s.to_string(), "-f", "matroska", "NUL"].map(Into::into));
    } else {
        a.extend(
            ["-f", "matroska", "-live", "1", "-cluster_time_limit", "50", "-flush_packets", "1", "pipe:1"].map(Into::into),
        );
    }
    Ok(a)
}

pub fn run(ctx: &CaptureCtx) {
    let _com = crate::win::ComGuard::mta();
    affinity::set_thread_qos(affinity::Qos::High);
    while !ctx.stop.is_set() {
        let r = session(ctx);
        ctx.stats.capturing.store(false, Relaxed);
        if ctx.stop.is_set() {
            break;
        }
        if let Err(e) = r {
            tracing::error!("FFmpeg capture: {e:#}");
            ctx.stats.set_error(format!("{e:#}"));
        }
        ctx.stop.wait(1000);
    }
}

fn session(ctx: &CaptureCtx) -> Result<()> {
    let tools = Tools::discover(&ctx.cfg.general.ffmpeg_dir)?;
    let mut cmd = hidden_command(&tools.ffmpeg);
    cmd.args(args(&ctx.cfg, None)?).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = spawn_tied(&mut cmd).context("cannot start FFmpeg")?;
    affinity::pin_child(&child);
    let out = child.stdout.take().context("no stdout")?;
    let mut err = child.stderr.take().context("no stderr")?;
    let errors = std::thread::spawn(move || {
        let mut b = Vec::new();
        _ = err.by_ref().take(64 * 1024).read_to_end(&mut b);
        _ = std::io::copy(&mut err, &mut std::io::sink());
        String::from_utf8_lossy(&b).trim().to_string()
    });
    // Reads block, so a watcher kills FFmpeg when the engine is asked to stop.
    let child = Arc::new(Mutex::new(child));
    let (c2, stop) = (child.clone(), ctx.stop.clone());
    let finished = Arc::new(crate::win::Handle::event(true)?);
    let f2 = finished.clone();
    let watcher = std::thread::spawn(move || {
        use windows::Win32::System::Threading::{INFINITE, WaitForMultipleObjects};
        unsafe { WaitForMultipleObjects(&[stop.0, f2.0], false, INFINITE) };
        _ = c2.lock().unwrap_or_else(|e| e.into_inner()).kill();
    });

    let result = pump(ctx, mkv::Reader::new(BufReader::with_capacity(256 * 1024, out)));
    finished.set();
    _ = watcher.join();
    _ = child.lock().unwrap_or_else(|e| e.into_inner()).wait();
    let errors = errors.join().unwrap_or_default();
    if ctx.stop.is_set() {
        return Ok(());
    }
    match result {
        Err(e) if errors.is_empty() => Err(e),
        _ => bail!("FFmpeg capture stopped: {errors}"),
    }
}

fn pump<R: Read>(ctx: &CaptureCtx, mut r: mkv::Reader<R>) -> Result<()> {
    let (mut epoch, mut offset) = (0, i64::MAX);
    let tick = 10_000_000 / i64::from(ctx.cfg.capture.fps);
    loop {
        let (pts, key, data) = r.next_frame().context("the FFmpeg stream ended")?;
        // FFmpeg's clock starts at zero. The smallest arrival delay seen is the best estimate of where
        // its zero lies on our QPC timeline.
        offset = offset.min(now_100ns() - pts);
        if epoch != 0 {
            ctx.ring.push(data, pts + offset, tick, key, StreamKind::Video, epoch)?;
        } else if key {
            let first = data.to_vec();
            let t = r.track.clone();
            epoch = ctx.publish_video(StreamInfo {
                epoch: 0,
                codec_id: t.codec_id,
                codec_private: t.codec_private,
                width: t.width,
                height: t.height,
                fps: ctx.cfg.capture.fps,
            });
            ctx.ring.push(&first, pts + offset, tick, key, StreamKind::Video, epoch)?;
            ctx.stats.set_stream(&format!("FFmpeg {}", ctx.cfg.ffmpeg.capture.encoder), t.width, t.height);
            ctx.stats.capturing.store(true, Relaxed);
            ctx.stats.clear_error();
        }
        ctx.stats.encoded.fetch_add(1, Relaxed);
    }
}
