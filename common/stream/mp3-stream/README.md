# MP3 stream

An allocation-free window of complete MPEG Layer III frames. Feed arbitrary
chunks to `Mp3Stream::push`. The framer confirms each frame using the next
compatible header, then the stream commits its original bytes and descriptor
together under an exclusive borrow. The trailing unconfirmed frame remains
outside the window. Each descriptor holds an absolute byte position, length
and `main_data_begin`. Frames are stored in an `iobewi-rolling-stream`
`RollingBuffer` and expire whole: once any byte of a frame is needed for newer
audio, its descriptor and all its bytes become unavailable together.

## Frames confirmed by the caller

A producer that already frames its input with `iobewi-mp3-framer` hands each
confirmed frame to `push_frame(frame, info)`. The frame is published at once,
through the same commit as `push`, without waiting for the next header and
without a compatibility check against the previous frame: a change of sample
rate or MPEG version keeps the retained history. Only the length
(`info.length`) and the sync word are checked; otherwise, or if the frame
exceeds the window, nothing changes. Validating the frame and its `FrameInfo`
is the caller's responsibility: the metadata, `main_data_begin` included, is
stored as given.
Publishing discards whatever `push` still holds unpublished, so a frame is
never published late, twice or out of order; the next `push` resynchronizes
without closing the segment. Use one input path per producer.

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

Retained frames are bounded by both the byte window `N` and the index of
`INDEX` entries: the oldest frame expires, whole, when either is full. Each
retained frame has a four-byte entry for its length and reservoir offset.
Absolute positions are derived by walking the entries from the oldest complete
frame. Expired entries leave before insertion so even a full index has room
for the incoming frame. Origin selection is linear in the number of retained
frames and uses constant auxiliary memory. Reads use the rolling window's
existing wraparound copy.

## Sizing the index

`Mp3Stream::<N, INDEX>::new()` accepts any `INDEX > 0`. A frame expires, whole,
when the incoming frame would exceed either limit: the `N` bytes of the window
or the `INDEX` entries of the index. Two sizing rules answer different
questions:

- **No extra expiry from a full index.** If no frame of the stream is shorter
  than `L` bytes, `INDEX >= floor(N / L)` guarantees that the index never
  causes additional frame expiry beyond that required by the byte capacity,
  whatever the frame sequence, VBR included. `index_capacity(N) = N / 24`
  is this rule for the framer's minimum supported frame of 24 bytes; it is the
  historical sizing and stays valid. For MPEG-1 Layer III at 32, 44.1 or
  48 kHz, no frame is shorter than 96 bytes, so `N / 96` gives the same
  guarantee for those streams.
- **Average-based sizing.** `INDEX = N / A`, with `A` the average frame size of
  the expected streams, keeps the index from filling first on average only. In
  VBR, a run of frames shorter than `A` fills the index first and frames
  expire earlier. It is a capacity estimate, not a guarantee.

Neither rule guarantees `N` retained bytes. Frames expire whole, so the
retained bytes can stay below `N` even when the index is large enough. With
`N = 98,304`, `INDEX = 1,024` and frames of 576 bytes, 170 frames fit and
97,920 bytes are retained. When the index is full, the retained bytes are the
sum of the last `INDEX` frame lengths.

`select_origin()` only considers retained frames, and `minimum_available` is
measured from a frame to the live edge. A policy whose `minimum_available`
exceeds what is actually retained returns no origin. Once frames have started
to expire in the current segment, at least `N - M + 1` bytes are retained when
the index cannot fill first, with `M` the longest frame of the stream; when it
can, the bound is the smaller of that and `INDEX` times the shortest frame.
Choose `minimum_available` within that bound.

The playing time retained follows the number of frames actually retained,
whichever limit expired the older ones. Each MPEG Layer III frame lasts at
least 24 ms (1,152 samples at 48 kHz or 576 at 24 kHz). `INDEX` is only an
upper bound on that count: a full index of 1,024 frames lasts at least 24.576 s,
but fewer frames may be retained.

Measured with Rust 1.99.1 on `riscv32imc-unknown-none-elf`, including the
framer's fixed scratch buffer:

| Type | Bytes |
| --- | --- |
| `Mp3Stream<98304, 4096>` (`index_capacity`) | 116,184 |
| `Mp3Stream<98304, 1024>` (`N / 96`) | 103,896 |
| `Mp3Stream<98304, 512>` | 101,848 |
| `Consumer` | 16 |

Caller buffers and consumer contexts are separate from the stream. Measure
again for a different target or compiler.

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
