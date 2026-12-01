#![no_std]
#![doc = include_str!("../README.md")]

/// Minimum frame length for supported non-free-format Layer III streams.
pub const MIN_FRAME_LEN: usize = 24;
/// Maximum frame length for supported non-free-format Layer III streams.
pub const MAX_FRAME_LEN: usize = 1441;
const BUFFER_LEN: usize = MAX_FRAME_LEN + 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpegVersion {
    V1,
    V2,
    V25,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub version: MpegVersion,
    pub length: usize,
    /// Bits per second.
    pub bitrate: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub has_crc: bool,
    pub main_data_begin: u16,
}

/// A confirmed frame or the loss of continuity after a previously emitted frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramerEvent<'a> {
    Frame(&'a [u8], FrameInfo),
    Discontinuity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Header {
    version: MpegVersion,
    length: usize,
    bitrate: u32,
    sample_rate: u32,
    channels: u8,
    has_crc: bool,
}

impl Header {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let h = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?);
        if h >> 21 != 0x7ff || (h >> 17) & 3 != 1 || h & 3 == 2 {
            return None;
        }
        let version = match (h >> 19) & 3 {
            3 => MpegVersion::V1,
            2 => MpegVersion::V2,
            0 => MpegVersion::V25,
            _ => return None,
        };
        let index = ((h >> 12) & 15) as usize;
        if index == 0 || index == 15 {
            return None;
        }
        let rates_v1 = [
            32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ];
        let rates_v2 = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
        let bitrate = 1000
            * if version == MpegVersion::V1 {
                rates_v1[index - 1]
            } else {
                rates_v2[index - 1]
            };
        let base = *[44100, 48000, 32000].get(((h >> 10) & 3) as usize)?;
        let (divisor, factor) = match version {
            MpegVersion::V1 => (1, 144),
            MpegVersion::V2 => (2, 72),
            MpegVersion::V25 => (4, 72),
        };
        let sample_rate = base / divisor;
        let length = (factor * bitrate / sample_rate + ((h >> 9) & 1)) as usize;
        let channels = if (h >> 6) & 3 == 3 { 1 } else { 2 };
        let has_crc = (h >> 16) & 1 == 0;
        let side_len = match (version, channels) {
            (MpegVersion::V1, 1) => 17,
            (MpegVersion::V1, _) => 32,
            (_, 1) => 9,
            _ => 17,
        };
        if length < 4 + usize::from(has_crc) * 2 + side_len || length > MAX_FRAME_LEN {
            return None;
        }
        Some(Self {
            version,
            length,
            bitrate,
            sample_rate,
            channels,
            has_crc,
        })
    }

    fn compatible(self, next: Self) -> bool {
        self.version == next.version && self.sample_rate == next.sample_rate
    }

    fn info(self, frame: &[u8]) -> FrameInfo {
        let side = 4 + usize::from(self.has_crc) * 2;
        let main_data_begin = if self.version == MpegVersion::V1 {
            (u16::from(frame[side]) << 1) | (u16::from(frame[side + 1]) >> 7)
        } else {
            u16::from(frame[side])
        };
        FrameInfo {
            version: self.version,
            length: self.length,
            bitrate: self.bitrate,
            sample_rate: self.sample_rate,
            channels: self.channels,
            has_crc: self.has_crc,
            main_data_begin,
        }
    }
}

/// Incremental structural framer. Each emitted frame has a compatible next header.
/// Call reset at an external discontinuity; no incomplete tail is emitted.
pub struct Framer {
    buffer: [u8; BUFFER_LEN],
    len: usize,
    synchronized: bool,
}

impl Default for Framer {
    fn default() -> Self {
        Self::new()
    }
}

impl Framer {
    pub const fn new() -> Self {
        Self {
            buffer: [0; BUFFER_LEN],
            len: 0,
            synchronized: false,
        }
    }

    pub fn reset(&mut self) {
        self.len = 0;
        self.synchronized = false;
    }

    pub fn is_synchronized(&self) -> bool {
        self.synchronized
    }

    /// Feed any chunk. The callback borrows a complete frame until it returns.
    /// One next-header lookahead is required, including after synchronization.
    pub fn push(&mut self, input: &[u8], mut emit: impl FnMut(&[u8], FrameInfo)) {
        self.push_with_events(input, |event| {
            if let FramerEvent::Frame(bytes, info) = event {
                emit(bytes, info);
            }
        });
    }

    /// Feed a chunk, reporting loss of synchronization before any reacquired frame.
    ///
    /// Emits one discontinuity when a previously synchronized boundary is rejected.
    /// Initial searching and external resets do not emit events.
    pub fn push_with_events(&mut self, mut input: &[u8], mut emit: impl FnMut(FramerEvent<'_>)) {
        while !input.is_empty() {
            let count = input.len().min(BUFFER_LEN - self.len);
            self.buffer[self.len..self.len + count].copy_from_slice(&input[..count]);
            self.len += count;
            input = &input[count..];
            self.process(&mut emit);
        }
    }

    fn lose_sync(&mut self, emit: &mut impl FnMut(FramerEvent<'_>)) {
        if self.synchronized {
            self.synchronized = false;
            emit(FramerEvent::Discontinuity);
        }
    }

    fn process(&mut self, emit: &mut impl FnMut(FramerEvent<'_>)) {
        let mut start = 0;
        while self.len - start >= 4 {
            let Some(header) = Header::parse(&self.buffer[start..self.len]) else {
                self.lose_sync(emit);
                start += 1;
                continue;
            };
            let end = start + header.length;
            if self.len < end + 4 {
                break;
            }
            if !Header::parse(&self.buffer[end..self.len])
                .is_some_and(|next| header.compatible(next))
            {
                self.lose_sync(emit);
                start += 1;
                continue;
            }
            self.synchronized = true;
            let frame = &self.buffer[start..end];
            emit(FramerEvent::Frame(frame, header.info(frame)));
            start = end;
        }
        self.buffer.copy_within(start..self.len, 0);
        self.len -= start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(
        version: u8,
        rate: u8,
        sample: u8,
        padding: bool,
        crc: bool,
        mono: bool,
    ) -> ([u8; MAX_FRAME_LEN], Header) {
        let h = (0x7ffu32 << 21)
            | (u32::from(version) << 19)
            | (1 << 17)
            | (u32::from(!crc) << 16)
            | (u32::from(rate) << 12)
            | (u32::from(sample) << 10)
            | (u32::from(padding) << 9)
            | (if mono { 3 } else { 0 } << 6);
        let mut bytes = [0; MAX_FRAME_LEN];
        bytes[..4].copy_from_slice(&h.to_be_bytes());
        let header = Header::parse(&bytes).unwrap();
        (bytes, header)
    }

    #[test]
    fn known_lengths_and_versions() {
        for (v, r, s, p, expected) in [
            (3, 9, 1, false, 384),
            (3, 9, 0, false, 417),
            (3, 9, 0, true, 418),
            (3, 14, 2, true, 1441),
            (2, 8, 0, false, 208),
            (0, 14, 2, true, 1441),
        ] {
            let (_, h) = frame(v, r, s, p, false, false);
            assert_eq!(h.length, expected);
        }
    }

    #[test]
    fn reservoir_crc_and_channel_modes() {
        for v in [3, 2, 0] {
            for crc in [false, true] {
                for mono in [false, true] {
                    let (mut b, h) = frame(v, 9, 0, false, crc, mono);
                    let side = 4 + usize::from(crc) * 2;
                    b[side] = 0xab;
                    b[side + 1] = 0x80;
                    let info = h.info(&b[..h.length]);
                    assert_eq!(info.main_data_begin, if v == 3 { 343 } else { 171 });
                    assert_eq!(info.channels, if mono { 1 } else { 2 });
                    assert_eq!(info.has_crc, crc);
                }
            }
        }
    }

    #[test]
    fn every_split_and_vbr() {
        let (a, ha) = frame(3, 9, 1, false, false, false);
        let (b, hb) = frame(3, 11, 1, true, true, true);
        let mut stream = [0; 2 * MAX_FRAME_LEN + 4];
        stream[..ha.length].copy_from_slice(&a[..ha.length]);
        let end = ha.length + hb.length;
        stream[ha.length..end].copy_from_slice(&b[..hb.length]);
        stream[end..end + 4].copy_from_slice(&a[..4]);
        for split in 0..=end + 4 {
            let mut f = Framer::new();
            let mut count = 0;
            let mut emit = |bytes: &[u8], info: FrameInfo| {
                let expected = if count == 0 {
                    &a[..ha.length]
                } else {
                    &b[..hb.length]
                };
                assert_eq!(bytes, expected);
                assert_eq!(info.length, expected.len());
                count += 1;
            };
            f.push(&stream[..split], &mut emit);
            f.push(&stream[split..end + 4], &mut emit);
            assert_eq!(count, 2);
            assert!(f.is_synchronized());
        }
    }

    #[test]
    fn false_sync_reset_and_reacquisition() {
        let (a, h) = frame(3, 9, 1, false, false, false);
        let mut f = Framer::new();
        f.push(&a[..20], |_, _| panic!("partial frame"));
        f.reset();
        assert!(!f.is_synchronized());
        f.push(&a[20..h.length], |_, _| panic!("old tail"));
        f.push(&a[..h.length], |_, _| panic!("unconfirmed frame"));
        f.push(&a[..4], |bytes, _| assert_eq!(bytes, &a[..h.length]));
        assert!(f.is_synchronized());
        f.push(&[0; MAX_FRAME_LEN + 4], |_, _| {
            panic!("invalid next header")
        });
        assert!(!f.is_synchronized());
        f.push(&a[..h.length], |_, _| panic!("unconfirmed frame"));
        let mut count = 0;
        f.push(&a[..4], |_, _| count += 1);
        assert_eq!(count, 1);
    }

    #[test]
    fn rejects_reserved_and_free_format_headers() {
        let (a, _) = frame(3, 9, 1, false, false, false);
        let h = u32::from_be_bytes(a[..4].try_into().unwrap());
        for invalid in [
            h & !(15 << 12),
            h | (15 << 12),
            h | (3 << 10),
            (h & !(3 << 19)) | (1 << 19),
            h & !(3 << 17),
            h | 2,
        ] {
            assert!(Header::parse(&invalid.to_be_bytes()).is_none());
        }
    }

    #[test]
    fn maximum_frame_and_bytewise_input() {
        let (a, h) = frame(3, 14, 2, true, false, false);
        let mut f = Framer::new();
        let mut count = 0;
        for byte in a[..h.length].iter().chain(&a[..4]) {
            f.push(core::slice::from_ref(byte), |bytes, _| {
                assert_eq!(bytes, &a[..h.length]);
                count += 1;
            });
        }
        assert_eq!(count, 1);
        assert_eq!(f.len, 4);
        assert!(core::mem::size_of::<Framer>() <= BUFFER_LEN + 3 * core::mem::size_of::<usize>());
    }

    #[test]
    fn exhaustive_header_matrix() {
        // Independent reference: samples per frame / 8, not the parser's factors.
        let versions = [
            (
                0xfb_u8,
                MpegVersion::V1,
                1152_u32,
                [44100, 48000, 32000],
                [
                    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
                ],
                [32, 17],
            ),
            (
                0xf3,
                MpegVersion::V2,
                576,
                [22050, 24000, 16000],
                [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
                [17, 9],
            ),
            (
                0xe3,
                MpegVersion::V25,
                576,
                [11025, 12000, 8000],
                [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
                [17, 9],
            ),
        ];
        let mut checked = 0;
        let mut rejected = 0;
        let mut shortest = usize::MAX;
        for (tag, version, samples, frequencies, rates, sides) in versions {
            for (i, kbps) in rates.into_iter().enumerate() {
                for (j, hz) in frequencies.into_iter().enumerate() {
                    for pad in [0_u8, 1] {
                        for crc in [false, true] {
                            for (mode, side) in sides.into_iter().enumerate() {
                                let bytes = [
                                    0xff,
                                    tag - u8::from(crc),
                                    ((i as u8 + 1) << 4) | ((j as u8) << 2) | (pad << 1),
                                    if mode == 1 { 0xc0 } else { 0 },
                                ];
                                let length =
                                    (samples * kbps * 1000 / (8 * hz)) as usize + usize::from(pad);
                                let minimum = 4 + 2 * usize::from(crc) + side;
                                checked += 1;
                                let actual = Header::parse(&bytes);
                                if length < minimum {
                                    assert_eq!(actual, None, "{bytes:02x?}");
                                    rejected += 1;
                                } else {
                                    shortest = shortest.min(length);
                                    assert!(length <= MAX_FRAME_LEN);
                                    assert_eq!(
                                        actual,
                                        Some(Header {
                                            version,
                                            length,
                                            bitrate: kbps * 1000,
                                            sample_rate: hz,
                                            channels: if mode == 1 { 1 } else { 2 },
                                            has_crc: crc,
                                        }),
                                        "{bytes:02x?}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 1008);
        // All supported indexed combinations fit their mandatory side information.
        // The tightest case is MPEG-2, 8 kbps, 24 kHz: 24 bytes vs 23 required.
        assert_eq!(rejected, 0);
        assert_eq!(shortest, MIN_FRAME_LEN);
    }

    // Independent fixed MPEG-1 Layer III fixtures: 128 kbps, 48 kHz, 384 bytes.
    fn tagged_frame(tag: u8) -> [u8; 384] {
        let mut data = [tag; 384];
        data[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0]);
        data
    }

    #[test]
    fn reports_one_discontinuity_before_reacquired_frames() {
        let old = tagged_frame(0x11);
        let recovered = tagged_frame(0x22);
        let mut input = [0; 1168];
        input[4..388].copy_from_slice(&old);
        input[388..772].copy_from_slice(&old);
        input[780..1164].copy_from_slice(&recovered);
        input[1164..].copy_from_slice(&recovered[..4]);

        for chunk_size in [1, 17, input.len()] {
            let mut observed = [None; 3];
            let mut count = 0;
            let mut framer = Framer::new();
            for chunk in input.chunks(chunk_size) {
                framer.push_with_events(chunk, |event| {
                    if let FramerEvent::Frame(bytes, _) = event {
                        observed[count] = Some(bytes[4]);
                    }
                    count += 1;
                });
            }
            assert_eq!(count, 3);
            assert_eq!(observed, [Some(0x11), None, Some(0x22)]);
        }
    }

    #[test]
    fn rejects_false_and_incompatible_boundaries() {
        let good = tagged_frame(0x21);
        for boundary in [[0, 0, 0, 0], [0xff, 0xf3, 0x84, 0], [0xff, 0xfb, 0x90, 0]] {
            let mut data = [0; 1156];
            data[..4].copy_from_slice(&good[..4]);
            data[384..388].copy_from_slice(&boundary);
            data[768..1152].copy_from_slice(&good);
            data[1152..].copy_from_slice(&good[..4]);
            let mut count = 0;
            Framer::new().push(&data, |bytes, _| {
                assert_eq!(bytes, good);
                count += 1;
            });
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn recovers_after_inserted_or_deleted_payload_bytes() {
        let damaged = tagged_frame(0x11);
        let good = tagged_frame(0x22);
        let mut data = [0; 1160];
        for gap in [381, 387] {
            data.fill(0);
            let prefix = gap.min(damaged.len());
            data[..prefix].copy_from_slice(&damaged[..prefix]);
            data[gap..gap + 384].copy_from_slice(&good);
            data[gap + 384..gap + 768].copy_from_slice(&good);
            data[gap + 768..gap + 772].copy_from_slice(&good[..4]);
            let mut count = 0;
            let mut framer = Framer::new();
            for chunk in data[..gap + 772].chunks(17) {
                framer.push(chunk, |bytes, _| {
                    assert_eq!(bytes, good);
                    count += 1;
                });
            }
            assert_eq!(count, 2);
            assert!(framer.is_synchronized());
        }
    }

    #[test]
    fn embedded_sync_and_documented_false_pair() {
        let mut data = tagged_frame(0x33);
        let header = [0xff, 0xfb, 0x94, 0];
        data[100..104].copy_from_slice(&header);
        let mut framer = Framer::new();
        framer.push(&data, |_, _| panic!("missing confirmation"));
        let mut count = 0;
        framer.push(&header, |bytes, _| {
            assert_eq!(bytes, data);
            count += 1;
        });
        assert_eq!(count, 1);

        // Two compatible headers can confirm arbitrary payload, not audio validity.
        framer.reset();
        let mut false_frame = [0xff; 384];
        false_frame[..4].copy_from_slice(&header);
        framer.push(&false_frame, |_, _| panic!("missing confirmation"));
        framer.push(&header, |bytes, _| {
            assert_eq!(bytes, false_frame);
            count += 1;
        });
        assert_eq!(count, 2);
    }

    #[test]
    fn deterministic_arbitrary_input_and_chunking() {
        extern crate std;
        use std::vec::Vec;

        fn collect(data: &[u8], chunk: usize) -> Vec<(Vec<u8>, FrameInfo)> {
            let mut out = Vec::new();
            let mut framer = Framer::new();
            for part in data.chunks(chunk) {
                framer.push(part, |bytes, info| {
                    assert_eq!(bytes.len(), info.length);
                    assert!(bytes.len() <= MAX_FRAME_LEN);
                    out.push((bytes.to_vec(), info));
                });
                assert!(framer.len < BUFFER_LEN);
            }
            out
        }

        let mut seed = 0x1234_5678_u32;
        let mut data = [0; 32768];
        for byte in &mut data {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8;
        }
        let known = tagged_frame(0x55);
        // Guard interval ensures even a maximum-sized false candidate expires.
        data[28000..30000].fill(0);
        data[30000..30384].copy_from_slice(&known);
        data[30384..30768].copy_from_slice(&known);
        data[30768..30772].copy_from_slice(&known[..4]);
        let reference = collect(&data, data.len());
        assert!(reference.iter().any(|(bytes, _)| bytes == &known));
        for chunk in [1, 3, 17, 512, 1445, 2048] {
            assert_eq!(collect(&data, chunk), reference);
        }

        let mut framer = Framer::new();
        framer.push(&known[..123], |_, _| panic!("partial frame"));
        framer.reset();
        let fresh = tagged_frame(0x66);
        framer.push(&fresh, |_, _| panic!("unconfirmed frame"));
        let mut count = 0;
        framer.push(&fresh[..4], |bytes, _| {
            assert_eq!(bytes, fresh);
            count += 1;
        });
        assert_eq!(count, 1);
    }
}
