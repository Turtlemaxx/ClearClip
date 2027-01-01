//! WASAPI loopback + microphone capture, mixed on the QPC timeline and encoded to AAC.
//!
//! Loopback delivers *nothing* while the system is silent, so audio is placed by timestamp instead of
//! by arrival: gaps simply stay silent, and a fixed latency decides when a block is complete.
//!
//! Track 0 is the finished mix. Next to it, every app and the microphone get a track of their own, so
//! the editor can leave one out later. Windows captures a single process for that ("process loopback").

use super::{
    Stats, affinity, game,
    native_capture::start_media_foundation,
    ring_buffer::{AudioInfo, RingBuffer, StreamKind},
};
use crate::{
    config::Audio,
    win::{self, ComGuard, Handle, now_100ns},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::HashMap,
    mem::ManuallyDrop,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};
use windows::{
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Media::{Audio::*, MediaFoundation::*},
        System::{
            Com::{StructuredStorage::*, *},
            Diagnostics::ToolHelp::*,
            Threading::*,
            Variant::VT_BLOB,
        },
    },
    core::{HSTRING, Interface, PWSTR},
};
use windows_core::implement;

const SEC: i64 = 10_000_000;
const FRAME: usize = 1024;
/// How long to wait for late packets before a block is mixed down.
const LATENCY: i64 = SEC * 8 / 100;
/// The audio thread looks at all sources this often. Waking for every packet of every source would cost
/// several hundred wake-ups per second, and the WASAPI buffers of whole devices hold 200 ms anyway.
const POLL_MS: u32 = 30;
/// Listening to a single app is less forgiving: Windows keeps three packets of 10 ms, whatever buffer size
/// is asked for, and drops the rest without a word. Measured: 30 ms loses 1 %, 15 ms loses nothing.
const POLL_APPS_MS: u32 = 10;
/// Windows stamps the sound of a single app two engine periods earlier than the same sound in the
/// device's output. Measured: 17 to 23 ms.
const APP_LEAD: i64 = SEC / 50;
/// A stereo AAC-LC frame without any spectral data. The encoder would pad its own silence to full size.
const SILENCE: [u8; 6] = [0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];

/// Single-source tracks that can exist at the same time. Further apps share the last one.
pub const MAX_TRACKS: usize = 10;
const MIX: u32 = 0;
const MIC: u32 = 1;
const DESKTOP: u32 = 2;
const OTHERS: u32 = 3;
const FIRST_APP: u32 = 4;
/// Blocks without sound after which a track stops being encoded. Longer than the encoder's delay.
const TAIL: u32 = 8;

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

unsafe fn take_string(p: PWSTR) -> String {
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0.cast()));
        s
    }
}

fn device_name(d: &IMMDevice) -> String {
    unsafe {
        d.OpenPropertyStore(STGM_READ)
            .and_then(|s| s.GetValue(&PKEY_Device_FriendlyName))
            .and_then(|v| PropVariantToStringAlloc(&v))
            .map(|p| take_string(p))
            .unwrap_or_else(|_| "Audio device".into())
    }
}

/// Active devices: playback endpoints (for loopback) or microphones.
pub fn devices(mic: bool) -> Vec<Device> {
    let _com = ComGuard::mta();
    let list = || -> windows::core::Result<Vec<Device>> {
        unsafe {
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let c = e.EnumAudioEndpoints(if mic { eCapture } else { eRender }, DEVICE_STATE_ACTIVE)?;
            (0..c.GetCount()?)
                .map(|i| {
                    let d = c.Item(i)?;
                    Ok(Device { id: take_string(d.GetId()?), name: device_name(&d) })
                })
                .collect()
        }
    };
    list().unwrap_or_default()
}

/// The clock all tracks share. A track is a ring of stereo samples addressed by absolute frame number.
struct Mixer {
    rate: i64,
    base: i64,
    frames: i64,
    emitted: i64,
}

impl Mixer {
    fn new(rate: u32, now: i64) -> Self {
        Self { rate: rate.into(), base: now, frames: rate.into(), emitted: 0 }
    }
    fn track(&self) -> Vec<f32> {
        vec![0.0; self.frames as usize * 2]
    }
    fn frame_at(&self, pts: i64) -> i64 {
        (i128::from(pts - self.base) * i128::from(self.rate) / i128::from(SEC)) as i64
    }
    fn pts_of(&self, frame: i64) -> i64 {
        self.base + (i128::from(frame) * i128::from(SEC) / i128::from(self.rate)) as i64
    }

    /// First frame of a packet. `cursor` is where the source's previous packet ended; timestamps that are
    /// off by more than `jitter_ms` mean that something is missing in between.
    fn place(&self, cursor: &mut Option<i64>, pts: i64, frames: usize, jitter_ms: i64) -> i64 {
        let want = self.frame_at(pts);
        let start = match *cursor {
            // Consecutive packets are laid end to end, so timestamp jitter never causes clicks. The
            // sound card's clock drifts against QPC though, so lean back by one frame at a time.
            Some(c) if (c - want).abs() < self.rate * jitter_ms / 1000 => {
                let slack = self.rate * 3 / 1000;
                c + i64::from(want - c > slack) - i64::from(c - want > slack)
            }
            _ => want,
        };
        *cursor = Some(start + frames as i64);
        start
    }

    fn add(&self, track: &mut [f32], start: i64, data: &[f32], gain: f32) {
        for (at, s) in (start..).zip(data.as_chunks::<2>().0) {
            if at >= self.emitted && at < self.emitted + self.frames {
                let i = (at % self.frames) as usize * 2;
                track[i] += s[0] * gain;
                track[i + 1] += s[1] * gain;
            }
        }
    }

    /// The first frame of the next block that lies `LATENCY` in the past. The flag says that time has
    /// jumped, so every track has to be cleared.
    fn next(&mut self, now: i64) -> Option<(i64, bool)> {
        let ready = self.frame_at(now - LATENCY);
        // The PC slept or the thread stalled: skip the hole instead of encoding minutes of silence.
        let jump = ready - self.emitted > self.frames - FRAME as i64;
        if jump {
            self.emitted = ready - FRAME as i64;
        }
        if self.emitted + FRAME as i64 > ready {
            return None;
        }
        self.emitted += FRAME as i64;
        Some((self.emitted - FRAME as i64, jump))
    }

    /// Move one block out of a track. Returns whether it contains any sound.
    fn read(&self, track: &mut [f32], frame: i64, out: &mut [i16; FRAME * 2]) -> bool {
        let mut any = 0;
        for (k, o) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let i = ((frame + k as i64) % self.frames) as usize * 2;
            for (o, s) in o.iter_mut().zip(&mut track[i..i + 2]) {
                *o = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                any |= *o;
                *s = 0.0;
            }
        }
        any != 0
    }
}

/// The Microsoft AAC encoder MFT (synchronous, raw AAC-LC output).
struct Aac {
    mft: IMFTransform,
    inputs: Vec<IMFSample>,
    next: usize,
    output: IMFSample,
    rate: u32,
}

/// The encoder accepts exactly four bitrates.
pub fn aac_bytes_per_sec(kbps: u32) -> u32 {
    [12_000u32, 16_000, 20_000, 24_000].into_iter().min_by_key(|b| (b * 8 / 1000).abs_diff(kbps)).unwrap_or(20_000)
}

impl Aac {
    fn new(rate: u32, kbps: u32) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)
                .context("the Windows AAC encoder is missing (install the Media Feature Pack on N editions)")?;
            let (i, o) = (MFCreateMediaType()?, MFCreateMediaType()?);
            for (t, sub) in [(&i, &MFAudioFormat_PCM), (&o, &MFAudioFormat_AAC)] {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, sub)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            }
            i.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            i.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * 4)?;
            o.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, aac_bytes_per_sec(kbps))?;
            o.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            mft.SetInputType(0, &i, 0)?;
            mft.SetOutputType(0, &o, 0)?;
            let make = |n: u32| -> Result<IMFSample> {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(n)?)?;
                Ok(s)
            };
            let output = make(mft.GetOutputStreamInfo(0)?.cbSize.max(8192))?;
            let inputs = (0..4).map(|_| make(FRAME as u32 * 4)).collect::<Result<_>>()?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self { mft, inputs, next: 0, output, rate })
        }
    }

    fn info(&self) -> AudioInfo {
        // AudioSpecificConfig: AAC-LC, frequency index, 2 channels.
        let freq: u8 = if self.rate == 44_100 { 4 } else { 3 };
        AudioInfo {
            codec_private: vec![2 << 3 | freq >> 1, (freq & 1) << 7 | 2 << 3],
            sample_rate: self.rate,
            channels: 2,
            ..Default::default()
        }
    }

    fn encode(&mut self, pcm: &[i16; FRAME * 2], pts: i64, mut sink: impl FnMut(&[u8], i64, i64) -> Result<()>) -> Result<()> {
        let dur = FRAME as i64 * SEC / i64::from(self.rate);
        unsafe {
            let s = &self.inputs[self.next];
            self.next = (self.next + 1) % self.inputs.len();
            let b = s.GetBufferByIndex(0)?;
            let mut p = std::ptr::null_mut();
            b.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr().cast::<u8>(), p, size_of_val(pcm));
            b.Unlock()?;
            b.SetCurrentLength(size_of_val(pcm) as u32)?;
            s.SetSampleTime(pts)?;
            s.SetSampleDuration(dur)?;
            self.mft.ProcessInput(0, s, 0)?;
            loop {
                self.output.GetBufferByIndex(0)?.SetCurrentLength(0)?;
                let mut o =
                    [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(self.output.clone())), ..Default::default() }];
                let mut st = 0;
                let r = self.mft.ProcessOutput(0, &mut o, &mut st);
                drop(ManuallyDrop::take(&mut o[0].pSample));
                drop(ManuallyDrop::take(&mut o[0].pEvents));
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
                let t = self.output.GetSampleTime()?;
                let b = self.output.GetBufferByIndex(0)?;
                let (mut p, mut n) = (std::ptr::null_mut(), 0);
                b.Lock(&mut p, None, Some(&mut n))?;
                let r = if n > 0 { sink(std::slice::from_raw_parts(p, n as usize), t, dur) } else { Ok(()) };
                b.Unlock()?;
                r?;
            }
        }
    }
}

/// What a source listens to.
#[derive(Clone, Copy, PartialEq)]
enum From {
    Output,
    Microphone,
    /// Everything one process and its children play.
    App(u32),
}

struct Source {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    _ev: Handle,
    from: From,
    id: String,
    follow_default: bool,
    /// Track of its own, and whether it is part of the mix.
    track: Option<u32>,
    mixed: bool,
    gain: f32,
    cursor: Option<i64>,
    name: String,
}

fn find_device(en: &IMMDeviceEnumerator, mic: bool, id: &str) -> Result<(IMMDevice, bool)> {
    unsafe {
        if !id.is_empty()
            && let Ok(d) = en.GetDevice(&HSTRING::from(id))
            && d.GetState()? == DEVICE_STATE_ACTIVE
        {
            return Ok((d, false));
        }
        // A chosen device that is unplugged falls back to the default until it returns.
        Ok((en.GetDefaultAudioEndpoint(if mic { eCapture } else { eRender }, eConsole)?, true))
    }
}

fn stereo(rate: u32) -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: 2,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Arc<Handle>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>) -> windows_core::Result<()> {
        self.0.set();
        Ok(())
    }
}

/// Told by Windows when an app opens its first sound stream.
#[implement(IAudioSessionNotification)]
struct NewSession(Arc<AtomicBool>);
impl IAudioSessionNotification_Impl for NewSession_Impl {
    fn OnSessionCreated(&self, _: windows_core::Ref<IAudioSessionControl>) -> windows_core::Result<()> {
        self.0.store(true, Relaxed);
        Ok(())
    }
}

/// The apps of one output device. Announcements end when this is dropped.
struct Sessions {
    output: String,
    manager: IAudioSessionManager2,
    news: IAudioSessionNotification,
}
impl Sessions {
    fn new(en: &IMMDeviceEnumerator, output: &str, created: &Arc<AtomicBool>) -> windows::core::Result<Self> {
        unsafe {
            let manager: IAudioSessionManager2 = en.GetDevice(&HSTRING::from(output))?.Activate(CLSCTX_ALL, None)?;
            let news: IAudioSessionNotification = NewSession(created.clone()).into();
            manager.RegisterSessionNotification(&news)?;
            Ok(Self { output: output.to_string(), manager, news })
        }
    }
}
impl Drop for Sessions {
    fn drop(&mut self) {
        unsafe { _ = self.manager.UnregisterSessionNotification(&self.news) };
    }
}

/// An audio client that hears only `pid` and its child processes. Needs Windows 10 build 20348 or later.
fn process_client(pid: u32) -> Result<IAudioClient> {
    let mut p = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    unsafe {
        // The blob points at our stack, so the PROPVARIANT must never be cleared.
        let mut v = ManuallyDrop::new(PROPVARIANT::default());
        let inner = &mut *v.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB { cbSize: size_of_val(&p) as u32, pBlobData: (&raw mut p).cast() };
        let done = Arc::new(Handle::event(true)?);
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(done.clone()).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const *v),
            &handler,
        )?;
        if !done.wait(1000) {
            bail!("Windows did not answer");
        }
        let (mut hr, mut client) = (windows::core::HRESULT(0), None);
        op.GetActivateResult(&mut hr, &mut client)?;
        hr.ok()?;
        Ok(client.context("no audio client")?.cast()?)
    }
}

impl Source {
    fn open(en: &IMMDeviceEnumerator, mic: bool, id: &str, gain_db: f32, rate: u32) -> Result<Self> {
        let (dev, follow_default) = find_device(en, mic, id)?;
        let mut flags =
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if !mic {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        let from = if mic { From::Microphone } else { From::Output };
        let mut s = Self::start(|| unsafe { Ok(dev.Activate(CLSCTX_ALL, None)?) }, flags, rate, from)?;
        s.id = unsafe { take_string(dev.GetId()?) };
        s.follow_default = follow_default;
        s.gain = 10f32.powf(gain_db / 20.0);
        s.mixed = true;
        s.name = device_name(&dev);
        Ok(s)
    }

    fn app(pid: u32, track: u32, name: &str, gain_db: f32, rate: u32) -> Result<Self> {
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        let mut s = Self::start(|| process_client(pid), flags, rate, From::App(pid))?;
        s.track = Some(track);
        s.gain = 10f32.powf(gain_db / 20.0);
        s.name = name.to_string();
        Ok(s)
    }

    fn start(activate: impl Fn() -> Result<IAudioClient>, flags: u32, rate: u32, from: From) -> Result<Self> {
        let fmt = stereo(rate);
        unsafe {
            // Ask for 200 ms so a busy E-core cannot overrun the buffer. The docs describe 0 for shared
            // event mode, so fall back to that if a driver insists.
            let mut client = activate()?;
            if client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, SEC / 5, 0, &fmt, None).is_err() {
                client = activate()?;
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &fmt, None).context("WASAPI refused the format")?;
            }
            let ev = Handle::event(false)?;
            client.SetEventHandle(ev.0)?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                _ev: ev,
                from,
                id: String::new(),
                follow_default: false,
                track: None,
                mixed: false,
                gain: 1.0,
                cursor: None,
                name: String::new(),
            })
        }
    }

    fn drain(&mut self, mixer: &Mixer, mix: &mut [f32], tracks: &mut [Track]) -> windows::core::Result<()> {
        // Devices stamp packets with some jitter, while the stamps of single apps are exact.
        let (jitter, lead) = if matches!(self.from, From::App(_)) { (5, APP_LEAD) } else { (30, 0) };
        let mut own = tracks.iter_mut().find(|t| Some(t.id) == self.track);
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut p, mut n, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0u64);
                self.capture.GetBuffer(&mut p, &mut n, &mut flags, None, Some(&mut qpc))?;
                // pu64QPCPosition is already in 100 ns units.
                let pts = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || qpc == 0 {
                    now_100ns() - i64::from(n) * SEC / mixer.rate
                } else {
                    qpc as i64 + lead
                };
                let start = mixer.place(&mut self.cursor, pts, n as usize, jitter);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !p.is_null() {
                    let data = std::slice::from_raw_parts(p.cast::<f32>(), n as usize * 2);
                    if self.mixed {
                        mixer.add(mix, start, data, self.gain);
                    }
                    if let Some(t) = &mut own {
                        mixer.add(&mut t.samples, start, data, self.gain);
                    }
                }
                self.capture.ReleaseBuffer(n)?;
            }
        }
        Ok(())
    }

    /// True if Windows now routes audio to a different default device.
    fn moved(&self, en: &IMMDeviceEnumerator) -> bool {
        self.follow_default
            && unsafe {
                en.GetDefaultAudioEndpoint(if self.from == From::Microphone { eCapture } else { eRender }, eConsole)
                    .and_then(|d| d.GetId())
                    .map(|p| take_string(p) != self.id)
                    .unwrap_or(false)
            }
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        unsafe { _ = self.client.Stop() };
    }
}

/// A single-source track while it is in use.
struct Track {
    id: u32,
    samples: Vec<f32>,
    /// Exists only while there is something to hear, so silent apps cost no encoding at all.
    aac: Option<Aac>,
    quiet: u32,
    /// When it was last heard.
    heard: i64,
}

/// Track ids and names. They outlive a session, because packets of old tracks may still be in the ring.
struct Names {
    next: u32,
    /// Id, program file in lower case, display name.
    list: Vec<(u32, String, String)>,
}
impl Names {
    fn new() -> Self {
        let fixed = [(MIC, "Microphone"), (DESKTOP, "Desktop"), (OTHERS, "Other apps")];
        Self { next: FIRST_APP, list: fixed.map(|(i, n)| (i, String::new(), n.to_string())).to_vec() }
    }
    fn of_app(&mut self, path: &str, name: String) -> u32 {
        if let Some(e) = self.list.iter_mut().find(|e| e.1 == path) {
            e.2 = name;
            return e.0;
        }
        self.list.push((self.next, path.to_string(), name));
        if self.list.len() > 64 {
            self.list.remove(3);
        }
        self.next += 1;
        self.next - 1
    }
    fn publish(&self) -> Vec<(u32, String)> {
        self.list.iter().map(|e| (e.0, e.2.clone())).collect()
    }
}

/// Processes that have an audio session on this output. Most are silent at any given moment, but
/// listening early means that their first sound is not missed.
fn playing(sessions: &IAudioSessionManager2) -> windows::core::Result<Vec<u32>> {
    let mut v = Vec::new();
    unsafe {
        let list = sessions.GetSessionEnumerator()?;
        for i in 0..list.GetCount()? {
            let Ok(c) = list.GetSession(i).and_then(|c| c.cast::<IAudioSessionControl2>()) else { continue };
            let gone = c.GetState().is_ok_and(|s| s == AudioSessionStateExpired);
            // S_OK means "yes, this is the Windows sounds session", which belongs to no process.
            if gone || c.IsSystemSoundsSession().0 == 0 {
                continue;
            }
            v.extend(c.GetProcessId().ok().filter(|p| *p != 0 && *p != std::process::id()));
        }
    }
    v.sort_unstable();
    v.dedup();
    Ok(v)
}

/// Parent of every running process.
fn parents() -> HashMap<u32, u32> {
    let mut m = HashMap::new();
    unsafe {
        let Ok(h) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return m };
        let h = Handle(h);
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut r = Process32FirstW(h.0, &mut e);
        while r.is_ok() {
            m.insert(e.th32ProcessID, e.th32ParentProcessID);
            r = Process32NextW(h.0, &mut e);
        }
    }
    m
}

/// Choose what to listen to so that nothing is heard twice. Listening to a process includes its children:
/// a child of the same program is already covered, and a launcher is left out while its game plays.
fn without_overlap(apps: &[(u32, String)], is_ancestor: impl Fn(u32, u32) -> bool) -> Vec<(u32, String)> {
    let launcher = |a: &(u32, String)| apps.iter().any(|b| b.1 != a.1 && is_ancestor(a.0, b.0));
    let rest: Vec<_> = apps.iter().filter(|a| !launcher(a)).collect();
    rest.iter().filter(|b| !rest.iter().any(|a| a.1 == b.1 && is_ancestor(a.0, b.0))).map(|a| (*a).clone()).collect()
}

fn ancestry() -> impl Fn(u32, u32) -> bool {
    let parent = parents();
    move |a, mut b| {
        for _ in 0..32 {
            let Some(&p) = parent.get(&b).filter(|p| **p != 0 && **p != b) else { return false };
            // Windows reuses process ids, so a "parent" that is younger than its child is a stranger.
            if let (Some(x), Some(y)) = (win::process_started(p), win::process_started(b))
                && x > y
            {
                return false;
            }
            if p == a {
                return true;
            }
            b = p;
        }
        false
    }
}

pub fn run(cfg: &Audio, pin: bool, game: Option<&game::Target>, ring: &Arc<RingBuffer>, stats: &Stats, stop: &Handle) {
    affinity::pin_current_thread(pin);
    affinity::set_thread_qos(affinity::Qos::High);
    unsafe { _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    let _com = ComGuard::mta();
    let mut names = Names::new();
    while !stop.is_set() {
        if let Err(e) = session(cfg, game, &mut names, ring, stats, stop) {
            tracing::error!("audio failed: {e:#}");
            stats.set_audio(format!("Audio error: {e:#}"));
            stop.wait(2000);
        }
    }
}

/// Follows the apps that play sound and keeps one source per app open.
struct Apps {
    gain_db: f32,
    rate: u32,
    sessions: Option<Sessions>,
    /// Set when a new app has started to play.
    created: Arc<AtomicBool>,
    seen: Vec<u32>,
    sources: Vec<Source>,
}
impl Apps {
    fn refresh(&mut self, en: &IMMDeviceEnumerator, output: &str, game: Option<&game::Target>, names: &mut Names) -> Result<()> {
        if self.sessions.as_ref().is_none_or(|s| s.output != output) {
            self.sessions = None;
            self.sessions = Some(Sessions::new(en, output, &self.created)?);
        }
        let Some(s) = &self.sessions else { return Ok(()) };
        let pids = playing(&s.manager)?;
        if pids == self.seen {
            return Ok(());
        }
        let apps: Vec<_> = pids.iter().filter_map(|p| Some((*p, win::process_path(*p)?.to_lowercase()))).collect();
        let want = without_overlap(&apps, ancestry());
        self.sources.retain(|s| want.iter().any(|w| s.from == From::App(w.0)));
        let playing = game.and_then(game::Target::get);
        for (pid, path) in want {
            if self.sources.iter().any(|s| s.from == From::App(pid)) {
                continue;
            }
            // `javaw.exe` and friends say little, so a game goes by the title of its window.
            let name = playing.as_ref().filter(|g| g.pid == pid).map_or_else(|| win::program_name(&path), game::Window::name);
            let mut track = names.of_app(&path, name.clone());
            let mut open: Vec<_> = self.sources.iter().filter_map(|s| s.track).collect();
            open.sort_unstable();
            open.dedup();
            if !open.contains(&track) && open.len() >= MAX_TRACKS - 2 {
                track = OTHERS;
            }
            match Source::app(pid, track, &name, self.gain_db, self.rate) {
                Ok(s) => self.sources.push(s),
                Err(e) => tracing::warn!("cannot listen to {name} alone: {e:#}"),
            }
        }
        self.seen = pids;
        Ok(())
    }
}

fn session(
    cfg: &Audio,
    game: Option<&game::Target>,
    names: &mut Names,
    ring: &Arc<RingBuffer>,
    stats: &Stats,
    stop: &Handle,
) -> Result<()> {
    start_media_foundation()?;
    let en: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let mut aac = Aac::new(cfg.sample_rate, cfg.bitrate_kbps)?;
    let mut info = aac.info();
    info.silence = SILENCE.to_vec();
    info.tracks = names.publish();
    ring.set_audio_info(info.clone());
    let mut mixer = Mixer::new(cfg.sample_rate, now_100ns());
    let mut mix = mixer.track();
    let wanted = [
        cfg.system.then_some((false, cfg.system_device.as_str(), cfg.system_gain_db)),
        cfg.mic.then_some((true, cfg.mic_device.as_str(), cfg.mic_gain_db)),
    ];
    if wanted.iter().all(Option::is_none) {
        bail!("no audio source is enabled");
    }
    // Windows versions that cannot capture one app still get the desktop and the microphone apart.
    let per_app = cfg.separate && cfg.system && process_client(std::process::id()).is_ok();
    let mut sources: [Option<Source>; 2] = [None, None];
    let (gain_db, rate) = (cfg.system_gain_db, cfg.sample_rate);
    let mut apps = Apps { gain_db, rate, sessions: None, created: Arc::default(), seen: vec![], sources: vec![] };
    let mut tracks: Vec<Track> = Vec::new();
    let mut next_check = 0;
    let mut shown = String::new();
    let mut pcm = [0i16; FRAME * 2];
    while !stop.is_set() {
        let now = now_100ns();
        if now >= next_check || apps.created.swap(false, Relaxed) {
            next_check = now + SEC;
            for (slot, want) in sources.iter_mut().zip(&wanted) {
                let Some((mic, id, gain)) = want else { continue };
                if slot.as_ref().is_some_and(|s| s.moved(&en)) {
                    *slot = None;
                }
                if slot.is_none() {
                    *slot = Source::open(&en, *mic, id, *gain, cfg.sample_rate)
                        .inspect_err(|e| tracing::warn!("audio source unavailable: {e:#}"))
                        .ok();
                    if let Some(s) = slot {
                        s.track = match *mic {
                            true => cfg.separate.then_some(MIC),
                            false => (cfg.separate && !per_app).then_some(DESKTOP),
                        };
                    }
                }
            }
            if let (true, Some(out)) = (per_app, &sources[0])
                && let Err(e) = apps.refresh(&en, &out.id, game, names)
            {
                tracing::warn!("cannot list the apps that play sound: {e:#}");
            }
            let all = || sources.iter().flatten().chain(&apps.sources);
            tracks.retain(|t| all().any(|s| s.track == Some(t.id)));
            for id in all().filter_map(|s| s.track).collect::<Vec<_>>() {
                if !tracks.iter().any(|t| t.id == id) {
                    tracks.push(Track { id, samples: mixer.track(), aac: None, quiet: TAIL, heard: 0 });
                }
            }
            let published = names.publish();
            if published != info.tracks {
                info.tracks = published;
                ring.set_audio_info(info.clone());
            }
            let text = describe(&sources, &tracks, names, now);
            if text != shown {
                stats.set_audio(text.clone());
                shown = text;
            }
        }
        if stop.wait(if apps.sources.is_empty() { POLL_MS } else { POLL_APPS_MS }) {
            break;
        }
        for slot in &mut sources {
            if let Some(s) = slot
                && let Err(e) = s.drain(&mixer, &mut mix, &mut tracks)
            {
                tracing::info!("audio device changed: {e}");
                *slot = None;
                next_check = 0;
            }
        }
        apps.sources.retain_mut(|s| {
            let r = s.drain(&mixer, &mut mix, &mut tracks);
            if let Err(e) = &r {
                tracing::info!("{} stopped playing: {e}", s.name);
                apps.seen.clear();
            }
            r.is_ok()
        });
        while let Some((frame, jump)) = mixer.next(now_100ns()) {
            if jump {
                mix.fill(0.0);
                tracks.iter_mut().for_each(|t| t.samples.fill(0.0));
            }
            let pts = mixer.pts_of(frame);
            mixer.read(&mut mix, frame, &mut pcm);
            // The encoder's own timestamps already account for its priming delay (see the unit test).
            aac.encode(&pcm, pts, |data, t, dur| ring.push(data, t, dur, false, StreamKind::Audio, MIX))?;
            for t in &mut tracks {
                let loud = mixer.read(&mut t.samples, frame, &mut pcm);
                t.quiet = if loud { 0 } else { t.quiet.saturating_add(1) };
                if loud {
                    t.heard = pts;
                }
                if t.quiet > TAIL {
                    t.aac = None;
                    continue;
                }
                if t.aac.is_none() {
                    t.aac = Some(Aac::new(cfg.sample_rate, cfg.bitrate_kbps)?);
                }
                if let Some(a) = &mut t.aac {
                    a.encode(&pcm, pts, |data, at, dur| ring.push(data, at, dur, false, StreamKind::Audio, t.id))?;
                }
            }
        }
    }
    Ok(())
}

/// One line for the settings page: the devices, and the apps heard within the last 30 seconds.
fn describe(sources: &[Option<Source>; 2], tracks: &[Track], names: &Names, now: i64) -> String {
    let devices: Vec<_> = sources.iter().flatten().map(|s| s.name.as_str()).collect();
    if devices.is_empty() {
        return "No audio device available".into();
    }
    let heard = |t: &&Track| t.heard != 0 && now - t.heard < 30 * SEC;
    let name = |t: &Track| names.list.iter().find(|n| n.0 == t.id).map(|n| n.2.as_str());
    let apps: Vec<_> = tracks.iter().filter(heard).filter_map(name).collect();
    if apps.is_empty() { devices.join(" + ") } else { format!("{}. Own lines: {}", devices.join(" + "), apps.join(", ")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_places_audio_by_timestamp_and_sums_sources() {
        let mut m = Mixer::new(48_000, 0);
        let mut t = m.track();
        let (mut a, mut b) = (None, None);
        let at = m.place(&mut a, 0, 480, 30);
        m.add(&mut t, at, &[0.25; 960], 1.0);
        let at = m.place(&mut b, 0, 480, 30);
        m.add(&mut t, at, &[0.25; 960], 2.0);
        // 100 ms hole, then more audio: the hole must stay silent.
        let at = m.place(&mut a, SEC / 10, 480, 30);
        m.add(&mut t, at, &[0.5; 960], 1.0);
        let mut out = [0i16; FRAME * 2];
        assert!(m.next(SEC / 50).is_none(), "nothing is ready before the latency has passed");
        let now = SEC / 4;
        assert_eq!(m.next(now), Some((0, false)));
        assert!(m.read(&mut t, 0, &mut out));
        assert_eq!(out[0], (0.75f32 * 32767.0) as i16);
        assert_eq!(out[2 * 500], 0);
        for i in 1..4 {
            assert_eq!(m.next(now), Some((i * 1024, false)));
            assert!(!m.read(&mut t, i * 1024, &mut out), "silence is recognised");
        }
        assert_eq!(m.next(now), Some((4096, false)));
        assert!(m.read(&mut t, 4096, &mut out)); // frames 4096..5120 contain frame 4800
        assert_eq!((out[2 * (4799 - 4096)], out[2 * (4800 - 4096)]), (0, (0.5f32 * 32767.0) as i16));
    }

    #[test]
    fn jitter_is_absorbed_and_sleep_is_skipped() {
        let mut m = Mixer::new(48_000, 0);
        let mut c = None;
        m.place(&mut c, 0, 480, 30);
        m.place(&mut c, 100_000 + 9_000, 480, 30); // 0.9 ms late
        assert_eq!(c, Some(960));
        m.place(&mut c, 200_000 + 50_000, 480, 30); // 5 ms late: lean by one frame
        assert_eq!(c, Some(1441));
        let (frame, jump) = m.next(3600 * SEC).unwrap();
        assert!(jump && m.pts_of(frame) > 3599 * SEC);
        assert!(m.next(3600 * SEC).is_none());
    }

    #[test]
    fn nothing_is_heard_twice() {
        // steam(1) -> game(2); discord(3) -> discord(4); chrome(5)
        let tree = |a: u32, b: u32| matches!((a, b), (1, 2) | (3, 4));
        let app = |p: u32, n: &str| (p, n.to_string());
        let all = [app(1, "steam"), app(2, "game"), app(3, "discord"), app(4, "discord"), app(5, "chrome")];
        assert_eq!(without_overlap(&all, tree), [app(2, "game"), app(3, "discord"), app(5, "chrome")]);
        assert_eq!(without_overlap(&all[..1], tree), [app(1, "steam")], "the launcher is heard while no game plays");
    }

    #[test]
    fn track_names_are_stable() {
        let mut n = Names::new();
        let a = n.of_app("c:\\discord.exe", "Discord".into());
        let b = n.of_app("c:\\javaw.exe", "OpenJDK".into());
        assert_eq!(n.of_app("c:\\javaw.exe", "Minecraft".into()), b);
        assert_ne!(a, b);
        let p = n.publish();
        assert!(p.contains(&(a, "Discord".into())) && p.contains(&(b, "Minecraft".into())) && p.contains(&(MIC, "Microphone".into())));
    }

    #[test]
    fn the_silent_packet_decodes_to_silence() {
        let Ok(tools) = crate::ffmpeg::probe::Tools::discover(std::path::Path::new("")) else { return };
        let dir = win::TempPath::dir("silence").unwrap();
        let (f, n) = (dir.0.join("a.aac"), SILENCE.len() as u16 + 7);
        // ADTS header: AAC-LC, 48 kHz, stereo, frame length.
        let head = [0xFF, 0xF1, 0x4C, 0x80 | (n >> 11) as u8, (n >> 3) as u8, (n << 5) as u8 | 0x1F, 0xFC];
        std::fs::write(&f, [&head[..], &SILENCE].concat().repeat(20)).unwrap();
        let mut c = win::hidden_command(&tools.ffmpeg);
        c.args(["-v", "error", "-i"]).arg(&f).args(["-f", "s16le", "pipe:1"]);
        let o = crate::ffmpeg::probe::run_limited(c, std::time::Duration::from_secs(20)).unwrap();
        assert!(o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(o.stdout.len() >= 19 * FRAME * 4 && o.stdout.iter().all(|b| *b == 0), "{}", o.stdout.len());
    }

    #[test]
    fn aac_bitrates_snap_to_supported_values() {
        assert_eq!([32, 96, 120, 160, 170, 320].map(aac_bytes_per_sec), [12_000, 12_000, 16_000, 20_000, 20_000, 24_000]);
    }

    /// Encode a click at a known time, decode it with FFmpeg, and check that it did not move.
    #[test]
    fn aac_timestamps_are_exact() {
        use super::super::{mkv, ring_buffer::*};
        let Ok(ff) = crate::ffmpeg::probe::Tools::discover(std::path::Path::new("")) else { return };
        let _com = ComGuard::mta();
        start_media_foundation().unwrap();
        let mut aac = Aac::new(48_000, 192).unwrap();
        let mut snap = Snapshot {
            audio: Some(aac.info()),
            video: vec![StreamInfo { codec_id: "V_UNCOMPRESSED".into(), width: 2, height: 2, fps: 1, ..Default::default() }],
            ..Default::default()
        };
        snap.packets.push(PacketSlot { is_keyframe: true, ..Default::default() });
        for block in 0..60usize {
            let mut pcm = [0i16; FRAME * 2];
            if block == 20 {
                pcm[2 * 300] = 30_000;
                pcm[2 * 300 + 1] = 30_000;
            }
            aac.encode(&pcm, (block * FRAME) as i64 * SEC / 48_000, |d, t, dur| {
                snap.packets.push(PacketSlot {
                    offset: snap.data.len(),
                    len: d.len() as u32,
                    pts_100ns: t,
                    duration_100ns: dur,
                    stream_kind: StreamKind::Audio,
                    ..Default::default()
                });
                snap.data.extend_from_slice(d);
                Ok(())
            })
            .unwrap();
        }
        snap.packets.retain(|p| p.pts_100ns >= 0);
        let first = snap.packets.iter().find(|p| p.stream_kind == StreamKind::Audio).unwrap().pts_100ns;
        let dir = crate::win::TempPath::dir("aac").unwrap();
        let f = dir.0.join("a.mkv");
        mkv::write(&snap, &snap.video[0], i64::MAX, &mut std::fs::File::create(&f).unwrap()).unwrap();
        let out = crate::win::hidden_command(&ff.ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&f)
            .args(["-map", "0:a", "-ac", "1", "-f", "s16le", "-"])
            .output()
            .unwrap();
        let pcm: Vec<i16> = out.stdout.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        let peak = pcm.iter().enumerate().max_by_key(|(_, v)| v.unsigned_abs()).unwrap().0 as i64;
        let at = peak + first * 48_000 / SEC;
        let want = 20 * FRAME as i64 + 300;
        println!("click at frame {at}, expected {want}");
        assert!((at - want).abs() <= 48, "audio is {} frames off", at - want);
    }
}
