#![no_std]
#![doc = include_str!("../README.md")]

use iobewi_mp3_framer::{FrameInfo, Framer, FramerEvent, MIN_FRAME_LEN};
use iobewi_rolling_stream::RollingStream;

pub use iobewi_rolling_stream::ReadStatus;

/// Number of index entries needed for a byte window of this capacity.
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
    /// Requires room for at least one minimum-size MP3 frame and exactly
    /// [`index_capacity(N)`](index_capacity) index entries.
    ///
    /// Frames larger than the byte window are rejected individually.
    pub const fn new() -> Self {
        assert!(N >= MIN_FRAME_LEN);
        assert!(INDEX == index_capacity(N));
        Self {
            framer: Framer::new(),
            window: Window {
                bytes: RollingStream::new(0, 0),
                index: [FrameEntry {
                    length: 0,
                    main_data_begin: 0,
                }; INDEX],
                head: 0,
                len: 0,
                head_position: 0,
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
        let window = &self.window;
        (0..window.len).scan(window.head_position, |position, i| {
            let entry = window.index[(window.head + i) % INDEX];
            let frame = FrameDescriptor {
                position: *position,
                length: entry.length,
                main_data_begin: entry.main_data_begin,
            };
            *position += u64::from(entry.length);
            Some(frame)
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
    /// Other range and output rules follow `RollingStream::read_at`.
    pub fn read_at(&self, position: u64, out: &mut [u8]) -> ReadStatus {
        if !out.is_empty() && position < self.window.segment_start {
            out.fill(0);
            return ReadStatus::Expired;
        }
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

#[derive(Clone, Copy)]
#[repr(C)]
struct FrameEntry {
    length: u16,
    main_data_begin: u16,
}

struct Window<const N: usize, const INDEX: usize> {
    bytes: RollingStream<N>,
    index: [FrameEntry; INDEX],
    head: usize,
    len: usize,
    head_position: u64,
    segment_start: u64,
}

impl<const N: usize, const INDEX: usize> Window<N, INDEX> {
    fn push_frame(&mut self, bytes: &[u8], info: FrameInfo) -> bool {
        if !self.bytes.try_push_overwrite(bytes) {
            return false;
        }

        let oldest = self.bytes.oldest_position();
        while self.len != 0 && self.head_position < oldest {
            self.head_position += u64::from(self.index[self.head].length);
            self.head = (self.head + 1) % INDEX;
            self.len -= 1;
        }
        // All surviving entries and the new frame fit fully in N bytes. Each
        // occupies at least MIN_FRAME_LEN bytes, so the new slot is available.
        debug_assert!(self.len < INDEX);
        self.index[(self.head + self.len) % INDEX] = FrameEntry {
            length: info.length as u16,
            main_data_begin: info.main_data_begin,
        };
        self.len += 1;
        true
    }

    fn discontinuity(&mut self) {
        self.segment_start = self.bytes.written();
        self.head_position = self.segment_start;
        self.head = 0;
        self.len = 0;
    }
}

#[cfg(test)]
mod tests;
