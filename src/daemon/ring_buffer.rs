//! Fixed-arena replay buffer.
//!
//! One `VirtualAlloc` block holds the compressed bytes and one fixed array holds packet metadata.
//! `push` only copies bytes and moves indices, so it never touches the heap. Packets may straddle the
//! end of the arena; they are then copied in two parts, which keeps the arena 100 % usable.
//!
//! A snapshot pins its first packet, releases the lock and copies without blocking the writer. The
//! writer only ever writes into free space, so the two never touch the same bytes.

use anyhow::{Result, bail};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use windows::Win32::System::Memory::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamKind {
    #[default]
    Video,
    Audio,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PacketSlot {
    pub offset: usize,
    pub len: u32,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
    pub stream_kind: StreamKind,
    /// Video: which `StreamInfo` decodes this packet; changes when the encoder is rebuilt differently.
    /// Audio: the track, where 0 is the finished mix and the others are single sources.
    pub epoch: u32,
}

/// What a decoder needs to know about the packets of one epoch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamInfo {
    pub epoch: u32,
    /// Matroska codec id, e.g. `V_MPEG4/ISO/AVC`.
    pub codec_id: String,
    pub codec_private: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Clone, Debug, Default)]
pub struct AudioInfo {
    pub codec_private: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u32,
    /// One encoded packet of silence. Silent sources store nothing, so this fills their gaps.
    pub silence: Vec<u8>,
    /// Names of the single-source tracks, by id.
    pub tracks: Vec<(u32, String)>,
}

struct Arena {
    ptr: *mut u8,
    cap: usize,
}
// SAFETY: access is coordinated by `RingBuffer` (see module docs).
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}
impl Arena {
    fn new(cap: usize) -> Result<Self> {
        let ptr = unsafe { VirtualAlloc(None, cap, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if ptr.is_null() {
            bail!("Windows refused to reserve {} MB for the replay buffer", cap >> 20);
        }
        Ok(Self { ptr: ptr.cast(), cap })
    }
    /// SAFETY: `[off, off + src.len())` modulo `cap` must be free space owned by the caller.
    unsafe fn write(&self, off: usize, src: &[u8]) {
        let first = src.len().min(self.cap - off);
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.add(off), first);
            std::ptr::copy_nonoverlapping(src.as_ptr().add(first), self.ptr, src.len() - first);
        }
    }
    /// SAFETY: the range must hold initialised bytes that no one is writing.
    unsafe fn append_to(&self, off: usize, len: usize, out: &mut Vec<u8>) {
        let first = len.min(self.cap - off);
        unsafe {
            out.extend_from_slice(std::slice::from_raw_parts(self.ptr.add(off), first));
            out.extend_from_slice(std::slice::from_raw_parts(self.ptr, len - first));
        }
    }
}
impl Drop for Arena {
    fn drop(&mut self) {
        unsafe { _ = VirtualFree(self.ptr.cast(), 0, MEM_RELEASE) };
    }
}

struct State {
    slots: Box<[PacketSlot]>,
    /// Sequence number of the oldest live packet; `slots[seq % slots.len()]` is its slot.
    first: u64,
    next: u64,
    write: usize,
    used: usize,
    /// Packets with a sequence number at or above this may not be evicted.
    pinned: Option<u64>,
    video: Vec<StreamInfo>,
    audio: AudioInfo,
}
impl State {
    fn slot(&self, seq: u64) -> &PacketSlot {
        &self.slots[(seq % self.slots.len() as u64) as usize]
    }
}

pub struct RingBuffer {
    arena: Arena,
    state: Mutex<State>,
    unpinned: Condvar,
    snapshot_gate: Mutex<()>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RingStats {
    pub used: usize,
    pub capacity: usize,
    pub packets: usize,
    pub span_100ns: i64,
}

/// A self-contained copy of the packets that make up one clip.
#[derive(Debug, Default)]
pub struct Snapshot {
    pub data: Vec<u8>,
    /// `offset` indexes into `data`. Starts with a video keyframe.
    pub packets: Vec<PacketSlot>,
    pub video: Vec<StreamInfo>,
    pub audio: Option<AudioInfo>,
    pub end_100ns: i64,
}
impl Snapshot {
    pub fn bytes(&self, p: &PacketSlot) -> &[u8] {
        &self.data[p.offset..p.offset + p.len as usize]
    }
}

pub fn arena_bytes(bytes_per_sec: u64, duration_secs: u32) -> usize {
    let raw = (bytes_per_sec as f64 * f64::from(duration_secs + 4) * 1.25).ceil() as usize;
    raw.next_multiple_of(64 * 1024)
}

impl RingBuffer {
    pub fn new(capacity: usize, max_packets: usize) -> Result<Arc<Self>> {
        if capacity == 0 || max_packets == 0 {
            bail!("the replay buffer needs a non-zero size");
        }
        Ok(Arc::new(Self {
            arena: Arena::new(capacity)?,
            state: Mutex::new(State {
                slots: vec![PacketSlot::default(); max_packets].into_boxed_slice(),
                first: 0,
                next: 0,
                write: 0,
                used: 0,
                pinned: None,
                video: Vec::with_capacity(8),
                audio: AudioInfo::default(),
            }),
            unpinned: Condvar::new(),
            snapshot_gate: Mutex::new(()),
        }))
    }

    /// Size the arena and the slot table for a capture configuration.
    pub fn for_stream(bytes_per_sec: u64, duration_secs: u32, fps: u32, sample_rate: u32) -> Result<Arc<Self>> {
        // Slots are tiny, so there is room for the mix and every single-source track at once.
        let per_sec = fps + sample_rate.div_ceil(1024) * (1 + super::audio::MAX_TRACKS as u32);
        let packets = (f64::from(per_sec) * f64::from(duration_secs + 4) * 1.25).ceil() as usize;
        Self::new(arena_bytes(bytes_per_sec, duration_secs), packets)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_video_info(&self, info: StreamInfo) {
        let mut s = self.lock();
        let oldest = (s.first..s.next).map(|q| s.slot(q)).find(|p| p.stream_kind == StreamKind::Video).map(|p| p.epoch);
        s.video.retain(|v| v.epoch != info.epoch && oldest.is_some_and(|o| v.epoch >= o));
        s.video.push(info);
    }

    pub fn set_audio_info(&self, info: AudioInfo) {
        self.lock().audio = info;
    }

    /// When the picture of the newest video packet ends.
    pub fn video_end(&self) -> Option<i64> {
        let s = self.lock();
        let last = (s.first..s.next).rev().map(|q| s.slot(q)).find(|p| p.stream_kind == StreamKind::Video);
        last.map(|p| p.pts_100ns + p.duration_100ns)
    }

    /// Append one packet, evicting the oldest ones as needed. Never allocates.
    pub fn push(
        &self,
        data: &[u8],
        pts_100ns: i64,
        duration_100ns: i64,
        is_keyframe: bool,
        stream_kind: StreamKind,
        epoch: u32,
    ) -> Result<()> {
        if data.len() > self.arena.cap {
            bail!("packet of {} bytes does not fit in the replay buffer", data.len());
        }
        let mut s = self.lock();
        while s.used + data.len() > self.arena.cap || s.next - s.first == s.slots.len() as u64 {
            if s.pinned.is_some_and(|p| s.first >= p) {
                // A snapshot is copying exactly these bytes. It finishes within milliseconds.
                s = self.unpinned.wait(s).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            s.used -= s.slot(s.first).len as usize;
            s.first += 1;
        }
        let offset = s.write;
        // SAFETY: the eviction loop guarantees `data.len()` free bytes starting at `write`.
        unsafe { self.arena.write(offset, data) };
        let i = (s.next % s.slots.len() as u64) as usize;
        s.slots[i] = PacketSlot {
            offset,
            len: data.len() as u32,
            pts_100ns,
            duration_100ns,
            is_keyframe,
            stream_kind,
            epoch,
        };
        s.next += 1;
        s.used += data.len();
        s.write = (offset + data.len()) % self.arena.cap;
        Ok(())
    }

    pub fn stats(&self) -> RingStats {
        let s = self.lock();
        let video = |q: &u64| s.slot(*q).stream_kind == StreamKind::Video;
        let first = (s.first..s.next).find(video).map(|q| s.slot(q).pts_100ns);
        let last = (s.first..s.next).rev().find(video).map(|q| s.slot(q).pts_100ns + s.slot(q).duration_100ns);
        RingStats {
            used: s.used,
            capacity: self.arena.cap,
            packets: (s.next - s.first) as usize,
            span_100ns: last.zip(first).map_or(0, |(l, f)| l - f),
        }
    }

    /// Copy out the clip that ends at `end_100ns` and is at most `duration_100ns` long.
    ///
    /// It starts at the earliest video keyframe inside the window. If the window holds no keyframe
    /// (for example right after the screen was locked) the newest keyframe before it is used.
    pub fn snapshot(&self, duration_100ns: i64, end_100ns: i64) -> Result<Snapshot> {
        let _gate = self.snapshot_gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut packets = Vec::with_capacity(self.stats().packets + 64);

        let mut s = self.lock();
        let cutoff = end_100ns - duration_100ns;
        let key = |q: &u64| {
            let p = s.slot(*q);
            p.stream_kind == StreamKind::Video && p.is_keyframe && p.pts_100ns <= end_100ns
        };
        let start = (s.first..s.next)
            .filter(key)
            .find(|q| s.slot(*q).pts_100ns >= cutoff)
            .or_else(|| (s.first..s.next).rev().find(key));
        let Some(start) = start else {
            bail!("nothing has been captured yet");
        };
        let t0 = s.slot(start).pts_100ns;
        // Audio is pushed on its own thread, so packets that belong to the clip can sit slightly
        // before the keyframe in the ring. Back up over them.
        let mut lo = start;
        while lo > s.first && s.slot(lo - 1).pts_100ns >= t0 - 10_000_000 {
            lo -= 1;
        }
        let mut total = 0;
        for q in lo..s.next {
            let p = *s.slot(q);
            let keep = match p.stream_kind {
                StreamKind::Video => q >= start && p.pts_100ns <= end_100ns,
                StreamKind::Audio => p.pts_100ns >= t0 && p.pts_100ns <= end_100ns,
            };
            if keep {
                total += p.len as usize;
                packets.push(p);
            }
        }
        let video = s.video.clone();
        let has_audio = packets.iter().any(|p| p.stream_kind == StreamKind::Audio);
        let mut audio = has_audio.then(|| s.audio.clone());
        if let Some(a) = &mut audio {
            a.tracks.retain(|t| packets.iter().any(|p| p.stream_kind == StreamKind::Audio && p.epoch == t.0));
        }
        s.pinned = Some(lo);
        drop(s);

        let mut data = Vec::with_capacity(total);
        for p in &mut packets {
            let at = data.len();
            // SAFETY: everything from `lo` on is pinned, so these bytes cannot be overwritten.
            unsafe { self.arena.append_to(p.offset, p.len as usize, &mut data) };
            p.offset = at;
        }
        self.lock().pinned = None;
        self.unpinned.notify_all();

        packets.sort_by_key(|p| p.pts_100ns);
        Ok(Snapshot { data, packets, video, audio, end_100ns })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc_meter;

    const SEC: i64 = 10_000_000;

    fn fill(seed: u64, len: usize) -> Vec<u8> {
        (0..len).map(|i| (seed.wrapping_mul(31).wrapping_add(i as u64 * 7) % 251) as u8).collect()
    }
    fn push_v(r: &RingBuffer, n: u64, len: usize, key: bool) {
        r.push(&fill(n, len), n as i64 * SEC / 10, SEC / 10, key, StreamKind::Video, 1).unwrap();
    }

    #[test]
    fn wrap_around_preserves_every_byte() {
        let r = RingBuffer::new(1000, 64).unwrap();
        let mut straddled = false;
        for n in 0..500u64 {
            let len = 50 + (n as usize * 37) % 140;
            push_v(&r, n, len, true);
            let s = r.lock();
            let last = *s.slot(s.next - 1);
            straddled |= last.offset + last.len as usize > 1000;
            assert!(s.used <= 1000);
            drop(s);
            let snap = r.snapshot(1000 * SEC, n as i64 * SEC / 10).unwrap();
            for p in &snap.packets {
                let id = (p.pts_100ns * 10 / SEC) as u64;
                assert_eq!(snap.bytes(p), fill(id, p.len as usize));
            }
        }
        assert!(straddled, "the test never exercised a packet across the arena end");
    }

    #[test]
    fn evicts_oldest_by_bytes_and_by_slots() {
        let r = RingBuffer::new(1000, 100).unwrap();
        for n in 0..15 {
            push_v(&r, n, 100, true);
        }
        let s = r.stats();
        assert_eq!((s.packets, s.used, s.span_100ns), (10, 1000, SEC));
        assert_eq!(r.snapshot(100 * SEC, 100 * SEC).unwrap().packets[0].pts_100ns, 5 * SEC / 10);

        let r = RingBuffer::new(100_000, 8).unwrap();
        for n in 0..20 {
            push_v(&r, n, 10, true);
        }
        assert_eq!(r.stats().packets, 8);
        assert!(r.push(&vec![0; 100_001], 0, 0, true, StreamKind::Video, 1).is_err());
    }

    #[test]
    fn push_never_allocates() {
        let r = RingBuffer::new(64 * 1024, 128).unwrap();
        let data = fill(3, 1500);
        r.push(&data, 0, 1, true, StreamKind::Video, 1).unwrap();
        let before = alloc_meter::thread_count();
        for n in 0..50_000i64 {
            r.push(&data[..(n as usize % 1500) + 1], n, 1, n % 60 == 0, StreamKind::Video, 1).unwrap();
        }
        assert_eq!(alloc_meter::thread_count() - before, 0);
    }

    #[test]
    fn snapshot_starts_on_first_keyframe_in_window_with_aligned_audio() {
        let r = RingBuffer::new(1 << 20, 4096).unwrap();
        r.set_video_info(StreamInfo { epoch: 1, ..Default::default() });
        // 20 s of 10 fps video, one keyframe every 2 s, audio every 50 ms that arrives 100 ms late.
        for n in 0..200u64 {
            push_v(&r, n, 100, n % 20 == 0);
            for k in 0..2 {
                let pts = n as i64 * SEC / 10 + k * SEC / 20 - SEC / 10;
                r.push(&[1, 2, 3], pts, SEC / 20, false, StreamKind::Audio, 0).unwrap();
            }
        }
        let end = 199 * SEC / 10;
        let s = r.snapshot(5 * SEC, end).unwrap();
        let first = s.packets.iter().find(|p| p.stream_kind == StreamKind::Video).unwrap();
        // Window opens at 14.9 s, so the first keyframe inside it is at 16 s.
        assert!(first.is_keyframe);
        assert_eq!(first.pts_100ns, 16 * SEC);
        let audio: Vec<_> = s.packets.iter().filter(|p| p.stream_kind == StreamKind::Audio).collect();
        assert_eq!(audio[0].pts_100ns, 16 * SEC, "audio starts with the keyframe, including late arrivals");
        assert!(s.packets.windows(2).all(|w| w[0].pts_100ns <= w[1].pts_100ns));
        assert!(s.packets.iter().all(|p| p.pts_100ns <= end));
        // No keyframe in the window: fall back to the newest one before it.
        let s = r.snapshot(SEC / 2, end).unwrap();
        assert_eq!(s.packets[0].pts_100ns, 18 * SEC);
    }

    #[test]
    fn empty_buffer_reports_an_error() {
        let r = RingBuffer::new(1000, 10).unwrap();
        assert!(r.snapshot(SEC, SEC).is_err());
        push_v(&r, 1, 10, false);
        assert!(r.snapshot(SEC, SEC).is_err());
    }

    #[test]
    fn concurrent_writer_never_corrupts_snapshots() {
        let r = RingBuffer::new(256 * 1024, 512).unwrap();
        let w = r.clone();
        let t = std::thread::spawn(move || {
            for n in 0..60_000u64 {
                push_v(&w, n, 700 + (n as usize % 900), n % 5 == 0);
            }
        });
        let mut checked = 0;
        while !t.is_finished() {
            if let Ok(s) = r.snapshot(i64::MAX / 4, i64::MAX / 2) {
                for p in &s.packets {
                    assert_eq!(s.bytes(p), fill((p.pts_100ns * 10 / SEC) as u64, p.len as usize));
                }
                checked += s.packets.len();
            }
        }
        t.join().unwrap();
        assert!(checked > 0);
    }

    #[test]
    fn arena_formula_matches_spec() {
        let want = (1_500_000f64 * 34.0 * 1.25).ceil() as usize;
        let got = arena_bytes(1_500_000, 30);
        assert!(got >= want && got < want + 64 * 1024);
    }
}
