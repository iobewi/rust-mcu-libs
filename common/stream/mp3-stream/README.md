# MP3 stream

An allocation-free window of complete MPEG Layer III frames. Feed arbitrary
chunks to `Mp3Stream::push`. The framer confirms each frame using the next
compatible header, then the stream commits its original bytes and descriptor
together under an exclusive borrow. The trailing unconfirmed frame remains
outside the window. Each descriptor holds an absolute byte position, length
and `main_data_begin`. Frames are stored in an `iobewi-rolling-stream`
`RollingBuffer` and expire whole: once any byte of a frame is needed for newer
audio, its descriptor and all its bytes become unavailable together.

## Origins and reads

`OriginPolicy::new(nominal_lead, minimum_available)` chooses a complete retained
frame with `main_data_begin == 0` nearest to `written().saturating_sub(nominal_lead)`.
The amount of confirmed audio from that frame through the live edge must meet
`minimum_available`. Both values are byte counts. For example, a caller can
choose a 64 KiB nominal lead and a lower startup minimum. Ties within the same
class choose the older frame. Without an eligible independent frame, the
strict policy returns no origin.

`with_fallback(max_distance)` allows a reservoir-dependent frame when strict
selection fails. The frame must satisfy the same availability constraints and
be within the inclusive distance (in bytes) from the nominal target. A
confirmed frame is a structural entry only. Even `main_data_begin == 0`
does not validate the compressed payload or guarantee decoder acceptance.

Each consumer owns a fixed origin. Logical reads use checked
`origin.position + offset`. Read status applies to the whole requested range.
`Ready` copies all bytes, `Pending` indicates a future range or overflow, and
`Expired` indicates an expired frame or an invalidated segment. Expiry
takes priority when the range starts before retained bytes. An unavailable
read zero-fills the whole output. Zero-length absolute reads are ready at
any position. Logical reads first verify the context and map the offset.
An active consumer can read later retained offsets even after the frame at
its origin expires. Resynchronization only changes a context if a
new origin is available. Use a consumer with the stream that created it.

## Discontinuities

Call `discontinuity` for a known input interruption. It discards any
unconfirmed input and closes the current segment. A framer synchronization
loss or a rejected frame also closes the segment before any subsequent frame
is published, even in the same `push`. The next confirmed frame begins at the
current absolute write position. The producer counter never rewinds. Bytes
from prior segments become unavailable to both absolute and logical reads, and
prior contexts stay expired until explicitly resynchronized. The crate does
not assume reservoir continuity across missing data.

If a frame exceeds the window size or the absolute position space, its bytes
and descriptor are not published. `PushReport` counts accepted and rejected
confirmed frames, and a call can continue processing frames after a rejection.

## Ownership and memory

The crate is `no_std` with no heap or platform dependency. The caller owns
synchronization when sharing the stream. Production requires `&mut`, reads
require `&self`, and the stream holds no per-reader state. A reader can be
created, resynchronized or dropped without changing producer progress.

The index has exactly `index_capacity(N) = N / 24` entries, so for MPEG frames
the byte window, not the index, bounds retention. The framer's
minimum supported frame length is 24 bytes. Each retained frame has a four-byte
entry for its length and reservoir offset. Absolute positions are derived by
walking the entries from the oldest complete frame. Expired entries leave
before insertion so even a full index has room for the incoming frame.
Origin selection is linear in the number of retained frames and uses constant
auxiliary memory. Reads use the rolling window's existing wraparound copy.

For 96 KiB of audio this is 4,096 entries, or exactly 16 KiB for the table,
plus the rolling and index bookkeeping and the framer's fixed scratch buffer.
On `riscv32imc-unknown-none-elf`, Rust 1.99.1 reports
`size_of::<Mp3Stream<98304, 4096>>() == 116184` bytes (about 113.5 KiB)
and `size_of::<Consumer>() == 16` bytes. Caller buffers and consumer contexts
are separate from the stream. Measure again for a different target or compiler.

## Example

```rust
use iobewi_mp3_stream::{Mp3Stream, OriginPolicy, ReadStatus, index_capacity};

const CAPACITY: usize = 1024;
let mut stream = Mp3Stream::<CAPACITY, { index_capacity(CAPACITY) }>::new();
// Synthetic structural fixture.
let header = [0xff, 0xfb, 0x94, 0];
let mut frame = [0; 384];
frame[..4].copy_from_slice(&header);
assert_eq!(stream.push(&frame).accepted, 0);
assert_eq!(stream.push(&header).accepted, 1);
let reader = stream.open_consumer(OriginPolicy::new(384, 384)).unwrap();
let mut out = [0; 4];
assert_eq!(stream.read(&reader, 0, &mut out), ReadStatus::Ready);
assert_eq!(out, header);
```

Tests use structural fixtures to verify framing, byte retention and consumer
mapping. They do not measure actual audio decoding.
