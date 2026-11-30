#![no_std]
#![doc = include_str!("../README.md")]

/// Availability of a requested byte range in the retained window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadStatus {
    Ready,
    Pending,
    Expired,
}

/// Consumer origin and highest successfully consumed absolute byte position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    pub base: u64,
    pub read_end: u64,
}

/// A single-producer, single-session rolling byte window.
/// Synchronization, scheduling and application policy belong to the caller.
pub struct RollingStream<const N: usize> {
    data: [u8; N],
    written: u64,
    retain: u64,
    max_lead: u64,
    session: Option<Session>,
}

impl<const N: usize> RollingStream<N> {
    /// `retain` is the history kept at a new session's origin.
    pub const fn new(retain: u64, max_lead: u64) -> Self {
        assert!(N > 0);
        assert!(retain <= max_lead && max_lead <= N as u64);
        Self {
            data: [0; N],
            written: 0,
            retain,
            max_lead,
            session: None,
        }
    }

    pub fn written(&self) -> u64 {
        self.written
    }
    /// Oldest absolute byte position still physically retained.
    pub fn oldest_position(&self) -> u64 {
        self.written.saturating_sub(N as u64)
    }

    pub fn session(&self) -> Option<Session> {
        self.session
    }

    /// Rebase offset zero near the live edge, including after a disconnected interval.
    pub fn begin_session(&mut self) -> Session {
        let base = self.written - self.written.min(self.retain);
        let session = Session {
            base,
            read_end: base,
        };
        self.session = Some(session);
        session
    }

    pub fn end_session(&mut self) -> Option<Session> {
        self.session.take()
    }

    /// Maximum safe next producer chunk. No session means the live edge keeps moving.
    pub fn writable(&self) -> usize {
        let allowance = self.session.map_or(N as u64, |s| {
            self.max_lead
                .saturating_sub(self.written.saturating_sub(s.read_end))
        });
        allowance.min(N as u64).min(u64::MAX - self.written) as usize
    }

    /// Returns the accepted prefix length; callers must retain any remaining input.
    pub fn push(&mut self, input: &[u8]) -> usize {
        let n = input.len().min(self.writable());
        self.copy_block(&input[..n]);
        n
    }

    // Caller has checked capacity and absolute position space.
    fn copy_block(&mut self, input: &[u8]) {
        let n = input.len();
        let pos = (self.written % N as u64) as usize;
        let first = n.min(N - pos);
        self.data[pos..pos + first].copy_from_slice(&input[..first]);
        self.data[..n - first].copy_from_slice(&input[first..n]);
        self.written += n as u64;
    }

    /// Insert the entire block or reject it without changing the window or session.
    ///
    /// Returns false if the block exceeds `writable()` (capacity, producer lead or
    /// remaining absolute position space). An empty block succeeds without changes.
    /// This operation is not a synchronization primitive: callers own exclusive access.
    pub fn try_push_exact(&mut self, input: &[u8]) -> bool {
        if input.len() > self.writable() {
            return false;
        }
        self.push(input);
        true
    }

    /// Insert an entire block, ignoring consumer backpressure.
    ///
    /// Old bytes may expire; the consumer session and its cursors are unchanged.
    /// Reject oversized blocks or absolute position overflow without mutation.
    /// Empty blocks succeed without mutation. Exclusive access is required.
    pub fn try_push_overwrite(&mut self, input: &[u8]) -> bool {
        if input.len() > N || input.len() as u64 > u64::MAX - self.written {
            return false;
        }
        self.copy_block(input);
        true
    }

    /// Relative session read. Unavailable reads fill output with zeroes and do not
    /// advance backpressure. Far-ahead probe policy is deliberately left to callers.
    pub fn read(&mut self, offset: u64, out: &mut [u8]) -> ReadStatus {
        out.fill(0);
        let Some(mut session) = self.session else {
            return ReadStatus::Pending;
        };
        let Some(start) = session.base.checked_add(offset) else {
            return ReadStatus::Pending;
        };
        let Some(end) = start.checked_add(out.len() as u64) else {
            return ReadStatus::Pending;
        };
        if end > self.written {
            return ReadStatus::Pending;
        }
        if start < self.oldest_position() {
            return ReadStatus::Expired;
        }
        let pos = (start % N as u64) as usize;
        let first = out.len().min(N - pos);
        out[..first].copy_from_slice(&self.data[pos..pos + first]);
        let remaining = out.len() - first;
        out[first..].copy_from_slice(&self.data[..remaining]);
        session.read_end = session.read_end.max(end);
        self.session = Some(session);
        ReadStatus::Ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_wrap_and_rebase() {
        let mut s = RollingStream::<12>::new(8, 10);
        assert_eq!(s.push(b"abcdefghijkl"), 12);
        assert_eq!(s.begin_session().base, 4);
        assert_eq!(s.push(b"mnop"), 2);
        assert_eq!(s.writable(), 0);
        let mut out = [0; 4];
        assert_eq!(s.read(0, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"efgh");
        assert_eq!(s.push(b"opqr"), 4);
        assert_eq!(s.read(8, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"mnop");
        let consumed = s.session().unwrap().read_end;
        assert_eq!(s.read(4, &mut out), ReadStatus::Ready);
        assert_eq!(s.session().unwrap().read_end, consumed);
        s.end_session();
        assert_eq!(s.push(b"stuvwxyz0123"), 12);
        assert_eq!(s.begin_session().base, 22);
        assert_eq!(s.read(0, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"wxyz");
    }

    #[test]
    fn unavailable_reads_do_not_consume() {
        let mut s = RollingStream::<8>::new(4, 6);
        let mut out = [1; 4];
        assert_eq!(s.read(0, &mut out), ReadStatus::Pending);
        assert_eq!(out, [0; 4]);
        s.begin_session();
        s.push(b"abcdef");
        assert_eq!(s.read(4, &mut out), ReadStatus::Pending);
        assert_eq!(s.read(u64::MAX, &mut out), ReadStatus::Pending);
        assert_eq!(s.session().unwrap().read_end, 0);
        assert_eq!(s.read(0, &mut out), ReadStatus::Ready);
        s.push(b"ghij");
        assert_eq!(s.read(0, &mut out), ReadStatus::Expired);
        assert_eq!(out, [0; 4]);
    }

    #[test]
    fn continuous_position_exceeds_old_file_extent() {
        let mut s = RollingStream::<96_000>::new(64_000, 80_000);
        let chunk = [7; 2048];
        for _ in 0..2048 {
            assert_eq!(s.push(&chunk), chunk.len());
        }
        assert!(s.written() > 2 * 1024 * 1024);
        s.begin_session();
        let mut out = [0; 512];
        assert_eq!(s.read(0, &mut out), ReadStatus::Ready);
        assert_eq!(out, [7; 512]);
    }

    #[test]
    fn exact_block_fills_remaining_lead_and_preserves_session() {
        let mut s = RollingStream::<12>::new(8, 10);
        assert_eq!(s.push(b"abcdefghijkl"), 12);
        let session = s.begin_session();
        assert_eq!(s.writable(), 2);
        assert!(s.try_push_exact(b"mn"));
        assert_eq!(s.written(), 14);
        assert_eq!(s.writable(), 0);
        assert_eq!(s.session(), Some(session));
        let mut out = [0; 10];
        assert_eq!(s.read(0, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"efghijklmn");
    }

    #[test]
    fn rejected_block_leaves_bytes_and_cursors_unchanged() {
        let mut s = RollingStream::<12>::new(8, 10);
        s.push(b"abcdefghijkl");
        s.begin_session();
        let before = (s.data, s.written(), s.session(), s.writable());
        assert!(!s.try_push_exact(b"mno"));
        assert_eq!((s.data, s.written(), s.session(), s.writable()), before);
        assert!(s.try_push_exact(b"mn"));
        let full = (s.data, s.written(), s.session(), s.writable());
        assert!(!s.try_push_exact(b"o"));
        assert_eq!((s.data, s.written(), s.session(), s.writable()), full);
        let mut out = [0; 4];
        assert_eq!(s.read(0, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"efgh");
        assert!(s.try_push_exact(b"opqr"));
        assert_eq!(s.read(10, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"opqr");
    }

    #[test]
    fn exact_block_wraps_without_a_session() {
        let mut s = RollingStream::<8>::new(8, 8);
        assert!(s.try_push_exact(b"abcdef"));
        assert!(s.try_push_exact(b"ghijkl"));
        assert_eq!(s.written(), 12);
        assert_eq!(s.session(), None);
        assert!(s.try_push_exact(b"mnopqrst"));
        assert_eq!(s.written(), 20);
        s.begin_session();
        let mut out = [0; 8];
        assert_eq!(s.read(0, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"mnopqrst");
    }

    #[test]
    fn oversized_and_empty_blocks_without_a_session() {
        let mut s = RollingStream::<8>::new(4, 6);
        s.push(b"abcdef");
        let before = (s.data, s.written(), s.session(), s.writable());
        assert!(!s.try_push_exact(b"123456789"));
        assert!(s.try_push_exact(b""));
        assert_eq!((s.data, s.written(), s.session(), s.writable()), before);
    }

    #[test]
    fn position_exhaustion_rejects_whole_block_and_accepts_empty() {
        let mut s = RollingStream::<8>::new(4, 6);
        s.written = u64::MAX - 2;
        let before = (s.data, s.written(), s.session(), s.writable());
        assert!(!s.try_push_exact(b"abc"));
        assert_eq!((s.data, s.written(), s.session(), s.writable()), before);
        assert!(s.try_push_exact(b"ab"));
        assert_eq!(s.written(), u64::MAX);
        s.begin_session();
        let full = (s.data, s.written(), s.session(), s.writable());
        assert!(!s.try_push_exact(b"c"));
        assert!(s.try_push_exact(b""));
        assert_eq!((s.data, s.written(), s.session(), s.writable()), full);
    }

    #[test]
    fn overwrite_ignores_lead_but_preserves_session_and_retained_bytes() {
        let mut s = RollingStream::<12>::new(8, 10);
        assert!(s.try_push_exact(b"abcdefghijkl"));
        let session = s.begin_session();
        assert!(s.try_push_overwrite(b"mnopqr"));
        assert_eq!(s.written(), 18);
        assert_eq!(s.oldest_position(), 6);
        assert_eq!(s.session(), Some(session));
        assert_eq!(s.writable(), 0);
        let mut out = [0; 4];
        assert_eq!(s.read(0, &mut out), ReadStatus::Expired);
        assert_eq!(out, [0; 4]);
        assert_eq!(s.session(), Some(session));
        assert_eq!(s.read(2, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"ghij");
        assert_eq!(s.writable(), 2);
        assert!(s.try_push_exact(b"st"));
        assert_eq!(s.read(6, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"klmn");
    }

    #[test]
    fn overwrite_full_capacity_and_rejection_are_atomic() {
        let mut s = RollingStream::<8>::new(4, 6);
        s.push(b"abc");
        s.begin_session();
        let before = (s.data, s.written(), s.session());
        assert!(s.try_push_overwrite(b""));
        assert!(!s.try_push_overwrite(b"123456789"));
        assert_eq!((s.data, s.written(), s.session()), before);
        assert!(s.try_push_overwrite(b"12345678"));
        assert_eq!(s.session(), before.2);
        assert_eq!(s.oldest_position(), 3);
        s.end_session();
        s.begin_session();
        let mut out = [0; 4];
        assert_eq!(s.read(0, &mut out), ReadStatus::Ready);
        assert_eq!(&out, b"5678");
    }

    #[test]
    fn overwrite_position_exhaustion_is_atomic() {
        let mut s = RollingStream::<8>::new(4, 6);
        s.written = u64::MAX - 2;
        s.begin_session();
        let before = (s.data, s.written(), s.session());
        assert!(!s.try_push_overwrite(b"abc"));
        assert_eq!((s.data, s.written(), s.session()), before);
        assert!(s.try_push_overwrite(b"ab"));
        let full = (s.data, s.written(), s.session());
        assert!(s.try_push_overwrite(b""));
        assert!(!s.try_push_overwrite(b"c"));
        assert_eq!((s.data, s.written(), s.session()), full);
    }

    #[test]
    #[should_panic]
    fn invalid_capacity_is_rejected() {
        let _ = RollingStream::<8>::new(7, 6);
    }
}
