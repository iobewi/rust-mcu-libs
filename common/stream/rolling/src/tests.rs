extern crate std;

use super::*;
use ReadStatus::{Expired, Pending, Ready};
use std::vec::Vec;

fn never(_: &u8) -> bool {
    false
}
fn zero(tag: &u8) -> bool {
    *tag == 0
}
const NEAREST: Selection<u8> = Selection {
    lag: 0,
    prefer: never,
    max_shift: 0,
};
const fn lag(lag: u64) -> Selection<u8> {
    Selection {
        lag,
        prefer: never,
        max_shift: 0,
    }
}

type Small = RollingBuffer<8, 4, u8>;

fn positions<const N: usize, const K: usize>(b: &RollingBuffer<N, K, u8>) -> Vec<(u64, u16)> {
    b.frames().map(|f| (f.position, f.len)).collect()
}

#[test]
fn d1_consume_beyond_the_peek_is_rejected_without_effect() {
    let mut b = Small::new(0);
    b.publish(b"abcdefgh", 0).unwrap();
    let mut c = Consumer::new(lag(8), true);
    let mut out = [0; 3];
    assert_eq!(
        c.peek(&b, &mut out),
        Peek::Ready {
            len: 3,
            discontinuity: true
        }
    );
    assert_eq!(c.consume(4), Err(ConsumeError::InvalidLength));
    assert_eq!(c.consume(0), Err(ConsumeError::InvalidLength));
    assert_eq!(c.position(), Some(0));
    assert_eq!(c.consume(3), Ok(()));
    assert_eq!(c.position(), Some(3));
}

#[test]
fn d2_a_peek_is_validated_once() {
    let mut b = Small::new(0);
    b.publish(b"abcdefgh", 0).unwrap();
    let mut c = Consumer::new(lag(8), true);
    let mut out = [0; 8];
    c.peek(&b, &mut out);
    assert_eq!(c.consume(5), Ok(()));
    assert_eq!(c.consume(1), Err(ConsumeError::NoPendingPeek));
    assert_eq!(c.position(), Some(5));
}

#[test]
fn d3_only_the_latest_peek_counts() {
    let mut b = Small::new(0);
    b.publish(b"abcdefgh", 0).unwrap();
    let mut c = Consumer::new(lag(8), true);
    let (mut long, mut short) = ([0; 6], [0; 2]);
    c.peek(&b, &mut long);
    c.peek(&b, &mut short);
    assert_eq!(c.consume(6), Err(ConsumeError::InvalidLength));
    assert_eq!(c.consume(2), Ok(()));
    assert_eq!(c.position(), Some(2));
}

#[test]
fn d4_stop_discards_the_pending_peek() {
    let mut b = Small::new(0);
    b.publish(b"abcdefgh", 0).unwrap();
    let mut c = Consumer::new(lag(8), true);
    c.peek(&b, &mut [0; 4]);
    c.stop();
    assert_eq!(c.consume(4), Err(ConsumeError::NoPendingPeek));
    assert_eq!(c.position(), None);
}

#[test]
fn d5_absolute_reads_do_not_touch_the_consumer() {
    let mut b = Small::new(0);
    b.publish(b"abcd", 0).unwrap();
    b.publish(b"efgh", 0).unwrap();
    let mut c = Consumer::new(lag(8), true);
    let mut out = [0; 4];
    c.peek(&b, &mut out);
    let mut other = [0; 2];
    assert_eq!(b.read_at(6, &mut other), Ready);
    assert_eq!(b.read_at(0, &mut [0; 9]), Pending);
    assert_eq!(c.consume(4), Ok(()));
    assert_eq!(
        c.peek(&b, &mut out),
        Peek::Ready {
            len: 4,
            discontinuity: false
        }
    );
    assert_eq!(&out, b"efgh");
}

#[test]
fn d6_discontinuity_is_reported_until_a_consume_succeeds() {
    let mut b = Small::new(0);
    b.publish(b"abcd", 0).unwrap();
    let mut c = Consumer::new(lag(0), true);
    let mut out = [0; 4];
    c.peek(&b, &mut out);
    c.consume(4).unwrap();
    b.publish(b"efgh", 0).unwrap();
    b.publish(b"ijkl", 0).unwrap();
    b.publish(b"mnop", 0).unwrap(); // the frame at position 4 expires
    for _ in 0..3 {
        assert_eq!(
            c.peek(&b, &mut out),
            Peek::Ready {
                len: 4,
                discontinuity: true
            }
        );
        assert_eq!(&out, b"mnop");
    }
    c.consume(2).unwrap();
    assert_eq!(
        c.peek(&b, &mut out),
        Peek::Ready {
            len: 2,
            discontinuity: false
        }
    );
}

#[test]
fn d7_a_consumer_at_the_live_edge_detects_a_new_segment() {
    for realign in [true, false] {
        let mut b = Small::new(0);
        b.publish(b"abcd", 0).unwrap();
        let mut c = Consumer::new(lag(4), realign);
        let mut out = [0; 4];
        c.peek(&b, &mut out);
        c.consume(4).unwrap();
        assert_eq!(c.position(), Some(b.written()));
        b.discontinuity();
        b.publish(b"wxyz", 0).unwrap();
        assert_eq!(b.oldest(), 4);
        let expected = if realign {
            Peek::Ready {
                len: 4,
                discontinuity: true,
            }
        } else {
            Peek::Expired
        };
        assert_eq!(c.peek(&b, &mut out), expected);
    }
}

#[test]
fn d8_a_full_index_never_prevents_an_origin() {
    // K sized for 8-byte frames receives 1-byte frames: retention shrinks, nothing blocks.
    let mut b = RollingBuffer::<64, 8, u8>::new(0);
    let mut c = Consumer::new(lag(48), true);
    for i in 0..100u8 {
        b.publish(&[i], 1).unwrap();
        assert_eq!(b.frames().count(), usize::from(i + 1).min(8));
        assert!(b.select_origin(&lag(48)).is_some());
        assert!(matches!(c.peek(&b, &mut [0; 4]), Peek::Ready { .. }));
    }
    assert_eq!(b.written() - b.oldest(), 8);
    assert_eq!(b.select_origin(&lag(48)), Some(b.oldest()));
}

#[test]
fn d9_preference_is_bounded_then_nearest_frame_wins() {
    let mut b = RollingBuffer::<64, 8, u8>::new(0);
    for tag in [0, 1, 1, 1, 1] {
        b.publish(&[tag; 4], tag).unwrap();
    }
    // written 20, target 12; preferred frame at 0 is 12 bytes away.
    let mut s = Selection {
        lag: 8,
        prefer: zero,
        max_shift: 11,
    };
    assert_eq!(b.select_origin(&s), Some(12));
    s.max_shift = 12;
    assert_eq!(b.select_origin(&s), Some(0));
    assert_eq!(b.select_origin(&lag(8)), Some(12));
}

#[test]
fn d10_ties_choose_the_older_frame() {
    let mut b = RollingBuffer::<64, 8, u8>::new(0);
    for _ in 0..3 {
        b.publish(&[0; 4], 0).unwrap();
    }
    // written 12, target 6: frames at 4 and 8 are both 2 bytes away.
    assert_eq!(b.select_origin(&lag(6)), Some(4));
    let both = Selection {
        lag: 6,
        prefer: zero,
        max_shift: 2,
    };
    assert_eq!(b.select_origin(&both), Some(4));
}

fn snapshot<const N: usize, const K: usize>(
    b: &RollingBuffer<N, K, u8>,
) -> ([u8; N], Vec<(u64, u16)>, u64, u64, u64) {
    (b.data, positions(b), b.oldest, b.written, b.segment)
}

#[test]
fn d11_rejected_frames_change_nothing() {
    let mut b = Small::new(0);
    b.publish(b"abc", 0).unwrap();
    let before = snapshot(&b);
    assert_eq!(b.publish(b"", 0), Err(PublishError::Empty));
    assert_eq!(b.publish(b"123456789", 0), Err(PublishError::TooLarge));
    assert_eq!(snapshot(&b), before);

    let mut big = RollingBuffer::<70_000, 2, u8>::new(0);
    let frame = std::vec![1; 65_536];
    assert_eq!(big.publish(&frame, 0), Err(PublishError::TooLarge));
    assert!(big.publish(&frame[1..], 0).is_ok());

    let mut b = Small::new(0);
    b.written = u64::MAX - 2;
    b.oldest = b.written;
    b.publish(b"ab", 0).unwrap();
    let full = snapshot(&b);
    assert_eq!(b.publish(b"c", 0), Err(PublishError::Exhausted));
    assert_eq!(snapshot(&b), full);
    let mut out = [0; 2];
    assert_eq!(b.read_at(u64::MAX - 2, &mut out), Ready);
    assert_eq!(&out, b"ab");
    assert_eq!(b.read_at(u64::MAX - 1, &mut out), Pending);
}

#[test]
fn d12_marked_bytes_survive_many_wraps_without_aliasing() {
    let mut b = RollingBuffer::<7, 3, u8>::new(0);
    let mut sizes = [3usize, 5, 1, 7, 2, 4, 6].iter().cycle();
    for _ in 0..200 {
        let start = b.written();
        let len = *sizes.next().unwrap();
        let frame: Vec<u8> = (start..start + len as u64).map(|p| p as u8).collect();
        b.publish(&frame, 0).unwrap();
        assert!(b.written() - b.oldest() <= 7);
        for f in b.frames() {
            let mut out = [0; 7];
            let out = &mut out[..usize::from(f.len)];
            assert_eq!(b.read_at(f.position, out), Ready);
            for (i, byte) in out.iter().enumerate() {
                assert_eq!(*byte, (f.position + i as u64) as u8);
            }
        }
        if b.oldest() > 0 {
            assert_eq!(b.read_at(b.oldest() - 1, &mut [0]), Expired);
        }
    }
}

#[test]
fn d13_peek_writes_only_the_reported_bytes() {
    let mut b = Small::new(0);
    let mut c = Consumer::new(lag(0), false);
    let mut out = [0xee; 6];
    assert_eq!(c.peek(&b, &mut out), Peek::NoOrigin);
    assert_eq!(out, [0xee; 6]);
    b.publish(b"ab", 0).unwrap();
    assert_eq!(
        c.peek(&b, &mut out),
        Peek::Ready {
            len: 2,
            discontinuity: true
        }
    );
    assert_eq!(out, *b"ab\xee\xee\xee\xee");
    c.consume(2).unwrap();
    out = [0xee; 6];
    assert_eq!(c.peek(&b, &mut out), Peek::Pending);
    assert_eq!(out, [0xee; 6]);
    b.publish(b"cdefgh", 0).unwrap();
    b.publish(b"ijkl", 0).unwrap(); // the position (2) expires with its frame
    assert_eq!(c.peek(&b, &mut out), Peek::Expired);
    assert_eq!(out, [0xee; 6]);
}

#[test]
fn empty_destination_binds_but_records_no_pending_peek() {
    let mut b = Small::new(0);
    b.publish(b"ab", 0).unwrap();
    let mut c = Consumer::new(lag(0), true);
    assert_eq!(
        c.peek(&b, &mut []),
        Peek::Ready {
            len: 0,
            discontinuity: true
        }
    );
    assert_eq!(c.position(), Some(0));
    assert_eq!(c.consume(1), Err(ConsumeError::NoPendingPeek));

    // At the live edge, no byte is available: Pending takes precedence.
    c.peek(&b, &mut [0; 2]);
    c.consume(2).unwrap();
    assert_eq!(c.position(), Some(b.written()));
    assert_eq!(c.peek(&b, &mut []), Peek::Pending);
    assert_eq!(c.consume(1), Err(ConsumeError::NoPendingPeek));
}

#[test]
fn absolute_ranges_apply_whole_range_precedence() {
    let mut b = Small::new(0);
    assert_eq!(b.read_at(0, &mut [0]), Pending);
    b.publish(b"abcd", 0).unwrap();
    b.publish(b"efgh", 0).unwrap();
    b.publish(b"ijkl", 0).unwrap();
    assert_eq!((b.oldest(), b.written()), (4, 12));
    for position in [0, 4, 12, 13, u64::MAX] {
        assert_eq!(b.read_at(position, &mut []), Ready);
    }
    for (position, len, status) in [
        (2, 1, Expired),
        (3, 2, Expired),
        (3, 10, Expired),
        (4, 9, Pending),
        (11, 2, Pending),
        (12, 1, Pending),
        (u64::MAX, 1, Pending),
        (4, 8, Ready),
    ] {
        let mut out = [0xff; 10];
        assert_eq!(b.read_at(position, &mut out[..len]), status);
        if status != Ready {
            assert!(out[..len].iter().all(|&x| x == 0));
        }
        assert!(out[len..].iter().all(|&x| x == 0xff));
    }
}

#[test]
fn whole_frames_expire_and_frames_iterate_both_ways() {
    let mut b = RollingBuffer::<10, 8, u8>::new(0);
    b.publish(b"aaaa", 1).unwrap();
    b.publish(b"bbbb", 2).unwrap();
    b.publish(b"cc", 3).unwrap();
    assert_eq!(positions(&b), [(0, 4), (4, 4), (8, 2)]);
    // 3 more bytes need 13 - 10 = 3 bytes: the whole first frame expires.
    assert_eq!(b.publish(b"ddd", 4), Ok(10));
    assert_eq!(b.oldest(), 4);
    assert_eq!(b.read_at(3, &mut [0]), Expired);
    let back: Vec<_> = b.frames().rev().map(|f| (f.position, f.tag)).collect();
    assert_eq!(back, [(10, 4), (8, 3), (4, 2)]);
    let mut it = b.frames();
    assert_eq!(it.next().map(|f| f.position), Some(4));
    assert_eq!(it.next_back().map(|f| f.position), Some(10));
    assert_eq!(it.next().map(|f| f.position), Some(8));
    assert!(it.next_back().is_none());
}

#[test]
fn discontinuity_expires_retained_frames() {
    let mut b = Small::new(0);
    b.publish(b"abcd", 0).unwrap();
    let segment = b.segment();
    b.discontinuity();
    assert_ne!(b.segment(), segment);
    assert_eq!((b.oldest(), b.written(), b.frames().count()), (4, 4, 0));
    assert_eq!(b.read_at(0, &mut [0]), Expired);
    assert_eq!(b.select_origin(&NEAREST), None);
}

#[test]
fn index_entry_costs_two_bytes_plus_the_tag() {
    use core::mem::size_of;
    let entries = |k: usize, one: usize| k * (2 + one);
    assert_eq!(
        size_of::<RollingBuffer<64, 9, u16>>() - size_of::<RollingBuffer<64, 1, u16>>(),
        entries(8, 2)
    );
    assert_eq!(
        size_of::<RollingBuffer<64, 9, ()>>() - size_of::<RollingBuffer<64, 1, ()>>(),
        entries(8, 0)
    );
}
