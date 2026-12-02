extern crate std;

use super::*;
use ReadStatus::{Expired, Pending, Ready};
use std::vec::Vec;

const CBR: [u8; 4] = [0xff, 0xfb, 0x94, 0]; // MPEG-1, 128 kbit/s, 48 kHz
const VBR: [u8; 4] = [0xff, 0xfb, 0xb4, 0]; // MPEG-1, 192 kbit/s, 48 kHz
const LONG: [u8; 4] = [0xff, 0xfb, 0xd4, 0]; // MPEG-1, 256 kbit/s, 48 kHz
const SHORT: [u8; 4] = [0xff, 0xf3, 0x14, 0]; // MPEG-2, 8 kbit/s, 24 kHz

fn frame<const L: usize>(header: [u8; 4], tag: u8, reservoir: u16) -> [u8; L] {
    let mut bytes = [tag; L];
    bytes[..4].copy_from_slice(&header);
    if header[1] & 0x18 == 0x18 {
        bytes[4] = (reservoir >> 1) as u8;
        bytes[5] = ((reservoir & 1) << 7) as u8;
    } else {
        bytes[4] = reservoir as u8;
    }
    bytes
}

#[test]
fn origin_prefers_independent_complete_frames_and_respects_startup_minimum() {
    let mut stream = Mp3Stream::<1536, { index_capacity(1536) }>::new();
    let policy = OriginPolicy::new(960, 500);
    assert_eq!(stream.select_origin(policy), None);
    assert_eq!(stream.push(&frame::<384>(CBR, 1, 0)).accepted, 0);
    assert_eq!(stream.select_origin(policy), None);
    assert_eq!(stream.push(&frame::<576>(VBR, 2, 511)).accepted, 1);
    assert_eq!(stream.select_origin(policy), None);
    assert_eq!(stream.push(&frame::<384>(CBR, 3, 0)).accepted, 1);
    assert_eq!(stream.push(&CBR).accepted, 1);

    let frames: Vec<_> = stream.frames().collect();
    assert_eq!(frames.len(), 3);
    assert_eq!(
        frames[1],
        FrameDescriptor {
            position: 384,
            length: 576,
            main_data_begin: 511,
        }
    );
    assert_eq!(
        stream.select_origin(policy.with_fallback(0)),
        Some(frames[0])
    );
    assert_eq!(
        stream.select_origin(OriginPolicy::new(864, 384)),
        Some(frames[0])
    );
    assert_eq!(
        stream.select_origin(OriginPolicy::new(384, 384)),
        Some(frames[2])
    );
    assert_eq!(
        stream.select_origin(OriginPolicy::new(384, 385)),
        Some(frames[0])
    );
}

#[test]
fn dependent_fallback_requires_opt_in_and_respects_inclusive_distance() {
    let mut stream = Mp3Stream::<1024, { index_capacity(1024) }>::new();
    stream.push(&frame::<384>(CBR, 1, 13));
    stream.push(&frame::<384>(CBR, 2, 27));
    stream.push(&CBR);
    let policy = OriginPolicy::new(400, 384);
    assert_eq!(stream.select_origin(policy), None);
    assert_eq!(stream.select_origin(policy.with_fallback(15)), None);
    let fallback = stream.select_origin(policy.with_fallback(16)).unwrap();
    assert_eq!((fallback.position, fallback.main_data_begin), (384, 27));
    assert_eq!(
        stream.select_origin(OriginPolicy::new(400, 385).with_fallback(16)),
        None
    );
}

#[test]
fn variable_frames_expire_on_partial_overwrite_and_survive_repeated_wraps() {
    const CAPACITY: usize = 1000;
    let mut stream = Mp3Stream::<CAPACITY, { index_capacity(CAPACITY) }>::new();
    let mut accepted_data = Vec::new();
    let mut reference = Vec::new();
    let mut previous: Option<Vec<u8>> = None;
    for tag in 1..=16 {
        let next = if tag % 2 == 0 {
            frame::<576>(VBR, tag, 0).to_vec()
        } else {
            frame::<384>(CBR, tag, 0).to_vec()
        };
        let report = stream.push(&next);
        if let Some(bytes) = previous.replace(next) {
            assert_eq!(report.accepted, 1);
            reference.push(FrameDescriptor {
                position: accepted_data.len() as u64,
                length: bytes.len() as u16,
                main_data_begin: 0,
            });
            accepted_data.extend(bytes);
        }

        assert_eq!(stream.written(), accepted_data.len() as u64);
        let oldest = accepted_data.len().saturating_sub(CAPACITY);
        let expected: Vec<_> = reference
            .iter()
            .filter(|f| f.position >= oldest as u64)
            .copied()
            .collect();
        assert_eq!(stream.frames().collect::<Vec<_>>(), expected);
        for descriptor in expected {
            let start = descriptor.position as usize;
            let mut out = [0; 576];
            let output = &mut out[..usize::from(descriptor.length)];
            let end = start + output.len();
            assert_eq!(stream.read_at(descriptor.position, output), Ready);
            assert_eq!(output, &accepted_data[start..end]);
        }
        if oldest > 0 {
            assert_eq!(
                stream.select_origin(OriginPolicy::new(u64::MAX, 1)),
                stream.frames().next()
            );
            let mut out = [0xff];
            assert_eq!(stream.read_at(oldest as u64 - 1, &mut out), Expired);
            assert_eq!(out, [0]);
        }
    }
}

#[test]
fn full_index_evicts_before_inserting_and_supports_a_64_kib_target() {
    const CAPACITY: usize = 96 * 1024;
    const INDEX: usize = index_capacity(CAPACITY);
    assert_eq!(INDEX, 4096);
    use core::mem::size_of;
    use iobewi_rolling_stream::RollingBuffer;
    let table = size_of::<RollingBuffer<CAPACITY, INDEX, u16>>()
        - size_of::<RollingBuffer<CAPACITY, 0, u16>>();
    assert_eq!(table, 16 * 1024);
    let mut stream = Mp3Stream::<CAPACITY, INDEX>::new();
    let smallest = frame::<MIN_FRAME_LEN>(SHORT, 1, 0);
    for _ in 0..INDEX {
        stream.push(&smallest);
    }
    stream.push(&smallest);
    assert_eq!(stream.frames().count(), INDEX);
    assert_eq!(stream.frames().next().unwrap().position, 0);
    assert_eq!(stream.push(&SHORT).accepted, 1);
    assert_eq!(stream.frames().count(), INDEX);
    assert_eq!(
        stream.frames().next().unwrap().position,
        MIN_FRAME_LEN as u64
    );
    let lead = 64 * 1024;
    let target = stream.written() - lead;
    let expected = target / MIN_FRAME_LEN as u64 * MIN_FRAME_LEN as u64;
    assert_eq!(
        stream
            .select_origin(OriginPolicy::new(lead, lead))
            .unwrap()
            .position,
        expected
    );
}

#[test]
fn consumers_keep_independent_mappings_and_can_resynchronize_explicitly() {
    let mut stream = Mp3Stream::<1000, { index_capacity(1000) }>::new();
    for tag in 1..=3 {
        stream.push(&frame::<384>(CBR, tag, 0));
    }
    let mut slow = stream.open_consumer(OriginPolicy::new(768, 384)).unwrap();
    let fast = stream.open_consumer(OriginPolicy::new(384, 384)).unwrap();
    assert_eq!((slow.origin().position, fast.origin().position), (0, 384));

    let mut out = [0; 8];
    assert_eq!(stream.read(&slow, 394, &mut out), Ready);
    assert_eq!(out, [2; 8]);
    assert_eq!(stream.read(&slow, 394, &mut out), Ready);
    assert_eq!(out, [2; 8]);
    assert_eq!(stream.read(&fast, 384, &mut out), Pending);
    assert_eq!(stream.read(&fast, u64::MAX, &mut out), Pending);
    assert_eq!(out, [0; 8]);

    stream.push(&frame::<384>(CBR, 4, 0));
    assert_eq!(stream.read(&slow, 0, &mut out), Expired);
    assert_eq!(stream.read(&slow, 394, &mut out), Ready);
    assert_eq!(out, [2; 8]);
    assert_eq!(stream.read(&fast, 10, &mut out), Ready);
    assert!(!stream.resynchronize(&mut slow, OriginPolicy::new(384, 1001)));
    assert_eq!(slow.origin().position, 0);
    assert!(stream.resynchronize(&mut slow, OriginPolicy::new(384, 384)));
    assert_eq!(slow.origin().position, 768);
    assert_eq!(fast.origin().position, 384);
    {
        let temporary = stream.open_consumer(OriginPolicy::new(384, 384)).unwrap();
        assert_eq!(stream.read(&temporary, 10, &mut out), Ready);
        assert_eq!(out, [3; 8]);
    }
    assert_eq!(stream.push(&CBR).accepted, 1);
    assert_eq!(stream.written(), 1536);
}

#[test]
fn gap_is_processed_before_reacquired_frame_in_one_push() {
    let mut stream = Mp3Stream::<1536, { index_capacity(1536) }>::new();
    stream.push(&frame::<384>(CBR, 1, 0));
    stream.push(&CBR);
    let policy = OriginPolicy::new(384, 384);
    let mut reader = stream.open_consumer(policy).unwrap();
    let broken = frame::<384>(CBR, 2, 0);
    let recovered = frame::<384>(CBR, 3, 0);
    let input = [&broken[4..], &[0; 8], recovered.as_slice(), &CBR].concat();
    assert_eq!(
        stream.push(&input),
        PushReport {
            accepted: 1,
            rejected: 0
        }
    );
    assert_eq!(stream.written(), 768);
    assert_eq!(stream.frames().count(), 1);
    assert_eq!(stream.frames().next().unwrap().position, 384);

    let mut out = [0xff; 8];
    assert_eq!(stream.read(&reader, 394, &mut out), Expired);
    assert_eq!(stream.read_at(380, &mut out), Expired);
    assert_eq!(out, [0; 8]);
    assert!(stream.resynchronize(&mut reader, policy));
    assert_eq!(stream.read(&reader, 10, &mut out), Ready);
    assert_eq!(out, [3; 8]);
}

#[test]
fn gap_expires_readers_before_reacquisition_across_pushes() {
    let mut stream = Mp3Stream::<1536, { index_capacity(1536) }>::new();
    stream.push(&frame::<384>(CBR, 1, 0));
    stream.push(&CBR);
    let policy = OriginPolicy::new(384, 384);
    let mut reader = stream.open_consumer(policy).unwrap();
    let broken = frame::<384>(CBR, 2, 0);
    let recovered = frame::<384>(CBR, 3, 7);
    assert_eq!(stream.push(&broken[4..]).accepted, 0);
    assert_eq!(stream.read(&reader, 0, &mut [0; 4]), Ready);
    assert_eq!(stream.push(&[0; 8]).accepted, 0);
    assert_eq!(stream.read(&reader, 0, &mut []), Expired);
    assert_eq!(stream.frames().count(), 0);
    assert!(!stream.resynchronize(&mut reader, policy));
    assert_eq!(stream.push(&recovered[..3]).accepted, 0);
    assert_eq!(stream.push(&recovered[3..]).accepted, 0);
    assert_eq!(stream.push(&CBR).accepted, 1);
    assert_eq!(stream.select_origin(policy), None);
    assert!(stream.resynchronize(&mut reader, policy.with_fallback(0)));
    assert_eq!(
        (reader.origin().position, reader.origin().main_data_begin),
        (384, 7)
    );
}

#[test]
fn explicit_discontinuity_discards_partial_input() {
    let mut stream = Mp3Stream::<1024, { index_capacity(1024) }>::new();
    let old = frame::<384>(CBR, 1, 0);
    let fresh = frame::<384>(CBR, 2, 0);
    stream.push(&old);
    stream.push(&old[..50]);
    let reader = stream.open_consumer(OriginPolicy::new(384, 384)).unwrap();
    stream.discontinuity();
    assert_eq!(stream.written(), 384);
    assert_eq!(stream.read(&reader, 0, &mut [0; 1]), Expired);
    assert_eq!(stream.push(&old[50..]).accepted, 0);
    assert_eq!(stream.push(&fresh).accepted, 0);
    assert_eq!(stream.push(&CBR).accepted, 1);
    assert_eq!(stream.frames().count(), 1);
    let mut out = [0; 384];
    assert_eq!(stream.read_at(384, &mut out), Ready);
    assert_eq!(out, fresh);
}

#[test]
fn oversized_frame_commits_neither_bytes_nor_descriptor() {
    let mut stream = Mp3Stream::<600, { index_capacity(600) }>::new();
    stream.push(&frame::<384>(CBR, 1, 0));
    stream.push(&frame::<768>(LONG, 2, 0));
    let reader = stream.open_consumer(OriginPolicy::new(384, 384)).unwrap();
    let next = frame::<384>(CBR, 3, 0);
    assert_eq!(
        stream.push(&next),
        PushReport {
            accepted: 0,
            rejected: 1
        }
    );
    assert_eq!(stream.written(), 384);
    assert_eq!(stream.frames().count(), 0);
    assert_eq!(stream.read(&reader, 10, &mut [0; 1]), Expired);
    let mut out = [0xff; 384];
    assert_eq!(stream.read_at(384, &mut out), Pending);
    assert_eq!(out, [0; 384]);
    assert_eq!(stream.push(&CBR).accepted, 1);
    assert_eq!(stream.read_at(384, &mut out), Ready);
    assert_eq!(out, next);
}

#[test]
fn reduced_index_bounds_retention_by_frame_count() {
    const INDEX: usize = 4;
    let mut stream = Mp3Stream::<1536, INDEX>::new();
    let small = frame::<MIN_FRAME_LEN>(SHORT, 7, 0);
    for _ in 0..10 {
        stream.push(&small);
    }
    assert_eq!(stream.push(&SHORT).accepted, 1);
    let len = MIN_FRAME_LEN as u64;
    assert_eq!(stream.written(), 10 * len);
    let frames: Vec<_> = stream.frames().collect();
    assert_eq!(frames.len(), INDEX);
    assert_eq!(frames[0].position, 6 * len);

    let mut out = [0xaa; MIN_FRAME_LEN];
    assert_eq!(stream.read_at(5 * len, &mut out), Expired);
    assert!(out.iter().all(|&b| b == 0));
    assert_eq!(stream.read_at(6 * len, &mut out), Ready);
    assert_eq!(out, small);
    assert_eq!(stream.read_at(10 * len, &mut out), Pending);
}

#[test]
fn origin_minimum_beyond_index_retention_has_no_origin() {
    const INDEX: usize = 4;
    let mut stream = Mp3Stream::<1536, INDEX>::new();
    let small = frame::<MIN_FRAME_LEN>(SHORT, 7, 0);
    for _ in 0..10 {
        stream.push(&small);
    }
    stream.push(&SHORT);
    let retained = INDEX as u64 * MIN_FRAME_LEN as u64;
    let oldest = stream.frames().next().unwrap();
    assert_eq!(
        stream.select_origin(OriginPolicy::new(retained, retained)),
        Some(oldest)
    );
    assert_eq!(
        stream.select_origin(OriginPolicy::new(retained, retained + 1)),
        None
    );
    assert_eq!(
        stream.select_origin(OriginPolicy::new(retained, retained + 1).with_fallback(u64::MAX)),
        None
    );
}

#[test]
fn mpeg1_minimum_frame_sizing_keeps_the_byte_window_binding() {
    const CAPACITY: usize = 96 * 1024;
    const MPEG1_MIN: usize = 96; // MPEG-1, 32 kbit/s, 48 kHz: the shortest MPEG-1 frame
    const INDEX: usize = CAPACITY / MPEG1_MIN;
    assert_eq!(INDEX, 1024);
    let header = [0xff, 0xfb, 0x14, 0];
    let mut stream = Mp3Stream::<CAPACITY, INDEX>::new();
    let shortest = frame::<MPEG1_MIN>(header, 3, 0);
    for _ in 0..INDEX + 10 {
        stream.push(&shortest);
    }
    let oldest = stream.frames().next().unwrap().position;
    assert_eq!(stream.frames().count(), INDEX);
    assert_eq!(stream.written() - oldest, CAPACITY as u64);
}

// ---- push_frame: frames confirmed by the caller ------------------------------------------------

const CBR_44: [u8; 4] = [0xff, 0xfb, 0x90, 0]; // MPEG-1, 128 kbit/s, 44.1 kHz: 417 bytes

/// The frame and its info as an external framer confirms them.
fn confirmed<const L: usize>(header: [u8; 4], tag: u8, reservoir: u16) -> ([u8; L], FrameInfo) {
    let bytes = frame::<L>(header, tag, reservoir);
    let mut framer = Framer::new();
    let mut info = None;
    framer.push(&bytes, |_, _| unreachable!());
    framer.push(&header, |f, i| {
        assert_eq!(f, &bytes[..]);
        info = Some(i);
    });
    (bytes, info.unwrap())
}

fn retained<const N: usize, const K: usize>(stream: &Mp3Stream<N, K>) -> Vec<FrameDescriptor> {
    stream.frames().collect()
}

fn bytes_at<const N: usize, const K: usize>(
    stream: &Mp3Stream<N, K>,
    position: u64,
    len: usize,
) -> Vec<u8> {
    let mut out = std::vec![0; len];
    assert_eq!(stream.read_at(position, &mut out), Ready);
    out
}

#[test]
fn push_frame_publishes_at_once_with_its_bytes_position_and_reservoir() {
    let mut stream = Mp3Stream::<4096, { index_capacity(4096) }>::new();
    let (a, a_info) = confirmed::<384>(CBR, 1, 0);
    let (b, b_info) = confirmed::<576>(VBR, 2, 511);
    assert!(stream.push_frame(&a, a_info));
    assert_eq!(stream.written(), 384, "no next header is needed");
    assert!(stream.push_frame(&b, b_info));
    assert_eq!(stream.written(), 960);
    assert_eq!(
        retained(&stream),
        [
            FrameDescriptor {
                position: 0,
                length: 384,
                main_data_begin: 0
            },
            FrameDescriptor {
                position: 384,
                length: 576,
                main_data_begin: 511
            },
        ]
    );
    assert_eq!(bytes_at(&stream, 0, 384), a);
    assert_eq!(bytes_at(&stream, 384, 576), b);
}

#[test]
fn a_change_of_sample_rate_or_version_keeps_the_history() {
    let mut stream = Mp3Stream::<4096, { index_capacity(4096) }>::new();
    let (a, a_info) = confirmed::<384>(CBR, 1, 0);
    let (b, b_info) = confirmed::<417>(CBR_44, 2, 0);
    let (c, c_info) = confirmed::<24>(SHORT, 3, 0);
    assert!(stream.push_frame(&a, a_info));
    // A consumer opened on the 48 kHz frame, before the changes.
    let consumer = stream.open_consumer(OriginPolicy::new(384, 0)).unwrap();
    assert_eq!(consumer.origin().position, 0);
    assert!(stream.push_frame(&b, b_info)); // 44.1 kHz
    assert!(stream.push_frame(&c, c_info)); // MPEG-2, 24 kHz
    let positions: Vec<_> = stream.frames().map(|f| (f.position, f.length)).collect();
    assert_eq!(positions, [(0, 384), (384, 417), (801, 24)]);
    // The same consumer reads the three frames, intact, through the changes.
    let mut out = [0; 825];
    assert_eq!(stream.read(&consumer, 0, &mut out), Ready);
    assert_eq!(out[..], [&a[..], &b[..], &c[..]].concat()[..]);
}

#[test]
fn an_invalid_or_oversized_frame_is_rejected_without_any_change() {
    let mut stream = Mp3Stream::<1024, { index_capacity(1024) }>::new();
    let (a, a_info) = confirmed::<384>(CBR, 1, 0);
    assert!(stream.push_frame(&a, a_info));
    // `push` holds a complete frame awaiting its next header.
    let (p, _) = confirmed::<384>(CBR, 9, 0);
    assert_eq!(stream.push(&p).accepted, 0);
    let before = (stream.written(), retained(&stream));

    let (b, b_info) = confirmed::<384>(CBR, 2, 0);
    let mut no_sync = b;
    no_sync[1] = 0x1b;
    let (big, big_info) = confirmed::<1440>([0xff, 0xfb, 0xe8, 0], 3, 0); // 320 kbit/s, 32 kHz: 1,440 bytes, more than the window
    for (bytes, info) in [
        (&b[..383], b_info),
        (
            &b[..],
            FrameInfo {
                length: 383,
                ..b_info
            },
        ),
        (&no_sync[..], b_info),
        (
            &[][..],
            FrameInfo {
                length: 0,
                ..b_info
            },
        ),
        (&big[..], big_info),
    ] {
        assert!(!stream.push_frame(bytes, info));
        assert_eq!((stream.written(), retained(&stream)), before);
    }
    assert_eq!(bytes_at(&stream, 0, 384), a);
    // The `push` input is untouched too: the next header still publishes the held frame.
    assert_eq!(stream.push(&CBR).accepted, 1);
    assert_eq!(bytes_at(&stream, 384, 384), p);
}

#[test]
fn push_frame_discards_unpublished_push_input_and_push_resumes_without_a_discontinuity() {
    for held in [384, 100, 3] {
        let mut stream = Mp3Stream::<4096, { index_capacity(4096) }>::new();
        // `push` holds a complete frame (awaiting the next header) or part of one.
        let (p, _) = confirmed::<384>(CBR, 9, 0);
        assert_eq!(stream.push(&p[..held]).accepted, 0);
        let (a, a_info) = confirmed::<384>(CBR, 1, 0);
        assert!(stream.push_frame(&a, a_info));
        // `push` input again: the held bytes are gone, never published late, twice or before `a`.
        let (c, _) = confirmed::<384>(CBR, 3, 0);
        let (d, _) = confirmed::<384>(CBR, 4, 0);
        let report = stream.push(&[&c[..], &d[..], &CBR[..]].concat());
        assert_eq!((report.accepted, report.rejected), (2, 0));
        let positions: Vec<_> = stream.frames().map(|f| f.position).collect();
        assert_eq!(positions, [0, 384, 768], "held={held}");
        assert_eq!(
            bytes_at(&stream, 0, 1152),
            [&a[..], &c[..], &d[..]].concat()
        );
        // No segment closed: `a` stays readable through a consumer opened on it.
        let consumer = stream.open_consumer(OriginPolicy::new(1152, 0)).unwrap();
        let mut out = [0; 384];
        assert_eq!(stream.read(&consumer, 0, &mut out), Ready);
        assert_eq!(out, a);
    }
}

#[test]
fn push_after_push_frame_keeps_its_one_header_lookahead() {
    let mut stream = Mp3Stream::<4096, { index_capacity(4096) }>::new();
    let (a, a_info) = confirmed::<384>(CBR, 1, 0);
    assert!(stream.push_frame(&a, a_info));
    let (c, _) = confirmed::<384>(CBR, 3, 0);
    assert_eq!(
        stream.push(&c).accepted,
        0,
        "the next header still confirms a pushed frame"
    );
    assert_eq!(stream.written(), 384);
    assert_eq!(stream.push(&CBR).accepted, 1);
    assert_eq!(bytes_at(&stream, 384, 384), c);
}
