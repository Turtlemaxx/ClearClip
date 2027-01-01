//! Just enough Matroska (RFC 9559) to carry exact timestamps between us and FFmpeg.
//!
//! Raw Annex-B has no timestamps, so piping it into FFmpeg would flatten our variable frame rate to a
//! constant one and desync the audio. The writer feeds `ffmpeg -f matroska -i pipe:0 -c copy`; the
//! reader turns the output of the custom FFmpeg capture backend back into packets.

use super::ring_buffer::{PacketSlot, Snapshot, StreamInfo, StreamKind};
use std::io::{self, Read, Write};

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63A2;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const NAME: u32 = 0x536E;
const FLAG_DEFAULT: u32 = 0x88;
const CLUSTER: u32 = 0x1F43_B675;
const CLUSTER_TS: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;
const REFERENCE_BLOCK: u32 = 0xFB;

fn id(out: &mut Vec<u8>, v: u32) {
    let b = v.to_be_bytes();
    out.extend_from_slice(&b[v.leading_zeros() as usize / 8..]);
}
fn size(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u64 | 1 << 56).to_be_bytes());
}
fn elem(out: &mut Vec<u8>, e: u32, body: &[u8]) {
    id(out, e);
    size(out, body.len());
    out.extend_from_slice(body);
}
fn uint(out: &mut Vec<u8>, e: u32, v: u64) {
    let b = v.to_be_bytes();
    elem(out, e, &b[(v.leading_zeros() as usize / 8).min(7)..]);
}
fn string(out: &mut Vec<u8>, e: u32, v: &str) {
    elem(out, e, v.as_bytes());
}

/// Write the packets of one video epoch, plus any audio, as a streamable Matroska file.
///
/// Every packet gets its own cluster, so timestamps are plain microseconds with no 16-bit limit.
pub fn write(snap: &Snapshot, video: &StreamInfo, until_100ns: i64, w: &mut impl Write) -> io::Result<()> {
    let keep = |p: &&PacketSlot| match p.stream_kind {
        StreamKind::Video => p.epoch == video.epoch,
        StreamKind::Audio => p.pts_100ns < until_100ns,
    };
    let Some(t0) = snap.packets.iter().filter(keep).find(|p| p.stream_kind == StreamKind::Video).map(|p| p.pts_100ns)
    else {
        return Err(io::Error::other("no video packets for this stream"));
    };
    let last_video = snap.packets.iter().rposition(|p| p.stream_kind == StreamKind::Video && p.epoch == video.epoch);

    let mut h = Vec::with_capacity(1024);
    let mut b = Vec::new();
    uint(&mut b, 0x4286, 1); // EBMLVersion
    uint(&mut b, 0x42F7, 1); // EBMLReadVersion
    uint(&mut b, 0x42F2, 4); // EBMLMaxIDLength
    uint(&mut b, 0x42F3, 8); // EBMLMaxSizeLength
    string(&mut b, 0x4282, "matroska");
    uint(&mut b, 0x4287, 4); // DocTypeVersion
    uint(&mut b, 0x4285, 2); // DocTypeReadVersion
    elem(&mut h, EBML, &b);
    id(&mut h, SEGMENT);
    h.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // unknown size: streaming

    b.clear();
    uint(&mut b, TIMESTAMP_SCALE, 1000); // one tick = 1 us
    string(&mut b, 0x4D80, "ClearClip"); // MuxingApp
    string(&mut b, 0x5741, "ClearClip"); // WritingApp
    elem(&mut h, INFO, &b);

    let mut tracks = Vec::new();
    b.clear();
    uint(&mut b, 0xD7, 1); // TrackNumber
    uint(&mut b, 0x73C5, 1); // TrackUID
    uint(&mut b, 0x83, 1); // TrackType: video
    uint(&mut b, 0x9C, 0); // FlagLacing
    string(&mut b, CODEC_ID, &video.codec_id);
    elem(&mut b, CODEC_PRIVATE, &video.codec_private);
    uint(&mut b, 0x23_E383, 1_000_000_000 / u64::from(video.fps.max(1))); // DefaultDuration
    let mut v = Vec::new();
    uint(&mut v, PIXEL_WIDTH, u64::from(video.width));
    uint(&mut v, PIXEL_HEIGHT, u64::from(video.height));
    let mut c = Vec::new();
    uint(&mut c, 0x55B1, 1); // MatrixCoefficients: BT.709
    uint(&mut c, 0x55B9, 1); // Range: broadcast
    uint(&mut c, 0x55BA, 1); // TransferCharacteristics: BT.709
    uint(&mut c, 0x55BB, 1); // Primaries: BT.709
    elem(&mut v, 0x55B0, &c);
    elem(&mut b, VIDEO, &v);
    elem(&mut tracks, TRACK_ENTRY, &b);
    let names = snap.audio.iter().flat_map(|a| std::iter::once("").chain(a.tracks.iter().map(|t| t.1.as_str())).map(move |n| (a, n)));
    for (n, (a, name)) in (2u64..).zip(names) {
        b.clear();
        uint(&mut b, 0xD7, n);
        uint(&mut b, 0x73C5, n);
        uint(&mut b, 0x83, 2); // TrackType: audio
        uint(&mut b, FLAG_DEFAULT, u64::from(n == 2));
        string(&mut b, NAME, if n == 2 { "Everything" } else { name });
        uint(&mut b, 0x9C, 0);
        string(&mut b, CODEC_ID, "A_AAC");
        elem(&mut b, CODEC_PRIVATE, &a.codec_private);
        uint(&mut b, 0x23_E383, 1024 * 1_000_000_000 / u64::from(a.sample_rate.max(1)));
        let mut v = Vec::new();
        elem(&mut v, 0xB5, &f64::from(a.sample_rate).to_be_bytes()); // SamplingFrequency
        uint(&mut v, 0x9F, u64::from(a.channels)); // Channels
        elem(&mut b, 0xE1, &v);
        elem(&mut tracks, TRACK_ENTRY, &b);
    }
    elem(&mut h, TRACKS, &tracks);
    w.write_all(&h)?;

    // The packets of each single-source track, as peekable queues.
    let mut lanes: Vec<_> = snap
        .audio
        .iter()
        .flat_map(|a| &a.tracks)
        .map(|t| snap.packets.iter().filter(move |p| p.stream_kind == StreamKind::Audio && p.epoch == t.0).peekable())
        .collect();
    let half = snap.audio.as_ref().map_or(0, |a| 512 * 10_000_000 / i64::from(a.sample_rate.max(1)));

    let (mut head, mut block) = (Vec::with_capacity(64), Vec::with_capacity(64));
    for (i, p) in snap.packets.iter().enumerate() {
        let single = p.stream_kind == StreamKind::Audio && p.epoch != 0;
        if single || !keep(&p) || p.pts_100ns < t0 {
            continue;
        }
        let data = snap.bytes(p);
        let track = if p.stream_kind == StreamKind::Video { 0x81 } else { 0x82 };
        let key = p.is_keyframe || p.stream_kind == StreamKind::Audio;
        let mut ts = Vec::with_capacity(20);
        uint(&mut ts, CLUSTER_TS, ((p.pts_100ns - t0) / 10) as u64);
        head.clear();
        block.clear();
        let mut tail = Vec::new();
        if Some(i) == last_video {
            // The last frame stays on screen until the clip ends, which only a BlockGroup can say.
            uint(&mut tail, BLOCK_DURATION, ((until_100ns - p.pts_100ns).max(10_000) / 10) as u64);
            if !key {
                elem(&mut tail, REFERENCE_BLOCK, &[0xFF]);
            }
            id(&mut block, BLOCK_GROUP);
            size(&mut block, 13 + data.len() + tail.len()); // 13 = Block id, size and header
            id(&mut block, BLOCK);
            size(&mut block, 4 + data.len());
            block.extend_from_slice(&[track, 0, 0, 0]);
        } else {
            id(&mut block, SIMPLE_BLOCK);
            size(&mut block, 4 + data.len());
            block.extend_from_slice(&[track, 0, 0, if key { 0x80 } else { 0 }]);
        }
        id(&mut head, CLUSTER);
        size(&mut head, ts.len() + block.len() + data.len() + tail.len());
        head.extend_from_slice(&ts);
        head.extend_from_slice(&block);
        w.write_all(&head)?;
        w.write_all(data)?;
        w.write_all(&tail)?;
        if p.stream_kind == StreamKind::Audio {
            // All audio shares one block clock. Where the mix has a block and a source has none, the source
            // was silent, and writing that silence keeps every track gapless.
            for (lane, track) in lanes.iter_mut().zip(0x83u8..) {
                while lane.next_if(|q| q.pts_100ns < p.pts_100ns - half).is_some() {}
                let data = match (lane.next_if(|q| q.pts_100ns <= p.pts_100ns + half), &snap.audio) {
                    (Some(q), _) => snap.bytes(q),
                    (None, Some(a)) => &a.silence,
                    (None, None) => continue,
                };
                head.clear();
                id(&mut head, CLUSTER);
                size(&mut head, ts.len() + 13 + data.len());
                head.extend_from_slice(&ts);
                id(&mut head, SIMPLE_BLOCK);
                size(&mut head, 4 + data.len());
                head.extend_from_slice(&[track, 0, 0, 0x80]);
                w.write_all(&head)?;
                w.write_all(data)?;
            }
        }
    }
    w.flush()
}

#[derive(Debug, Default, Clone)]
pub struct TrackInfo {
    pub codec_id: String,
    pub codec_private: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Streaming reader for a single-video-track Matroska pipe.
pub struct Reader<R> {
    r: R,
    scale_ns: u64,
    cluster: u64,
    pub track: TrackInfo,
    buf: Vec<u8>,
}

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m)
}

impl<R: Read> Reader<R> {
    pub fn new(r: R) -> Self {
        Self { r, scale_ns: 1_000_000, cluster: 0, track: TrackInfo::default(), buf: Vec::with_capacity(1 << 20) }
    }

    fn byte(&mut self) -> io::Result<u8> {
        let mut b = [0];
        self.r.read_exact(&mut b)?;
        Ok(b[0])
    }
    fn vint(&mut self, keep_marker: bool) -> io::Result<(u64, usize)> {
        let b = self.byte()?;
        let n = b.leading_zeros() as usize + 1;
        if n > 8 {
            return Err(bad("invalid EBML length"));
        }
        let mut v = if keep_marker { u64::from(b) } else { u64::from(b) & ((1 << (8 - n)) - 1) };
        for _ in 1..n {
            v = v << 8 | u64::from(self.byte()?);
        }
        Ok((v, n))
    }
    fn body(&mut self, len: u64) -> io::Result<()> {
        if len > 256 << 20 {
            return Err(bad("oversized Matroska element"));
        }
        self.buf.resize(len as usize, 0);
        self.r.read_exact(&mut self.buf)
    }
    fn uint(&self) -> u64 {
        self.buf.iter().fold(0, |a, b| a << 8 | u64::from(*b))
    }

    /// Next frame as `(pts in 100 ns, keyframe, bytes)`.
    pub fn next_frame(&mut self) -> io::Result<(i64, bool, &[u8])> {
        loop {
            let (e, _) = self.vint(true)?;
            let (len, n) = self.vint(false)?;
            let unknown = len == (1u64 << (7 * n)) - 1;
            match e as u32 {
                // Containers we look inside simply by not skipping their body.
                SEGMENT | TRACKS | TRACK_ENTRY | VIDEO | CLUSTER | INFO | BLOCK_GROUP => continue,
                _ if unknown => return Err(bad("unexpected element of unknown size")),
                _ => {}
            }
            self.body(len)?;
            match e as u32 {
                TIMESTAMP_SCALE => self.scale_ns = self.uint().max(1),
                CODEC_ID => self.track.codec_id = String::from_utf8_lossy(&self.buf).trim_end_matches('\0').into(),
                CODEC_PRIVATE => self.track.codec_private = self.buf.clone(),
                PIXEL_WIDTH => self.track.width = self.uint() as u32,
                PIXEL_HEIGHT => self.track.height = self.uint() as u32,
                CLUSTER_TS => self.cluster = self.uint(),
                x @ (SIMPLE_BLOCK | BLOCK) => {
                    if self.buf.len() < 4 {
                        return Err(bad("truncated block"));
                    }
                    let rel = i16::from_be_bytes([self.buf[1], self.buf[2]]);
                    let ticks = self.cluster as i64 + i64::from(rel);
                    // FFmpeg writes SimpleBlocks for video, which carry the keyframe flag directly.
                    let key = x == SIMPLE_BLOCK && self.buf[3] & 0x80 != 0;
                    return Ok((ticks * self.scale_ns as i64 / 100, key, &self.buf[4..]));
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ring_buffer::AudioInfo;
    use super::*;

    #[test]
    fn writer_output_reads_back_with_exact_timestamps() {
        let info = StreamInfo {
            epoch: 3,
            codec_id: "V_TEST".into(),
            codec_private: vec![9, 8, 7],
            width: 2164,
            height: 1080,
            fps: 60,
        };
        let mut s = Snapshot { video: vec![info.clone()], ..Default::default() };
        // Irregular spacing, including a 40 s gap that would overflow a 16-bit block timestamp.
        let pts = [5_000_000i64, 5_166_670, 5_300_010, 405_300_010, 405_500_000];
        for (i, t) in pts.iter().enumerate() {
            let offset = s.data.len();
            s.data.extend(std::iter::repeat_n(i as u8, 10 + i));
            s.packets.push(PacketSlot {
                offset,
                len: 10 + i as u32,
                pts_100ns: *t,
                is_keyframe: i == 0,
                epoch: 3,
                ..Default::default()
            });
        }
        let mut out = Vec::new();
        write(&s, &info, 410_000_000, &mut out).unwrap();
        let mut r = Reader::new(&out[..]);
        for (i, t) in pts.iter().enumerate() {
            let (got, key, data) = r.next_frame().unwrap();
            assert_eq!(got / 10, (t - pts[0]) / 10);
            assert_eq!(key, i == 0);
            assert_eq!(data, vec![i as u8; 10 + i]);
        }
        assert!(r.next_frame().is_err());
        assert_eq!((r.track.width, r.track.height), (2164, 1080));
        assert_eq!((r.track.codec_id.as_str(), &r.track.codec_private[..]), ("V_TEST", &[9u8, 8, 7][..]));
    }

    #[test]
    fn silent_gaps_in_single_source_tracks_are_filled() {
        let info = StreamInfo { epoch: 1, codec_id: "V_TEST".into(), width: 2, height: 2, fps: 60, ..Default::default() };
        let audio = AudioInfo {
            sample_rate: 48_000,
            channels: 2,
            silence: vec![0xEE],
            tracks: vec![(7, "Discord".into())],
            ..Default::default()
        };
        let mut s = Snapshot { video: vec![info.clone()], audio: Some(audio), ..Default::default() };
        let mut add = |byte: u8, pts_100ns: i64, stream_kind, epoch| {
            s.packets.push(PacketSlot { offset: s.data.len(), len: 1, pts_100ns, stream_kind, epoch, ..Default::default() });
            s.data.push(byte);
        };
        add(1, 0, StreamKind::Video, 1);
        for i in 0..4 {
            add(10 + i, i64::from(i) * 213_333, StreamKind::Audio, 0);
            if i == 2 {
                add(99, i64::from(i) * 213_333 + 3, StreamKind::Audio, 7);
            }
        }
        let mut out = Vec::new();
        write(&s, &info, i64::MAX, &mut out).unwrap();
        // Everything after the headers is one-byte payloads, so the last byte of each cluster tells the story.
        let mut r = Reader::new(&out[..]);
        let got: Vec<u8> = std::iter::from_fn(|| r.next_frame().ok().map(|f| f.2[0])).collect();
        assert_eq!(got, [1, 10, 0xEE, 11, 0xEE, 12, 99, 13, 0xEE]);
    }

    #[test]
    fn ids_and_sizes_are_encoded_minimally() {
        let mut v = Vec::new();
        uint(&mut v, 0xD7, 1);
        assert_eq!(v, [0xD7, 0x01, 0, 0, 0, 0, 0, 0, 1, 1]);
        v.clear();
        uint(&mut v, TIMESTAMP_SCALE, 1000);
        assert_eq!(&v[..3], [0x2A, 0xD7, 0xB1]);
        assert_eq!(&v[11..], [0x03, 0xE8]);
    }
}
