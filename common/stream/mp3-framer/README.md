# MP3 framer

Incremental, allocation-free MPEG Audio Layer III structural framing for embedded
byte streams. No decoder, encoder, network transport, USB or retention policy.

Supports MPEG-1, MPEG-2 and MPEG-2.5 Layer III, indexed bitrates (CBR/VBR),
padding, optional CRC location, mono/stereo and main_data_begin extraction.
Free-format, other layers and reserved header values are rejected. CRC values
and compressed audio payloads are not validated.

`Framer::push` accepts arbitrary chunk boundaries and emits borrowed complete
frames through a callback. A compatible next header (same version and sample
rate) is required for each emission, including after synchronization; bitrate,
padding, CRC and channel mode may vary. This adds one header of lookahead.
An unconfirmed final frame is intentionally not emitted. Invalid boundaries
trigger a bytewise search; a false header pair is still possible, and structural
framing cannot prove audible decoding. Corruption can cause loss of frames.
`is_synchronized` reports the last observed boundary validation state, not
network readiness. Call `reset` on known transport discontinuities; old partial
data must not cross streams. Format changes can discard the preceding frame.

`Framer::push_with_events` reports a discontinuity when a previously synchronized
boundary is rejected. It reports the gap before any subsequently confirmed
frame, including when both occur during one call. Initial searching and
`reset` emit no event. The shortest supported frame is 24 bytes (MPEG-2,
8 kbit/s, 24 kHz, no padding).

`main_data_begin == 0` indicates no backward bit-reservoir reference, not a
guarantee of seamless audio. The consumer decides how to handle gaps.

The framer owns a fixed 1445-byte array plus a length and synchronization flag.
No heap or unsafe code. Callbacks execute synchronously and must not retain
borrowed frames. The library does not queue frames or apply backpressure.

```rust
use iobewi_mp3_framer::Framer;
let mut framer = Framer::new();
// Synthetic structural fixture, not an audio sample.
let header = [0xff, 0xfb, 0x94, 0x00];
let mut data = [0; 388];
data[..4].copy_from_slice(&header);
data[384..].copy_from_slice(&header);
let mut emitted = 0;
framer.push(&data, |frame, info| {
    assert_eq!(frame.len(), 384);
    assert_eq!(frame.len(), info.length);
    emitted += 1;
});
assert_eq!(emitted, 1);
framer.reset();
```

Host validation: `cargo test -p iobewi-mp3-framer` and
`cargo clippy -p iobewi-mp3-framer --all-targets -- -D warnings`.
Synthetic structural fixtures are not decodable audio qualification.
