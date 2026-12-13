# oxideav-ogg

[![CI](https://github.com/OxideAV/oxideav-ogg/actions/workflows/ci.yml/badge.svg)](https://github.com/OxideAV/oxideav-ogg/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/oxideav-ogg.svg)](https://crates.io/crates/oxideav-ogg) [![docs.rs](https://docs.rs/oxideav-ogg/badge.svg)](https://docs.rs/oxideav-ogg) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Pure-Rust **Ogg** container (RFC 3533) — page framing, CRC32
checksumming, packet reassembly across page boundaries (including
multi-page packets and 'nil' pages), the full §4 grouping + chaining
topology, registry-first codec identification, metadata, a muxer that
emits compliant Ogg for Vorbis, Opus, Theora, FLAC and Speex, and a
whole-file conformance validator with a typed per-rule report. Zero C
dependencies.

Part of the [oxideav](https://github.com/OxideAV/oxideav-workspace)
framework but usable standalone.

[Engineering notes](ENGINEERING.md) cover codec detection, seeking, live input, muxing, validation and benchmarks.

Ogg stores the granule of the last packet completed on each page. When you need the timestamp of every packet, account for codec-specific timing. See [packet timing and flags](#per-packet-timing--flags) for Opus end trimming.

## Installation

```toml
[dependencies]
oxideav-core = "0.1"
oxideav-ogg = "0.1.9"
```

## Quick use

Ogg is codec-agnostic: this crate only frames packets. Pair it with
a codec crate (`oxideav-vorbis`, `oxideav-opus`, `oxideav-theora`,
`oxideav-flac`, ...) to decode the payloads.

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use oxideav_core::{Frame, ReadSeek, RuntimeContext};

    let mut ctx = RuntimeContext::new();
    oxideav_vorbis::register(&mut ctx); // codec crate (here: oxideav-vorbis)
    oxideav_ogg::register(&mut ctx);    // the Ogg container

    let input: Box<dyn ReadSeek> = Box::new(
        std::io::Cursor::new(std::fs::read("song.ogg")?),
    );
    let mut dmx = ctx.containers.open_demuxer("ogg", input, &ctx.codecs)?;
    let params = dmx.streams()[0].params.clone();
    let mut dec = ctx.codecs.first_decoder(&params)?;

    loop {
        match dmx.next_packet() {
            Ok(pkt) => {
                dec.send_packet(&pkt)?;
                while let Ok(Frame::Audio(af)) = dec.receive_frame() {
                    // af.data carries decoded PCM in the codec's native layout
                    // (sample format / channels come from the stream params).
                    let _ = af;
                }
            }
            Err(oxideav_core::Error::Eof) => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
```

### Multi-stream

Multiplexed Ogg (e.g., Theora video + Vorbis audio in the same `.ogv`)
is supported end-to-end: every BOS page yields its own `StreamInfo`,
packets are reassembled per-stream across interleaved pages, and the
muxer emits BOS pages for every stream before any non-BOS page as
required by RFC 3533 §6. The mux side also enforces the Theora spec's
multiplexed-stream mapping (`docs/video/theora/Theora.pdf` §A.3.2):
the Theora identification page leads the BOS group even when the
caller lists audio first, every stream's header pages are drained onto
the wire before any data page, and data pages are released in
increasing granule-time order across streams (per-stream release
queues gated by a cross-stream watermark; the newest page of each
stream is held back so the trailer can stamp EOS onto a real final
page, and a stream whose pages are all on the wire closes with an
RFC 3533 §4 nil EOS page).

### Per-packet timing & flags

Ogg's only timing signal is a page's `granulepos`, which RFC 3533 §6 pins to
"the last packet completed on that page". The demuxer therefore stamps the
**last packet finishing on a page** with that granule as its `pts`/`dts`;
earlier packets on the same page get `None` (a container-aware consumer that
needs intermediate timestamps derives them from codec-level knowledge, e.g.
Opus TOC parsing). The final packet on each page is also flagged
`PacketFlags::unit_boundary` so a re-muxer can recreate similar page
boundaries.

For **Opus**, the demuxer compares the final page's granule delta with
the packet durations in the Opus TOCs (RFC 7845 §4.4). A shortened
packet gets a `duration` in 48 kHz samples, including any pre-skip.
The raw page-end `pts` and `unit_boundary` flag stay intact for remuxing.
Fresh Opus encoder packets leave `unit_boundary` clear and supply a
start `pts` and `duration`. The muxer adds them to get the end granule.

`PacketFlags::keyframe` follows the granuleshift packing the Skeleton 4.0
`fisbone\0` declares (`docs/container/ogg/ogg-skeleton-4.0.md`: the
granuleshift is "the number of lower bits from the granulepos field that are
used to provide position information for sub-seekable units (like the keyframe
shift in theora)"):

- **Audio mappings** (Vorbis / Opus / FLAC / Speex) declare granuleshift `0`
  — every packet is an independent random-access point, so every delivered
  content packet is a keyframe.
- **Theora** declares a non-zero keyframe shift. The granule splits into a
  keyframe index (high bits) and an offset-since-keyframe (low `shift` bits);
  the last-on-page packet is a keyframe exactly when that offset is zero. A
  non-granule-bearing packet on a shifted track cannot be proven a keyframe
  and is flagged `false` rather than mislabelled random-access.
- A Theora stream **with no fisbone** (granuleshift unknown, defaulting to 0)
  keeps the conservative all-keyframe flagging so random access is never
  under-reported.

This flag flows end-to-end into the muxer-built Skeleton 4.0 keyframe index
([`open_with_skeleton_indexed`](ENGINEERING.md)), which records a keypoint per
keyframe-flagged page — so a demux→remux of a Theora track produces an index
of its *keyframes*, not one entry per frame.

`OggDemuxer::stream_granuleshift(stream_index)` surfaces the per-stream
granuleshift the keyframe decision is derived from (`Some(0)` for an audio
mapping or a stream with no fisbone, the declared shift for a Theora stream
with one), alongside `opus_pre_skip` / `stream_serial` / `stream_link_index`,
for callers that want to unpack a page's raw granule into its
`(keyframe_index, offset)` halves themselves.

## License

MIT — see [LICENSE](LICENSE).
