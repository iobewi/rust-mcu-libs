#![no_std]
#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

/// Availability of a requested absolute byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadStatus {
    Ready,
    Pending,
    Expired,
}

/// Reason for rejecting a frame. A rejected frame changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishError {
    /// The frame has no bytes.
    Empty,
    /// The frame is longer than `min(N, u16::MAX)` bytes.
    TooLarge,
    /// The frame would move the write position beyond `u64::MAX`.
    Exhausted,
}

/// A retained frame: absolute position, length and opaque tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<T> {
    pub position: u64,
    pub len: u16,
    pub tag: T,
}

/// Origin selection policy: values and a predicate. The tag is never interpreted.
#[derive(Clone, Copy, Debug)]
pub struct Selection<T> {
    /// Target distance behind the live edge, in bytes.
    pub lag: u64,
    /// Frames preferred as an origin.
    pub prefer: fn(&T) -> bool,
    /// Largest distance from the target, in bytes, at which a preferred frame wins.
    pub max_shift: u64,
}

#[derive(Clone, Copy)]
struct Entry<T> {
    len: u16,
    tag: T,
}

/// Bounded overwrite ring of opaque frames with a compact index of up to `K` frames.
///
/// Frames expire whole, oldest first, when their bytes or their index entry are needed.
/// Production requires `&mut`; reads require `&self`. Synchronization belongs to the caller.
pub struct RollingBuffer<const N: usize, const K: usize, T: Copy = ()> {
    data: [u8; N],
    index: [Entry<T>; K],
    head: usize,
    count: usize,
    oldest: u64,
    written: u64,
    segment: u64,
}

impl<const N: usize, const K: usize, T: Copy> RollingBuffer<N, K, T> {
    // Largest accepted frame.
    const MAX_FRAME: usize = if N < u16::MAX as usize {
        N
    } else {
        u16::MAX as usize
    };

    /// `blank` only initializes unused index slots.
    pub const fn new(blank: T) -> Self {
        assert!(N > 0 && K > 0);
        Self {
            data: [0; N],
            index: [Entry { len: 0, tag: blank }; K],
            head: 0,
            count: 0,
            oldest: 0,
            written: 0,
            segment: 0,
        }
    }

    /// Publish a complete frame, expiring the oldest frames as needed, and return its position.
    ///
    /// One call expires at most `K` frames, each in constant time, then copies the frame once.
    pub fn publish(&mut self, frame: &[u8], tag: T) -> Result<u64, PublishError> {
        let len = frame.len();
        if len == 0 {
            return Err(PublishError::Empty);
        }
        if len > Self::MAX_FRAME {
            return Err(PublishError::TooLarge);
        }
        let position = self.written;
        let end = position
            .checked_add(len as u64)
            .ok_or(PublishError::Exhausted)?;
        while self.count != 0 && (self.count == K || end - self.oldest > N as u64) {
            self.oldest += u64::from(self.index[self.head].len);
            self.head = (self.head + 1) % K;
            self.count -= 1;
        }
        self.copy_in(position, frame);
        self.index[(self.head + self.count) % K] = Entry {
            len: len as u16,
            tag,
        };
        self.count += 1;
        self.written = end;
        Ok(position)
    }

    /// Close the current segment: every retained frame expires and `segment` changes.
    pub fn discontinuity(&mut self) {
        self.head = 0;
        self.count = 0;
        self.oldest = self.written;
        self.segment = self.segment.wrapping_add(1);
    }

    /// Exclusive end of published bytes, monotonic across segments.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Start of the oldest retained frame, or `written` when nothing is retained.
    pub fn oldest(&self) -> u64 {
        self.oldest
    }

    /// Identifier of the current segment, compared for equality only.
    pub fn segment(&self) -> u64 {
        self.segment
    }

    /// Copy a complete half-open range, or zero-fill `out` and report why it is unavailable.
    ///
    /// Empty ranges are `Ready`; a range starting before `oldest` is `Expired`; a range
    /// ending after `written` or overflowing is `Pending`.
    pub fn read_at(&self, position: u64, out: &mut [u8]) -> ReadStatus {
        let status = self.range_status(position, out.len());
        if status == ReadStatus::Ready {
            self.copy_out(position, out);
        } else {
            out.fill(0);
        }
        status
    }

    /// Retained frames of the current segment, oldest first (or newest first with `rev`).
    pub fn frames(&self) -> impl DoubleEndedIterator<Item = Frame<T>> + '_ {
        Frames {
            buffer: self,
            front: 0,
            back: self.count,
            front_position: self.oldest,
            back_end: self.written,
        }
    }

    /// Choose an origin frame. `None` only when no frame is retained.
    ///
    /// The target is `max(oldest, written - lag)`. The preferred frame nearest to the
    /// target within `max_shift` wins, otherwise the nearest frame. Ties pick the older.
    pub fn select_origin(&self, selection: &Selection<T>) -> Option<u64> {
        let target = self.written.saturating_sub(selection.lag).max(self.oldest);
        let mut preferred: Option<(u64, u64)> = None;
        let mut nearest: Option<(u64, u64)> = None;
        for frame in self.frames() {
            let distance = frame.position.abs_diff(target);
            let candidate = Some((distance, frame.position));
            if nearest.is_none_or(|(best, _)| distance < best) {
                nearest = candidate;
            }
            if distance <= selection.max_shift
                && (selection.prefer)(&frame.tag)
                && preferred.is_none_or(|(best, _)| distance < best)
            {
                preferred = candidate;
            }
        }
        preferred.or(nearest).map(|(_, position)| position)
    }

    fn range_status(&self, position: u64, len: usize) -> ReadStatus {
        if len == 0 {
            return ReadStatus::Ready;
        }
        if position < self.oldest {
            return ReadStatus::Expired;
        }
        match position.checked_add(len as u64) {
            Some(end) if end <= self.written => ReadStatus::Ready,
            _ => ReadStatus::Pending,
        }
    }

    // Caller has checked the length against N.
    fn copy_in(&mut self, position: u64, input: &[u8]) {
        let n = input.len();
        let pos = (position % N as u64) as usize;
        let first = n.min(N - pos);
        self.data[pos..pos + first].copy_from_slice(&input[..first]);
        self.data[..n - first].copy_from_slice(&input[first..]);
    }

    // Caller has checked that the whole range is retained.
    fn copy_out(&self, position: u64, out: &mut [u8]) {
        let pos = (position % N as u64) as usize;
        let first = out.len().min(N - pos);
        out[..first].copy_from_slice(&self.data[pos..pos + first]);
        let remaining = out.len() - first;
        out[first..].copy_from_slice(&self.data[..remaining]);
    }
}

struct Frames<'a, const N: usize, const K: usize, T: Copy> {
    buffer: &'a RollingBuffer<N, K, T>,
    front: usize,
    back: usize,
    front_position: u64,
    back_end: u64,
}

impl<const N: usize, const K: usize, T: Copy> Frames<'_, N, K, T> {
    fn entry(&self, i: usize) -> Entry<T> {
        self.buffer.index[(self.buffer.head + i) % K]
    }
}

impl<const N: usize, const K: usize, T: Copy> Iterator for Frames<'_, N, K, T> {
    type Item = Frame<T>;

    fn next(&mut self) -> Option<Frame<T>> {
        if self.front == self.back {
            return None;
        }
        let entry = self.entry(self.front);
        let frame = Frame {
            position: self.front_position,
            len: entry.len,
            tag: entry.tag,
        };
        self.front += 1;
        self.front_position += u64::from(entry.len);
        Some(frame)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.back - self.front;
        (n, Some(n))
    }
}

impl<const N: usize, const K: usize, T: Copy> DoubleEndedIterator for Frames<'_, N, K, T> {
    fn next_back(&mut self) -> Option<Frame<T>> {
        if self.front == self.back {
            return None;
        }
        self.back -= 1;
        let entry = self.entry(self.back);
        self.back_end -= u64::from(entry.len);
        Some(Frame {
            position: self.back_end,
            len: entry.len,
            tag: entry.tag,
        })
    }
}

/// Outcome of [`Consumer::peek`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peek {
    /// The first `len` bytes of the output were written. `discontinuity` stays set until
    /// a successful [`Consumer::consume`] after the position was bound or realigned.
    Ready { len: usize, discontinuity: bool },
    /// No byte is available at the position yet. The output is untouched.
    Pending,
    /// The position expired and realignment is disabled. The output is untouched.
    Expired,
    /// No frame is retained to bind or realign the position. The output is untouched.
    NoOrigin,
}

/// Reason for rejecting [`Consumer::consume`]. A rejection changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumeError {
    /// No bytes are waiting from the last `peek`.
    NoPendingPeek,
    /// The length is zero or exceeds the bytes copied by the last `peek`.
    InvalidLength,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cursor {
    position: u64,
    segment: u64,
}

/// Independent sequential cursor over a [`RollingBuffer`]; the buffer never knows it.
///
/// One delivery at a time: a `consume` must follow the `peek` whose bytes it validates.
/// Use a consumer only with the buffer that bound it.
#[derive(Debug)]
pub struct Consumer<T> {
    cursor: Option<Cursor>,
    pending: usize,
    discontinuity: bool,
    selection: Selection<T>,
    realign: bool,
}

impl<T: Copy> Consumer<T> {
    /// A stopped consumer; its first `peek` binds a position with `selection`.
    pub const fn new(selection: Selection<T>, realign: bool) -> Self {
        Self {
            cursor: None,
            pending: 0,
            discontinuity: false,
            selection,
            realign,
        }
    }

    /// Copy available bytes at the position into `out` without advancing.
    ///
    /// Binds a stopped consumer, or realigns an expired one when enabled, to
    /// [`RollingBuffer::select_origin`]. Copies at most `out.len()` bytes.
    pub fn peek<const N: usize, const K: usize>(
        &mut self,
        buffer: &RollingBuffer<N, K, T>,
        out: &mut [u8],
    ) -> Peek {
        self.pending = 0;
        let valid = self
            .cursor
            .is_some_and(|c| c.segment == buffer.segment && c.position >= buffer.oldest);
        if !valid {
            if self.cursor.is_some() && !self.realign {
                return Peek::Expired;
            }
            let Some(position) = buffer.select_origin(&self.selection) else {
                return Peek::NoOrigin;
            };
            self.cursor = Some(Cursor {
                position,
                segment: buffer.segment,
            });
            self.discontinuity = true;
        }
        let position = self.cursor.map_or(0, |c| c.position);
        let available = buffer.written - position;
        if available == 0 {
            return Peek::Pending;
        }
        let len = (out.len() as u64).min(available) as usize;
        buffer.copy_out(position, &mut out[..len]);
        self.pending = len;
        Peek::Ready {
            len,
            discontinuity: self.discontinuity,
        }
    }

    /// Advance by `n` bytes copied by the last `peek`.
    pub fn consume(&mut self, n: usize) -> Result<(), ConsumeError> {
        if self.pending == 0 {
            return Err(ConsumeError::NoPendingPeek);
        }
        if n == 0 || n > self.pending {
            return Err(ConsumeError::InvalidLength);
        }
        if let Some(cursor) = &mut self.cursor {
            cursor.position += n as u64;
        }
        self.pending = 0;
        self.discontinuity = false;
        Ok(())
    }

    /// Abandon the position; the next `peek` binds a new one.
    pub fn stop(&mut self) {
        self.cursor = None;
        self.pending = 0;
    }

    pub fn position(&self) -> Option<u64> {
        self.cursor.map(|c| c.position)
    }
}

#[cfg(test)]
mod tests;
