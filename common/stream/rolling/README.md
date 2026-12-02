# Rolling frame stream

## Summary

A bounded, allocation-free overwrite ring of opaque frames, with absolute positions,
a compact frame index and independent sequential consumers. The producer never waits
for a consumer: the oldest frames expire whole. Extracted from USB Radio golden c118e0c;
the frame index comes from `iobewi-mp3-stream`.

## Responsibilities

- Retain the latest complete frames in `N` bytes and at most `K` index entries.
- Give each frame an absolute position, a length and an opaque `Copy` tag.
- Read complete ranges at absolute positions: `Ready`, `Pending` or `Expired`.
- Close a segment on a known discontinuity.
- Select an origin frame near a target lag, with a caller predicate on tags.
- Deliver bytes sequentially to independent consumers, with explicit validation.

## Non-responsibilities

- No network, USB, sector, FAT, MP3 or device behavior; the tag is never interpreted.
- No synchronization, timers, producer backpressure or consumer registration.

## Public API

`RollingBuffer<N, K, T = ()>::new(blank)` requires `N > 0` and `K > 0`; `blank` only
fills unused index slots.

`publish(frame, tag)` stores a complete frame and returns its position. It rejects
an empty frame (`Empty`), a frame longer than `min(N, 65535)` bytes (`TooLarge`) and
a frame whose end would exceed `u64::MAX` (`Exhausted`). A rejected frame changes
nothing. Otherwise the oldest frames expire, whole, until the new frame fits in `N`
bytes and an index entry is free; then the frame is copied and indexed.

`discontinuity()` expires every retained frame and changes `segment()`. The next frame
starts at `written()`, which never rewinds.

`written()` is the exclusive end of published bytes. `oldest()` is the position of the
oldest retained frame, or `written()` when nothing is retained. It is always a frame
boundary of the current segment and `written() - oldest() <= N`.

`frames()` iterates the retained frames of the current segment, oldest first, and can
run backward.

`select_origin(&Selection { lag, prefer, max_shift })` returns `None` only when no
frame is retained. The target is `max(oldest(), written() - lag)` (saturating). The
frame nearest to the target whose tag satisfies `prefer` wins when its distance is at
most `max_shift`; otherwise the frame nearest to the target wins. Ties pick the older
frame. Selection is deterministic.

### Absolute reads

`read_at(position, out)` classifies the half-open range `[position, position + out.len())`
in this order:

1. An empty range is `Ready` at any position.
2. A nonempty range starting before `oldest()` is `Expired`, including ranges that also
   request future bytes or whose end overflows.
3. If the end exceeds `written()` or cannot be represented as a `u64`, it is `Pending`.
4. Otherwise it is `Ready` and every byte is copied, across wraparound if needed.

`Pending` and `Expired` zero-fill the whole output. Reads never change the buffer or a
consumer. A range larger than `N` can never become `Ready`.

### Consumers

`Consumer::new(selection, realign)` is a stopped cursor. The buffer keeps no reference
to it, so consumers are created and dropped freely.

`peek(&buffer, out)` copies without advancing:

1. Any earlier peek is forgotten.
2. A stopped consumer binds to `select_origin`; `NoOrigin` if none.
3. A position from another segment, or before `oldest()`, is invalid. With `realign` the
   consumer binds again (`NoOrigin` if none, position unchanged); otherwise `Expired`.
4. With no byte after the position, `Pending`.
5. Otherwise `n = min(out.len(), written() - position)` bytes are copied into `out[..n]`
   and `Ready { len: n, discontinuity }` is returned.

Each bind or realignment sets the `discontinuity` flag. Every `Ready` reports it, and only
a successful `consume` clears it, so a notice is not lost when a delivery is abandoned.
On `Ready`, `out[len..]` is left untouched; on any other result `out` is untouched.
`peek` never zero-fills. An empty `out` follows the same steps: after binding or
realignment if needed, it returns `Pending` when the position has reached `written()`,
otherwise `Ready { len: 0, .. }`. In both cases nothing is recorded to consume.

`consume(n)` advances by `n` bytes of the latest `peek`. It requires a pending peek
(`NoPendingPeek`) and `1 <= n <= len` (`InvalidLength`); a rejection changes nothing.
After a success nothing is pending. `stop()` forgets the position and any pending peek.
`position()` reports the current position.

Precondition: one delivery at a time per consumer. A delivery that is abandoned must not
call `consume`. A late `consume` after a newer `peek` cannot be detected and applies to
the newer peek. Only binding and realignment place the position on a frame start; a
partial `consume` may leave it inside a frame. Use a consumer with the buffer that
bound it.

## Lifecycle

The producer holds `&mut RollingBuffer` and publishes complete frames; readers hold
`&RollingBuffer`. The caller wraps shared access in its own synchronization primitive.
Each consumer is owned by its reader and passed the buffer on each `peek`.

## Validation

`cargo test -p iobewi-rolling-stream`. Unit tests cover the contract cases: consume
validation, latest-peek rule, `stop`, read isolation, persistent discontinuity notice,
segment change at the live edge, small frames filling the index, bounded preference,
ties, rejected frames without mutation, wraparound with position-marked bytes, and the
destination rules of `peek`. `tests/model.rs` compares buffer and two consumers
(realigning and not) with an independent reference model over 10 deterministic seeds:
100,000 operations per seed for `N` in {7, 8, 64} and `K` in {1, 2, 4, 8}, and
10,000 operations per seed for `N = 4096` with `K` in {64, 4096}.
Hardware acceptance belongs to the consumer.

## Known limitations

Old frames expire. A frame is at most `min(N, 65535)` bytes. With `K` frames of minimum
size the index, not the byte ring, bounds retention. Position exhaustion at `u64::MAX`
stops production. `segment()` wraps after 2^64 discontinuities and is compared for
equality only. A consumer detects a late or mismatched `consume` only by its length.

## Migration provenance

Ported from `iobewi/iobewi_old` at `345378e`, `stream/rolling`.
See [issue #66 parity and evidence](../../../docs/migrations/66-usb-stream.md).
The session, pacing and prefix-insertion API of that port is replaced by this contract;
the byte copy and the absolute range rules are kept.

## Resource bounds

The crate is `no_std`, `forbid(unsafe_code)`, with no heap, internal mutex or timer.
Storage is an inline `[u8; N]`, `K` index entries of `2 + size_of::<T>()` bytes (with
padding) and fixed counters. Measured with Rust 1.99.1 on `riscv32imc-unknown-none-elf`:

| Type | Bytes |
| --- | --- |
| `RollingBuffer<98304, 1024, u16>` | 102,432 |
| `RollingBuffer<98304, 4096, u16>` | 114,720 |
| `RollingBuffer<98304, 1024, ()>` | 100,384 |
| `Consumer<u16>` | 56 |

Measure again for another target or compiler.

`publish` copies the frame once and expires at most `K` frames, each in constant time,
so one call costs O(len + K) and the expiries are amortized O(1) per published frame.
`read_at` and `peek` are linear in the bytes copied. `frames` yields each frame in
constant time. `select_origin`, and so a `peek` that binds or realigns, is linear in the
number of retained frames. All operations use constant auxiliary memory.

## Example

```rust
use iobewi_rolling_stream::{Consumer, Peek, ReadStatus, RollingBuffer, Selection};

let mut buffer = RollingBuffer::<8, 4>::new(());
assert_eq!(buffer.publish(b"abcd", ()), Ok(0));
assert_eq!(buffer.publish(b"efgh", ()), Ok(4));
assert_eq!(buffer.publish(b"ij", ()), Ok(8)); // "abcd" expires whole
assert_eq!(buffer.oldest(), 4);

let mut out = [0; 4];
assert_eq!(buffer.read_at(6, &mut out), ReadStatus::Ready);
assert_eq!(&out, b"ghij");
assert_eq!(buffer.read_at(2, &mut out), ReadStatus::Expired);

let latest = Selection { lag: 0, prefer: |_| false, max_shift: 0 };
let mut consumer = Consumer::new(latest, true);
assert_eq!(consumer.peek(&buffer, &mut out), Peek::Ready { len: 2, discontinuity: true });
assert_eq!(&out[..2], b"ij");
consumer.consume(2).unwrap();
assert_eq!(consumer.peek(&buffer, &mut out), Peek::Pending);
```
