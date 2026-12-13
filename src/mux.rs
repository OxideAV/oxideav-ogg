//! Ogg muxer: pack incoming packets into pages.
//!
//! Strategy: maintain one buffered page per logical stream. Pack a packet by
//! appending its bytes and lacing values. Flush the page whenever it reaches
//! the 255-segment limit, when an explicit flush is requested, or at trailer
//! time. Granule positions come from `Packet::pts` for non-header packets.

use std::collections::{HashMap, HashSet};
use std::io::{Seek, SeekFrom, Write};

use oxideav_core::{CodecId, Error, Packet, Result, StreamInfo};
use oxideav_core::{Muxer, WriteSeek};

use crate::codec_id;
use crate::page::{self, Page, flags, lace};
use crate::skeleton::{KeyPoint, SkelIndex, Skeleton};
use crate::theora::{TheoraGranule, TheoraIdHeader};

pub fn open(output: Box<dyn WriteSeek>, streams: &[StreamInfo]) -> Result<Box<dyn Muxer>> {
    open_inner(output, streams, None, None)
}

/// Open an Ogg muxer with an optional Skeleton metadata bitstream.
///
/// When `skeleton` is `Some`, the muxer emits a Skeleton logical bitstream
/// before any content bitstream pages, per the encapsulation order
/// described in `docs/container/ogg/ogg-skeleton-3.0.md` and
/// `docs/container/ogg/ogg-skeleton-4.0.md`:
///
/// 1. The Skeleton `fishead\0` BOS is the very first BOS page in the
///    physical stream so decoders can identify it straight away.
/// 2. The BOS pages of all other logical bitstreams follow (existing
///    `write_header` flow, unchanged).
/// 3. Secondary header pages — Skeleton's `fisbone\0` packets plus
///    every content codec's remaining headers — interleave next.
/// 4. Skeleton 4.0 `index\0` packets, if any, ride alongside the
///    fisbones in the secondary-header section.
/// 5. The Skeleton EOS page (an empty-payload packet sitting on its
///    own page) closes the control section before any content data
///    page appears.
///
/// Each Skeleton packet is emitted on its own page with the carrier's
/// own serial number and a monotonically increasing sequence number,
/// matching the per-packet pagination the existing 3.0 / 4.0 streams
/// in the wild use.
///
/// If `skeleton.serial` is `None`, a serial is derived (one past the
/// largest content stream's derived serial) so it cannot collide with
/// any content bitstream the muxer is already writing.
///
/// If `skeleton` is `None`, this function reduces to [`open`] — no
/// Skeleton bytes are written and the output is byte-identical to the
/// pre-Skeleton muxer.
pub fn open_with_skeleton(
    output: Box<dyn WriteSeek>,
    streams: &[StreamInfo],
    skeleton: Option<Skeleton>,
) -> Result<Box<dyn Muxer>> {
    open_inner(output, streams, skeleton, None)
}

/// Per-stream limits for muxer-built Skeleton 4.0 keyframe indexes
/// (see [`open_with_skeleton_indexed`]).
///
/// `docs/container/ogg/ogg-skeleton-4.0.md` §"Keyframe index packets":
/// "The exact number of keyframes used to construct key points in the
/// index is up to the indexer, but to limit the index size, we recommend
/// including at most one key point per every 64KB of data, or every
/// 1000ms, whichever is least frequent." The defaults implement exactly
/// that recommendation; tests and high-keypoint-density use cases can
/// relax both gaps.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct AutoIndexConfig {
    /// Maximum number of keypoints recorded per content stream. The
    /// placeholder `index\0` packet written in the header section
    /// reserves `42 + 20 * max_keypoints` bytes (42-byte fixed prefix
    /// per the 4.0 spec, plus the worst-case two 10-byte variable-byte
    /// integers per keypoint), so this bounds the on-wire size paid up
    /// front. Keyframes past the cap are silently not indexed — the
    /// spec allows a partial index ("a keyframe index may not index
    /// all keyframes in the Ogg segment").
    ///
    /// Must be at least 1 and at most 3249 (the largest reservation
    /// that still fits a single maximal Ogg page of 255×255 body
    /// bytes, since every Skeleton packet rides on its own page).
    pub max_keypoints: usize,
    /// Minimum number of bytes between two consecutive keypoints of
    /// the same stream. Spec-recommended default: 64 KiB.
    pub min_keypoint_byte_gap: u64,
    /// Minimum presentation-time distance, in milliseconds, between
    /// two consecutive keypoints of the same stream. Spec-recommended
    /// default: 1000 ms.
    pub min_keypoint_time_gap_ms: u64,
}

impl AutoIndexConfig {
    /// Builder: set [`max_keypoints`](Self::max_keypoints).
    #[must_use]
    pub fn with_max_keypoints(mut self, v: usize) -> Self {
        self.max_keypoints = v;
        self
    }

    /// Builder: set [`min_keypoint_byte_gap`](Self::min_keypoint_byte_gap).
    #[must_use]
    pub fn with_min_keypoint_byte_gap(mut self, v: u64) -> Self {
        self.min_keypoint_byte_gap = v;
        self
    }

    /// Builder: set [`min_keypoint_time_gap_ms`](Self::min_keypoint_time_gap_ms).
    #[must_use]
    pub fn with_min_keypoint_time_gap_ms(mut self, v: u64) -> Self {
        self.min_keypoint_time_gap_ms = v;
        self
    }
}

impl Default for AutoIndexConfig {
    fn default() -> Self {
        Self {
            max_keypoints: 128,
            min_keypoint_byte_gap: 64 * 1024,
            min_keypoint_time_gap_ms: 1000,
        }
    }
}

/// Largest permitted `AutoIndexConfig::max_keypoints`: the reserved
/// packet (42 + 20·n bytes) must fit the 255×255-byte body of a single
/// Ogg page because every Skeleton packet is emitted on its own page.
const AUTO_INDEX_MAX_KEYPOINTS_LIMIT: usize = (255 * 255 - 42) / 20;

/// Open an Ogg muxer that emits a Skeleton metadata bitstream AND
/// builds a Skeleton 4.0 keyframe `index\0` packet per content stream
/// while muxing.
///
/// The 4.0 spec places every index packet in the segment's header
/// pages ("all the Skeleton track's index packets appear in the header
/// pages of the Ogg segment", so "all the keyframe indexes are
/// immediately available once the header packets have been read"), but
/// a keypoint's byte offset and the segment's first/last sample times
/// are only knowable after the content has been written. The muxer
/// therefore reserves a fixed-size placeholder `index\0` page per
/// auto-indexed stream in `write_header` (between the fisbones and the
/// Skeleton EOS, per the §"Further restrictions" ordering), records a
/// keypoint whenever a page carrying a keyframe-flagged packet
/// ([`oxideav_core::packet::PacketFlags::keyframe`]) hits the wire, and
/// rewrites each placeholder page in place at `write_trailer` time —
/// same page length, CRC recomputed per RFC 3533 §6 field 7, exactly
/// like the fishead segment-length / content-byte-offset backfill.
///
/// Keypoint semantics (per §"Keyframe indexes for faster seeking" /
/// §"Keyframe index packets"):
/// * a keypoint's offset is the first byte of a page of the indexed
///   stream — here, the page on which the keyframe packet *starts*,
///   which is "the last page which lies before all data required to
///   decode the keyframe" for a packet-aligned muxer;
/// * its timestamp numerator is the presentation time of the first
///   keyframe starting on that page, expressed over the stream
///   time-base denominator (`timestamp_denominator = time_base.den`,
///   numerator = `pts × time_base.num`);
/// * keypoints are thinned per [`AutoIndexConfig`]: a candidate is
///   accepted only when BOTH the byte gap and the time gap since the
///   previously accepted keypoint are met ("whichever is least
///   frequent"), and never beyond `max_keypoints`;
/// * the index's first/last-sample-time numerators are taken from the
///   first and last content-packet pts observed on the stream (Ogg
///   granule semantics make the final granule the segment's end
///   position for the audio mappings this muxer writes).
///
/// For streams without the concept of a keyframe (Vorbis &c.), set
/// the keyframe flag on every independently decodable packet — the
/// gap gating then produces exactly the spec's "periodic samples"
/// indexing for keyframe-less streams.
///
/// Streams whose serial already has a caller-supplied [`SkelIndex`]
/// attached to `skeleton.indexes` are passed through verbatim and not
/// auto-indexed (a pre-measured remux knows better).
///
/// Because the rewritten packet must keep the placeholder's byte
/// length (in-place page rewrites cannot move the pages that follow),
/// the bytes after the final encoded keypoint remain zero. Those tail
/// bytes lie outside every field the 4.0 index layout defines — a
/// reader consumes exactly *n* keypoints starting at byte 42 — so any
/// conforming parser ignores them.
///
/// Errors: the attached fishead (when present) must be version 4.0 or
/// later (`index\0` packets are a 4.0 feature; a 3.0 fishead has no
/// segment-length field to validate them against), `max_keypoints`
/// must be in `1..=3249`, and every content stream's time base must
/// be positive (the spec's "presentation time denominator … must not
/// be 0" rule for field 4 of the index packet).
pub fn open_with_skeleton_indexed(
    output: Box<dyn WriteSeek>,
    streams: &[StreamInfo],
    skeleton: Skeleton,
    config: AutoIndexConfig,
) -> Result<Box<dyn Muxer>> {
    if config.max_keypoints == 0 || config.max_keypoints > AUTO_INDEX_MAX_KEYPOINTS_LIMIT {
        return Err(Error::invalid(format!(
            "Ogg muxer: AutoIndexConfig::max_keypoints must be in 1..={AUTO_INDEX_MAX_KEYPOINTS_LIMIT} (got {})",
            config.max_keypoints
        )));
    }
    if let Some(head) = skeleton.head.as_ref()
        && !head.version.at_least(crate::skeleton::Version::V4_0)
    {
        return Err(Error::invalid(
            "Ogg muxer: Skeleton keyframe index packets require a 4.0 fishead",
        ));
    }
    for s in streams {
        if s.time_base.0.num <= 0 || s.time_base.0.den <= 0 {
            return Err(Error::invalid(format!(
                "Ogg muxer: stream {} has a non-positive time base; the Skeleton index timestamp denominator must not be 0",
                s.index
            )));
        }
    }
    open_inner(output, streams, Some(skeleton), Some(config))
}

fn open_inner(
    output: Box<dyn WriteSeek>,
    streams: &[StreamInfo],
    skeleton: Option<Skeleton>,
    auto_index: Option<AutoIndexConfig>,
) -> Result<Box<dyn Muxer>> {
    Ok(Box::new(open_concrete_inner(
        output, streams, skeleton, auto_index,
    )?))
}

/// Open a concrete [`OggMuxer`] rather than a boxed `dyn Muxer`.
///
/// The concrete type exposes chained-stream muxing via
/// [`OggMuxer::begin_new_link`] — RFC 3533 §4 sequential multiplexing —
/// which the object-safe [`Muxer`] trait cannot express (a new link takes
/// a fresh `&[StreamInfo]`). It is the write-side companion to
/// [`crate::demux::open_concrete`]: a chained file the demuxer partitions
/// into per-link streams can be reproduced link-for-link. Callers that do
/// not need chaining should prefer [`open`].
pub fn open_concrete(output: Box<dyn WriteSeek>, streams: &[StreamInfo]) -> Result<OggMuxer> {
    open_concrete_inner(output, streams, None, None)
}

fn open_concrete_inner(
    output: Box<dyn WriteSeek>,
    streams: &[StreamInfo],
    skeleton: Option<Skeleton>,
    auto_index: Option<AutoIndexConfig>,
) -> Result<OggMuxer> {
    check_streams_mappable(streams)?;
    let mut used_serials: HashSet<u32> = HashSet::new();
    let (per_stream, stream_order, max_serial) = build_link_writers(streams, &mut used_serials);
    let skeleton_writer = skeleton.map(|sk| {
        let serial = match sk.serial {
            Some(s) => s,
            None => {
                // Pick a serial past the largest content serial, skipping
                // any already claimed so it cannot collide (RFC 3533 §4
                // unique-serial MUST).
                let mut cand = max_serial.wrapping_add(1);
                while used_serials.contains(&cand) {
                    cand = cand.wrapping_add(1);
                }
                cand
            }
        };
        used_serials.insert(serial);
        SkeletonWriter {
            skel: sk,
            serial,
            seq_no: 0,
            emitted_head: None,
            content_byte_offset_measured: None,
        }
    });
    // Build one auto-index collector per content stream that does not
    // already carry a caller-supplied index for its serial. Only
    // meaningful when a Skeleton is attached (the index packets ride
    // the Skeleton logical bitstream).
    let mut auto_states: Vec<AutoIndexState> = Vec::new();
    if let (Some(cfg), Some(sw)) = (auto_index, skeleton_writer.as_ref()) {
        for s in streams {
            let serial = per_stream[&s.index].serial;
            if sw.skel.indexes.iter().any(|idx| idx.serial == serial) {
                continue;
            }
            auto_states.push(AutoIndexState {
                stream_index: s.index,
                serial,
                timestamp_denominator: s.time_base.0.den,
                tb_num: s.time_base.0.num,
                reserved_packet_len: 42 + 20 * cfg.max_keypoints,
                config: cfg,
                placeholder: None,
                keypoints: Vec::new(),
                first_ts: None,
                last_ts: None,
            });
        }
    }
    let mut output = output;
    // A position query, not a move; a sink that cannot answer is taken
    // to start at 0.
    let base = output.stream_position().unwrap_or(0);
    Ok(OggMuxer {
        output,
        streams: streams.to_vec(),
        per_stream,
        stream_order,
        header_written: false,
        trailer_written: false,
        skeleton: skeleton_writer,
        auto_index: auto_states,
        used_serials,
        link_index: 0,
        content_started: false,
        page_target: Some(DEFAULT_PAGE_TARGET_BYTES),
        page_duration: Some(DEFAULT_PAGE_TARGET_DURATION.as_secs_f64()),
        keep_source_boundaries: true,
        interleave_cap: DEFAULT_INTERLEAVE_BUFFER_BYTES,
        queued_bytes: 0,
        base,
        written: 0,
    })
}

/// The codecs with an Ogg encapsulation this muxer implements: Vorbis
/// I (RFC 5215 / Vorbis I spec §A), Opus (RFC 7845), FLAC (the FLAC
/// Ogg mapping), Speex (Speex manual, Ogg mapping) and Theora (Theora
/// spec §A). Each mapping fixes how the codec's header packets and
/// granule positions are carried; any other codec has no defined
/// Ogg carriage and a reader could not identify its logical stream.
pub const MAPPED_CODECS: &[&str] = &["vorbis", "opus", "flac", "speex", "theora"];

/// Refuse streams whose codec has no Ogg mapping (see
/// [`MAPPED_CODECS`]) at open time, so callers that probe the muxer
/// to learn which streams fit (stream selection, per-container codec
/// defaults) see the refusal before any byte is written, instead of
/// an Ogg file a reader cannot identify.
fn check_streams_mappable(streams: &[StreamInfo]) -> Result<()> {
    for s in streams {
        let id = s.params.codec_id.as_str();
        if !MAPPED_CODECS.contains(&id) {
            return Err(Error::unsupported(format!(
                "Ogg muxer: no Ogg mapping for codec '{id}' (stream #{}); \
                 Ogg carries {}",
                s.index,
                MAPPED_CODECS.join(", ")
            )));
        }
    }
    Ok(())
}

/// Build the per-stream writers for one chain link, assigning each a
/// globally-unique serial (RFC 3533 §4: "Each chained logical bitstream
/// MUST have a unique serial number within the scope of the physical
/// bitstream"). Serials already claimed by an earlier link — or by another
/// stream of this link whose derived serial collides — are bumped to the
/// next free value. Returns the writer map, the stream order, and the
/// largest serial assigned (so the Skeleton serial can sit past it).
fn build_link_writers(
    streams: &[StreamInfo],
    used_serials: &mut HashSet<u32>,
) -> (HashMap<u32, StreamWriter>, Vec<u32>, u32) {
    let mut per_stream = HashMap::with_capacity(streams.len());
    let mut max_serial: u32 = 0;
    for s in streams {
        let mut serial = derive_serial(s);
        while used_serials.contains(&serial) {
            serial = serial.wrapping_add(1);
        }
        used_serials.insert(serial);
        max_serial = max_serial.max(serial);
        let headers_remaining = match s.params.codec_id.as_str() {
            // FLAC: the mapping packet plus one packet per metadata
            // block, as many as `extract_codec_headers` lays out.
            "flac" => extract_codec_headers(&s.params.codec_id, &s.params.extradata)
                .len()
                .max(1),
            _ => codec_id::header_packet_count(&s.params.codec_id),
        };
        // Theora: recover the granule-position packer from the ID header
        // (the first packet of the Xiph-laced extradata blob). A stream
        // whose extradata is missing or unparseable muxes with the
        // legacy pts-as-raw-granule behaviour instead.
        let theora = if s.params.codec_id.as_str() == "theora" {
            xiph_unlace(&s.params.extradata)
                .and_then(|packets| packets.first().cloned())
                .and_then(|id| TheoraIdHeader::parse(&id).ok())
                .map(|id| TheoraMuxState {
                    gran: id.granule(),
                    next_frame: 0,
                    last_kf: 0,
                    frn: id.frn,
                    frd: id.frd,
                })
        } else {
            None
        };
        per_stream.insert(
            s.index,
            StreamWriter {
                serial,
                seq_no: 0,
                buffered: PageBuilder::new(),
                headers_remaining,
                bos_emitted: false,
                queue: std::collections::VecDeque::new(),
                newest_time: 0.0,
                last_granule: 0,
                running_granule: None,
                time_base: s.time_base,
                opus: s.params.codec_id.as_str() == "opus",
                theora,
            },
        );
    }
    let stream_order = streams.iter().map(|s| s.index).collect();
    (per_stream, stream_order, max_serial)
}

/// Derive a stable serial number for a stream. Real-world muxers use random
/// 32-bit numbers; we use the stream index for determinism (which makes
/// remux output byte-stable when the input numbering is also dense from 0).
fn derive_serial(s: &StreamInfo) -> u32 {
    s.index
}

/// Order streams for header-page emission. The Theora spec's multiplexed
/// stream mapping (`docs/video/theora/Theora.pdf` §A.3.2) requires that
/// among the grouped 'beginning of stream' pages "the first page to
/// occur MUST be the Theora page. This facilitates identification of Ogg
/// Theora files among other Ogg-encapsulated content." — so Theora
/// streams are stably moved ahead of the audio (and any other) streams;
/// with several Theora streams the caller's first-listed one leads (the
/// spec's "primary stream" recommendation). Files without a Theora
/// stream keep the caller's order byte-for-byte. When a Skeleton is
/// attached its fishead BOS still precedes everything, per the
/// Skeleton spec's own encapsulation order.
fn header_emission_order(streams: &[StreamInfo]) -> Vec<StreamInfo> {
    let mut ordered = streams.to_vec();
    ordered.sort_by_key(|s| s.params.codec_id.as_str() != "theora");
    ordered
}

/// Concrete Ogg muxer.
///
/// Returned by [`open_concrete`]; the [`open`] / [`open_with_skeleton`] /
/// [`open_with_skeleton_indexed`] factories box it as a `dyn Muxer`. The
/// concrete type additionally exposes [`OggMuxer::begin_new_link`] for
/// writing RFC 3533 §4 chained (sequentially multiplexed) physical
/// bitstreams, which the object-safe [`Muxer`] trait cannot express.
pub struct OggMuxer {
    output: Box<dyn WriteSeek>,
    /// Stream descriptors retained so write_header can reconstruct the
    /// codec-specific setup packets from each stream's extradata.
    streams: Vec<StreamInfo>,
    per_stream: HashMap<u32, StreamWriter>,
    stream_order: Vec<u32>,
    header_written: bool,
    trailer_written: bool,
    /// Optional Skeleton metadata bitstream. When present, its fishead
    /// BOS is emitted first (before any content BOS) and its EOS page
    /// is emitted after the last content secondary header, before any
    /// content data page is written — per the encapsulation order in
    /// `docs/container/ogg/ogg-skeleton-{3,4}.0.md`.
    skeleton: Option<SkeletonWriter>,
    /// Per-stream Skeleton 4.0 keyframe-index collectors (one per
    /// content stream when [`open_with_skeleton_indexed`] was used;
    /// empty otherwise). Each reserves a placeholder `index\0` page in
    /// the header section and is backfilled in place at trailer time.
    auto_index: Vec<AutoIndexState>,
    /// Every `bitstream_serial_number` claimed so far across *all* chain
    /// links (RFC 3533 §4: serials MUST be unique within the scope of the
    /// physical bitstream). A new link's derived serials that collide are
    /// bumped to the next free value.
    used_serials: HashSet<u32>,
    /// Zero-based index of the chain link currently being written. `0`
    /// for a plain (single-link) file; incremented by
    /// [`OggMuxer::begin_new_link`].
    link_index: u32,
    /// Whether any content data page (post-header) has been written for
    /// the current link. A new link may only begin after content — the
    /// demuxer detects a link boundary as a BOS page following a non-BOS
    /// (data) page, so a link with no data page would not be recognised
    /// as a separate link on read-back.
    content_started: bool,
    /// Soft page-size target in body bytes for data (non-header)
    /// packets: when set, a stream's buffered page is flushed as soon
    /// as a packet completes at or past this size, keeping pages near
    /// the "usually 4-8 kB" band RFC 3533 describes even when the
    /// caller never sets `unit_boundary`. `None` (the default) keeps
    /// the historical behaviour: pages flush only on `unit_boundary`
    /// or at the 255-segment limit.
    page_target: Option<usize>,
    /// Soft page-duration target in seconds of stream time (see
    /// [`OggMuxer::set_page_target_duration`]).
    page_duration: Option<f64>,
    /// Whether a packet's `unit_boundary` flag closes the page (see
    /// [`OggMuxer::set_keep_source_page_boundaries`]).
    keep_source_boundaries: bool,
    /// Most bytes of finalized pages the interleaver may hold back
    /// waiting for another stream to catch up (see
    /// [`OggMuxer::set_interleave_buffer_bytes`]).
    interleave_cap: usize,
    /// Bytes of finalized pages currently held in the per-stream queues.
    queued_bytes: usize,
    /// Absolute position of the sink when the muxer was opened; only
    /// used to address the in-place Skeleton backfills.
    base: u64,
    /// Bytes appended to the sink so far. Tracked here so that plain
    /// muxing never asks the sink for its position or seeks it — an
    /// append-only sink (a pipe, a socket) works.
    written: u64,
}

/// Default soft page-size target for content pages, in body bytes: the
/// low end of the "usually 4-8 kB" band RFC 3533 describes. Framing
/// overhead at this size is about 1 %.
pub const DEFAULT_PAGE_TARGET_BYTES: usize = 4096;

/// Default soft page-duration target: a content page is closed once it
/// spans one second of stream time, which bounds both the latency a
/// live listener sees and the distance between seek points on
/// low-bitrate streams that would take many seconds to fill a page.
pub const DEFAULT_PAGE_TARGET_DURATION: std::time::Duration = std::time::Duration::from_secs(1);

/// Tolerance, in seconds, when comparing a page's time span with the
/// duration target: spans are differences of binary fractions, and a
/// page exactly on target must not be extended by one more packet
/// because of a rounding residue. A nanosecond is far below one sample
/// of any audio rate.
const PAGE_SPAN_SLACK: f64 = 1e-9;

/// Default bound on finalized pages held back for cross-stream time
/// ordering: 4 MiB.
pub const DEFAULT_INTERLEAVE_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Keyframe-index collector for one content stream — the WRITE-side
/// counterpart of the demuxer's Skeleton 4.0 `index\0` fast-path seek.
struct AutoIndexState {
    stream_index: u32,
    /// On-wire `bitstream_serial_number` of the indexed content stream
    /// (Skeleton index packets are keyed by serial, field 2 of the
    /// `index\0` layout).
    serial: u32,
    /// Field 4 of the index packet: "The presentation time denominator
    /// for this stream … All timestamps, including keypoint timestamps,
    /// first and last sample timestamps are fractions of seconds over
    /// this denominator. This must not be 0." Taken from the stream
    /// time base denominator so that `pts × tb.num` is directly the
    /// numerator.
    timestamp_denominator: i64,
    tb_num: i64,
    /// Byte length of the placeholder packet reserved in the header
    /// section: 42-byte fixed prefix + 20 bytes per `max_keypoints`
    /// (two worst-case 10-byte variable-byte integers per keypoint).
    reserved_packet_len: usize,
    config: AutoIndexConfig,
    /// `(wire offset, page sequence number)` of the placeholder page,
    /// recorded when `write_header` emits it.
    placeholder: Option<(u64, u32)>,
    /// Accepted keypoints in increasing-offset order (the spec's
    /// "stored in increasing order by offset" invariant holds by
    /// construction — pages of one stream hit the wire in order).
    keypoints: Vec<KeyPoint>,
    /// First/last content-packet pts observed, in numerator units
    /// (`pts × tb_num`); fills the index packet's first-sample-time /
    /// last-sample-time fields at trailer time.
    first_ts: Option<i64>,
    last_ts: Option<i64>,
}

impl AutoIndexState {
    /// Record a content-packet pts (numerator units) for the
    /// first/last-sample-time fields.
    fn note_pts(&mut self, ts: i64) {
        if self.first_ts.is_none() {
            self.first_ts = Some(ts);
        }
        self.last_ts = Some(ts);
    }

    /// Offer a keypoint candidate: a page of this stream just hit the
    /// wire at `offset` and the first keyframe-flagged packet starting
    /// on it has presentation-time numerator `ts`. Accepts the first
    /// candidate unconditionally; subsequent candidates must satisfy
    /// BOTH the byte gap and the time gap relative to the previously
    /// accepted keypoint (the spec's "at most one key point per every
    /// 64KB of data, or every 1000ms, whichever is least frequent"
    /// recommendation), and the `max_keypoints` reservation cap.
    fn offer_keypoint(&mut self, offset: u64, ts: i64) {
        if self.keypoints.len() >= self.config.max_keypoints {
            return;
        }
        if let Some(last) = self.keypoints.last() {
            // Defensive monotonicity: never record a keypoint that
            // would violate the increasing-offset (and thus
            // increasing-time) ordering invariant.
            if offset <= last.offset || ts < last.timestamp {
                return;
            }
            if offset - last.offset < self.config.min_keypoint_byte_gap {
                return;
            }
            // (ts - last.ts) / den seconds >= gap_ms / 1000
            // ⇔ (ts - last.ts) × 1000 >= gap_ms × den   (den > 0)
            let dt = (ts - last.timestamp) as i128;
            if dt * 1000
                < self.config.min_keypoint_time_gap_ms as i128 * self.timestamp_denominator as i128
            {
                return;
            }
        }
        self.keypoints.push(KeyPoint {
            offset,
            timestamp: ts,
        });
    }
}

/// A finalized page not yet on the wire, plus the metadata the
/// auto-indexer needs once the page's wire offset is known and the
/// presentation time driving the cross-stream release order.
struct PendingPage {
    bytes: Vec<u8>,
    /// pts of the first keyframe-flagged packet that *starts* on this
    /// page, if any — the keypoint timestamp source.
    first_keyframe_pts: Option<i64>,
    /// Presentation time (seconds) equivalent of the page's granule
    /// position, monotone per stream (a `-1` "no packet finishes"
    /// granule inherits the previous page's time). Multiplexed data
    /// pages are released to the wire "in increasing order by the time
    /// equivalents of their granule position fields" (Theora spec
    /// §A.3.2; the RFC 3533 §4 interleave design).
    time_secs: f64,
}

struct SkeletonWriter {
    skel: Skeleton,
    serial: u32,
    seq_no: u32,
    /// The fishead actually written into the BOS page — the caller's
    /// head, or the default-constructed 4.0 head when the attached
    /// `Skeleton` carried none. Retained so `write_trailer` can
    /// backfill the 4.0 *Segment length in bytes* / *Content byte
    /// offset* fields in place once the whole segment is measured.
    emitted_head: Option<crate::skeleton::FisHead>,
    /// Byte offset of the first non-header page, recorded at the end of
    /// `write_header` (immediately after the Skeleton EOS page closes
    /// the control section). This is the value the 4.0 fishead's
    /// *Content byte offset* field declares per
    /// `docs/container/ogg/ogg-skeleton-4.0.md` ("the offset of the
    /// first non header page in the Ogg segment").
    content_byte_offset_measured: Option<u64>,
}

struct StreamWriter {
    serial: u32,
    seq_no: u32,
    buffered: PageBuilder,
    headers_remaining: usize,
    bos_emitted: bool,
    /// Finalized pages not yet on the wire, oldest first. The newest
    /// entry is held back until a newer one exists — so the trailer can
    /// stamp EOS onto a real final page — while older entries are
    /// released in cross-stream time order (see
    /// [`OggMuxer::release_ready_pages`]). Header-section pages are
    /// fully drained at the end of `write_header` (RFC 3533 / Theora
    /// spec §A.3.2: all header pages MUST precede any data page).
    queue: std::collections::VecDeque<PendingPage>,
    /// Presentation time (seconds) of the newest finalized page —
    /// monotone, and a lower bound on every future page of this stream
    /// (granule positions only increase). Drives the release watermark.
    newest_time: f64,
    /// Granule of the most recent finalized page that carried one
    /// (`>= 0`); a stream that ends with no data pages closes with a
    /// nil EOS page carrying this value (RFC 3533 §4: "Eos pages may be
    /// 'nil' pages ... simply a page header with position information
    /// and the eos flag set").
    last_granule: i64,
    /// End position (granule) of the packet most recently appended, when
    /// it is known.
    running_granule: Option<i64>,
    /// The stream's declared time base — converts a granule into the
    /// release-order presentation time for non-Theora streams.
    time_base: oxideav_core::TimeBase,
    /// The Opus encoder supplies packet starts and durations in 48 kHz ticks.
    opus: bool,
    /// Theora granule-position packer, present when the stream's
    /// extradata carried a parseable identification header. Turns
    /// per-packet `(frame index, keyframe flag)` into the split
    /// `(keyframe << KFGSHIFT) | offset` on-wire granules the Theora
    /// Ogg mapping requires (`docs/video/theora/Theora.pdf` §A.2.3).
    /// `None` for non-Theora streams and for Theora streams without a
    /// parseable ID header, which keep the historical
    /// pts-as-raw-granule behaviour.
    theora: Option<TheoraMuxState>,
}

impl StreamWriter {
    /// Presentation-time (seconds) equivalent of a page granule, for
    /// the cross-stream release ordering.
    ///
    /// * Theora: unpack the split granule to a frame count and divide
    ///   by the ID header's FRN/FRD rate (the packed value is not a
    ///   tick count, so the stream time base cannot convert it); a
    ///   granule below the counting origin (the header pages' 0) maps
    ///   to time zero.
    /// * Everything else: the granule is a tick count in the stream's
    ///   own time base (audio mappings: samples).
    /// * The `-1` "no packet finishes on this page" sentinel inherits
    ///   the newest known time — such a page must stay glued behind
    ///   its predecessor regardless.
    fn page_time(&self, granule: i64) -> f64 {
        if granule < 0 {
            return self.newest_time;
        }
        if let Some(th) = &self.theora {
            return match th.gran.frame_count(granule) {
                Some(count) => count as f64 * th.frd as f64 / th.frn as f64,
                None => 0.0,
            };
        }
        self.time_base.seconds_of(granule)
    }
}

/// Per-stream Theora granule bookkeeping (spec §A.2.3).
struct TheoraMuxState {
    gran: TheoraGranule,
    /// Absolute 0-based frame index the next data packet will carry if
    /// it brings no pts of its own (each Theora packet is exactly one
    /// frame).
    next_frame: i64,
    /// Frame index of the most recent keyframe-flagged packet. Starts
    /// at 0: the Theora mapping requires the stream to open on a
    /// keyframe, so frame 0 is its own keyframe whether or not the
    /// caller flagged it.
    last_kf: i64,
    /// FRN/FRD from the ID header — the packed granule's time axis for
    /// the cross-stream release ordering (a Theora granule is not a
    /// tick count, so the stream time base cannot convert it directly).
    frn: u32,
    frd: u32,
}

#[derive(Default)]
struct PageBuilder {
    /// Lacing values for the page so far (≤ 255 entries).
    lacing: Vec<u8>,
    /// Concatenated segment data for the page so far.
    data: Vec<u8>,
    /// First-segment-on-page is the continuation of an unfinished packet
    /// from the previous page.
    starts_continued: bool,
    /// Granule position to record on this page — set to the most recent
    /// completed packet's pts. -1 means "no packet ends here".
    granule_position: i64,
    /// pts of the first keyframe-flagged content packet appended to this
    /// page. Feeds the Skeleton 4.0 auto-index keypoint candidate once
    /// the page's wire offset is known (a keypoint's timestamp is "the
    /// presentation time … of the first key frame which starts on the
    /// page at the keypoint's offset").
    first_keyframe_pts: Option<i64>,
}

impl PageBuilder {
    fn new() -> Self {
        Self {
            granule_position: -1,
            ..Default::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.lacing.is_empty()
    }
}

impl OggMuxer {
    /// Append bytes to the sink.
    fn emit(&mut self, bytes: &[u8]) -> Result<()> {
        self.output.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    fn writer_for(&mut self, stream_index: u32) -> Result<&mut StreamWriter> {
        self.per_stream
            .get_mut(&stream_index)
            .ok_or_else(|| Error::invalid(format!("unknown stream index {stream_index}")))
    }

    /// Append a packet whose lacing exceeds one page's 255-segment limit,
    /// "distributed over several pages" per RFC 3533 §5. The builder is
    /// filled up to 255 segments at a time; each time it is full, a page is
    /// flushed and reassembly continues on the next page. Because every
    /// intermediate page ends on a 255-valued lacing segment (the packet is
    /// still open), `flush_page` marks the following page `continued`
    /// (RFC 3533 §6 field 3) automatically. The packet's terminator segment
    /// (`< 255`, or the trailing `0` for an exact multiple of 255) lands on
    /// the final page, which is left in the builder for the caller's normal
    /// flush logic (granule carry-through, `unit_boundary`, header-page
    /// flush) to finish.
    ///
    /// Precondition: the builder is empty (the caller flushes any partial
    /// page first), so the spanning packet starts on a fresh page boundary
    /// and its first page is never spuriously continued.
    fn append_packet_spanning(
        &mut self,
        stream_index: u32,
        lacing: &[u8],
        data: &[u8],
    ) -> Result<()> {
        let mut seg_off = 0usize; // index into `lacing`
        let mut data_off = 0usize; // byte index into `data`
        while seg_off < lacing.len() {
            let writer = self.writer_for(stream_index)?;
            let room = 255 - writer.buffered.lacing.len();
            // Take as many segments as fit on the current page.
            let take = room.min(lacing.len() - seg_off);
            let chunk = &lacing[seg_off..seg_off + take];
            let chunk_bytes: usize = chunk.iter().map(|&v| v as usize).sum();
            writer.buffered.lacing.extend_from_slice(chunk);
            writer
                .buffered
                .data
                .extend_from_slice(&data[data_off..data_off + chunk_bytes]);
            seg_off += take;
            data_off += chunk_bytes;
            // If there is still packet left, the page is full (255 segments)
            // — flush it as a non-forced page so the remainder spills onto a
            // fresh `continued` page. The very last chunk is *not* flushed
            // here; it stays in the builder for the caller to finalize.
            if seg_off < lacing.len() {
                self.flush_page(stream_index, false)?;
            }
        }
        Ok(())
    }

    /// Emit a single Skeleton-stream page carrying `packet_bytes` as one
    /// whole packet, with the supplied header flags. Granule is always 0
    /// (Skeleton itself defines no time-axis content) and the sequence
    /// number advances per call.
    fn write_skeleton_page(&mut self, packet_bytes: &[u8], page_flags: u8) -> Result<()> {
        let sk = self.skeleton.as_mut().expect("skeleton writer present");
        let lacing = lace(packet_bytes.len());
        let page = Page {
            flags: page_flags,
            granule_position: 0,
            serial: sk.serial,
            seq_no: sk.seq_no,
            lacing,
            data: packet_bytes.to_vec(),
        };
        sk.seq_no = sk.seq_no.wrapping_add(1);
        let bytes = page.to_bytes();
        self.emit(&bytes)
    }

    /// Emit the Skeleton fishead BOS page. Must run before any content
    /// stream's BOS page, per the Skeleton 3.0 / 4.0 encapsulation order.
    fn write_skeleton_fishead_bos(&mut self) -> Result<()> {
        let head = {
            let sk = self.skeleton.as_ref().expect("skeleton writer present");
            sk.skel.head.clone().unwrap_or_else(|| {
                // Caller attached a Skeleton with no fishead — emit a
                // minimal 4.0 fishead (zero-valued presentation time /
                // basetime / segment-length / content-byte-offset)
                // so the BOS is structurally valid for downstream
                // parsers.
                crate::skeleton::FisHead::new(crate::skeleton::Version::V4_0)
            })
        };
        let head_bytes = head.to_bytes();
        self.skeleton
            .as_mut()
            .expect("skeleton writer present")
            .emitted_head = Some(head);
        self.write_skeleton_page(&head_bytes, flags::FIRST_PAGE)
    }

    /// Emit every fisbone + index packet sitting on the attached
    /// Skeleton (one packet per page, each at granule 0), then close
    /// the Skeleton control section with an empty-payload EOS page.
    /// Per the spec, the EOS packet appears by itself on its own page.
    fn write_skeleton_fisbones_and_eos(&mut self) -> Result<()> {
        // Take ownership of the secondary-header byte sequences first so
        // we can hand each one to write_skeleton_page (which borrows
        // self.skeleton mutably for seq_no advancement).
        let payloads: Vec<Vec<u8>> = {
            let sk = self.skeleton.as_ref().expect("skeleton writer present");
            let mut out = Vec::with_capacity(sk.skel.bones.len() + sk.skel.indexes.len());
            for bone in &sk.skel.bones {
                out.push(bone.to_bytes());
            }
            for idx in &sk.skel.indexes {
                out.push(idx.to_bytes());
            }
            out
        };
        for payload in &payloads {
            self.write_skeleton_page(payload, 0)?;
        }
        // Auto-index placeholders: one fixed-size `index\0` page per
        // auto-indexed content stream, emitted in the secondary-header
        // section per the 4.0 spec ("Before the Skeleton EOS page in
        // the segment header pages come the Skeleton 4.0 keyframe index
        // packets"). The placeholder declares zero keypoints over the
        // stream's timestamp denominator and pads the body to the full
        // reservation; `backfill_auto_indexes` rewrites it in place at
        // trailer time once the keypoints are known. Wire offset and
        // page sequence number are recorded so the rewrite reproduces
        // an identical-length page.
        for i in 0..self.auto_index.len() {
            let placeholder = {
                let state = &self.auto_index[i];
                let mut data = SkelIndex::new(state.serial, state.timestamp_denominator).to_bytes();
                data.resize(state.reserved_packet_len, 0);
                data
            };
            let offset = self.written;
            let seq_no = self
                .skeleton
                .as_ref()
                .expect("skeleton writer present")
                .seq_no;
            self.write_skeleton_page(&placeholder, 0)?;
            self.auto_index[i].placeholder = Some((offset, seq_no));
        }
        // Empty packet on its own EOS page closes the Skeleton control
        // section (per spec). A zero-byte packet lacing-encodes as a
        // single `0` lacing value (lace(0) → [0]); the on-wire page
        // therefore carries one segment whose body length is zero.
        self.write_skeleton_page(&[], flags::LAST_PAGE)
    }

    /// Rewrite every auto-index placeholder page in place with the
    /// keypoints collected while muxing.
    ///
    /// Mirrors [`Self::backfill_skeleton_fishead`]: the page is
    /// reconstructed exactly as the placeholder was emitted (same
    /// flags / granule 0 / serial / recorded sequence number) with the
    /// finished packet body, so the page byte length is unchanged and
    /// `Page::to_bytes` recomputes the CRC over the new bytes
    /// (RFC 3533 §6 field 7). The finished packet keeps the
    /// reservation length — bytes past the final encoded keypoint stay
    /// zero; they sit beyond the *n* keypoints the 4.0 layout defines
    /// (field 7: "*n* key points, starting with the first keypoint at
    /// byte 42"), so readers never consume them.
    fn backfill_auto_indexes(&mut self) -> Result<()> {
        if self.auto_index.is_empty() {
            return Ok(());
        }
        let skel_serial = match self.skeleton.as_ref() {
            Some(sk) => sk.serial,
            None => return Ok(()),
        };
        let end_pos = self.base + self.written;
        for i in 0..self.auto_index.len() {
            let (page_off, seq_no, data) = {
                let state = &self.auto_index[i];
                let Some((page_off, seq_no)) = state.placeholder else {
                    continue;
                };
                let mut idx = SkelIndex::new(state.serial, state.timestamp_denominator);
                idx.first_sample_time = state.first_ts.unwrap_or(0);
                idx.last_sample_time = state.last_ts.unwrap_or(0);
                idx.keypoints = state.keypoints.clone();
                let mut data = idx.to_bytes();
                debug_assert!(
                    data.len() <= state.reserved_packet_len,
                    "auto-index reservation must hold max_keypoints worst-case encodings"
                );
                data.resize(state.reserved_packet_len, 0);
                (page_off, seq_no, data)
            };
            let page = Page {
                flags: 0,
                granule_position: 0,
                serial: skel_serial,
                seq_no,
                lacing: lace(data.len()),
                data,
            };
            let bytes = page.to_bytes();
            self.output.seek(SeekFrom::Start(self.base + page_off))?;
            self.output.write_all(&bytes)?;
        }
        self.output.seek(SeekFrom::Start(end_pos))?;
        Ok(())
    }

    /// Finalize the buffered page for `stream_index` onto the stream's
    /// release queue, then let [`Self::release_ready_pages`] move every
    /// page whose cross-stream ordering is settled onto the wire.
    fn flush_page(&mut self, stream_index: u32, force: bool) -> Result<()> {
        let writer = self
            .per_stream
            .get_mut(&stream_index)
            .ok_or_else(|| Error::invalid(format!("unknown stream index {stream_index}")))?;
        if writer.buffered.is_empty() && !force {
            return Ok(());
        }
        let mut page_flags = 0u8;
        if writer.buffered.starts_continued {
            page_flags |= flags::CONTINUED;
        }
        if !writer.bos_emitted {
            page_flags |= flags::FIRST_PAGE;
            writer.bos_emitted = true;
        }
        let granule = writer.buffered.granule_position;
        // Serialize straight out of the builder (one allocation per
        // page, the builder keeps its capacity for the next one).
        let bytes = serialize_page(
            page_flags,
            granule,
            writer.serial,
            writer.seq_no,
            &writer.buffered.lacing,
            &writer.buffered.data,
        );
        writer.seq_no = writer.seq_no.wrapping_add(1);
        writer.buffered.starts_continued = writer.buffered.lacing.last().copied() == Some(255);
        writer.buffered.lacing.clear();
        writer.buffered.data.clear();
        writer.buffered.granule_position = -1;
        let first_keyframe_pts = writer.buffered.first_keyframe_pts.take();

        // Presentation-time equivalent of the page's granule, clamped
        // monotone: a `-1` "no packet finishes here" page inherits the
        // previous page's time (it must stay glued behind it anyway).
        let time_secs = writer.page_time(granule);
        writer.newest_time = writer.newest_time.max(time_secs);
        if granule >= 0 {
            writer.last_granule = granule;
        }
        let time_secs = writer.newest_time;
        self.queued_bytes += bytes.len();
        writer.queue.push_back(PendingPage {
            bytes,
            first_keyframe_pts,
            time_secs,
        });
        self.release_ready_pages()
    }

    /// Write every queued page whose position in the multiplex is
    /// settled.
    ///
    /// Two invariants govern a release:
    ///
    /// 1. **EOS deferral** — a stream's newest queued page stays queued
    ///    until a newer one exists, so `write_trailer` /
    ///    [`Self::begin_new_link`] can stamp the EOS flag onto a real
    ///    final page.
    /// 2. **Time order** — the Theora spec's multiplexed mapping
    ///    (§A.3.2, mirroring RFC 3533 §4's interleave design) wants
    ///    data pages "placed in the stream in increasing order by the
    ///    time equivalents of their granule position fields". A page at
    ///    time `t` is released only once every other started stream has
    ///    finalized a page at time `>= t`: granules increase per
    ///    stream, so nothing earlier than `t` can still arrive.
    ///
    /// Iteration follows `stream_order`, so equal-time candidates
    /// release in the caller's stream order — deterministic output.
    /// With a single content stream both conditions collapse to the
    /// historical "hold exactly one page back" behaviour and the wire
    /// bytes are unchanged.
    fn release_ready_pages(&mut self) -> Result<()> {
        loop {
            let mut best: Option<(u32, f64)> = None;
            for &idx in &self.stream_order {
                let w = &self.per_stream[&idx];
                if w.queue.len() > 1 {
                    let t = w.queue.front().expect("len > 1").time_secs;
                    if !best.is_some_and(|(_, bt)| bt <= t) {
                        best = Some((idx, t));
                    }
                }
            }
            let Some((idx, t)) = best else {
                return Ok(());
            };
            // Past the interleave bound the earliest candidate goes out
            // regardless: a stream that has fallen silent must not make
            // the muxer buffer the rest of the file.
            let settled = self.queued_bytes > self.interleave_cap
                || self.stream_order.iter().all(|&o| {
                    if o == idx {
                        return true;
                    }
                    let w = &self.per_stream[&o];
                    // A stream that has not begun (no BOS yet) cannot hold
                    // pages and is not consulted; a started stream vouches
                    // for `t` once its newest finalized page reaches it.
                    !w.bos_emitted || w.newest_time >= t
                });
            if !settled {
                return Ok(());
            }
            let page = self
                .per_stream
                .get_mut(&idx)
                .expect("stream present")
                .queue
                .pop_front()
                .expect("candidate had a queued page");
            self.write_pending_page(idx, page)?;
        }
    }

    /// Write out every queued page across all streams in global time
    /// order (stable stream-order tie-break), ignoring the EOS-deferral
    /// holdback. Used when a section boundary makes the layout final:
    /// the end of the header section (all header pages MUST precede any
    /// data page) and the trailer / chain-link finalization (after EOS
    /// stamping).
    fn drain_all_queued(&mut self) -> Result<()> {
        loop {
            let mut best: Option<(u32, f64)> = None;
            for &idx in &self.stream_order {
                let w = &self.per_stream[&idx];
                if let Some(front) = w.queue.front()
                    && !best.is_some_and(|(_, bt)| bt <= front.time_secs)
                {
                    best = Some((idx, front.time_secs));
                }
            }
            let Some((idx, _)) = best else {
                return Ok(());
            };
            let page = self
                .per_stream
                .get_mut(&idx)
                .expect("stream present")
                .queue
                .pop_front()
                .expect("candidate had a queued page");
            self.write_pending_page(idx, page)?;
        }
    }

    /// Write a previously held-back page to the sink, recording its wire
    /// offset as a Skeleton 4.0 keypoint candidate when the page starts
    /// a keyframe-flagged packet and the stream is being auto-indexed.
    fn write_pending_page(&mut self, stream_index: u32, pending: PendingPage) -> Result<()> {
        let offset = self.written;
        self.queued_bytes -= pending.bytes.len();
        self.emit(&pending.bytes)?;
        if let Some(pts) = pending.first_keyframe_pts
            && let Some(state) = self
                .auto_index
                .iter_mut()
                .find(|s| s.stream_index == stream_index)
        {
            // Presentation-time numerator over the stream's
            // time-base denominator: pts × tb.num (saturating —
            // tb.num is 1 for every sample-rate-style base, so
            // the multiply is exact in practice).
            let ts = (pts as i128 * state.tb_num as i128).clamp(i64::MIN as i128, i64::MAX as i128)
                as i64;
            state.offer_keypoint(offset, ts);
        }
        Ok(())
    }

    /// Backfill the Skeleton 4.0 fishead *Segment length in bytes* and
    /// *Content byte offset* fields with the measured values, rewriting
    /// the BOS page in place at trailer time.
    ///
    /// `docs/container/ogg/ogg-skeleton-4.0.md` §"Keyframe indexes for
    /// faster seeking" has decoders "check the length of the physical
    /// segment, and if it doesn't match the length stored in the
    /// Skeleton header packet, you know that either the index is out of
    /// date, or the file has been chained since indexing"; the BOS
    /// "also contains the offset of the first non header page in the
    /// Ogg segment" so a player "can skip forward to that offset, and
    /// start decoding from that offset forwards" when it wants to delay
    /// index loading. Neither value is knowable before the whole
    /// segment is written, hence the in-place patch here.
    ///
    /// The backfill is per-field and conservative:
    /// * a field the caller already set to a non-zero value is
    ///   preserved verbatim (a pre-measured remux knows better than we
    ///   do), only `None` / `0` ("unknown") values are filled in;
    /// * a 3.0 fishead is never touched — its 64-byte layout has no
    ///   such fields;
    /// * when nothing needs backfilling the BOS page is not rewritten
    ///   at all, keeping the output bytes identical to a straight
    ///   sequential write.
    ///
    /// The rewrite reconstructs the BOS page exactly as
    /// `write_skeleton_fishead_bos` emitted it (same flags / granule /
    /// serial / sequence number 0 / lacing) with the patched packet
    /// body, so the page length is unchanged and `Page::to_bytes`
    /// recomputes the CRC over the new bytes (RFC 3533 §6 field 7).
    fn backfill_skeleton_fishead(&mut self) -> Result<()> {
        let (serial, mut head, measured_offset) = {
            let Some(sk) = self.skeleton.as_ref() else {
                return Ok(());
            };
            let Some(head) = sk.emitted_head.as_ref() else {
                return Ok(());
            };
            if !head.version.at_least(crate::skeleton::Version::V4_0) {
                return Ok(());
            }
            (sk.serial, head.clone(), sk.content_byte_offset_measured)
        };
        let end_pos = self.base + self.written;
        let mut changed = false;
        if head.segment_length.unwrap_or(0) == 0 && self.written != 0 {
            head.segment_length = Some(self.written);
            changed = true;
        }
        if head.content_byte_offset.unwrap_or(0) == 0
            && let Some(off) = measured_offset
        {
            head.content_byte_offset = Some(off);
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        let data = head.to_bytes();
        let page = Page {
            flags: flags::FIRST_PAGE,
            granule_position: 0,
            serial,
            seq_no: 0,
            lacing: lace(data.len()),
            data,
        };
        let bytes = page.to_bytes();
        // The fishead BOS is always the very first page of the physical
        // stream (it is the first thing write_header emits when a
        // Skeleton is attached), so the patch target offset is 0.
        self.output.seek(SeekFrom::Start(self.base))?;
        self.output.write_all(&bytes)?;
        self.output.seek(SeekFrom::Start(end_pos))?;
        if let Some(sk) = self.skeleton.as_mut() {
            sk.emitted_head = Some(head);
        }
        Ok(())
    }
}

impl Muxer for OggMuxer {
    fn format_name(&self) -> &str {
        "ogg"
    }

    fn write_header(&mut self) -> Result<()> {
        if self.header_written {
            return Err(Error::other("Ogg muxer: write_header called twice"));
        }
        self.header_written = true;
        // RFC 3533 §6: every logical bitstream's BOS page must precede any
        // non-BOS page. We emit BOS pages directly here (bypassing the
        // per-stream pending-bytes mechanism used for EOS) so BOS pages for
        // all streams land at the very front of the output.
        let stream_clone = header_emission_order(&self.streams);
        let mut header_queues: Vec<(u32, oxideav_core::TimeBase, Vec<Vec<u8>>)> =
            Vec::with_capacity(stream_clone.len());
        for s in &stream_clone {
            let packets = extract_codec_headers(&s.params.codec_id, &s.params.extradata);
            header_queues.push((s.index, s.time_base, packets));
        }
        // Step 0: Skeleton fishead BOS — the very first BOS page in the
        // physical stream, per `docs/container/ogg/ogg-skeleton-{3,4}.0.md`
        // ("the Skeleton bos page is the very first bos page in the Ogg
        // stream"). The fisbones / indexes / EOS for Skeleton are emitted
        // in step 3 once content BOS pages are out.
        if self.skeleton.is_some() {
            self.write_skeleton_fishead_bos()?;
        }
        // Step 1: BOS page per content stream, written immediately.
        for (idx, _tb, packets) in &header_queues {
            let Some(first) = packets.first() else {
                continue;
            };
            let writer = self.writer_for(*idx)?;
            if writer.headers_remaining == 0 {
                continue;
            }
            let lacing = lace(first.len());
            let page = Page {
                flags: flags::FIRST_PAGE,
                granule_position: 0,
                serial: writer.serial,
                seq_no: writer.seq_no,
                lacing,
                data: first.clone(),
            };
            writer.seq_no = writer.seq_no.wrapping_add(1);
            writer.bos_emitted = true;
            writer.headers_remaining -= 1;
            let bytes = page.to_bytes();
            self.emit(&bytes)?;
        }
        // Step 2: remaining content-codec header packets — normal
        // write_packet flow.
        for (idx, tb, packets) in &header_queues {
            for hp in packets.iter().skip(1) {
                let pkt = Packet::new(*idx, *tb, hp.clone());
                self.write_packet(&pkt)?;
            }
        }
        // Step 2.5: drain every content stream's queued header page so
        // ALL header pages physically precede any data page. RFC 3533's
        // interleave design and the Theora spec's multiplexed mapping
        // (§A.3.2: "After the 'beginning of stream' pages, the header
        // pages of each of the logical streams MUST be grouped together
        // before any data pages occur") both make this a hard boundary;
        // without the drain the EOS-deferral holdback would keep each
        // stream's last header page (e.g. the Vorbis setup page) queued
        // until that stream's first data flush — by which time another
        // stream's data pages may already be on the wire. The Skeleton
        // encapsulation order (`docs/container/ogg/ogg-skeleton-4.0.md`
        // §"Further restrictions") needs the same drain so the content
        // secondary headers precede the Skeleton EOS page.
        self.drain_all_queued()?;
        // Step 3: Skeleton secondary headers (fisbone packets + any
        // 4.0 index packets) followed by the Skeleton EOS page. The
        // EOS must precede any content data page (the spec requires
        // it ends the control section "before any data pages of the
        // other logical bitstreams appear"). Subsequent write_packet
        // calls supply those content data pages.
        if self.skeleton.is_some() {
            self.write_skeleton_fisbones_and_eos()?;
            // Everything in the control section is now on the wire, so
            // the current position is the offset of the first non-header
            // page — the 4.0 fishead's *Content byte offset* value,
            // backfilled at trailer time.
            let pos = self.written;
            self.skeleton
                .as_mut()
                .expect("skeleton writer present")
                .content_byte_offset_measured = Some(pos);
        }
        Ok(())
    }

    fn write_packet(&mut self, packet: &Packet) -> Result<()> {
        if !self.header_written {
            return Err(Error::other("Ogg muxer: write_header not called"));
        }
        let stream_index = packet.stream_index;
        // Lacing values this packet needs: one 255 per full 255 bytes,
        // then the remainder (0 for an exact multiple) as terminator.
        let segments = packet.data.len() / 255 + 1;

        let (is_header, needs_boundary_flush) = {
            let writer = self.writer_for(stream_index)?;
            (
                writer.headers_remaining > 0,
                writer.buffered.lacing.len() + segments > 255 && !writer.buffered.is_empty(),
            )
        };

        // A single Ogg page holds at most 255 lacing segments (RFC 3533 §6
        // field 4). A packet ≥ 255×255 = 65025 bytes laces to ≥ 256 segments
        // (e.g. 65025 → 255 full + a 0 terminator), so it cannot fit one page
        // even when the page is otherwise empty — it MUST be "distributed
        // over several pages" (§5). `append_packet_spanning` fills the
        // current builder up to 255 segments, flushes a `continued`-marked
        // page (the flush sets `starts_continued` because its last segment is
        // 255), and repeats until the whole packet is laced. For the common
        // case (a packet that fits) it is a single append with no early flush.
        //
        // When the packet would not fit alongside the already-buffered
        // segments, flush the partial page first so the packet starts on a
        // fresh page boundary (and an oversized packet's spanning split
        // begins on an empty builder, as `append_packet_spanning` requires).
        if needs_boundary_flush {
            self.flush_page(stream_index, false)?;
        }

        if segments > 255 {
            let lacing_for_packet = lace(packet.data.len());
            self.append_packet_spanning(stream_index, &lacing_for_packet, &packet.data)?;
        } else {
            let writer = self.writer_for(stream_index)?;
            let lacing = &mut writer.buffered.lacing;
            lacing.resize(lacing.len() + segments - 1, 255);
            lacing.push((packet.data.len() % 255) as u8);
            writer.buffered.data.extend_from_slice(&packet.data);
        }

        if is_header {
            // Header packets each get their own page with granule 0. A header
            // packet that already spanned pages above has left its final
            // partial page in the builder; flushing here closes it.
            let writer = self.writer_for(stream_index)?;
            writer.headers_remaining -= 1;
            writer.buffered.granule_position = 0;
            self.flush_page(stream_index, true)?;
            return Ok(());
        }

        let writer = self.writer_for(stream_index)?;
        // The page granule describes the last packet ending on it.
        // Theora's mapping packs
        // `(keyframe << KFGSHIFT) | frames-since-keyframe` into the
        // granule (`docs/video/theora/Theora.pdf` §A.2.3), so the muxer
        // tracks the frame counter (each packet is exactly one frame;
        // a caller-supplied pts re-anchors it) and the last
        // keyframe-flagged frame, and stamps the packed value on every
        // packet — spec §A.2.2 requires a granule on every page where a
        // packet finishes, whether or not the caller set pts.
        let effective_pts = if let Some(th) = writer.theora.as_mut() {
            let frame = packet.pts.unwrap_or(th.next_frame);
            if packet.flags.keyframe {
                th.last_kf = frame;
            }
            let granule = th.gran.pack(frame, th.last_kf)?;
            th.next_frame = frame + 1;
            writer.buffered.granule_position = granule;
            writer.running_granule = Some(granule);
            Some(frame)
        } else if let Some(pts) = packet.pts {
            // RFC 7845 §4 counts through the *end* of each Opus packet.
            // Fresh packets have start PTS and a possibly shortened
            // duration. A remuxed Ogg page boundary already carries its
            // raw end granule in PTS, even when the decoder needs a trim.
            let granule = if writer.opus && !packet.flags.unit_boundary {
                pts.saturating_add(packet.duration.unwrap_or(0))
            } else {
                pts
            };
            writer.buffered.granule_position = granule;
            writer.running_granule = Some(granule);
            Some(pts)
        } else if let (Some(prev), Some(duration)) = (writer.running_granule, packet.duration) {
            // No end position of its own, but a duration to add to the
            // previous packet's.
            let granule = prev.saturating_add(duration);
            writer.buffered.granule_position = granule;
            writer.running_granule = Some(granule);
            Some(granule)
        } else {
            // The end position of this packet is unknown; the page must
            // not be closed on it by choice (see the boundary policy
            // below), because the granule position it would carry
            // belongs to an earlier packet.
            writer.running_granule = None;
            None
        };
        if let Some(pts) = effective_pts {
            // Auto-index bookkeeping: the packet starts on the page the
            // builder is currently filling, so a keyframe-flagged packet
            // makes this page a keypoint candidate once it reaches the
            // wire.
            if packet.flags.keyframe && writer.buffered.first_keyframe_pts.is_none() {
                writer.buffered.first_keyframe_pts = Some(pts);
            }
        }
        // Every content pts feeds the index packet's first/last-sample-
        // time fields (separate lookup — the per-stream writer borrow
        // must end before `auto_index` is touched).
        if let Some(pts) = effective_pts
            && let Some(state) = self
                .auto_index
                .iter_mut()
                .find(|s| s.stream_index == stream_index)
        {
            let ts = (pts as i128 * state.tb_num as i128).clamp(i64::MIN as i128, i64::MAX as i128)
                as i64;
            state.note_pts(ts);
        }
        // A content data page for this link now exists (even if still
        // buffered) — record it so `begin_new_link` knows the link has
        // real content preceding the next BOS.
        self.content_started = true;

        // Page boundary policy (see `set_page_target_bytes`,
        // `set_page_target_duration`, `set_keep_source_page_boundaries`):
        // close the page when the source container did, or once the
        // page is large enough, or once it spans enough stream time —
        // whichever comes first. The size and duration rules only act
        // on a packet whose end position is known, so the page's granule
        // position is always that of the last packet finishing on it
        // (RFC 3533 §6 field 4); a remux of packets that carry a position
        // only at their source page ends therefore merges source pages
        // up to the targets but never splits one.
        let close_page = {
            let (page_target, page_duration) = (self.page_target, self.page_duration);
            let keep = self.keep_source_boundaries;
            let writer = self.writer_for(stream_index)?;
            let end_known = writer.running_granule.is_some();
            let granule = writer.buffered.granule_position;
            let spanned = if end_known && granule >= 0 {
                writer.page_time(granule) - writer.newest_time
            } else {
                0.0
            };
            (packet.flags.unit_boundary && keep)
                || end_known
                    && (page_target.is_some_and(|target| writer.buffered.data.len() >= target)
                        || page_duration.is_some_and(|secs| spanned + PAGE_SPAN_SLACK >= secs))
        };
        if close_page {
            self.flush_page(stream_index, false)?;
        }

        Ok(())
    }

    fn write_trailer(&mut self) -> Result<()> {
        if self.trailer_written {
            return Ok(());
        }
        self.finalize_current_link()?;
        self.backfill_auto_indexes()?;
        self.backfill_skeleton_fishead()?;
        self.output.flush()?;
        self.trailer_written = true;
        Ok(())
    }
}

impl OggMuxer {
    /// Drain every current-link stream's buffered page and stamp the
    /// closing page of each with the EOS flag (RFC 3533 §6 field 5:
    /// "set: this page is the last page in the logical bitstream").
    ///
    /// Shared by [`Muxer::write_trailer`] (end of file) and
    /// [`OggMuxer::begin_new_link`] (end of a chain link): a chained
    /// physical bitstream requires "the eos page of a given logical
    /// bitstream is immediately followed by the bos page of the next"
    /// (RFC 3533 §4), so every link's streams must be EOS-terminated
    /// before the next link's BOS pages are written.
    fn finalize_current_link(&mut self) -> Result<()> {
        let order = self.stream_order.clone();
        for idx in order {
            // Drain any in-progress builder onto the release queue.
            let needs_flush = {
                let writer = self.writer_for(idx)?;
                !writer.buffered.is_empty()
            };
            if needs_flush {
                self.flush_page(idx, true)?;
            }
            let writer = self.writer_for(idx)?;
            if let Some(last) = writer.queue.back_mut() {
                // The newest queued page is the truly last page — set
                // EOS, recompute its CRC (RFC 3533 §6 field 7).
                let bytes = &mut last.bytes;
                if bytes.len() >= 27 {
                    bytes[5] |= flags::LAST_PAGE;
                    bytes[22..26].fill(0);
                    let crc = crate::crc::checksum(bytes);
                    bytes[22..26].copy_from_slice(&crc.to_le_bytes());
                }
            } else if writer.bos_emitted {
                // Every page of this stream is already on the wire (a
                // stream whose last page was released by the header-
                // section drain and that saw no data packets). RFC 3533
                // §4: "Eos pages may be 'nil' pages, that is, pages
                // containing no content but simply a page header with
                // position information and the eos flag set" — close
                // the stream with one, carrying the final granule.
                let page = Page {
                    flags: flags::LAST_PAGE,
                    granule_position: writer.last_granule,
                    serial: writer.serial,
                    seq_no: writer.seq_no,
                    lacing: Vec::new(),
                    data: Vec::new(),
                };
                writer.seq_no = writer.seq_no.wrapping_add(1);
                let time_secs = writer.newest_time;
                let bytes = page.to_bytes();
                self.queued_bytes += bytes.len();
                let writer = self.writer_for(idx)?;
                writer.queue.push_back(PendingPage {
                    bytes,
                    first_keyframe_pts: None,
                    time_secs,
                });
            }
        }
        // Everything is final now — put the tail pages on the wire in
        // global time order.
        self.drain_all_queued()
    }

    /// Begin a new chain link (RFC 3533 §4 sequential multiplexing).
    ///
    /// Finalizes the current link — draining and EOS-terminating every one
    /// of its logical bitstreams so "the eos page of a given logical
    /// bitstream is immediately followed by the bos page of the next" —
    /// then writes the BOS + secondary-header pages of `streams` as a
    /// fresh link. Each new stream is assigned a serial that does not
    /// collide with any serial used by an earlier link ("Each chained
    /// logical bitstream MUST have a unique serial number within the scope
    /// of the physical bitstream"): a stream whose derived serial is
    /// already taken is bumped to the next free value.
    ///
    /// Subsequent [`Muxer::write_packet`] calls carry `stream_index`
    /// values addressing the *new* link's `StreamInfo::index` numbering.
    /// The demuxer recognises the boundary because the first BOS page of
    /// the new link follows the previous link's data pages (a
    /// BOS-after-non-BOS transition), assigning the new link its own
    /// `link_index`.
    ///
    /// Errors:
    /// * `write_header` has not run yet (a chain must have a first link);
    /// * the current link has written no content data page — a link with
    ///   only header pages would not be seen as a distinct link on
    ///   read-back (the demuxer keys link boundaries on BOS-after-data);
    /// * a Skeleton is attached — the muxer-built Skeleton control section
    ///   describes a single link's streams and its trailer-time
    ///   segment-length backfill assumes one link, so Skeleton + chaining
    ///   are mutually exclusive in this muxer;
    /// * `streams` is empty.
    pub fn begin_new_link(&mut self, streams: &[StreamInfo]) -> Result<()> {
        if !self.header_written {
            return Err(Error::other(
                "Ogg muxer: begin_new_link before write_header",
            ));
        }
        if self.trailer_written {
            return Err(Error::other(
                "Ogg muxer: begin_new_link after write_trailer",
            ));
        }
        if self.skeleton.is_some() || !self.auto_index.is_empty() {
            return Err(Error::invalid(
                "Ogg muxer: chained links are not supported alongside a Skeleton bitstream",
            ));
        }
        if !self.content_started {
            return Err(Error::invalid(
                "Ogg muxer: begin_new_link requires at least one content packet in the current link",
            ));
        }
        if streams.is_empty() {
            return Err(Error::invalid("Ogg muxer: begin_new_link with no streams"));
        }
        check_streams_mappable(streams)?;

        // 1. EOS-terminate every current-link stream. Its last data page
        //    is the non-BOS page the demuxer sees immediately before the
        //    next link's BOS.
        self.finalize_current_link()?;

        // 2. Re-arm per-stream writers for the new link with globally
        //    unique serials.
        let (per_stream, stream_order, _max) = build_link_writers(streams, &mut self.used_serials);
        self.per_stream = per_stream;
        self.stream_order = stream_order;
        self.streams = streams.to_vec();
        self.link_index = self.link_index.saturating_add(1);
        self.content_started = false;

        // 3. Write the new link's BOS + remaining header packets, exactly
        //    as write_header does for the first link (minus Skeleton,
        //    which chaining excludes).
        let stream_clone = header_emission_order(&self.streams);
        let mut header_queues: Vec<(u32, oxideav_core::TimeBase, Vec<Vec<u8>>)> =
            Vec::with_capacity(stream_clone.len());
        for s in &stream_clone {
            let packets = extract_codec_headers(&s.params.codec_id, &s.params.extradata);
            header_queues.push((s.index, s.time_base, packets));
        }
        // BOS page per content stream, written immediately so all BOS
        // pages of the new link precede any of its data pages.
        for (idx, _tb, packets) in &header_queues {
            let Some(first) = packets.first() else {
                continue;
            };
            let writer = self.writer_for(*idx)?;
            if writer.headers_remaining == 0 {
                continue;
            }
            let lacing = lace(first.len());
            let page = Page {
                flags: flags::FIRST_PAGE,
                granule_position: 0,
                serial: writer.serial,
                seq_no: writer.seq_no,
                lacing,
                data: first.clone(),
            };
            writer.seq_no = writer.seq_no.wrapping_add(1);
            writer.bos_emitted = true;
            writer.headers_remaining -= 1;
            let bytes = page.to_bytes();
            self.emit(&bytes)?;
        }
        // Remaining content-codec header packets — normal write_packet flow.
        for (idx, tb, packets) in &header_queues {
            for hp in packets.iter().skip(1) {
                let pkt = Packet::new(*idx, *tb, hp.clone());
                self.write_packet(&pkt)?;
            }
        }
        // Same hard boundary as write_header step 2.5: the new link's
        // header pages all precede its data pages.
        self.drain_all_queued()?;
        Ok(())
    }

    /// The zero-based index of the chain link currently being written
    /// (`0` before any [`begin_new_link`](Self::begin_new_link) call).
    /// After N successful `begin_new_link` calls this returns N, matching
    /// the demuxer's `stream_link_index` on read-back.
    pub fn link_index(&self) -> u32 {
        self.link_index
    }

    /// The on-wire `bitstream_serial_number` assigned to a stream of the
    /// *current* link, keyed by its `StreamInfo::index`. Returns `None`
    /// for an index not in the current link.
    pub fn stream_serial(&self, stream_index: u32) -> Option<u32> {
        self.per_stream.get(&stream_index).map(|w| w.serial)
    }

    /// Set (or clear) a soft page-size target, in body bytes, for data
    /// (non-header) packets: a stream's buffered page is flushed as
    /// soon as a packet completes at or past this size, keeping pages
    /// near the "usually 4-8 kB" band RFC 3533 describes even when
    /// the caller never sets `Packet::flags::unit_boundary`. `4096`
    /// is a good general-purpose value. A `unit_boundary` flag still
    /// forces an immediate boundary regardless of the target.
    ///
    /// The default is [`DEFAULT_PAGE_TARGET_BYTES`]. `None` removes
    /// the size bound; with the duration bound removed as well
    /// ([`OggMuxer::set_page_target_duration`]) pages flush only on
    /// `unit_boundary` or at the 255-segment limit — which for a short
    /// stream can put *every* audio packet on a single page. Beyond
    /// RFC politeness, avoiding that layout
    /// measurably improves player interop: black-box testing against
    /// an independent reference decoder showed an Ogg/Vorbis stream
    /// whose first audio-bearing
    /// page is also its EOS page decodes short by `blocksize0 / 2`
    /// samples (128 samples across twelve staged fixtures), while the
    /// same packets split over two or more audio pages decode to the
    /// full declared length.
    ///
    /// Only reachable on the concrete [`OggMuxer`] (via
    /// [`open_concrete`]); the boxed [`oxideav_core::Muxer`] from
    /// [`open`] keeps the defaults.
    pub fn set_page_target_bytes(&mut self, target: Option<usize>) {
        self.page_target = target;
    }

    /// Set (or clear) the soft page-duration target for content pages:
    /// a stream's page is closed as soon as the packets on it span this
    /// much stream time (measured from the end of the stream's previous
    /// page to the granule position of the newest packet). Shorter
    /// pages mean lower latency for a live listener and denser seek
    /// points, at the price of more framing overhead (27 bytes plus one
    /// lacing value per packet, per page); longer pages the reverse.
    ///
    /// The default is [`DEFAULT_PAGE_TARGET_DURATION`] (one second).
    /// `None` removes the time bound. Packets that carry no `pts` do
    /// not advance the page's time span.
    pub fn set_page_target_duration(&mut self, target: Option<std::time::Duration>) {
        self.page_duration = target.map(|d| d.as_secs_f64());
    }

    /// The current soft page-size target in body bytes, if any.
    pub fn page_target_bytes(&self) -> Option<usize> {
        self.page_target
    }

    /// The current soft page-duration target, if any.
    pub fn page_target_duration(&self) -> Option<std::time::Duration> {
        self.page_duration.map(std::time::Duration::from_secs_f64)
    }

    /// Whether a packet flagged `unit_boundary` closes its page
    /// (default `true`). The flag marks the last packet of a framing
    /// unit in the source container, so honouring it reproduces the
    /// source's page layout on a remux. Turn it off to repaginate
    /// purely by the size and duration targets — for instance when the
    /// source flags every packet and one page per packet is not wanted.
    pub fn set_keep_source_page_boundaries(&mut self, keep: bool) {
        self.keep_source_boundaries = keep;
    }

    /// Bound, in bytes, on finalized pages held back so that pages of
    /// different streams reach the output in presentation-time order
    /// (default [`DEFAULT_INTERLEAVE_BUFFER_BYTES`]). A page waits only
    /// until every other stream has produced a page at or past its
    /// time; once more than this many bytes are waiting — one stream
    /// has stopped producing — the earliest pages are written anyway,
    /// so memory stays bounded however lopsided the input.
    pub fn set_interleave_buffer_bytes(&mut self, bytes: usize) {
        self.interleave_cap = bytes;
    }

    /// Bytes appended to the output so far.
    pub fn bytes_written(&self) -> u64 {
        self.written
    }
}

/// Serialize one page: 27-byte header, segment table, body, with the
/// checksum computed over the whole (RFC 3533 §6). `lacing` holds at
/// most 255 values and sums to `data.len()` by construction.
fn serialize_page(
    page_flags: u8,
    granule: i64,
    serial: u32,
    seq_no: u32,
    lacing: &[u8],
    data: &[u8],
) -> Vec<u8> {
    debug_assert!(lacing.len() <= 255);
    let mut buf = Vec::with_capacity(27 + lacing.len() + data.len());
    buf.extend_from_slice(&page::CAPTURE_PATTERN);
    buf.push(0);
    buf.push(page_flags);
    buf.extend_from_slice(&granule.to_le_bytes());
    buf.extend_from_slice(&serial.to_le_bytes());
    buf.extend_from_slice(&seq_no.to_le_bytes());
    buf.extend_from_slice(&[0u8; 4]);
    buf.push(lacing.len() as u8);
    buf.extend_from_slice(lacing);
    buf.extend_from_slice(data);
    let crc = crate::crc::checksum(&buf);
    buf[22..26].copy_from_slice(&crc.to_le_bytes());
    buf
}

// Keep imports honest for downstream consumers.
#[allow(dead_code)]
const _SANITY: () = {
    let _ = page::CAPTURE_PATTERN;
};

/// Inverse of `oxideav_ogg::demux::build_codec_private`: turn a stream's
/// extradata back into the per-codec sequence of header packets that an Ogg
/// stream needs at its start.
fn extract_codec_headers(codec_id: &CodecId, extradata: &[u8]) -> Vec<Vec<u8>> {
    if extradata.is_empty() {
        return Vec::new();
    }
    match codec_id.as_str() {
        // Vorbis and Theora both store their 3-packet header sequence
        // (identification, comment, setup) as a single Xiph-laced blob in
        // `extradata` — the inverse of the demuxer's `xiph_lace_three`. Both
        // must be split back into their constituent packets so each rides on
        // the wire as a distinct Ogg packet; a Theora header blob muxed as one
        // packet would be unparseable by a Theora decoder.
        "vorbis" | "theora" => xiph_unlace(extradata).unwrap_or_default(),
        "flac" => flac_header_packets(extradata).unwrap_or_else(|| vec![extradata.to_vec()]),
        "opus" => {
            // OpusHead followed by a synthetic minimal OpusTags. (Original
            // tags are dropped during demux — they're not load-bearing.)
            let head = extradata.to_vec();
            let mut tags = Vec::with_capacity(20);
            tags.extend_from_slice(b"OpusTags");
            tags.extend_from_slice(&0u32.to_le_bytes()); // vendor string length = 0
            tags.extend_from_slice(&0u32.to_le_bytes()); // user comment count = 0
            vec![head, tags]
        }
        _ => vec![extradata.to_vec()],
    }
}

/// The FLAC-in-Ogg header packets (RFC 9639 §10.1) for a FLAC stream
/// whose `extradata` holds its metadata blocks — bare (as the FLAC
/// encoder and the MP4 `dfLa` box carry them), behind the `fLaC`
/// signature (Matroska `CodecPrivate`), or already behind an Ogg
/// mapping header (the Ogg demuxer's concatenated header packets):
///
/// 1. the mapping packet: `0x7F "FLAC"`, mapping version 1.0, the
///    big-endian count of header packets that follow, `fLaC`, and the
///    STREAMINFO block;
/// 2. one packet per further metadata block, the Vorbis comment block
///    first ("SHOULD", for historic reasons — a minimal one is
///    synthesized when the source has none); PADDING and SEEKTABLE are
///    dropped (padding is meaningless here and seek-table offsets point
///    into a native FLAC stream). The last packet's block header has
///    the last-metadata-block flag set.
///
/// `None` when no STREAMINFO block can be found.
fn flac_header_packets(extradata: &[u8]) -> Option<Vec<Vec<u8>>> {
    const STREAMINFO: u8 = 0;
    const PADDING: u8 = 1;
    const SEEKTABLE: u8 = 3;
    const VORBIS_COMMENT: u8 = 4;
    let mut rest = extradata;
    if rest.len() >= 9 && rest[0] == 0x7F && &rest[1..5] == b"FLAC" {
        rest = &rest[9..];
    }
    if rest.starts_with(b"fLaC") {
        rest = &rest[4..];
    }
    // (block type, body) in stream order.
    let mut blocks: Vec<(u8, &[u8])> = Vec::new();
    while rest.len() >= 4 {
        let kind = rest[0] & 0x7F;
        let len = u32::from_be_bytes([0, rest[1], rest[2], rest[3]]) as usize;
        let body = rest.get(4..4 + len)?;
        blocks.push((kind, body));
        let last = rest[0] & 0x80 != 0;
        rest = &rest[4 + len..];
        if last {
            break;
        }
    }
    let (first_kind, streaminfo) = *blocks.first()?;
    if first_kind != STREAMINFO || streaminfo.len() != 34 {
        return None;
    }
    let mut others: Vec<(u8, Vec<u8>)> = Vec::new();
    match blocks.iter().find(|(k, _)| *k == VORBIS_COMMENT) {
        Some((_, body)) => others.push((VORBIS_COMMENT, body.to_vec())),
        None => {
            // vendor_length + vendor + user_comment_list_length (LE).
            let vendor = b"oxideav";
            let mut body = (vendor.len() as u32).to_le_bytes().to_vec();
            body.extend_from_slice(vendor);
            body.extend_from_slice(&0u32.to_le_bytes());
            others.push((VORBIS_COMMENT, body));
        }
    }
    others.extend(
        blocks
            .iter()
            .skip(1)
            .filter(|(k, _)| !matches!(*k, STREAMINFO | PADDING | SEEKTABLE | VORBIS_COMMENT))
            .map(|(k, b)| (*k, b.to_vec())),
    );
    let count = u16::try_from(others.len()).ok()?;
    let block = |kind: u8, last: bool, body: &[u8]| -> Option<Vec<u8>> {
        let len = u32::try_from(body.len()).ok().filter(|&l| l < 1 << 24)?;
        let mut out = vec![kind | if last { 0x80 } else { 0 }];
        out.extend_from_slice(&len.to_be_bytes()[1..]);
        out.extend_from_slice(body);
        Some(out)
    };
    let mut first = vec![0x7F];
    first.extend_from_slice(b"FLAC");
    first.extend_from_slice(&[1, 0]);
    first.extend_from_slice(&count.to_be_bytes());
    first.extend_from_slice(b"fLaC");
    first.extend(block(STREAMINFO, false, streaminfo)?);
    let mut packets = vec![first];
    let n = others.len();
    for (i, (kind, body)) in others.iter().enumerate() {
        packets.push(block(*kind, i + 1 == n, body)?);
    }
    Some(packets)
}

/// Xiph-lace codec header packets into the single-blob `extradata`
/// format [`open`] expects for Vorbis and Theora streams (and the same
/// layout MP4/MKV use for those codecs): one byte `(packet_count - 1)`,
/// then for every packet but the last its length as a run of `0xFF`
/// bytes ending in a value `< 0xFF`, then the packets' bytes
/// back-to-back. The last packet's length is implicit (it runs to the
/// end of the blob).
///
/// This is the inverse of [`xiph_unlace`] and matches the `extradata`
/// the demuxer reports for such streams — so a codec crate that
/// produced its header packets (e.g. `oxideav-vorbis`'s
/// identification/comment/setup trio) can build a muxable
/// `StreamInfo` without hand-rolling the lacing.
///
/// Returns `None` when `packets` is empty or holds more than 256
/// entries (the count byte stores `packet_count - 1`).
#[must_use]
pub fn xiph_lace(packets: &[&[u8]]) -> Option<Vec<u8>> {
    if packets.is_empty() || packets.len() > 256 {
        return None;
    }
    let total: usize = packets.iter().map(|p| p.len()).sum();
    let mut out = Vec::with_capacity(1 + packets.len() + total);
    out.push((packets.len() - 1) as u8);
    for p in &packets[..packets.len() - 1] {
        let mut n = p.len();
        while n >= 255 {
            out.push(255);
            n -= 255;
        }
        out.push(n as u8);
    }
    for p in packets {
        out.extend_from_slice(p);
    }
    Some(out)
}

/// Parse a Xiph-laced header blob (Vorbis/Theora `extradata` layout)
/// back into its constituent packets — the inverse of [`xiph_lace`].
/// The first byte is `(packet_count - 1)`, followed by
/// `(packet_count - 1)` lacing records (each a series of `0xFF`
/// continuation bytes ending in a value `< 0xFF`); the last packet
/// runs to the end of the blob.
///
/// Returns `None` when the blob is empty or its declared sizes
/// overrun the buffer.
#[must_use]
pub fn xiph_unlace(buf: &[u8]) -> Option<Vec<Vec<u8>>> {
    if buf.is_empty() {
        return None;
    }
    let n_packets = buf[0] as usize + 1;
    let mut sizes = Vec::with_capacity(n_packets);
    let mut i = 1usize;
    for _ in 0..n_packets - 1 {
        let mut s = 0usize;
        loop {
            if i >= buf.len() {
                return None;
            }
            let b = buf[i];
            i += 1;
            s += b as usize;
            if b < 255 {
                break;
            }
        }
        sizes.push(s);
    }
    let used: usize = sizes.iter().sum();
    if i + used > buf.len() {
        return None;
    }
    let last_size = buf.len() - i - used;
    sizes.push(last_size);
    let mut packets = Vec::with_capacity(n_packets);
    for sz in sizes {
        if i + sz > buf.len() {
            return None;
        }
        packets.push(buf[i..i + sz].to_vec());
        i += sz;
    }
    Some(packets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xiph_lace_round_trips_three_packets() {
        let id = vec![0x01u8; 30];
        let comment = vec![0x03u8; 300]; // needs a 255-continuation size byte
        let setup = vec![0x05u8; 700];
        let blob = xiph_lace(&[&id, &comment, &setup]).unwrap();
        assert_eq!(blob[0], 0x02); // 3 packets - 1
        let packets = xiph_unlace(&blob).unwrap();
        assert_eq!(packets, vec![id, comment, setup]);
    }

    #[test]
    fn xiph_lace_handles_exact_255_multiples_and_empties() {
        // A 255-byte packet laces its size as [255, 0].
        let a = vec![0xAAu8; 255];
        let b: Vec<u8> = Vec::new();
        let c = vec![0xCCu8; 3];
        let blob = xiph_lace(&[&a, &b, &c]).unwrap();
        let packets = xiph_unlace(&blob).unwrap();
        assert_eq!(packets, vec![a, b, c]);
        // Single packet: no size records, just the count byte.
        let solo = xiph_lace(&[&[1u8, 2, 3][..]]).unwrap();
        assert_eq!(solo, vec![0x00, 1, 2, 3]);
        assert_eq!(xiph_unlace(&solo).unwrap(), vec![vec![1u8, 2, 3]]);
    }

    fn stream(index: u32, codec: &str) -> StreamInfo {
        let mut params = oxideav_core::CodecParameters::audio(CodecId::new(codec));
        params.sample_rate = Some(48_000);
        params.channels = Some(2);
        StreamInfo {
            index,
            time_base: oxideav_core::TimeBase::new(1, 48_000),
            duration: None,
            start_time: Some(0),
            params,
        }
    }

    fn sink() -> Box<dyn WriteSeek> {
        Box::new(std::io::Cursor::new(Vec::new()))
    }

    fn streaminfo_block(last: bool) -> Vec<u8> {
        let mut b = vec![if last { 0x80 } else { 0 }, 0, 0, 34];
        b.extend((0..34u8).map(|i| i + 1));
        b
    }

    #[test]
    fn flac_headers_follow_the_ogg_mapping() {
        // Bare blocks (encoder / dfLa form), STREAMINFO + PADDING.
        let mut bare = streaminfo_block(false);
        bare.extend_from_slice(&[0x81, 0, 0, 4, 0, 0, 0, 0]);
        // `fLaC`-prefixed (Matroska form) with a Vorbis comment.
        let mut comment = vec![4u8, 0, 0, 12];
        comment.extend_from_slice(&[1, 0, 0, 0, b'x', 0, 0, 0, 0, 0, 0, 0]);
        let mut mkv = b"fLaC".to_vec();
        mkv.extend(streaminfo_block(false));
        mkv.extend_from_slice(&[0x80 | 4, 0, 0, 12]);
        mkv.extend_from_slice(&comment[4..]);
        for (name, extradata, comment_len) in [("bare", bare, 15usize), ("mkv", mkv, 12)] {
            let packets = extract_codec_headers(&CodecId::new("flac"), &extradata);
            assert_eq!(packets.len(), 2, "{name}");
            let first = &packets[0];
            assert_eq!(first.len(), 51, "{name}: 79-byte first page = 27 + 1 + 51");
            assert_eq!(&first[..9], &[0x7F, b'F', b'L', b'A', b'C', 1, 0, 0, 1]);
            assert_eq!(&first[9..13], b"fLaC");
            assert_eq!(
                &first[13..17],
                &[0, 0, 0, 34],
                "{name}: STREAMINFO not last"
            );
            assert_eq!(packets[1][0], 0x80 | 4, "{name}: last block = comment");
            assert_eq!(packets[1].len(), 4 + comment_len, "{name}");
        }
        // The Ogg demuxer's own form round-trips to the same layout.
        let own: Vec<u8> = extract_codec_headers(&CodecId::new("flac"), &{
            let mut v = vec![0x7F];
            v.extend_from_slice(b"FLAC");
            v.extend_from_slice(&[1, 0, 0, 0]);
            v.extend_from_slice(b"fLaC");
            v.extend(streaminfo_block(true));
            v
        })
        .concat();
        assert_eq!(&own[13..17], &[0, 0, 0, 34]);
        // No STREAMINFO: passed through untouched.
        assert_eq!(
            extract_codec_headers(&CodecId::new("flac"), &[1, 2, 3]),
            vec![vec![1, 2, 3]]
        );
    }

    #[test]
    fn open_accepts_every_mapped_codec() {
        for codec in MAPPED_CODECS {
            assert!(open(sink(), &[stream(0, codec)]).is_ok(), "{codec}");
        }
    }

    #[test]
    fn open_refuses_codecs_without_an_ogg_mapping() {
        for codec in ["h264", "aac", "pcm_s16le", "mp3", "rawvideo", "vp9"] {
            let err = match open(sink(), &[stream(0, codec)]) {
                Err(e) => e,
                Ok(_) => panic!("{codec}: accepted"),
            };
            assert!(matches!(err, Error::Unsupported(_)), "{codec}: {err:?}");
            assert!(err.to_string().contains(codec), "{err}");
        }
        // One unmappable stream refuses the whole set: a Vorbis +
        // H.264 pair is not silently written as an audio-only file.
        assert!(open(sink(), &[stream(0, "vorbis"), stream(1, "h264")]).is_err());
        assert!(open_concrete(sink(), &[stream(0, "aac")]).is_err());
    }

    #[test]
    fn xiph_lace_rejects_empty_and_oversize_inputs() {
        assert!(xiph_lace(&[]).is_none());
        let one = [0u8; 1];
        let too_many: Vec<&[u8]> = vec![&one; 257];
        assert!(xiph_lace(&too_many).is_none());
        // Unlace rejects an empty blob and a truncated size table.
        assert!(xiph_unlace(&[]).is_none());
        assert!(xiph_unlace(&[0x02, 255]).is_none());
    }

    #[test]
    fn xiph_lace_matches_extract_codec_headers() {
        // The muxer's extradata parser must accept what xiph_lace built.
        let id = {
            let mut p = vec![0x01u8];
            p.extend_from_slice(b"vorbis");
            p
        };
        let comment = vec![0x03u8; 12];
        let setup = vec![0x05u8; 40];
        let blob = xiph_lace(&[&id, &comment, &setup]).unwrap();
        let packets = extract_codec_headers(&CodecId::new("vorbis"), &blob);
        assert_eq!(packets, vec![id, comment, setup]);
    }
}
