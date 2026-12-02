//! Deterministic pseudo-random comparison with an independent reference model.
//!
//! The model keeps the retained frames as owned vectors and recomputes retention as the
//! longest suffix of the current segment that fits in N bytes and K entries. It uses no
//! modular arithmetic and no index ring.

use iobewi_rolling_stream::{
    ConsumeError, Consumer, Peek, PublishError, ReadStatus, RollingBuffer, Selection,
};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone)]
struct MFrame {
    position: u64,
    bytes: Vec<u8>,
    tag: u8,
}

struct Model {
    n: usize,
    k: usize,
    written: u64,
    segment: u64,
    retained: Vec<MFrame>,
}

impl Model {
    fn oldest(&self) -> u64 {
        self.retained.first().map_or(self.written, |f| f.position)
    }

    fn publish(&mut self, bytes: &[u8], tag: u8) -> Result<u64, PublishError> {
        if bytes.is_empty() {
            return Err(PublishError::Empty);
        }
        if bytes.len() > self.n.min(65_535) {
            return Err(PublishError::TooLarge);
        }
        let position = self.written;
        self.written += bytes.len() as u64;
        let mut all = self.retained.clone();
        all.push(MFrame {
            position,
            bytes: bytes.to_vec(),
            tag,
        });
        // Longest suffix within N bytes and K frames.
        let mut keep = 0;
        let mut size = 0;
        for f in all.iter().rev() {
            if keep == self.k || size + f.bytes.len() > self.n {
                break;
            }
            keep += 1;
            size += f.bytes.len();
        }
        self.retained = all.split_off(all.len() - keep);
        Ok(position)
    }

    fn discontinuity(&mut self) {
        self.retained.clear();
        self.segment += 1;
    }

    fn byte(&self, p: u64) -> u8 {
        let f = self
            .retained
            .iter()
            .find(|f| f.position <= p && p < f.position + f.bytes.len() as u64)
            .unwrap();
        f.bytes[(p - f.position) as usize]
    }

    fn read_at(&self, position: u64, len: usize) -> (ReadStatus, Vec<u8>) {
        if len == 0 {
            return (ReadStatus::Ready, Vec::new());
        }
        if position < self.oldest() {
            return (ReadStatus::Expired, vec![0; len]);
        }
        if (position as u128) + (len as u128) > self.written as u128 {
            return (ReadStatus::Pending, vec![0; len]);
        }
        let bytes = (position..position + len as u64)
            .map(|p| self.byte(p))
            .collect();
        (ReadStatus::Ready, bytes)
    }

    fn select(&self, s: &Selection<u8>) -> Option<u64> {
        let target = self.written.saturating_sub(s.lag).max(self.oldest());
        let distance = |f: &MFrame| f.position.abs_diff(target);
        // Stable min_by_key keeps the first (oldest) frame among equals.
        let preferred = self
            .retained
            .iter()
            .filter(|f| (s.prefer)(&f.tag) && distance(f) <= s.max_shift)
            .min_by_key(|f| distance(f));
        preferred
            .or_else(|| self.retained.iter().min_by_key(|f| distance(f)))
            .map(|f| f.position)
    }
}

/// Reference consumer, written from the contract text.
struct MConsumer {
    position: Option<(u64, u64)>,
    pending: usize,
    discontinuity: bool,
    realign: bool,
}

impl MConsumer {
    fn peek(&mut self, m: &Model, s: &Selection<u8>, want: usize) -> (Peek, Vec<u8>) {
        self.pending = 0;
        let valid = matches!(self.position, Some((p, seg)) if seg == m.segment && p >= m.oldest());
        if !valid {
            if self.position.is_some() && !self.realign {
                return (Peek::Expired, Vec::new());
            }
            match m.select(s) {
                None => return (Peek::NoOrigin, Vec::new()),
                Some(p) => {
                    self.position = Some((p, m.segment));
                    self.discontinuity = true;
                }
            }
        }
        let p = self.position.unwrap().0;
        let available = m.written - p;
        if available == 0 {
            return (Peek::Pending, Vec::new());
        }
        let len = (want as u64).min(available) as usize;
        self.pending = len;
        let bytes = (p..p + len as u64).map(|q| m.byte(q)).collect();
        (
            Peek::Ready {
                len,
                discontinuity: self.discontinuity,
            },
            bytes,
        )
    }

    fn consume(&mut self, n: usize) -> Result<(), ConsumeError> {
        if self.pending == 0 {
            return Err(ConsumeError::NoPendingPeek);
        }
        if n == 0 || n > self.pending {
            return Err(ConsumeError::InvalidLength);
        }
        let (p, seg) = self.position.unwrap();
        self.position = Some((p + n as u64, seg));
        self.pending = 0;
        self.discontinuity = false;
        Ok(())
    }
}

fn even(tag: &u8) -> bool {
    tag.is_multiple_of(2)
}

fn check_invariants<const N: usize, const K: usize>(b: &RollingBuffer<N, K, u8>, m: &Model) {
    assert_eq!(b.written(), m.written);
    assert_eq!(b.oldest(), m.oldest());
    assert!(b.written() - b.oldest() <= N as u64);
    let frames: Vec<_> = b.frames().collect();
    assert!(frames.len() <= K);
    assert_eq!(frames.len(), m.retained.len());
    let mut next = b.oldest();
    for (f, r) in frames.iter().zip(&m.retained) {
        assert!(f.len >= 1);
        assert_eq!(
            (f.position, usize::from(f.len), f.tag),
            (r.position, r.bytes.len(), r.tag)
        );
        assert_eq!(f.position, next);
        next += u64::from(f.len);
        let mut out = vec![0; r.bytes.len()];
        assert_eq!(b.read_at(f.position, &mut out), ReadStatus::Ready);
        assert_eq!(out, r.bytes);
    }
    assert_eq!(next, b.written());
    let back: Vec<_> = b.frames().rev().collect();
    assert!(back.iter().rev().eq(frames.iter()));
}

fn campaign<const N: usize, const K: usize>(seed: u64, ops: usize) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut b = RollingBuffer::<N, K, u8>::new(0);
    let mut m = Model {
        n: N,
        k: K,
        written: 0,
        segment: 0,
        retained: Vec::new(),
    };
    let selections = [
        Selection {
            lag: 0,
            prefer: even,
            max_shift: 0,
        },
        Selection {
            lag: N as u64 / 2,
            prefer: even,
            max_shift: N as u64 / 4,
        },
        Selection {
            lag: u64::MAX,
            prefer: even,
            max_shift: u64::MAX,
        },
    ];
    let mut consumers: Vec<(Consumer<u8>, MConsumer, Selection<u8>)> = [true, false]
        .iter()
        .enumerate()
        .map(|(i, &realign)| {
            (
                Consumer::new(selections[i + 1], realign),
                MConsumer {
                    position: None,
                    pending: 0,
                    discontinuity: false,
                    realign,
                },
                selections[i + 1],
            )
        })
        .collect();
    let max_small = (N + 1).min(64) as u64;
    for _ in 0..ops {
        match rng.below(16) {
            0..=6 => {
                let len = if rng.below(8) == 0 {
                    rng.below(N as u64 + 2)
                } else {
                    rng.below(max_small + 1)
                } as usize;
                let start = b.written();
                let bytes: Vec<u8> = (0..len as u64).map(|i| (start + i) as u8 ^ 0x5a).collect();
                let tag = rng.below(4) as u8;
                assert_eq!(b.publish(&bytes, tag), m.publish(&bytes, tag));
            }
            7 => {
                if rng.below(8) == 0 {
                    b.discontinuity();
                    m.discontinuity();
                }
            }
            8 => {
                let span = m.written + 4;
                let position = match rng.below(4) {
                    0 => u64::MAX - rng.below(4),
                    _ => rng.below(span),
                };
                let len = rng.below(N as u64 + 3) as usize;
                let mut out = vec![0xee; len];
                let (status, bytes) = m.read_at(position, len);
                assert_eq!(b.read_at(position, &mut out), status);
                assert_eq!(out, bytes);
            }
            9 => {
                let s = &selections[rng.below(3) as usize];
                assert_eq!(b.select_origin(s), m.select(s));
            }
            10..=12 => {
                let (c, mc, s) = &mut consumers[rng.below(2) as usize];
                let want = rng.below(N as u64 + 2) as usize;
                let mut out = vec![0xee; want];
                let (expected, bytes) = mc.peek(&m, s, want);
                assert_eq!(c.peek(&b, &mut out), expected);
                let written = match expected {
                    Peek::Ready { len, .. } => len,
                    _ => 0,
                };
                assert_eq!(&out[..written], &bytes[..]);
                assert!(out[written..].iter().all(|&x| x == 0xee));
            }
            13 | 14 => {
                let (c, mc, _) = &mut consumers[rng.below(2) as usize];
                let n = rng.below(N as u64 + 2) as usize;
                assert_eq!(c.consume(n), mc.consume(n));
            }
            _ => {
                let (c, mc, _) = &mut consumers[rng.below(2) as usize];
                if rng.below(4) == 0 {
                    c.stop();
                    mc.position = None;
                    mc.pending = 0;
                }
            }
        }
        for (c, mc, _) in &consumers {
            assert_eq!(c.position(), mc.position.map(|p| p.0));
        }
        check_invariants(&b, &m);
    }
}

#[test]
fn small_rings_against_the_model() {
    for seed in 1..=10 {
        campaign::<7, 1>(seed, 100_000);
        campaign::<7, 2>(seed, 100_000);
        campaign::<8, 2>(seed, 100_000);
        campaign::<8, 8>(seed, 100_000);
        campaign::<64, 4>(seed, 100_000);
    }
}

#[test]
fn large_rings_against_the_model() {
    for seed in 1..=10 {
        campaign::<4096, 64>(seed, 10_000);
        campaign::<4096, 4096>(seed, 10_000);
    }
}
