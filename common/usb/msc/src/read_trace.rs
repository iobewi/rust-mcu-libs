use core::cell::RefCell;

use embassy_sync::{
    blocking_mutex::{Mutex, raw::CriticalSectionRawMutex},
    signal::Signal,
};
use embassy_time::{Duration, Instant};

/// Maximum commands retained during a capture, including any unfinished command.
pub const READ_TRACE_CAPACITY: usize = 12;

/// The terminal outcome of a captured READ(10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadTraceOutcome {
    Completed,
    Aborted,
    Rejected,
}

/// One received READ(10) and the terminal result, if already available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadTraceEntry {
    pub tag: u32,
    pub lba: u32,
    pub blocks: u16,
    pub started: Instant,
    pub end: Option<(Instant, ReadTraceOutcome)>,
}

struct Capture {
    entries: [Option<ReadTraceEntry>; READ_TRACE_CAPACITY],
    len: usize,
    next: usize,
    dropped: u32,
    generation: u32,
    last_read: Option<Instant>,
    frozen: bool,
}

/// Optional RAM-only diagnostic capture for a single MSC class and observer.
///
/// Arms at startup and after two seconds without a READ(10). The observer can
/// freeze and retrieve records even while the class is awaiting USB I/O.
/// While frozen the class still tracks when a READ(10) was last received.
/// Call `rearm` after draining to allow the next capture.
pub struct ReadTrace {
    capture: Mutex<CriticalSectionRawMutex, RefCell<Capture>>,
    started: Signal<CriticalSectionRawMutex, ()>,
}

impl ReadTrace {
    pub const fn new() -> Self {
        Self {
            capture: Mutex::new(RefCell::new(Capture {
                entries: [None; READ_TRACE_CAPACITY],
                len: 0,
                next: 0,
                dropped: 0,
                generation: 0,
                last_read: None,
                frozen: false,
            })),
            started: Signal::new(),
        }
    }

    /// Wait for the first command in the capture. Use from an independent task.
    pub async fn wait_started(&self) {
        self.started.wait().await;
    }

    /// Stop recording and return the number of commands omitted after capacity.
    /// A captured start without a terminal result stays visible in the snapshot.
    pub fn freeze(&self) -> u32 {
        self.capture.lock(|capture| {
            let mut capture = capture.borrow_mut();
            capture.frozen = true;
            capture.dropped
        })
    }

    /// Remove the oldest unread record from the frozen snapshot.
    pub fn pop(&self) -> Option<ReadTraceEntry> {
        self.capture.lock(|capture| {
            let mut capture = capture.borrow_mut();
            if !capture.frozen || capture.next == capture.len {
                return None;
            }
            let index = capture.next;
            capture.next += 1;
            capture.entries[index].take()
        })
    }

    /// Discard the frozen snapshot and allow another capture after a quiet gap.
    /// Returns false if the current snapshot was not frozen.
    pub fn rearm(&self) -> bool {
        self.capture.lock(|capture| {
            let mut capture = capture.borrow_mut();
            if !capture.frozen {
                return false;
            }
            self.started.reset();
            capture.len = 0;
            capture.next = 0;
            capture.dropped = 0;
            capture.generation = capture.generation.wrapping_add(1);
            capture.frozen = false;
            true
        })
    }

    pub(super) fn begin(
        &self,
        tag: u32,
        lba: u32,
        blocks: u16,
        now: Instant,
    ) -> Option<TraceGuard<'_>> {
        self.capture.lock(|capture| {
            let mut capture = capture.borrow_mut();
            let last = capture.last_read.replace(now);
            if capture.frozen
                || (capture.len == 0
                    && last.is_some_and(|last| now - last < Duration::from_secs(2)))
            {
                return None;
            }
            let index = capture.len;
            if index == READ_TRACE_CAPACITY {
                capture.dropped = capture.dropped.saturating_add(1);
                return None;
            }
            capture.entries[index] = Some(ReadTraceEntry {
                tag,
                lba,
                blocks,
                started: now,
                end: None,
            });
            capture.len += 1;
            if index == 0 {
                self.started.signal(());
            }
            Some(TraceGuard {
                trace: self,
                generation: capture.generation,
                index,
                outcome: ReadTraceOutcome::Aborted,
            })
        })
    }
}

impl Default for ReadTrace {
    fn default() -> Self {
        Self::new()
    }
}

pub(super) struct TraceGuard<'a> {
    trace: &'a ReadTrace,
    generation: u32,
    index: usize,
    pub(super) outcome: ReadTraceOutcome,
}

impl Drop for TraceGuard<'_> {
    fn drop(&mut self) {
        let now = Instant::now();
        self.trace.capture.lock(|capture| {
            let mut capture = capture.borrow_mut();
            if !capture.frozen
                && capture.generation == self.generation
                && let Some(entry) = &mut capture.entries[self.index]
            {
                entry.end = Some((now, self.outcome));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freeze_preserves_an_in_flight_start_and_rearm_ignores_its_late_end() {
        let trace = ReadTrace::new();
        let pending = trace.begin(11, 261, 1, Instant::from_millis(100)).unwrap();
        assert_eq!(trace.pop(), None);
        assert_eq!(trace.freeze(), 0);
        let entry = trace.pop().unwrap();
        assert_eq!((entry.tag, entry.lba, entry.blocks), (11, 261, 1));
        assert_eq!(entry.started, Instant::from_millis(100));
        assert_eq!(entry.end, None);
        assert_eq!(trace.pop(), None);
        assert!(trace.rearm());
        assert!(trace.begin(12, 262, 1, Instant::from_millis(200)).is_none());
        let next = trace.begin(13, 263, 4, Instant::from_millis(2200)).unwrap();
        drop(pending);
        assert_eq!(trace.freeze(), 0);
        let entry = trace.pop().unwrap();
        assert_eq!(entry.tag, 13);
        assert_eq!(entry.end, None);
        drop(next);
    }

    #[test]
    fn full_capture_keeps_earliest_commands_and_reports_omissions() {
        let trace = ReadTrace::new();
        for tag in 0..READ_TRACE_CAPACITY as u32 + 3 {
            let guard = trace.begin(tag, 261, 1, Instant::now());
            if let Some(mut guard) = guard {
                guard.outcome = ReadTraceOutcome::Completed;
            }
        }
        assert_eq!(trace.freeze(), 3);
        for tag in 0..READ_TRACE_CAPACITY as u32 {
            let entry = trace.pop().unwrap();
            assert_eq!(entry.tag, tag);
            assert_eq!(entry.end.unwrap().1, ReadTraceOutcome::Completed);
        }
        assert_eq!(trace.pop(), None);
        assert!(trace.rearm());
        assert!(!trace.rearm());
    }
}
