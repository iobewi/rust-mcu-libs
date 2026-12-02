#![no_std]
#![doc = include_str!("../README.md")]

use iobewi_mp3_framer::{Framer, FramerEvent, MIN_FRAME_LEN};
use iobewi_rolling_stream::RollingBuffer;

pub use iobewi_mp3_framer::FrameInfo;
pub use iobewi_rolling_stream::ReadStatus;

/// Index entries for which the byte window, never the index, bounds retention,
/// whatever the MPEG frame sizes. Any `INDEX > 0` is accepted; see the README.
pub const fn index_capacity(byte_capacity: usize) -> usize {
    byte_capacity / MIN_FRAME_LEN
}

/// A structurally confirmed frame at an absolute byte position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDescriptor {
    pub position: u64,
    pub length: u16,
    pub main_data_begin: u16,
}

/// Selection of a frame boundary relative to the live edge, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OriginPolicy {
    nominal_lead: u64,
    minimum_available: u64,
    fallback_distance: Option<u64>,
}

impl OriginPolicy {
    /// Require a frame whose `main_data_begin` is zero.
    pub const fn new(nominal_lead: u64, minimum_available: u64) -> Self {
        Self {
            nominal_lead,
            minimum_available,
            fallback_distance: None,
        }
    }

    /// If strict selection fails, allow a dependent frame within this inclusive
    /// distance of the nominal target position.
    pub const fn with_fallback(mut self, max_distance: u64) -> Self {
        self.fallback_distance = Some(max_distance);
        self
    }
}

/// An independent mapping from logical offset zero to a confirmed frame.
///
/// Use this context with the stream that created it. The stream keeps no
/// registration, so the caller may discard the context at any time.
#[derive(Debug, PartialEq, Eq)]
pub struct Consumer {
    origin: FrameDescriptor,
}

impl Consumer {
    pub const fn origin(&self) -> FrameDescriptor {
        self.origin
    }
}

/// Frames accepted or rejected during one input call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PushReport {
    pub accepted: usize,
    pub rejected: usize,
}

/// Fixed-memory window of confirmed MP3 frames, with caller-owned readers.
pub struct Mp3Stream<const N: usize, const INDEX: usize> {
    framer: Framer,
    window: Window<N, INDEX>,
}

impl<const N: usize, const INDEX: usize> Mp3Stream<N, INDEX> {
    /// Requires room for at least one minimum-size MP3 frame and at least one
    /// index entry. With fewer than [`index_capacity(N)`](index_capacity) entries,
    /// the index can bound retention before the byte window does.
    ///
    /// Frames larger than the byte window are rejected individually.
    pub const fn new() -> Self {
        assert!(N >= MIN_FRAME_LEN);
        assert!(INDEX > 0);
        Self {
            framer: Framer::new(),
            window: Window {
                bytes: RollingBuffer::new(0),
                segment_start: 0,
            },
        }
    }

    /// Feed input bytes; only complete, confirmed frames advance the live edge.
    /// A rejected frame creates a discontinuity. Later frames in the same call
    /// are still processed. The report counts accepted frames even if they
    /// expire or are invalidated before the call ends.
    pub fn push(&mut self, input: &[u8]) -> PushReport {
        let window = &mut self.window;
        let mut report = PushReport::default();
        self.framer.push_with_events(input, |event| match event {
            FramerEvent::Frame(bytes, info) => {
                if window.push_frame(bytes, info) {
                    report.accepted += 1;
                } else {
                    window.discontinuity();
                    report.rejected += 1;
                }
            }
            FramerEvent::Discontinuity => window.discontinuity(),
        });
        report
    }

    /// Publish at once one frame already confirmed by the caller's framer.
    ///
    /// Only two checks are made: `frame.len() == info.length` and `frame` starts with an MPEG sync
    /// word (eleven set bits). The header is not parsed and the frame is not confirmed again:
    /// validating the frame and its `FrameInfo` is the caller's responsibility, and the metadata,
    /// `main_data_begin` included, is stored as given. No compatibility with the previous frame is
    /// required, so a change of sample rate or version keeps the retained history; no segment closes.
    ///
    /// Returns `false` and changes nothing, published frames and `push` input alike, when a check
    /// fails or the frame exceeds the window or the position space. Once the frame is published,
    /// input that `push` holds and has not published (an incomplete frame, or a complete one
    /// awaiting the next header) is discarded, so it is never published after this frame; the next
    /// `push` searches for synchronization again, without a discontinuity.
    pub fn push_frame(&mut self, frame: &[u8], info: FrameInfo) -> bool {
        let coherent =
            frame.len() == info.length && frame.len() >= 4 && frame[0] == 0xff && frame[1] >= 0xe0;
        if !coherent || !self.window.push_frame(frame, info) {
            return false;
        }
        self.framer.reset();
        true
    }

    /// Discard incomplete input and start a segment at the current write position.
    /// Existing origins expire immediately.
    pub fn discontinuity(&mut self) {
        self.framer.reset();
        self.window.discontinuity();
    }

    /// Exclusive end of accepted audio, monotonic across discontinuities.
    pub fn written(&self) -> u64 {
        self.window.bytes.written()
    }

    /// Iterate over the complete retained frames of the current segment, oldest first.
    pub fn frames(&self) -> impl Iterator<Item = FrameDescriptor> + '_ {
        self.window.bytes.frames().map(|frame| FrameDescriptor {
            position: frame.position,
            length: frame.len,
            main_data_begin: frame.tag,
        })
    }

    /// Choose the nearest eligible frame to `written - nominal_lead` (saturating).
    /// Independent frames take priority; ties within a class favor the older frame.
    pub fn select_origin(&self, policy: OriginPolicy) -> Option<FrameDescriptor> {
        let written = self.written();
        let target = written.saturating_sub(policy.nominal_lead);
        let mut best = None;
        for frame in self.frames() {
            if written - frame.position < policy.minimum_available {
                break;
            }
            let dependent = frame.main_data_begin != 0;
            let distance = frame.position.abs_diff(target);
            if dependent
                && policy
                    .fallback_distance
                    .is_none_or(|limit| distance > limit)
            {
                continue;
            }
            let rank = (dependent, distance);
            if best.is_none_or(|(previous, _)| rank < previous) {
                best = Some((rank, frame));
            }
        }
        best.map(|(_, frame)| frame)
    }

    pub fn open_consumer(&self, policy: OriginPolicy) -> Option<Consumer> {
        Some(Consumer {
            origin: self.select_origin(policy)?,
        })
    }

    /// Replace the mapping only when a new origin is available.
    pub fn resynchronize(&self, consumer: &mut Consumer, policy: OriginPolicy) -> bool {
        let Some(origin) = self.select_origin(policy) else {
            return false;
        };
        consumer.origin = origin;
        true
    }

    /// Read at an absolute position in the current segment. A nonempty range
    /// starting before the segment is expired even if its bytes are still in RAM.
    /// Other range and output rules follow `RollingBuffer::read_at`.
    pub fn read_at(&self, position: u64, out: &mut [u8]) -> ReadStatus {
        self.window.bytes.read_at(position, out)
    }

    /// Read through a consumer's fixed mapping. A prior-segment mapping is expired
    /// even for an empty read. An overflowing offset maps to `Pending`.
    /// Unavailable reads zero-fill the output and never change the mapping.
    pub fn read(&self, consumer: &Consumer, offset: u64, out: &mut [u8]) -> ReadStatus {
        let base = consumer.origin.position;
        if base < self.window.segment_start {
            out.fill(0);
            return ReadStatus::Expired;
        }
        let Some(position) = base.checked_add(offset) else {
            out.fill(0);
            return ReadStatus::Pending;
        };
        self.read_at(position, out)
    }
}

impl<const N: usize, const INDEX: usize> Default for Mp3Stream<N, INDEX> {
    fn default() -> Self {
        Self::new()
    }
}

struct Window<const N: usize, const INDEX: usize> {
    bytes: RollingBuffer<N, INDEX, u16>,
    segment_start: u64,
}

impl<const N: usize, const INDEX: usize> Window<N, INDEX> {
    fn push_frame(&mut self, bytes: &[u8], info: FrameInfo) -> bool {
        self.bytes.publish(bytes, info.main_data_begin).is_ok()
    }

    fn discontinuity(&mut self) {
        self.bytes.discontinuity();
        self.segment_start = self.bytes.written();
    }
}

#[cfg(test)]
mod tests;
