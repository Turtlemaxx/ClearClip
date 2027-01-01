//! Zero-copy capture: DXGI Desktop Duplication, or the game's window -> D3D11 video processor (NV12)
//! -> hardware encoder MFT.
//!
//! Video frames stay in VRAM for their whole life. Only the compressed bitstream reaches the CPU,
//! where it is copied once, straight into the replay arena.

use super::{
    Stats, affinity, game,
    ring_buffer::{RingBuffer, StreamInfo, StreamKind},
    window_capture::{self, WindowFeed},
};
use crate::{
    alloc_meter,
    config::{Config, NativeCodec, RateControl},
    win::{Handle, now_100ns, ticks_to_100ns},
};
use anyhow::{Context, Result, anyhow, bail};
use std::{
    mem::ManuallyDrop,
    sync::{Arc, atomic::Ordering::Relaxed},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D::{Fxc::D3DCompile, *},
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        Media::MediaFoundation::*,
        System::{Com::{CoIncrementMTAUsage, CoTaskMemFree}, Threading::*, Variant::VARIANT},
        UI::WindowsAndMessaging::GetForegroundWindow,
    },
    core::{Interface, PCSTR, PCWSTR, PWSTR, s},
};

const SEC: i64 = 10_000_000;
/// While nothing moves, one frame per second keeps the timeline and keyframes alive.
const KEEPALIVE: i64 = SEC;
const POOL: usize = 8;
const MAX_IN_FLIGHT: u32 = 6;

/// Start Media Foundation once and keep it, and COM's MTA, for the life of the process.
///
/// Hardware encoders run callbacks on Media Foundation's threads even after they were shut down, so
/// their DLLs must never be unloaded. `MFShutdown` can also block for seconds while it waits for them.
pub fn start_media_foundation() -> Result<()> {
    static STARTED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if !*started {
        unsafe {
            CoIncrementMTAUsage()?;
            MFStartup(MF_VERSION, MFSTARTUP_LITE).context("Media Foundation is not available")?;
        }
        *started = true;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub device: String,
    pub adapter: String,
    /// Indices that FFmpeg's ddagrab understands.
    pub adapter_index: u32,
    pub output_index: u32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}
impl Monitor {
    pub fn label(&self) -> String {
        format!(
            "{} - {}x{}{} ({})",
            self.device.trim_start_matches(r"\\.\"),
            self.width,
            self.height,
            if self.primary { " primary" } else { "" },
            self.adapter
        )
    }
}

fn utf16(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())])
}

fn outputs() -> Result<Vec<(Monitor, IDXGIAdapter1, IDXGIOutput1)>> {
    let mut v = Vec::new();
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1()?;
        for ai in 0.. {
            let Ok(a) = f.EnumAdapters1(ai) else { break };
            let ad = a.GetDesc1()?;
            for oi in 0.. {
                let Ok(o) = a.EnumOutputs(oi) else { break };
                let d = o.GetDesc()?;
                let r = d.DesktopCoordinates;
                if !d.AttachedToDesktop.as_bool() {
                    continue;
                }
                v.push((
                    Monitor {
                        device: utf16(&d.DeviceName),
                        adapter: utf16(&ad.Description),
                        adapter_index: ai,
                        output_index: oi,
                        width: (r.right - r.left) as u32,
                        height: (r.bottom - r.top) as u32,
                        primary: r.left == 0 && r.top == 0,
                    },
                    a.clone(),
                    o.cast()?,
                ));
            }
        }
    }
    Ok(v)
}

pub fn monitors() -> Vec<Monitor> {
    outputs().map(|v| v.into_iter().map(|(m, ..)| m).collect()).unwrap_or_default()
}

/// The configured monitor, or the primary one when it is unset or unplugged.
pub fn pick_monitor(name: &str) -> Option<Monitor> {
    let all = monitors();
    all.iter().find(|m| m.device == name).or_else(|| all.iter().find(|m| m.primary)).or(all.first()).cloned()
}

struct Gpu {
    /// The monitor that was asked for, which may not be the one that was found.
    wanted: String,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    output: IDXGIOutput1,
    luid: LUID,
    manager: IMFDXGIDeviceManager,
}

impl Gpu {
    fn open(monitor: &str) -> Result<Self> {
        let mut all = outputs()?;
        let i = all
            .iter()
            .position(|(m, ..)| m.device == monitor)
            .or_else(|| all.iter().position(|(m, ..)| m.primary))
            .or((!all.is_empty()).then_some(0))
            .context("no monitor is attached to the desktop")?;
        let (_, adapter, output) = all.swap_remove(i);
        unsafe {
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .context("cannot create a Direct3D 11 video device")?;
            let device = device.context("no D3D11 device")?;
            let ctx = ctx.context("no D3D11 context")?;
            // The encoder MFT uses our device from its own threads.
            _ = device.cast::<ID3D10Multithread>()?.SetMultithreadProtected(true);
            if let Ok(d) = device.cast::<IDXGIDevice1>() {
                // A GPU-bound game must not starve our one tiny blit per frame. Best effort.
                _ = d.SetGPUThreadPriority(7);
                _ = d.SetMaximumFrameLatency(1);
            }
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(&device, token)?;
            Ok(Self {
                wanted: monitor.to_string(),
                vdev: device.cast().context("this GPU driver has no video support")?,
                vctx: ctx.cast()?,
                luid: adapter.GetDesc1()?.AdapterLuid,
                device,
                ctx,
                output,
                manager,
            })
        }
    }

    fn texture(&self, w: u32, h: u32, format: DXGI_FORMAT, bind: u32, data: Option<&[u8]>) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            ..Default::default()
        };
        let init = data.map(|d| D3D11_SUBRESOURCE_DATA { pSysMem: d.as_ptr().cast(), SysMemPitch: w * 4, SysMemSlicePitch: 0 });
        let mut t = None;
        unsafe { self.device.CreateTexture2D(&desc, init.as_ref().map(|i| &raw const *i), Some(&mut t))? };
        t.context("no texture")
    }
}

// ------------------------------------------------------------------------------------------ encoder

fn enumerate_mfts(codec: NativeCodec, luid: Option<LUID>) -> Result<Vec<(String, IMFActivate)>> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let (mut list, mut n) = (std::ptr::null_mut::<Option<IMFActivate>>(), 0u32);
    let mut out = Vec::new();
    unsafe {
        match luid {
            // Multi-GPU PCs expose several vendors' encoders. Only the one on the capture adapter can
            // read our textures, and MFTEnum2 is the API that filters by adapter.
            Some(l) => {
                let mut attrs = None;
                MFCreateAttributes(&mut attrs, 1)?;
                let attrs = attrs.context("no attributes")?;
                let bytes = std::slice::from_raw_parts((&raw const l).cast::<u8>(), size_of::<LUID>());
                attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes)?;
                MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &attrs, &mut list, &mut n)?;
            }
            None => MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut list, &mut n)?,
        }
        for i in 0..n as usize {
            if let Some(a) = std::ptr::read(list.add(i)) {
                let (mut name, mut len) = (PWSTR::null(), 0);
                let label = if a.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len).is_ok() {
                    let s = name.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(name.0.cast()));
                    s
                } else {
                    "Hardware encoder".into()
                };
                out.push((label, a));
            }
        }
        CoTaskMemFree(Some(list.cast()));
    }
    Ok(out)
}

/// Friendly names of every hardware encoder MFT, for the Settings page.
pub fn list_hardware_encoders() -> Vec<String> {
    let _com = crate::win::ComGuard::mta();
    if start_media_foundation().is_err() {
        return vec![];
    }
    let mut v = Vec::new();
    for c in [NativeCodec::H264, NativeCodec::Hevc] {
        for (name, _) in enumerate_mfts(c, None).unwrap_or_default() {
            if !v.contains(&name) {
                v.push(name);
            }
        }
    }
    v
}

fn subtype(c: NativeCodec) -> windows::core::GUID {
    match c {
        NativeCodec::H264 => MFVideoFormat_H264,
        NativeCodec::Hevc => MFVideoFormat_HEVC,
    }
}

fn pack(hi: u32, lo: u32) -> u64 {
    u64::from(hi) << 32 | u64::from(lo)
}

struct Encoder {
    mft: IMFTransform,
    api: ICodecAPI,
    events: IMFMediaEventGenerator,
    activate: IMFActivate,
    name: String,
    codec: NativeCodec,
    textures: Vec<ID3D11Texture2D>,
    samples: Vec<IMFSample>,
    /// Used only if the MFT expects the caller to bring output buffers.
    own_output: Option<IMFSample>,
    next: usize,
    credits: u32,
    in_flight: u32,
    width: u32,
    height: u32,
    fps: u32,
    gop: i64,
    last_key: i64,
    last_pts: i64,
    epoch: u32,
}

struct Retired(#[allow(dead_code)] IMFTransform, #[allow(dead_code)] IMFActivate);
// SAFETY: both are free-threaded and live in the MTA; the other thread only releases them.
unsafe impl Send for Retired {}

impl Drop for Encoder {
    /// Flush, shut down, and release later. (Draining instead sometimes blocks for 5 s in the driver.)
    ///
    /// NVIDIA's encoder can still have a callback queued after `Shutdown` returns. If the last reference
    /// is gone by then, the callback enters a deleted lock and takes the process down (seen on about one
    /// teardown in four), so a helper thread holds the object a little longer.
    fn drop(&mut self) {
        unsafe {
            self.settle();
            _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                _ = s.Shutdown();
            }
            _ = self.activate.ShutdownObject();
            let late = Retired(self.mft.clone(), self.activate.clone());
            _ = std::thread::Builder::new().name("mft-release".into()).stack_size(64 * 1024).spawn(move || {
                let _com = crate::win::ComGuard::mta();
                std::thread::sleep(std::time::Duration::from_secs(2));
                drop(late);
            });
        }
    }
}

impl Encoder {
    fn open(gpu: &Gpu, cfg: &Config, width: u32, height: u32) -> Result<Self> {
        let codec = cfg.native.codec;
        let list = enumerate_mfts(codec, Some(gpu.luid)).unwrap_or_default();
        if list.is_empty() {
            bail!(
                "the GPU that drives this monitor has no {codec:?} hardware encoder; choose the other codec or the \
                 Custom FFmpeg backend in Settings"
            );
        }
        let mut last = anyhow!("no encoder");
        for (name, act) in list {
            match Self::try_open(gpu, cfg, width, height, &name, act) {
                Ok(e) => return Ok(e),
                Err(e) => {
                    tracing::warn!("encoder {name} rejected the settings: {e:#}");
                    last = e.context(format!("{name} rejected the settings"));
                }
            }
        }
        Err(last)
    }

    fn try_open(gpu: &Gpu, cfg: &Config, width: u32, height: u32, name: &str, activate: IMFActivate) -> Result<Self> {
        let n = &cfg.native;
        let fps = cfg.capture.fps;
        unsafe {
            let mft: IMFTransform = activate.ActivateObject()?;
            let attrs = mft.GetAttributes()?;
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 0 {
                bail!("not an asynchronous hardware transform");
            }
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            _ = attrs.SetUINT32(&MF_LOW_LATENCY, u32::from(n.low_latency));
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)
                .context("the encoder does not accept D3D11 surfaces")?;
            let api: ICodecAPI = mft.cast()?;

            let set = |id: &windows::core::GUID, v: VARIANT, what: &str| {
                // Properties differ between vendors. An unsupported one keeps its driver default.
                if let Err(e) = api.SetValue(id, &v) {
                    tracing::debug!("{name}: {what} not applied: {e}");
                }
            };
            let bits = n.bitrate_kbps.saturating_mul(1000);
            let max_bits = n.max_bitrate_kbps.saturating_mul(1000);
            let mode = match n.rate_control {
                RateControl::Cbr => eAVEncCommonRateControlMode_CBR,
                RateControl::Vbr => eAVEncCommonRateControlMode_PeakConstrainedVBR,
                RateControl::Quality => eAVEncCommonRateControlMode_Quality,
            };
            set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(mode.0 as u32), "rate control");
            match n.rate_control {
                RateControl::Quality => set(&CODECAPI_AVEncCommonQuality, VARIANT::from(n.quality), "quality"),
                RateControl::Vbr => {
                    set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bits), "bitrate");
                    set(&CODECAPI_AVEncCommonMaxBitRate, VARIANT::from(max_bits), "max bitrate");
                }
                RateControl::Cbr => set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bits), "bitrate"),
            }
            let gop_frames = (n.gop_secs * fps as f32).round().max(1.0) as u32;
            set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(gop_frames), "GOP");
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "B-frames");
            set(&CODECAPI_AVLowLatencyMode, VARIANT::from(n.low_latency), "low latency");

            // "The output type must be set before the input type."
            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &subtype(codec_of(cfg)))?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bits)?;
            let profile = match (n.codec, n.profile.as_str()) {
                (NativeCodec::Hevc, _) => eAVEncH265VProfile_Main_420_8.0,
                (_, "baseline") => eAVEncH264VProfile_ConstrainedBase.0,
                (_, "main") => eAVEncH264VProfile_Main.0,
                _ => eAVEncH264VProfile_High.0,
            };
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            for t in [&out, &input] {
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
                t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            }
            mft.SetOutputType(0, &out, 0)
                .with_context(|| format!("{width}x{height} at {fps} fps is not supported with this profile"))?;
            mft.SetInputType(0, &input, 0).context("the encoder refused NV12 input")?;

            let info = mft.GetOutputStreamInfo(0)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let own_output = if info.dwFlags & provides == 0 {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(width * height * 2))?)?;
                Some(s)
            } else {
                None
            };

            let (mut textures, mut samples) = (Vec::with_capacity(POOL), Vec::with_capacity(POOL));
            for _ in 0..POOL {
                let rt = D3D11_BIND_RENDER_TARGET.0 as u32;
                let t = gpu
                    .texture(width, height, DXGI_FORMAT_NV12, rt | D3D11_BIND_VIDEO_ENCODER.0 as u32, None)
                    .or_else(|_| gpu.texture(width, height, DXGI_FORMAT_NV12, rt, None))
                    .context("cannot create NV12 surfaces")?;
                let b = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &t, 0, false)?;
                b.SetCurrentLength(b.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
                let s = MFCreateSample()?;
                s.AddBuffer(&b)?;
                textures.push(t);
                samples.push(s);
            }

            let events = mft.cast()?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                mft,
                api,
                events,
                activate,
                name: name.to_string(),
                codec: n.codec,
                textures,
                samples,
                own_output,
                next: 0,
                credits: 0,
                in_flight: 0,
                width,
                height,
                fps,
                gop: (f64::from(n.gop_secs) * SEC as f64) as i64,
                last_key: i64::MIN / 2,
                last_pts: i64::MIN / 2,
                epoch: 0,
            })
        }
    }

    fn ready(&self) -> bool {
        self.credits > 0 && self.in_flight < MAX_IN_FLIGHT
    }

    /// Hand the texture at `self.next` to the encoder.
    fn submit(&mut self, pts: i64) -> Result<()> {
        // Timestamps must strictly increase, and the 90 kHz MP4 clock must be able to tell them apart.
        let pts = pts.max(self.last_pts + 1000);
        unsafe {
            // The encoder counts its GOP in frames, which means nothing at a variable frame rate.
            // Forcing IDRs by time keeps every clip start and Smart Cut within one GOP.
            if pts - self.last_key >= self.gop {
                _ = self.api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                self.last_key = pts;
            }
            let s = &self.samples[self.next];
            s.SetSampleTime(pts)?;
            s.SetSampleDuration(SEC / i64::from(self.fps))?;
            self.mft.ProcessInput(0, s, 0)?;
        }
        self.last_pts = pts;
        self.next = (self.next + 1) % POOL;
        self.credits -= 1;
        self.in_flight += 1;
        Ok(())
    }

    /// Let frames the GPU is still encoding finish, and discard them. Takes at most 300 ms.
    unsafe fn settle(&mut self) {
        let end = now_100ns() + SEC * 3 / 10;
        while self.in_flight > 0 && now_100ns() < end {
            unsafe {
                let Ok(ev) = self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                };
                if ev.GetType().is_ok_and(|t| MF_EVENT_TYPE(t as i32) == METransformHaveOutput) {
                    let own = ManuallyDrop::new(self.own_output.clone());
                    let mut out = [MFT_OUTPUT_DATA_BUFFER { pSample: own, ..Default::default() }];
                    _ = self.mft.ProcessOutput(0, &mut out, &mut 0);
                    ManuallyDrop::drop(&mut out[0].pSample);
                    ManuallyDrop::drop(&mut out[0].pEvents);
                    self.in_flight -= 1;
                }
            }
        }
    }

    /// Collect everything the encoder has finished, without blocking.
    #[allow(non_upper_case_globals)] // Media Foundation's own constant names
    fn pump(&mut self, ctx: &CaptureCtx) -> Result<()> {
        loop {
            let ev = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => ev,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            match MF_EVENT_TYPE(unsafe { ev.GetType()? } as i32) {
                METransformNeedInput => self.credits += 1,
                METransformHaveOutput => self.pull(ctx)?,
                MEError => {
                    unsafe { ev.GetStatus()?.ok()? };
                    bail!("the hardware encoder reported an error");
                }
                _ => {}
            }
        }
    }

    fn pull(&mut self, ctx: &CaptureCtx) -> Result<()> {
        unsafe {
            let mut out = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(self.own_output.clone()), ..Default::default() }];
            let mut status = 0;
            let r = self.mft.ProcessOutput(0, &mut out, &mut status);
            let sample = ManuallyDrop::take(&mut out[0].pSample);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.mft.GetOutputAvailableType(0, 0)?;
                    self.mft.SetOutputType(0, &t, 0)?;
                    return Ok(());
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => return Err(e.into()),
            }
            let sample = sample.context("the encoder returned no sample")?;
            self.in_flight = self.in_flight.saturating_sub(1);
            let pts = sample.GetSampleTime()?;
            let dur = sample.GetSampleDuration().unwrap_or(SEC / i64::from(self.fps));
            let buf = match sample.GetBufferCount()? {
                1 => sample.GetBufferByIndex(0)?,
                _ => sample.ConvertToContiguousBuffer()?,
            };
            let (mut p, mut len) = (std::ptr::null_mut(), 0);
            buf.Lock(&mut p, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(p, len as usize);
            let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let r = (|| {
                if key && self.epoch == 0 {
                    self.publish_headers(ctx, data)?;
                }
                if self.epoch != 0 && !data.is_empty() {
                    ctx.ring.push(data, pts, dur, key, StreamKind::Video, self.epoch)?;
                    ctx.stats.encoded.fetch_add(1, Relaxed);
                }
                anyhow::Ok(())
            })();
            _ = buf.Unlock();
            r
        }
    }

    /// Record the SPS/PPS (and VPS) so clips can start at any keyframe.
    fn publish_headers(&mut self, ctx: &CaptureCtx, key_frame: &[u8]) -> Result<()> {
        let mut header = parameter_sets(key_frame, self.codec);
        if header.is_empty() {
            unsafe {
                let t = self.mft.GetOutputCurrentType(0)?;
                let n = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).context("the encoder exposes no SPS/PPS")?;
                header = vec![0; n as usize];
                t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
            }
        }
        let info = StreamInfo {
            epoch: 0,
            codec_id: match self.codec {
                NativeCodec::H264 => "V_MPEG4/ISO/AVC",
                NativeCodec::Hevc => "V_MPEGH/ISO/HEVC",
            }
            .into(),
            codec_private: header,
            width: self.width,
            height: self.height,
            fps: self.fps,
        };
        self.epoch = ctx.publish_video(info);
        Ok(())
    }
}

fn codec_of(cfg: &Config) -> NativeCodec {
    cfg.native.codec
}

/// Extract the parameter-set NAL units from an Annex-B access unit.
pub fn parameter_sets(au: &[u8], codec: NativeCodec) -> Vec<u8> {
    let mut out = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map_or(au.len(), |n| n - 3);
        while end > s && au[end - 1] == 0 {
            end -= 1;
        }
        let Some(&b) = au.get(s) else { continue };
        let wanted = match codec {
            NativeCodec::H264 => matches!(b & 0x1F, 7 | 8),
            NativeCodec::Hevc => matches!(b >> 1 & 0x3F, 32..=34),
        };
        if wanted {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&au[s..end]);
        }
    }
    out
}

// ------------------------------------------------------------------------------------------- cursor

const SHADER: &str = r"
cbuffer C : register(b0) { float4 v[4]; };
Texture2D t : register(t0);
SamplerState s : register(s0);
struct O { float4 p : SV_Position; float2 uv : TEXCOORD0; };
O vs(uint i : SV_VertexID) { O o; o.p = float4(v[i].xy, 0, 1); o.uv = v[i].zw; return o; }
float4 ps(O i) : SV_Target { return t.Sample(s, i.uv); }
";

struct Cursor {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cb: ID3D11Buffer,
    alpha: ID3D11BlendState,
    invert: ID3D11BlendState,
    /// Normal pixels, and the pixels that invert whatever is underneath.
    layers: [Option<ID3D11ShaderResourceView>; 2],
    shape: Vec<u8>,
    w: u32,
    h: u32,
    x: i32,
    y: i32,
    visible: bool,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    unsafe {
        let (mut blob, mut err) = (None, None);
        D3DCompile(SHADER.as_ptr().cast(), SHADER.len(), None, None, None, entry, target, 0, 0, &mut blob, Some(&mut err))
            .context("cursor shader")?;
        let b = blob.context("no shader")?;
        Ok(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec())
    }
}

/// Split a DXGI pointer shape into an alpha-blended layer and an inverting layer, both BGRA.
fn decode_pointer(kind: u32, w: u32, h: u32, pitch: u32, d: &[u8]) -> Option<(u32, Vec<u8>, Option<Vec<u8>>)> {
    let (wu, pitch) = (w as usize, pitch as usize);
    let real_h = if kind == 1 { h / 2 } else { h };
    let hu = real_h as usize;
    if d.len() < pitch * h as usize || wu == 0 || hu == 0 {
        return None;
    }
    let (mut normal, mut invert) = (vec![0u8; wu * hu * 4], vec![0u8; wu * hu * 4]);
    let mut inverted = false;
    for y in 0..hu {
        for x in 0..wu {
            let o = (y * wu + x) * 4;
            match kind {
                // Monochrome: an AND mask followed by an XOR mask, one bit per pixel.
                1 => {
                    let bit = |row: usize| d[row * pitch + x / 8] >> (7 - x % 8) & 1;
                    match (bit(y), bit(y + hu)) {
                        (0, c) => normal[o..o + 4].copy_from_slice(&[c * 255, c * 255, c * 255, 255]),
                        (_, 1) => {
                            invert[o..o + 4].fill(255);
                            inverted = true;
                        }
                        _ => {}
                    }
                }
                2 => normal[o..o + 4].copy_from_slice(&d[y * pitch + x * 4..][..4]),
                // Masked colour: alpha 0 replaces the pixel, alpha 255 XORs with it.
                _ => {
                    let p = &d[y * pitch + x * 4..][..4];
                    if p[3] == 0 {
                        normal[o..o + 4].copy_from_slice(&[p[0], p[1], p[2], 255]);
                    } else if p[..3] != [0, 0, 0] {
                        invert[o..o + 4].copy_from_slice(&[p[0], p[1], p[2], 255]);
                        inverted = true;
                    }
                }
            }
        }
    }
    Some((real_h, normal, inverted.then_some(invert)))
}

/// Map a point on the (possibly rotated) desktop back onto the un-rotated duplication surface.
fn desktop_to_surface(rot: DXGI_MODE_ROTATION, w: f32, h: f32, x: f32, y: f32) -> (f32, f32) {
    match rot {
        DXGI_MODE_ROTATION_ROTATE90 => (y, h - x),
        DXGI_MODE_ROTATION_ROTATE180 => (w - x, h - y),
        DXGI_MODE_ROTATION_ROTATE270 => (w - y, x),
        _ => (x, y),
    }
}

impl Cursor {
    fn new(gpu: &Gpu) -> Result<Self> {
        let d = &gpu.device;
        let (vs_code, ps_code) = (compile(s!("vs"), s!("vs_4_0"))?, compile(s!("ps"), s!("ps_4_0"))?);
        unsafe {
            let (mut vs, mut ps, mut sampler, mut cb) = (None, None, None, None);
            d.CreateVertexShader(&vs_code, None, Some(&mut vs))?;
            d.CreatePixelShader(&ps_code, None, Some(&mut ps))?;
            d.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            d.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 64,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut cb),
            )?;
            let blend = |src, dst| -> Result<ID3D11BlendState> {
                let mut desc = D3D11_BLEND_DESC::default();
                desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: true.into(),
                    SrcBlend: src,
                    DestBlend: dst,
                    BlendOp: D3D11_BLEND_OP_ADD,
                    SrcBlendAlpha: D3D11_BLEND_ZERO,
                    DestBlendAlpha: D3D11_BLEND_ONE,
                    BlendOpAlpha: D3D11_BLEND_OP_ADD,
                    RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                };
                let mut b = None;
                d.CreateBlendState(&desc, Some(&mut b))?;
                b.context("no blend state")
            };
            Ok(Self {
                vs: vs.context("vs")?,
                ps: ps.context("ps")?,
                sampler: sampler.context("sampler")?,
                cb: cb.context("cb")?,
                alpha: blend(D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA)?,
                // src*(1-dst) + dst*(1-src): white inverts, black leaves the pixel alone.
                invert: blend(D3D11_BLEND_INV_DEST_COLOR, D3D11_BLEND_INV_SRC_COLOR)?,
                layers: [None, None],
                shape: Vec::with_capacity(256 * 256 * 4),
                w: 0,
                h: 0,
                x: 0,
                y: 0,
                visible: false,
            })
        }
    }

    /// Apply the pointer part of a duplication frame. Returns true if the recorded picture changes.
    fn update(&mut self, gpu: &Gpu, dup: &IDXGIOutputDuplication, fi: &DXGI_OUTDUPL_FRAME_INFO) -> Result<bool> {
        if fi.LastMouseUpdateTime == 0 {
            return Ok(false);
        }
        let was = (self.visible, self.x, self.y);
        self.visible = fi.PointerPosition.Visible.as_bool();
        if self.visible {
            (self.x, self.y) = (fi.PointerPosition.Position.x, fi.PointerPosition.Position.y);
        }
        let mut changed = was != (self.visible, self.x, self.y) && (self.visible || was.0);
        if fi.PointerShapeBufferSize > 0 {
            self.shape.resize(fi.PointerShapeBufferSize as usize, 0);
            let (mut need, mut info) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
            unsafe {
                dup.GetFramePointerShape(self.shape.len() as u32, self.shape.as_mut_ptr().cast(), &mut need, &mut info)?;
            }
            if let Some((h, normal, invert)) = decode_pointer(info.Type, info.Width, info.Height, info.Pitch, &self.shape) {
                let view = |px: &[u8]| -> Result<ID3D11ShaderResourceView> {
                    let t = gpu.texture(info.Width, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE.0 as u32, Some(px))?;
                    let mut v = None;
                    unsafe { gpu.device.CreateShaderResourceView(&t, None, Some(&mut v))? };
                    v.context("no view")
                };
                self.layers = [Some(view(&normal)?), invert.as_deref().map(view).transpose()?];
                (self.w, self.h) = (info.Width, h);
                changed |= self.visible;
            }
        }
        Ok(changed)
    }

    fn draw(&self, gpu: &Gpu, target: &ID3D11RenderTargetView, sw: u32, sh: u32, rot: DXGI_MODE_ROTATION) {
        let (fw, fh) = (sw as f32, sh as f32);
        let mut v = [[0f32; 4]; 4];
        for (i, c) in v.iter_mut().enumerate() {
            let (u, t) = ((i & 1) as f32, (i >> 1) as f32);
            let (x, y) = desktop_to_surface(rot, fw, fh, self.x as f32 + u * self.w as f32, self.y as f32 + t * self.h as f32);
            *c = [x / fw * 2.0 - 1.0, 1.0 - y / fh * 2.0, u, t];
        }
        unsafe {
            let c = &gpu.ctx;
            c.UpdateSubresource(&self.cb, 0, None, v.as_ptr().cast(), 64, 64);
            c.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: fw, Height: fh, MaxDepth: 1.0, ..Default::default() }]));
            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            c.VSSetShader(&self.vs, None);
            c.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            c.PSSetShader(&self.ps, None);
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            for (layer, blend) in self.layers.iter().zip([&self.alpha, &self.invert]) {
                if layer.is_some() {
                    c.PSSetShaderResources(0, Some(std::slice::from_ref(layer)));
                    c.OMSetBlendState(blend, None, u32::MAX);
                    c.Draw(4, 0);
                }
            }
            c.OMSetRenderTargets(Some(&[None]), None);
        }
    }
}

// -------------------------------------------------------------------------- duplication + conversion

/// Where the pictures come from.
enum Feed {
    Desktop { dup: IDXGIOutputDuplication, holding: bool },
    Window(WindowFeed),
}

/// The size and orientation of the pictures a feed delivers.
struct Surface {
    width: u32,
    height: u32,
    rotation: DXGI_MODE_ROTATION,
    /// Only this part is recorded.
    crop: Option<RECT>,
}
impl Surface {
    /// What a person would call the size of the picture.
    fn visible(&self) -> (u32, u32) {
        let (w, h) = self.crop.map_or((self.width, self.height), |c| ((c.right - c.left) as u32, (c.bottom - c.top) as u32));
        if is_sideways(self.rotation) { (h, w) } else { (w, h) }
    }
}

struct Source {
    feed: Feed,
    width: u32,
    height: u32,
    rotation: DXGI_MODE_ROTATION,
    /// Clean copy of the desktop: the source for keepalives and cursor-only updates.
    desktop: ID3D11Texture2D,
    composed: ID3D11Texture2D,
    composed_rtv: ID3D11RenderTargetView,
    vp: ID3D11VideoProcessor,
    in_desktop: ID3D11VideoProcessorInputView,
    in_composed: ID3D11VideoProcessorInputView,
    out_views: Vec<ID3D11VideoProcessorOutputView>,
    cursor: Option<Cursor>,
    has_image: bool,
}

enum Acquired {
    Changed(i64),
    Unchanged,
    Timeout,
}

/// Largest centred rectangle with the source's aspect ratio. Dimensions stay even for NV12.
pub fn letterbox(sw: u32, sh: u32, dw: u32, dh: u32) -> RECT {
    let (mut w, mut h) = (dw, (u64::from(dw) * u64::from(sh) / u64::from(sw.max(1))) as u32);
    if h > dh {
        (w, h) = ((u64::from(dh) * u64::from(sw) / u64::from(sh.max(1))) as u32, dh);
    }
    // Rounding must not leave a one-pixel bar when the ratios really match.
    if dw - w <= 2 && dh - h <= 2 {
        (w, h) = (dw, dh);
    }
    let (w, h) = (w & !1, h & !1);
    let (x, y) = (((dw - w) / 2) & !1, ((dh - h) / 2) & !1);
    RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 }
}

fn duplicate(gpu: &Gpu) -> windows::core::Result<(IDXGIOutputDuplication, DXGI_OUTDUPL_DESC)> {
    unsafe {
        let dup = gpu.output.DuplicateOutput(&gpu.device)?;
        let d = dup.GetDesc();
        Ok((dup, d))
    }
}

fn is_sideways(r: DXGI_MODE_ROTATION) -> bool {
    matches!(r, DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270)
}

/// Size of the recorded picture.
fn output_size(cfg: &Config, s: &Surface) -> (u32, u32) {
    if cfg.capture.width != 0 {
        return (cfg.capture.width, cfg.capture.height);
    }
    let (w, h) = s.visible();
    (w & !1, h & !1)
}

/// A present with metadata but no dirty and no moved rectangles did not change a single pixel.
fn touched_pixels(dup: &IDXGIOutputDuplication, fi: &DXGI_OUTDUPL_FRAME_INFO) -> bool {
    if fi.TotalMetadataBufferSize == 0 {
        return true;
    }
    let (mut rects, mut moves, mut need) = ([RECT::default(); 1], [DXGI_OUTDUPL_MOVE_RECT::default(); 1], 0u32);
    unsafe {
        // Room for one rectangle is enough: more than that fails with MORE_DATA, i.e. "dirty".
        let r = dup.GetFrameDirtyRects(size_of_val(&rects) as u32, rects.as_mut_ptr(), &mut need);
        if r.is_err() || need > 0 {
            return true;
        }
        let r = dup.GetFrameMoveRects(size_of_val(&moves) as u32, moves.as_mut_ptr(), &mut need);
        r.is_err() || need > 0
    }
}

impl Source {
    fn open(gpu: &Gpu, cfg: &Config, enc: &Encoder, feed: Feed, s: &Surface) -> Result<Self> {
        let (w, h) = (s.width, s.height);
        let rt = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        let desktop = gpu.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, rt, None)?;
        let composed = gpu.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, rt, None)?;
        unsafe {
            let mut rtv = None;
            gpu.device.CreateRenderTargetView(&composed, None, Some(&mut rtv))?;
            let rate = DXGI_RATIONAL { Numerator: cfg.capture.fps, Denominator: 1 };
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: w,
                InputHeight: h,
                OutputFrameRate: rate,
                OutputWidth: enc.width,
                OutputHeight: enc.height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let en = gpu.vdev.CreateVideoProcessorEnumerator(&content)?;
            let vp = gpu.vdev.CreateVideoProcessor(&en, 0)?;
            let input = |t: &ID3D11Texture2D| -> Result<ID3D11VideoProcessorInputView> {
                let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                let mut v = None;
                gpu.vdev.CreateVideoProcessorInputView(t, &en, &desc, Some(&mut v))?;
                v.context("no input view")
            };
            let mut out_views = Vec::with_capacity(POOL);
            for t in &enc.textures {
                let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                let mut v = None;
                gpu.vdev.CreateVideoProcessorOutputView(t, &en, &desc, Some(&mut v))?;
                out_views.push(v.context("no output view")?);
            }

            let (vc, v1) = (&gpu.vctx, gpu.vctx.cast::<ID3D11VideoContext1>());
            vc.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // No driver "enhancements": they cost GPU time and change the picture.
            vc.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            if let Ok(v1) = v1 {
                v1.VideoProcessorSetStreamColorSpace1(&vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                v1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            } else {
                // Bitfield: YCbCr_Matrix (bit 2) = BT.709, Nominal_Range (bits 4-5) = 16-235.
                vc.VideoProcessorSetStreamColorSpace(&vp, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
                vc.VideoProcessorSetOutputColorSpace(&vp, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 | 1 << 4 });
            }
            let (ow, oh) = s.visible();
            if let Some(c) = &s.crop {
                vc.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(c));
            }
            vc.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&letterbox(ow, oh, enc.width, enc.height)));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 16.0 / 255.0, Cb: 0.5, Cr: 0.5, A: 1.0 },
                },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&vp, true, &black);
            let rot = match s.rotation {
                DXGI_MODE_ROTATION_ROTATE90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
                DXGI_MODE_ROTATION_ROTATE180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
                DXGI_MODE_ROTATION_ROTATE270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
                _ => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
            };
            if rot != D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY {
                vc.VideoProcessorSetStreamRotation(&vp, 0, true, rot);
            }
            Ok(Self {
                // Windows draws the pointer into window captures by itself.
                cursor: (cfg.capture.cursor && matches!(feed, Feed::Desktop { .. })).then(|| Cursor::new(gpu)).transpose()?,
                feed,
                width: w,
                height: h,
                rotation: s.rotation,
                in_desktop: input(&desktop)?,
                in_composed: input(&composed)?,
                desktop,
                composed,
                composed_rtv: rtv.context("no render target")?,
                vp,
                out_views,
                has_image: false,
            })
        }
    }

    fn release(&mut self) {
        if let Feed::Desktop { dup, holding } = &mut self.feed
            && std::mem::take(holding)
        {
            unsafe { _ = dup.ReleaseFrame() };
        }
    }

    /// Wait for the next update and copy it, GPU to GPU.
    fn acquire(&mut self, gpu: &Gpu, timeout_ms: u32) -> windows::core::Result<Acquired> {
        if let Feed::Window(f) = &mut self.feed {
            let at = f.next(timeout_ms, |t| unsafe { gpu.ctx.CopyResource(&self.desktop, t) })?;
            self.has_image |= at.is_some();
            return Ok(at.map_or(Acquired::Timeout, Acquired::Changed));
        }
        // Microsoft: release "just before you call" AcquireNextFrame. While a frame is held, the OS
        // accumulates updates instead of copying each one, which saves the game GPU time.
        self.release();
        let Feed::Desktop { dup, holding } = &mut self.feed else { return Ok(Acquired::Timeout) };
        let (mut fi, mut res) = (DXGI_OUTDUPL_FRAME_INFO::default(), None);
        unsafe {
            match dup.AcquireNextFrame(timeout_ms, &mut fi, &mut res) {
                Ok(()) => *holding = true,
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Acquired::Timeout),
                Err(e) => return Err(e),
            }
            // LastPresentTime == 0 means a pointer-only update.
            let image = fi.LastPresentTime != 0 && (touched_pixels(dup, &fi) || !self.has_image);
            if image && let Some(res) = res {
                gpu.ctx.CopyResource(&self.desktop, &res.cast::<ID3D11Texture2D>()?);
                self.has_image = true;
            }
            let pointer = match &mut self.cursor {
                Some(c) => c.update(gpu, dup, &fi).unwrap_or(false),
                None => false,
            };
            Ok(if image || (pointer && self.has_image) {
                Acquired::Changed(ticks_to_100ns(fi.LastPresentTime.max(fi.LastMouseUpdateTime)))
            } else {
                Acquired::Unchanged
            })
        }
    }

    /// Convert the current picture to NV12 in the encoder's next pool texture.
    fn convert(&self, gpu: &Gpu, enc: &Encoder) -> windows::core::Result<()> {
        let mut input = &self.in_desktop;
        if let Some(c) = &self.cursor
            && c.visible
        {
            unsafe { gpu.ctx.CopyResource(&self.composed, &self.desktop) };
            c.draw(gpu, &self.composed_rtv, self.width, self.height, self.rotation);
            input = &self.in_composed;
        }
        let mut stream =
            [D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: ManuallyDrop::new(Some(input.clone())), ..Default::default() }];
        unsafe {
            let r = gpu.vctx.VideoProcessorBlt(&self.vp, &self.out_views[enc.next], 0, &stream);
            ManuallyDrop::drop(&mut stream[0].pInputSurface);
            r
        }
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        self.release();
    }
}

// ------------------------------------------------------------------------------------- capture loop

pub struct CaptureCtx {
    pub cfg: Config,
    pub ring: Arc<RingBuffer>,
    pub stats: Arc<Stats>,
    pub stop: Arc<Handle>,
    /// Set when only the game is recorded.
    pub game: Option<Arc<game::Target>>,
    /// A game window that Windows cannot capture on its own (true exclusive full screen).
    pub exclusive: std::sync::atomic::AtomicIsize,
    last_info: std::sync::Mutex<Option<StreamInfo>>,
    #[cfg(test)]
    pub inject_lost: std::sync::atomic::AtomicBool,
    /// Pretend the desktop switched to this height (test hook).
    #[cfg(test)]
    pub inject_height: std::sync::atomic::AtomicU32,
}

impl CaptureCtx {
    pub fn new(
        cfg: Config,
        ring: Arc<RingBuffer>,
        stats: Arc<Stats>,
        stop: Arc<Handle>,
        game: Option<Arc<game::Target>>,
    ) -> Self {
        Self {
            cfg,
            ring,
            stats,
            stop,
            game,
            exclusive: Default::default(),
            last_info: Default::default(),
            #[cfg(test)]
            inject_lost: Default::default(),
            #[cfg(test)]
            inject_height: Default::default(),
        }
    }

    /// Register a decoder configuration. An unchanged one keeps its epoch, so a clip that spans an
    /// alt-tab or a UAC prompt is still one continuous stream.
    pub fn publish_video(&self, mut info: StreamInfo) -> u32 {
        let mut last = self.last_info.lock().unwrap_or_else(|e| e.into_inner());
        let prev = last.as_ref().map_or(0, |l| l.epoch);
        info.epoch = prev;
        if last.as_ref() != Some(&info) {
            info.epoch = prev + 1;
            self.ring.set_video_info(info.clone());
            *last = Some(info);
        }
        last.as_ref().map_or(0, |l| l.epoch)
    }
}

/// A high-resolution timer that also wakes on the stop event.
struct Pacer {
    timer: Handle,
    stop: Arc<Handle>,
}
impl Pacer {
    fn new(stop: Arc<Handle>) -> Result<Self> {
        let t = unsafe {
            CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)
                .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))?
        };
        Ok(Self { timer: Handle(t), stop })
    }
    /// Returns false when asked to stop.
    fn sleep(&self, d: i64) -> bool {
        if d > 0 {
            unsafe {
                if SetWaitableTimer(self.timer.0, &-d, 0, None, None, false).is_ok() {
                    return WaitForMultipleObjects(&[self.stop.0, self.timer.0], false, INFINITE) != WAIT_OBJECT_0;
                }
            }
        }
        !self.stop.is_set()
    }
}

/// Not a failure: the picture to record has changed, so the session starts over.
#[derive(Debug)]
struct Retarget(&'static str);
impl std::fmt::Display for Retarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Retarget {}

fn in_front(hwnd: isize) -> bool {
    unsafe { GetForegroundWindow().0 as isize == hwnd }
}

/// Run until stopped, rebuilding whatever Windows takes away.
pub fn run(ctx: &CaptureCtx) {
    let _com = crate::win::ComGuard::mta();
    affinity::pin_current_thread(ctx.cfg.capture.ecore_pinning);
    affinity::set_thread_qos(affinity::Qos::High);
    unsafe { _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    let pacer = match start_media_foundation().and_then(|()| Pacer::new(ctx.stop.clone())) {
        Ok(p) => p,
        Err(e) => return ctx.stats.set_error(format!("{e:#}")),
    };
    let (mut gpu, mut enc): (Option<Gpu>, Option<Encoder>) = (None, None);
    let mut failures = 0u32;
    while !ctx.stop.is_set() {
        let started = now_100ns();
        let target = ctx.game.as_ref().map(|g| g.hwnd());
        if target == Some(0) {
            // No game: give the graphics memory back and look again twice a second.
            (enc, gpu) = (None, None);
            ctx.stats.waiting.store(true, Relaxed);
            if !pacer.sleep(SEC / 2) {
                break;
            }
            continue;
        }
        ctx.stats.waiting.store(false, Relaxed);
        let Err(e) = session(ctx, &pacer, &mut gpu, &mut enc, target) else { break };
        ctx.stats.capturing.store(false, Relaxed);
        if let Some(r) = e.downcast_ref::<Retarget>() {
            tracing::info!("{r}");
            continue;
        }
        let code = e.downcast_ref::<windows::core::Error>().map(|e| e.code());
        // A session that ran for a while was healthy, so start the back-off afresh.
        failures = if now_100ns() - started > 2 * SEC { 0 } else { failures + 1 };
        let wait = match code {
            Some(DXGI_ERROR_ACCESS_LOST) => {
                tracing::info!("desktop duplication lost, rebuilding");
                if failures < 5 { 20 } else { 250 }
            }
            Some(E_ACCESSDENIED) => {
                ctx.stats.set_error("Paused by Windows: lock screen or UAC prompt".into());
                250
            }
            _ => {
                tracing::error!("capture failed: {e:#}");
                ctx.stats.set_error(format!("{e:#}"));
                (enc, gpu) = (None, None);
                if failures < 3 { 250 } else { 2000 }
            }
        };
        if !pacer.sleep(wait * 10_000) {
            break;
        }
    }
    ctx.stats.capturing.store(false, Relaxed);
}

fn desktop_feed(gpu: &Gpu) -> Result<(Feed, Surface)> {
    let (dup, d) = match duplicate(gpu) {
        Ok(d) => d,
        Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == E_ACCESSDENIED => return Err(e.into()),
        Err(e) if e.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => {
            bail!("too many programs are already capturing this screen")
        }
        Err(e) => return Err(anyhow::Error::from(e).context("cannot capture this monitor")),
    };
    let s = Surface { width: d.ModeDesc.Width, height: d.ModeDesc.Height, rotation: d.Rotation, crop: None };
    Ok((Feed::Desktop { dup, holding: false }, s))
}

/// Record one desktop mode or one game window for as long as it lasts.
fn session(
    ctx: &CaptureCtx,
    pacer: &Pacer,
    gpu_slot: &mut Option<Gpu>,
    enc_slot: &mut Option<Encoder>,
    target: Option<isize>,
) -> Result<()> {
    let cfg = &ctx.cfg;
    let monitor = target.map_or_else(|| cfg.capture.monitor.clone(), window_capture::monitor_of);
    if gpu_slot.as_ref().is_none_or(|g| g.wanted != monitor) {
        *enc_slot = None;
        *gpu_slot = Some(Gpu::open(&monitor)?);
    }
    let gpu = gpu_slot.as_ref().context("gpu")?;
    // An exclusive full-screen game is read from the screen, but only while it really is in front.
    let guard = target.filter(|h| ctx.exclusive.load(Relaxed) == *h);
    let (feed, surface) = match target {
        Some(hwnd) if guard.is_none() => {
            let f = WindowFeed::open(&gpu.device, hwnd, cfg.capture.cursor)?;
            let s = Surface {
                width: f.size.Width as u32,
                height: f.size.Height as u32,
                rotation: DXGI_MODE_ROTATION_IDENTITY,
                crop: Some(f.crop),
            };
            (Feed::Window(f), s)
        }
        _ => desktop_feed(gpu)?,
    };
    let (ow, oh) = output_size(cfg, &surface);
    #[cfg(test)]
    let (ow, oh) = match ctx.inject_height.load(Relaxed) {
        0 => (ow, oh),
        h => (h * 4 / 3, h),
    };
    // Same picture size: keep the encoder, so buffered packets and new ones stay one stream.
    if enc_slot.as_ref().is_none_or(|e| (e.width, e.height) != (ow, oh)) {
        *enc_slot = None;
        *enc_slot = Some(Encoder::open(gpu, cfg, ow, oh)?);
    }
    let enc = enc_slot.as_mut().context("encoder")?;
    let mut src = Source::open(gpu, cfg, enc, feed, &surface)?;
    let opened = now_100ns();
    enc.last_key = i64::MIN / 2;
    ctx.stats.set_stream(&enc.name, ow, oh);
    ctx.stats.capturing.store(true, Relaxed);

    let tick = SEC / i64::from(cfg.capture.fps);
    let idle = if cfg.capture.static_skip { KEEPALIVE } else { tick };
    let mut due = now_100ns();
    let mut last_submit = i64::MIN / 2;
    let mut polls = 0u32;
    let mut frames = 0u64;
    let mut alloc_base = 0u64;

    loop {
        enc.pump(ctx)?;
        if affinity::on_pcore() {
            ctx.stats.pcore_hits.fetch_add(1, Relaxed);
        }
        ctx.stats.wakeups.fetch_add(1, Relaxed);
        if !pacer.sleep(due - now_100ns()) {
            return Ok(());
        }
        enc.pump(ctx)?;
        #[cfg(test)]
        if ctx.inject_lost.swap(false, Relaxed) {
            return Err(windows::core::Error::from(DXGI_ERROR_ACCESS_LOST).into());
        }

        if let (Some(g), Some(hwnd)) = (&ctx.game, target) {
            if g.hwnd() != hwnd {
                return Err(Retarget("the game has changed").into());
            }
            if let Feed::Window(f) = &src.feed {
                if f.outgrown() {
                    return Err(Retarget("the game window has a new size").into());
                }
                if !src.has_image && now_100ns() - opened > 2 * SEC && in_front(hwnd) {
                    ctx.exclusive.store(hwnd, Relaxed);
                    return Err(Retarget("the game window delivers no picture, so it is read from the screen").into());
                }
            }
        }

        // Sleep inside AcquireNextFrame: it returns the instant something is presented. Poll briefly
        // only while the encoder still owes us output.
        let until_idle = (last_submit + idle - now_100ns()).clamp(0, KEEPALIVE) / 10_000;
        let wait = if enc.in_flight > 0 && polls < 8 { until_idle.min(8) } else { until_idle.min(250) };
        let pts = match src.acquire(gpu, wait as u32)? {
            Acquired::Changed(t) => {
                polls = 0;
                ctx.stats.is_static.store(false, Relaxed);
                t
            }
            other => {
                polls += 1;
                if matches!(other, Acquired::Unchanged) {
                    ctx.stats.skipped.fetch_add(1, Relaxed);
                }
                let now = now_100ns();
                if now - last_submit > SEC / 4 {
                    ctx.stats.is_static.store(true, Relaxed);
                }
                if !src.has_image || now - last_submit < idle {
                    if matches!(other, Acquired::Unchanged) {
                        // Do not spin if something presents identical frames at a high rate.
                        due = now + tick;
                    }
                    continue;
                }
                now
            }
        };

        if guard.is_some_and(|h| !in_front(h)) {
            due = now_100ns() + SEC / 10;
            continue;
        }

        // Wait for the encoder for at most one frame, then drop: never stall the desktop.
        let give_up = now_100ns() + tick;
        while !enc.ready() && now_100ns() < give_up {
            if !pacer.sleep(5_000) {
                return Ok(());
            }
            enc.pump(ctx)?;
        }
        let now = now_100ns();
        if enc.ready() {
            src.convert(gpu, enc)?;
            enc.submit(pts)?;
            last_submit = now;
            frames += 1;
        } else {
            ctx.stats.dropped.fetch_add(1, Relaxed);
        }
        due = if now - due > tick { now + tick } else { due + tick };

        if frames == 120 {
            alloc_base = alloc_meter::thread_count();
            ctx.stats.clear_error();
        } else if frames > 120 {
            ctx.stats.hot_allocs.store(alloc_meter::thread_count() - alloc_base, Relaxed);
        } else if frames == 1 {
            ctx.stats.clear_error();
        }
    }
}

/// Build the GPU device and encoder with a candidate configuration, without touching the live engine.
pub fn validate(cfg: &Config) -> Result<String> {
    let _com = crate::win::ComGuard::mta();
    start_media_foundation()?;
    let gpu = Gpu::open(&cfg.capture.monitor)?;
    let (w, h) = if cfg.capture.width != 0 {
        (cfg.capture.width, cfg.capture.height)
    } else {
        let d = unsafe { gpu.output.GetDesc()? }.DesktopCoordinates;
        ((d.right - d.left) as u32 & !1, (d.bottom - d.top) as u32 & !1)
    };
    let e = Encoder::open(&gpu, cfg, w, h)?;
    Ok(format!("{} at {w}x{h}, {} fps", e.name, cfg.capture.fps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_sets_are_extracted_from_annex_b() {
        let au = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9];
        assert_eq!(parameter_sets(&au, NativeCodec::H264), [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3]);
        let au = [0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1];
        assert_eq!(parameter_sets(&au, NativeCodec::Hevc), [0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x44, 1]);
        assert!(parameter_sets(&[0, 0, 1, 0x41, 5], NativeCodec::H264).is_empty());
    }

    #[test]
    fn letterbox_keeps_aspect() {
        let r = letterbox(1440, 1080, 1920, 1080);
        assert_eq!((r.left, r.top, r.right, r.bottom), (240, 0, 1680, 1080));
        let r = letterbox(2164, 1080, 2164, 1080);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 2164, 1080));
        let r = letterbox(1080, 1920, 1920, 1080);
        assert_eq!((r.right - r.left, r.bottom - r.top), (606, 1080));
    }

    #[test]
    fn pointer_shapes_decode() {
        // 8x1 monochrome: AND mask 0b01100000, XOR mask 0b10100000.
        let (h, n, i) = decode_pointer(1, 8, 2, 1, &[0b0110_0000, 0b1010_0000]).unwrap();
        let i = i.unwrap();
        assert_eq!(h, 1);
        assert_eq!(&n[0..4], [255; 4]); // AND 0, XOR 1: white
        assert_eq!((&n[4..8], &i[4..8]), (&[0u8; 4][..], &[0u8; 4][..])); // AND 1, XOR 0: transparent
        assert_eq!(&i[8..12], [255; 4]); // AND 1, XOR 1: invert
        assert_eq!(&n[12..16], [0, 0, 0, 255]); // AND 0, XOR 0: black
        let (_, n, i) = decode_pointer(4, 2, 1, 8, &[1, 2, 3, 0, 9, 9, 9, 255]).unwrap();
        assert_eq!(n, [1, 2, 3, 255, 0, 0, 0, 0]);
        assert_eq!(&i.unwrap()[4..], [9, 9, 9, 255]);
        assert!(decode_pointer(2, 32, 32, 128, &[0; 10]).is_none());
    }

    #[test]
    fn rotation_maps_corners_onto_the_surface() {
        // 1024x768 surface showing a 768x1024 portrait desktop.
        let (w, h) = (1024.0, 768.0);
        assert_eq!(desktop_to_surface(DXGI_MODE_ROTATION_ROTATE90, w, h, 0.0, 0.0), (0.0, 768.0));
        assert_eq!(desktop_to_surface(DXGI_MODE_ROTATION_ROTATE270, w, h, 0.0, 0.0), (1024.0, 0.0));
        assert_eq!(desktop_to_surface(DXGI_MODE_ROTATION_ROTATE180, w, h, 0.0, 0.0), (1024.0, 768.0));
        assert_eq!(desktop_to_surface(DXGI_MODE_ROTATION_IDENTITY, w, h, 5.0, 6.0), (5.0, 6.0));
    }
}
