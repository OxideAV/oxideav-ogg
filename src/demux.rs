//! Ogg demuxer: page reader → per-stream packet reassembly.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use oxideav_core::{
    CodecId, CodecParameters, CodecResolver, Error, MediaType, Packet, Result, StreamInfo, TimeBase,
};
use oxideav_core::{Demuxer, ReadSeek};

use crate::codec_id;
use crate::page::{self, Page};
use crate::skeleton::{self, FisBone, FisHead, SkelIndex, Skeleton};
use crate::source::PageSource;
use crate::theora::{TheoraGranule, TheoraIdHeader};

/// Page budget for the `open()`-time header-collection wait
/// ([`OggDemuxer::read_until_headers_collected`]). Guards against a
/// hostile file whose header-completion condition never comes true — a
/// Skeleton BOS with no Skeleton EOS page, or a declared header count
/// the stream never delivers — which would otherwise buffer the whole
/// file's packets in memory during `open()`. Far above any conforming
/// header section (tens of pages), far below a whole-file walk.
const HEADER_SECTION_MAX_PAGES: usize = 8192;

/// How much of the end of the input the duration probe reads: one
/// maximum-size page plus slack, so the final page of at least one
/// stream is always inside it.
const DURATION_PROBE_BYTES: u64 = 128 * 1024;

/// Default cap on the size of one reassembled packet: 64 MiB, far above
/// any packet a real encoder produces, far below what a forged lacing
/// run on an endless stream could otherwise make the demuxer buffer.
pub const DEFAULT_MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;

/// Most entries per stream kept in the seek index from pages merely
/// noted in passing (linear demux, seek probes): 1 MiB per stream.
const PASSING_INDEX_ENTRIES: usize = 65_536;

/// How far a single seek probe walks past pages that decide nothing
/// (pages of other streams in the same chain link, pages on which no
/// packet finishes) before giving up on its starting offset.
const SEEK_PROBE_SCAN_BYTES: u64 = 512 * 1024;

/// Once the search interval is this narrow, a seek stops guessing and
/// walks it page by page.
const SEEK_LINEAR_SPAN: u64 = 128 * 1024;

/// A seek's interpolated guess is pulled back by this much so it tends
/// to start just *before* the page it is looking for.
const SEEK_GUESS_BACKOFF: u64 = 64 * 1024;

/// Opus decoder convergence window, in 48 kHz samples: 80 ms. A seek on
/// an Opus stream lands at least this far ahead of the target so the
/// decoder has converged by the time it reaches it.
const OPUS_PREROLL_SAMPLES: i64 = 3840;

/// What one seek probe learned (see [`OggDemuxer::probe_from`]).
enum SeekProbe {
    /// A page of the wanted stream on which a packet finishes.
    Wanted {
        off: u64,
        granule: i64,
        end: u64,
        bos: bool,
    },
    /// A page of a stream from an earlier chain link, ending at `end`:
    /// the wanted stream starts after it.
    EarlierLink { end: u64 },
    /// A page of a stream from a later chain link: the wanted stream
    /// ended before the probe offset.
    LaterLink,
    /// No decisive page before the limit.
    Nothing,
}

/// Offset of the first `OggS` capture pattern in `bytes`, if any.
fn find_capture(bytes: &[u8]) -> Option<usize> {
    let mut from = 0usize;
    while let Some(rel) = bytes[from..].iter().position(|&b| b == b'O') {
        let at = from + rel;
        if bytes.len() - at < 4 {
            return None;
        }
        if bytes[at..at + 4] == page::CAPTURE_PATTERN {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// Cap on the number of [`DamageEvent`]s the demuxer retains. A hostile
/// or badly mangled file can manufacture damage indefinitely; past the
/// cap the ledger keeps *counting* ([`OggDemuxer::damage_event_total`])
/// without allocating, so memory stays bounded while the aggregate
/// counters (`hole_count`, `framing_error_count`, `resync_count`,
/// `duplicate_serial_count`) remain exact.
pub const MAX_DAMAGE_EVENTS: usize = 64;

/// The kind of damage a [`DamageEvent`] records.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DamageKind {
    /// Page-loss hole: a non-BOS page whose `page_sequence_number` is
    /// not exactly the previous page's plus one (RFC 3533 §6 field 6).
    /// Any partial packet buffered from before the gap was dropped, not
    /// spliced.
    Hole,
    /// `continued`-flag framing inconsistency (RFC 3533 §6 field 3,
    /// header_type bit 0x01): an orphaned continuation tail, or an
    /// abandoned partial head, within an otherwise sequence-consistent
    /// page run. The orphaned bytes were dropped.
    FramingError,
    /// Recapture after a parsing error (RFC 3533 §3 / §6 field 1): the
    /// reader skipped bytes that were not a checksum-valid page —
    /// spliced junk, a CRC-damaged page, or a page with an unspecified
    /// `stream_structure_version` — and resumed at the next page whose
    /// checksum verifies.
    Resync,
    /// `bitstream_serial_number` collision (RFC 3533 §4: "Each grouped
    /// logical bitstream MUST have a unique serial number within the
    /// scope of the physical bitstream", stated identically for
    /// chaining). The demuxer restarted the serial in place.
    DuplicateSerial,
    /// The input ends inside a page: a partially transferred file. The
    /// complete pages before the cut were all delivered; the fragment
    /// was dropped and demux ended as a normal EOF.
    TruncatedTail,
    /// A packet continued across pages grew past the demuxer's
    /// reassembly cap ([`OggDemuxer::set_max_packet_bytes`]) and was
    /// dropped whole. Without the cap a lacing run that never
    /// terminates would make the demuxer buffer the rest of the stream.
    OversizedPacket,
}

impl std::fmt::Display for DamageKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DamageKind::Hole => "hole",
            DamageKind::FramingError => "framing-error",
            DamageKind::Resync => "resync",
            DamageKind::DuplicateSerial => "duplicate-serial",
            DamageKind::TruncatedTail => "truncated-tail",
            DamageKind::OversizedPacket => "oversized-packet",
        })
    }
}

/// One damage event observed while demuxing — the per-event companion
/// of the aggregate `hole_count` / `framing_error_count` /
/// `resync_count` / `duplicate_serial_count` counters. Retrieved via
/// [`OggDemuxer::damage_events`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DamageEvent {
    /// What happened.
    pub kind: DamageKind,
    /// Input byte offset associated with the event, when the observing
    /// code path knows it: the offset of the page the reader *resumed*
    /// at for [`DamageKind::Resync`], and the offset of the incomplete
    /// page for [`DamageKind::TruncatedTail`]. `None` for events
    /// detected at the page-model layer (holes, framing errors, serial
    /// collisions), which the demuxer observes after the page left the
    /// byte stream.
    pub byte_offset: Option<u64>,
    /// `bitstream_serial_number` of the logical bitstream concerned,
    /// when the event is attributable to one.
    pub serial: Option<u32>,
    /// `page_sequence_number` of the page on which the damage was
    /// observed (for [`DamageKind::Resync`], of the page resumed at).
    pub page_seq: Option<u32>,
}

impl std::fmt::Display for DamageEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.kind)?;
        if let Some(off) = self.byte_offset {
            write!(f, " @ byte {off}")?;
        }
        if let Some(s) = self.serial {
            write!(f, " (serial {s:#010x})")?;
        }
        if let Some(seq) = self.page_seq {
            write!(f, " (page seq {seq})")?;
        }
        Ok(())
    }
}

/// Open an Ogg bitstream.
///
/// `codecs` drives per-logical-stream codec identification: each BOS
/// packet's leading bytes are handed to
/// [`CodecResolver::resolve_payload_magic`], so codecs that declared
/// their BOS-packet magic prefixes at registration are identified by
/// the registry (longest matching prefix wins); the built-in
/// [`codec_id::detect`] table remains as the fallback for magics no
/// registered codec claims. See [`open_shared`] for the resolver
/// lifetime caveat around chained links.
pub fn open(input: Box<dyn ReadSeek>, codecs: &dyn CodecResolver) -> Result<Box<dyn Demuxer>> {
    Ok(Box::new(open_concrete(input, codecs)?))
}

/// Open an Ogg bitstream and pre-build the page-level seek index by
/// scanning every page header in the file once. The index makes
/// subsequent [`Demuxer::seek_to`] calls O(log n) lookup + a single seek
/// instead of a log-n bisection that re-reads the file each time. Pages
/// with granule `-1` (no packet boundary) are skipped per RFC 3533 §6.
///
/// Returns the same boxed [`Demuxer`] as [`open`]; the index lives
/// inside the concrete type and accelerates seek_to transparently.
///
/// Because the full-file scan runs while the borrowed `codecs`
/// resolver is still in scope, every chained link's BOS discovered by
/// the scan is identified registry-first here too — `open_indexed` is
/// the borrowed-resolver entry point without the chained-link fallback
/// caveat documented on [`open`] / [`open_shared`].
pub fn open_indexed(
    input: Box<dyn ReadSeek>,
    codecs: &dyn CodecResolver,
) -> Result<Box<dyn Demuxer>> {
    let mut state = open_concrete(input, codecs)?;
    state.build_seek_index_with(Some(codecs))?;
    Ok(Box::new(state))
}

/// Open an Ogg bitstream and return the concrete [`OggDemuxer`] type
/// (rather than a boxed trait object). Useful for callers that want to
/// invoke [`OggDemuxer::build_seek_index`] / [`OggDemuxer::seek_index_len`]
/// on demand without going through trait downcasts.
pub fn open_concrete(input: Box<dyn ReadSeek>, codecs: &dyn CodecResolver) -> Result<OggDemuxer> {
    let mut state = OggDemuxer::new(input);
    state.init(Some(codecs))?;
    Ok(state)
}

/// Open an Ogg bitstream with a **shared** codec resolver the demuxer
/// keeps for its whole lifetime.
///
/// The plain [`open`] entry point matches the
/// [`ContainerRegistry`](oxideav_core::ContainerRegistry) factory
/// signature (`fn(input, &dyn CodecResolver)`), whose resolver is only
/// *borrowed* for the duration of the call — long enough to identify
/// every logical stream in the file's initial (grouped) BOS section,
/// but gone by the time a chained link's BOS page shows up mid-file
/// during `next_packet`. Streams registered after `open` returns
/// therefore fall back to the built-in [`codec_id::detect`] table on
/// that path.
///
/// This variant stores the resolver handle inside the demuxer instead,
/// so *every* identification — grouped streams at open, chained links
/// discovered later, and BOS pages met by
/// [`OggDemuxer::build_seek_index`]'s full-file scan — resolves through
/// the registry first. Prefer it when you hold an owned registry handle
/// and the input may be a chained physical bitstream.
pub fn open_shared(
    input: Box<dyn ReadSeek>,
    codecs: Arc<dyn CodecResolver + Send + Sync>,
) -> Result<Box<dyn Demuxer>> {
    Ok(Box::new(open_concrete_shared(input, codecs)?))
}

/// [`open_shared`], returning the concrete [`OggDemuxer`] type — the
/// shared-resolver companion to [`open_concrete`].
pub fn open_concrete_shared(
    input: Box<dyn ReadSeek>,
    codecs: Arc<dyn CodecResolver + Send + Sync>,
) -> Result<OggDemuxer> {
    let mut state = OggDemuxer::new(input);
    state.resolver = Some(codecs);
    // The held resolver covers every identification from here on; no
    // additional open-time borrow to thread through.
    state.init(None)?;
    Ok(state)
}

/// Per-codec strategy for the bisection-path comparison axis in
/// [`OggDemuxer::seek_to`]. The bisection works by comparing each page's
/// "ordering key" (`key_of(granule)`) against a target key derived from
/// the user-supplied `pts`. For most codecs the granule itself is the
/// key; Theora layers a `(keyframe << shift) | offset` packing on top of
/// its native granule space so the comparison axis is the underlying
/// frame number, derived from the Skeleton 4.0 `fisbone` per-stream
/// `granuleshift` + `granule_rate`.
#[derive(Clone, Copy)]
struct SeekKey {
    target_key: i64,
    flavor: SeekKeyFlavor,
}

#[derive(Clone, Copy)]
enum SeekKeyFlavor {
    /// `key_of(g) == g - granule_offset`. For Vorbis / FLAC / Speex the
    /// offset is 0, so the page's raw granule IS the comparison key and
    /// `pts` IS the target granule. For **Opus** the offset is the stream's
    /// pre-skip: the user-supplied `pts` is a *PCM sample position*
    /// (playback time, RFC 7845 §4.3), but a page's on-wire granule counts
    /// 48 kHz samples *including* the pre-skip padding, so the comparison
    /// axis is `granule − pre-skip = PCM sample position`. Subtracting the
    /// offset on the page side lines both sides up in PCM-position space, so
    /// a `seek_to(pts)` lands on the page whose PCM position floors the
    /// target rather than `pre-skip / 48000` s early.
    Identity { granule_offset: i64 },
    /// `key_of(g) == (g >> shift) + (g & ((1 << shift) - 1)) - bias`.
    /// Used by Theora: the encoded granule packs a keyframe index in
    /// the upper `64-shift` bits and a frame offset from that keyframe
    /// in the lower `shift` bits. The sum of the two is the absolute
    /// frame number — offset by `bias = 1` on version 3.2.1+ streams,
    /// whose upper half counts frames from 1 rather than indexing from
    /// 0 (spec §A.2.3; the ID-header-derived key sets the bias, the
    /// legacy fisbone-derived key keeps 0). With `shift == 0` the
    /// offset half is empty and the key collapses to the raw granule,
    /// which is also a valid frame number — so the same codec path can
    /// also drive seeks on pre-Skeleton (shift-unset) fisbones, though
    /// that's vanishingly rare in practice (Theora streams in the wild
    /// almost always declare a non-zero shift).
    TheoraFrame { shift: u32, bias: i64 },
}

impl SeekKey {
    fn identity(target: i64) -> Self {
        Self {
            target_key: target,
            flavor: SeekKeyFlavor::Identity { granule_offset: 0 },
        }
    }

    /// Identity axis offset by a per-stream granule bias — used for Opus,
    /// whose pages carry `PCM position + pre-skip` (RFC 7845 §4.3). The
    /// target stays in PCM-position space; the page side has the bias
    /// subtracted by `key_of`.
    fn identity_offset(target: i64, granule_offset: i64) -> Self {
        Self {
            target_key: target,
            flavor: SeekKeyFlavor::Identity { granule_offset },
        }
    }

    fn theora_frame(target_frame: i64, shift: u32) -> Self {
        Self {
            target_key: target_frame,
            flavor: SeekKeyFlavor::TheoraFrame { shift, bias: 0 },
        }
    }

    /// Theora axis derived from the identification header: the
    /// comparison key is the 0-based absolute frame index, so version
    /// 3.2.1+ streams (frame-*count* upper half) carry `bias = 1`.
    fn theora_frame_biased(target_frame: i64, gran: TheoraGranule) -> Self {
        Self {
            target_key: target_frame,
            flavor: SeekKeyFlavor::TheoraFrame {
                shift: gran.shift,
                bias: i64::from(gran.count_from_one),
            },
        }
    }

    /// Map an on-wire page granule into the comparison key.
    fn key_of(&self, granule: i64) -> i64 {
        match self.flavor {
            // The `-1` "no packet finishes on this page" sentinel (RFC 3533
            // §6) passes through so the comparator keeps treating it as
            // "smaller than every real page" — matching `theora_frame_no`'s
            // sentinel handling. For a real granule, subtract the per-stream
            // bias (0 for Vorbis / FLAC / Speex; the pre-skip for Opus) so
            // the axis is the PCM sample position, clamped at 0 so a page
            // whose granule is below the bias (a pre-skip-region page) does
            // not wrap negative and mis-sort.
            SeekKeyFlavor::Identity { granule_offset } => {
                if granule < 0 {
                    granule
                } else {
                    (granule - granule_offset).max(0)
                }
            }
            SeekKeyFlavor::TheoraFrame { shift, bias } => {
                let no = theora_frame_no(granule, shift);
                if no < 0 { no } else { no - bias }
            }
        }
    }
}

/// Decode the Theora granule packing `granule = (frame_idx_of_last_keyframe
/// << shift) | (frame_offset_from_last_keyframe)` into the absolute frame
/// index. Per `docs/container/ogg/ogg-skeleton-4.0.md` (granuleshift is
/// "the number of lower bits from the granulepos field that are used to
/// provide position information for sub-seekable units (like the
/// keyframe shift in theora)"), the sum of the two halves is the
/// absolute frame number.
///
/// Negative granules (`-1` "no packet finishes on this page" per RFC 3533
/// §6) are returned as-is so that the bisection comparator treats them
/// as "smaller than every real page" — matching the existing
/// "skip pages with granule -1" convention used elsewhere in this
/// module.
///
/// A `shift >= 63` is clamped to a frame number of `0`; the spec
/// doesn't write down a maximum value and a shift past `63` would mean
/// every bit is "offset" with no room for a keyframe index, which is
/// nonsensical. Round 227 prefers a degenerate but well-defined output
/// over a panic so a misbuilt or attacker-edited fisbone cannot crash
/// the seek path.
fn theora_frame_no(granule: i64, shift: u32) -> i64 {
    if granule < 0 {
        return granule;
    }
    if shift == 0 {
        return granule;
    }
    if shift >= 63 {
        return 0;
    }
    let g = granule as u64;
    let kf = (g >> shift) as i64;
    let off = (g & ((1u64 << shift) - 1)) as i64;
    kf.saturating_add(off)
}

/// Whether the last frame finishing on a page with raw on-wire `granule` is a
/// keyframe, for a track whose Skeleton fisbone declares `granuleshift`.
///
/// `docs/container/ogg/ogg-skeleton-4.0.md` defines the granuleshift as the
/// "number of lower bits from the granulepos field that are used to provide
/// position information for sub-seekable units (like the keyframe shift in
/// theora)": the high `64 - shift` bits hold the index of the last keyframe and
/// the low `shift` bits hold the offset of the current frame *since* that
/// keyframe. The frame is therefore a keyframe exactly when that offset is
/// zero — the frame coincides with the keyframe it counts from.
///
/// For a `shift == 0` track (every audio mapping — Vorbis / Opus / FLAC /
/// Speex — packs no keyframe index, and every packet is an independent
/// random-access point) this returns `true`. The `-1` "no packet finishes on
/// this page" sentinel and a degenerate `shift >= 63` also return `true`
/// (conservatively random-access, matching the seek axis's pass-through of
/// those values) so callers never under-report a random-access point.
fn granule_is_keyframe(granule: i64, shift: u32) -> bool {
    if granule < 0 || shift == 0 || shift >= 63 {
        return true;
    }
    (granule as u64) & ((1u64 << shift) - 1) == 0
}

/// Outcome of the Skeleton 4.0 keyframe-index fast-path lookup.
///
/// Carries the byte offset chosen by the multi-stream minimisation
/// (per `docs/container/ogg/ogg-skeleton-4.0.md` §"Keyframe indexes
/// for faster seeking"), the serial of the stream whose keypoint won
/// that minimisation (used by the per-keypoint validity check, which
/// expects the page at the offset to belong to that serial — not
/// necessarily the originally-requested stream), and the granule the
/// public `seek_to` contract should return, which is always expressed
/// in the requested stream's own time-base units.
struct SkeletonIndexSeek {
    byte_offset: u64,
    winning_serial: u32,
    returned_granule: i64,
}

struct LogicalStream {
    /// Index into the public `streams` vec.
    public_index: usize,
    /// Buffered partial-packet bytes from a previous page that ended without
    /// a terminator (lacing 255). Concatenated with the next page's leading
    /// segments to form a complete packet.
    pending: Vec<u8>,
    /// Number of header packets still to be absorbed (not delivered).
    headers_remaining: usize,
    /// Header packets accumulated so far — used to populate codec-specific
    /// extradata on the stream's `CodecParameters` once they're all in.
    header_packets: Vec<Vec<u8>>,
    /// Last granule of a page with complete data packets. On the first
    /// audio page Opus end trimming starts at zero (RFC 7845 §4.4).
    granule_seen: i64,
    /// Chained-link index this stream belongs to. RFC 3533 §4: chained Ogg
    /// is the concatenation of independent logical bitstreams; the first
    /// link is index 0, each subsequent BOS-after-non-BOS group increments
    /// the counter. Streams sharing a link play concurrently (multiplex);
    /// streams in different links play sequentially.
    link_index: u32,
    /// `page_sequence_number` of the last page consumed for this stream, or
    /// `None` before the first page. RFC 3533 §6 field 6: this counter
    /// "is increasing on each logical bitstream separately" and exists "so
    /// the decoder can identify page loss." A consumed page whose `seq_no`
    /// is not exactly `last_seq + 1` signals one or more dropped pages — a
    /// "hole" — which the demuxer must not paper over by silently splicing
    /// the broken packet halves together.
    last_seq: Option<u32>,
    /// True when the packet currently buffered in `pending` was left
    /// unterminated by a page that ended with a 255-lacing segment AND that
    /// page was not itself a continuation orphaned by a hole. Cleared once
    /// the packet completes or a hole invalidates the partial bytes.
    pending_valid: bool,
    /// True once `process_page` has handled this serial's BOS page (the
    /// initial header-capture drain). `read_bos_section` registers a stream
    /// and queues its BOS page, which `process_page` then re-processes during
    /// header collection — that first re-processing is normal and sets this
    /// flag. A BOS page for a serial whose stream already has this flag set
    /// is a genuine RFC 3533 §4 unique-serial violation (a second grouped or
    /// chained BOS reusing the serial), not the expected initial drain.
    bos_processed: bool,
    /// True while leading continuation data is being thrown away
    /// *deliberately* — after a seek (the head of the packet lies
    /// before the landing point) or after a packet outgrew
    /// [`OggDemuxer::max_packet_bytes`]. Cleared when that packet's
    /// terminator passes or a fresh packet starts. While set, a
    /// `continued` page with nothing buffered is expected, not damage.
    discarding: bool,
    /// Set when a pre-seek walk for this stream's outstanding header
    /// packets ran out of budget or input; the walk is not repeated.
    headers_abandoned: bool,
    /// True while every page of this stream since its BOS has been read
    /// in order (no seek in between), which is what makes
    /// `first_data_page_off` trustworthy when it is recorded.
    contiguous: bool,
    /// Byte offset of the first page on which one of this stream's
    /// content (non-header) packets was completed. Seeks never land
    /// before it, so header pages are never replayed as content.
    first_data_page_off: Option<u64>,
    /// For Theora streams with a parsed ID header: the absolute frame
    /// index the *next* data packet will carry, propagated forward from
    /// the most recent granule-bearing page (each Theora data packet is
    /// exactly one frame, so indices advance by one per packet). `None`
    /// before the first anchor on a stream whose pages never carry a
    /// granule (non-conformant; spec §A.2.2 requires one on every page
    /// where a packet finishes).
    theora_next_frame: Option<i64>,
}

/// Concrete Ogg demuxer state. Most callers should use the boxed
/// [`Demuxer`] returned by [`open`] / [`open_indexed`]; this type is
/// public so consumers who want the inherent
/// [`build_seek_index`](OggDemuxer::build_seek_index) /
/// [`seek_index_len`](OggDemuxer::seek_index_len) API can hold it
/// directly.
pub struct OggDemuxer {
    input: RefCell<PageSource>,
    /// Byte offset of the page most recently returned by `read_page`.
    last_page_off: u64,
    streams: Vec<StreamInfo>,
    state_by_serial: HashMap<u32, LogicalStream>,
    /// Pages we've already read but not yet drained for packets.
    page_queue: std::collections::VecDeque<(u64, Page)>,
    /// Packets ready to emit, in insertion order across all streams.
    out_queue: std::collections::VecDeque<Packet>,
    /// True once we've read past the BOS section and into the data pages.
    eof_reached: bool,
    metadata: Vec<(String, String)>,
    /// Total duration in microseconds, `0` while unknown. Filled lazily
    /// by [`OggDemuxer::probe_duration`] or by the seek-index scan.
    duration_micros: Cell<i64>,
    /// Set once the end-of-input duration probe has run (or has been
    /// made redundant by the seek-index scan).
    duration_probed: Cell<bool>,
    /// Per-serial sorted page-level seek index. Each value is a list of
    /// `(granule, page_offset)` ordered by `granule`. Pages with granule
    /// `-1` (no packet terminates on the page) are NOT indexed because
    /// they carry no usable seek timestamp. Built lazily as pages flow
    /// through the demuxer, and may be densely pre-populated by
    /// [`OggDemuxer::build_seek_index`].
    seek_index: HashMap<u32, Vec<(i64, u64)>>,
    /// True once `build_seek_index` has run successfully, so we don't
    /// repeat the full-file scan on later calls.
    seek_index_built: bool,
    /// True while the `build_seek_index` scan is recording pages.
    index_scan_active: bool,
    /// Next chained-link index to assign on the next BOS-after-non-BOS.
    /// Initialised to 0; the very first BOS section all shares link 0,
    /// and the counter increments on each subsequent BOS that follows
    /// at least one non-BOS page (the RFC 3533 §4 "link boundary").
    next_link_index: u32,
    /// True once we've seen any non-BOS page in the current link. Resets
    /// to false when a new link begins (so its multiplexed BOS pages all
    /// share the same link index).
    seen_nonbos_in_current_link: bool,
    /// Number of page-loss "holes" detected during demux. RFC 3533 §6
    /// field 6: a logical stream's `page_sequence_number` increases by one
    /// per page; a jump signals dropped pages. Each gap (regardless of how
    /// many pages went missing) counts as one hole. Surfaced via
    /// [`OggDemuxer::hole_count`] for diagnostics and tests.
    holes: u64,
    /// Number of `continued`-flag (RFC 3533 §6 field 3, header_type bit
    /// 0x01) framing inconsistencies detected during demux. The bit is a
    /// normative declaration about packet reassembly: "set: page contains
    /// data of a packet continued from the previous page; unset: page
    /// contains a fresh packet." A page whose bit disagrees with the
    /// demuxer's own reassembly state is a framing error independent of any
    /// `page_sequence_number` gap:
    ///   * bit SET but no valid partial packet is buffered — the leading
    ///     segment is an orphaned continuation tail whose head never arrived
    ///     (or arrived but already terminated); it is dropped, not spliced.
    ///   * bit UNSET but a partial packet IS buffered — the previous page
    ///     promised a continuation (it ended on a 255-lacing segment) yet
    ///     this page abandons it by declaring a fresh packet; the orphaned
    ///     partial head is dropped.
    ///
    /// Discontinuities that the hole counter already accounted for in the
    /// same page are NOT double-counted here. Surfaced via
    /// [`OggDemuxer::framing_error_count`].
    framing_errors: u64,
    /// Number of times the demuxer had to *recapture* page sync after a
    /// parsing error. RFC 3533 §3 lists "recapture after a parsing error"
    /// as a design requirement, and §6 field 1 (capture_pattern) says the
    /// `OggS` magic "helps a decoder to find the page boundaries and regain
    /// synchronisation after parsing a corrupted stream. Once the capture
    /// pattern is found, the decoder verifies page sync and integrity by
    /// computing and comparing the checksum." When a read finds bytes that
    /// are not a valid page (garbage spliced between pages, or a page whose
    /// CRC fails), the demuxer scans forward byte-by-byte for the next
    /// `OggS` whose header + body parse with a matching checksum, then
    /// resumes there. Each such recovery — however many bytes were skipped —
    /// counts as one resync. Surfaced via [`OggDemuxer::resync_count`].
    resyncs: u64,
    /// Parsed Skeleton metadata (fishead + fisbones + 4.0 indexes). Set
    /// when the demuxer sees a `fishead\0` BOS page as the very first
    /// BOS of the file. `None` for streams without Skeleton.
    ///
    /// The Skeleton logical bitstream is NOT exposed via the public
    /// `streams()` list — it has no content packets and exists purely
    /// to describe the *other* logical bitstreams. Callers retrieve
    /// its parsed state via [`OggDemuxer::skeleton`].
    skeleton: Option<Skeleton>,
    /// `bitstream_serial_number` of the Skeleton logical bitstream, if
    /// any. Used internally to route Skeleton stream packets away from
    /// the public stream-packet path.
    skeleton_serial: Option<u32>,
    /// Buffered partial-packet bytes for the Skeleton logical bitstream.
    /// Skeleton packets typically fit in a single page, but the framing
    /// itself does not preclude them spanning page boundaries.
    skeleton_pending: Vec<u8>,
    /// `last_seq` tracker for the Skeleton stream (matches the
    /// `LogicalStream::last_seq` semantics of content streams).
    skeleton_last_seq: Option<u32>,
    /// Set once the demuxer consumes the Skeleton EOS page — the empty
    /// packet that closes the control section before any content pages
    /// appear (`ogg-skeleton-{3,4}.0.md`). The initial open() flow waits
    /// for this so callers can read [`OggDemuxer::skeleton`] immediately
    /// after `open` and see every fisbone / index packet.
    skeleton_eos_seen: bool,
    /// Number of times [`seek_to`](oxideav_core::Demuxer::seek_to)
    /// satisfied a request directly from a Skeleton 4.0 `index\0` packet
    /// (`docs/container/ogg/ogg-skeleton-4.0.md`) without paying for
    /// either page-bisection or the [`build_seek_index`] full-file scan.
    /// Stays at 0 when no Skeleton index is present for the requested
    /// stream's serial. Surfaced via
    /// [`OggDemuxer::skeleton_index_seek_count`].
    skeleton_index_seeks: u64,
    /// Number of times the Skeleton 4.0 fast-path keypoint was rejected
    /// because the per-spec validity checks failed
    /// (`docs/container/ogg/ogg-skeleton-4.0.md` §"Keyframe indexes for
    /// faster seeking" — three conditions: segment length mismatch,
    /// keypoint offset not on a page boundary, keypoint offset's page
    /// belongs to a different serial). Each rejection forces the seek
    /// to fall back to the page-level index_floor / bisection path,
    /// which is correct but pays the slower I/O cost. A non-zero count
    /// surfaces "this file's Skeleton index is stale or corrupted"
    /// without losing the seek result. Surfaced via
    /// [`OggDemuxer::skeleton_index_invalid_count`].
    skeleton_index_rejects: u64,
    /// Cached result of validating the Skeleton 4.0 BOS `Segment length
    /// in bytes` field against the actual file length. Computed lazily
    /// on the first [`Demuxer::seek_to`] call after `open`, then reused
    /// across subsequent calls.
    ///
    /// * `None` — not yet computed, or no Skeleton / no 4.0 segment-length
    ///   field present (3.0 streams; 4.0 streams that left segment_length
    ///   at 0 to opt out of this check).
    /// * `Some(true)` — segment-length matches the file, index believed
    ///   trustworthy at the file level.
    /// * `Some(false)` — segment-length mismatches the file, the spec
    ///   says the index is invalid; fast path is skipped.
    skeleton_segment_length_ok: Option<bool>,
    /// Number of [`OggDemuxer::seek_to_with_preroll`] calls that actually
    /// backed the resume offset up to honour a non-zero per-track preroll
    /// (`docs/container/ogg/ogg-skeleton-4.0.md` §"How to describe the
    /// logical bitstreams within an Ogg container?": "the preroll: the
    /// number of past content packets to take into account when decoding
    /// the current Ogg page, which is necessary for seeking"). Stays at 0
    /// when no Skeleton fisbone records a preroll for the requested
    /// stream, when the recorded preroll is 0, or when the landed page is
    /// already the stream's first content page (no earlier page to back
    /// up to). Surfaced via [`OggDemuxer::preroll_seek_count`].
    preroll_seeks: u64,
    /// Number of `bitstream_serial_number` collisions the demuxer has
    /// observed — a violation of the RFC 3533 §4 normative rule that
    /// "Each grouped logical bitstream MUST have a unique serial number
    /// within the scope of the physical bitstream" (and the identical
    /// rule for chained bitstreams). A collision is a BOS page whose
    /// serial is already live in `state_by_serial`: either two grouped
    /// streams in the same link sharing a serial, or a chained link
    /// reusing a serial a prior link already used. The demuxer recovers
    /// by treating the second BOS as a logical restart of that serial
    /// (its stale reassembly buffer is dropped and `last_seq` reset so
    /// the new bitstream's packets are not spliced onto the old one's
    /// pending bytes), and the link index is updated to the new BOS's
    /// link so subsequent diagnostics attribute the serial to the link
    /// it now belongs to. Surfaced via
    /// [`OggDemuxer::duplicate_serial_count`].
    duplicate_serials: u64,
    /// Largest packet the demuxer will reassemble, in bytes (see
    /// [`OggDemuxer::set_max_packet_bytes`]).
    max_packet_bytes: usize,
    /// Packets dropped for exceeding `max_packet_bytes`.
    oversized_packets: u64,
    /// Last granule position of each logical stream found in the final
    /// stretch of the input, filled by the end-of-input probe.
    tail_granules: RefCell<HashMap<u32, i64>>,
    /// Per-event damage ledger: the first [`MAX_DAMAGE_EVENTS`] damage
    /// events observed on the linear demux path (open + `next_packet`),
    /// each with its kind and whatever position information the
    /// observing code path had. The `build_seek_index` full-file scan
    /// does NOT append here (it re-walks pages the linear path may also
    /// visit and would double-report). Surfaced via
    /// [`OggDemuxer::damage_events`].
    damage_events: Vec<DamageEvent>,
    /// Total damage events observed, including those past the
    /// [`MAX_DAMAGE_EVENTS`] retention cap. Surfaced via
    /// [`OggDemuxer::damage_event_total`].
    damage_events_total: u64,
    /// Per-serial Opus **pre-skip** (`docs/audio/opus/rfc7845-ogg-opus.txt`
    /// §5.1 field 4: "the number of samples (at 48 kHz) to discard from the
    /// decoder output when starting playback, and also the number to
    /// subtract from a page's granule position to calculate its PCM sample
    /// position"). Read from the `OpusHead` ID header at BOS time, in the
    /// 48 kHz granule units Opus always uses. RFC 7845 §4.3 makes the
    /// granule→time mapping `PCM sample position = granule position −
    /// pre-skip`; without subtracting it the demuxer over-reports an Opus
    /// stream's duration by `pre-skip / 48000` seconds (a non-Opus stream
    /// never has an entry here, so its granule passes through unchanged).
    opus_pre_skip: HashMap<u32, u16>,
    /// Per-serial Theora granule-position codec, parsed from the
    /// identification header's `KFGSHIFT` + `VREV` fields at BOS time
    /// (`docs/video/theora/Theora.pdf` §6.2 / §A.2.3). Present only
    /// when the ID header parsed cleanly; a stream with an
    /// unparseable ID header keeps the historical raw-granule
    /// behaviour (Skeleton fisbone data may still cover it). Drives
    /// per-packet frame-index pts, keyframe flags, duration, and
    /// Skeleton-free seeking for Theora streams.
    theora_granule: HashMap<u32, TheoraGranule>,
    /// Shared codec resolver held for the demuxer's whole lifetime, set
    /// by [`open_shared`] / [`open_concrete_shared`]. When present,
    /// every logical-stream identification (including chained links
    /// discovered mid-file and the synthetic BOS registrations of
    /// [`OggDemuxer::build_seek_index`]) consults it via
    /// [`CodecResolver::resolve_payload_magic`] before the built-in
    /// [`codec_id::detect`] table. `None` when the demuxer was opened
    /// through the borrowed-resolver entry points ([`open`] /
    /// [`open_concrete`] / [`open_indexed`]) — those use the borrow for
    /// open-time identification only (the registry factory signature
    /// does not let the demuxer outlive the loan), so post-open
    /// registrations fall back to the built-in table.
    resolver: Option<Arc<dyn CodecResolver + Send + Sync>>,
}

impl OggDemuxer {
    fn new(input: Box<dyn ReadSeek>) -> Self {
        Self {
            input: RefCell::new(PageSource::new(input)),
            last_page_off: 0,
            streams: Vec::new(),
            state_by_serial: HashMap::new(),
            page_queue: std::collections::VecDeque::new(),
            out_queue: std::collections::VecDeque::new(),
            eof_reached: false,
            metadata: Vec::new(),
            duration_micros: Cell::new(0),
            duration_probed: Cell::new(false),
            seek_index: HashMap::new(),
            seek_index_built: false,
            index_scan_active: false,
            next_link_index: 0,
            seen_nonbos_in_current_link: false,
            holes: 0,
            framing_errors: 0,
            resyncs: 0,
            skeleton: None,
            skeleton_serial: None,
            skeleton_pending: Vec::new(),
            skeleton_last_seq: None,
            skeleton_eos_seen: false,
            skeleton_index_seeks: 0,
            skeleton_index_rejects: 0,
            skeleton_segment_length_ok: None,
            preroll_seeks: 0,
            duplicate_serials: 0,
            max_packet_bytes: DEFAULT_MAX_PACKET_BYTES,
            oversized_packets: 0,
            tail_granules: RefCell::new(HashMap::new()),
            damage_events: Vec::new(),
            damage_events_total: 0,
            opus_pre_skip: HashMap::new(),
            theora_granule: HashMap::new(),
            resolver: None,
        }
    }

    /// Shared `open` body: read the BOS section and the header pages,
    /// then derive the container-level metadata. `codecs` is the
    /// open-time borrowed resolver ([`open`] / [`open_concrete`]);
    /// the shared-resolver entry points pass `None` and rely on the
    /// [`OggDemuxer::resolver`] field instead (see
    /// [`OggDemuxer::identify_codec`] for the resolution order).
    fn init(&mut self, codecs: Option<&dyn CodecResolver>) -> Result<()> {
        self.read_bos_section(codecs)?;
        self.read_until_headers_collected(codecs)?;
        self.populate_extradata();
        self.populate_metadata();
        self.anchor_start_times_from_skeleton();
        Ok(())
    }

    /// Identify the codec of a logical bitstream from its BOS packet's
    /// leading bytes.
    ///
    /// Resolution order (the codec registry is the single source of
    /// truth for codec identification whenever one is supplied; the
    /// crate-local table is a fallback, not a peer):
    ///
    /// 1. the resolver borrowed for the duration of `open()`, via
    ///    [`CodecResolver::resolve_payload_magic`] — codecs declare
    ///    their BOS-packet magic prefixes at registration
    ///    ([`CodecInfo::payload_magic`](oxideav_core::CodecInfo::payload_magic))
    ///    and the longest matching prefix wins;
    /// 2. the demuxer-held shared resolver, when the demuxer was opened
    ///    through [`open_shared`] / [`open_concrete_shared`];
    /// 3. the built-in [`codec_id::detect`] table — local knowledge of
    ///    the Ogg family mappings (Vorbis / Opus / Theora / Speex /
    ///    FLAC), kept for streams whose codec crate isn't registered or
    ///    whose registration predates payload-magic declarations.
    ///
    /// Note the codec-mapping intelligence keyed off the *canonical* id
    /// strings (header-packet budgets, granule time bases, Opus
    /// pre-skip, Theora granule packing) applies equally to
    /// registry-resolved ids: a registry that resolves `\x01vorbis` to
    /// `vorbis` gets identical downstream treatment to the built-in
    /// table. A registry claim that maps a magic to a *non*-canonical
    /// id opts that stream out of the mapping specifics (header packets
    /// are then delivered as data, the time base stays at the 1 µs
    /// placeholder) — the registry's answer is honoured either way.
    fn identify_codec(&self, open_resolver: Option<&dyn CodecResolver>, first: &[u8]) -> CodecId {
        if let Some(r) = open_resolver
            && let Some(id) = r.resolve_payload_magic(first)
        {
            return id;
        }
        if let Some(r) = self.resolver.as_deref()
            && let Some(id) = r.resolve_payload_magic(first)
        {
            return id;
        }
        codec_id::detect(first)
    }

    /// Parsed Ogg Skeleton metadata bitstream, if the file's first BOS
    /// page was a `fishead\0` ident packet (Skeleton 3.0 / 4.0).
    ///
    /// Skeleton is the metadata logical bitstream that describes the
    /// other logical bitstreams in the same physical stream — per-track
    /// MIME type, role, name, granule rate, preroll, and (4.0 only) a
    /// keyframe index. The Skeleton stream itself has no content
    /// packets, so it is not exposed in [`Demuxer::streams`]; callers
    /// read its parsed state through this accessor instead.
    ///
    /// Returns `None` for files without Skeleton; the demuxer otherwise
    /// behaves identically (Skeleton is purely additive).
    pub fn skeleton(&self) -> Option<&Skeleton> {
        self.skeleton.as_ref()
    }

    /// Record a page's `(granule, byte_offset)` into the per-serial seek
    /// index, keeping each serial's list sorted by granule. Pages whose
    /// granule is `-1` (RFC 3533 §6: "no packets finish on this page")
    /// carry no seek-target information and are skipped. Duplicate
    /// inserts (same offset already present at the same granule) are
    /// suppressed so re-scans are idempotent.
    fn index_record(&mut self, serial: u32, granule: i64, offset: u64) {
        if granule < 0 {
            return;
        }
        let dense = self.seek_index_built || self.index_scan_active;
        let entries = self.seek_index.entry(serial).or_default();
        match entries.binary_search_by(|(g, o)| g.cmp(&granule).then_with(|| o.cmp(&offset))) {
            Ok(_) => {} // already present
            Err(pos) => entries.insert(pos, (granule, offset)),
        }
        // Pages noted in passing only seed later seeks, so the list may
        // be thinned: on an endless stream it must not grow with the
        // stream. Dropping every other entry (the first one stays — it
        // is the stream's earliest known page) keeps old regions
        // sparsely covered and recent ones densely. The explicit
        // `build_seek_index` scan is exempt: its index is exhaustive by
        // contract.
        if !dense && entries.len() >= PASSING_INDEX_ENTRIES {
            let mut keep = false;
            entries.retain(|_| {
                keep = !keep;
                keep
            });
        }
    }

    /// Walk every page header in the file once, recording
    /// `(serial, granule, page_offset)` into the seek index. Only the
    /// 27-byte page header + N-byte segment table are read; payload is
    /// skipped over with a single relative seek per page, so cost is
    /// O(pages) seeks, not O(bytes).
    ///
    /// After this returns, [`seek_to`](oxideav_core::Demuxer::seek_to)
    /// becomes O(log n) lookup + one
    /// seek for any covered timestamp on any logical stream. Pages
    /// whose granule is `-1` (no packet boundary, RFC 3533 §6) are
    /// skipped because they carry no seek-target information.
    ///
    /// On error the index is left partially populated — subsequent
    /// `seek_to` calls remain correct (they fall back to bisection for
    /// uncovered targets); only the speedup is incomplete.
    ///
    /// Chained links met for the first time by this scan are
    /// pre-registered; their codec identification goes through the
    /// demuxer-held shared resolver when one exists ([`open_shared`] /
    /// [`open_concrete_shared`]), else the built-in [`codec_id`]
    /// table. [`open_indexed`] additionally threads its borrowed
    /// resolver into the scan it runs at open time.
    pub fn build_seek_index(&mut self) -> Result<()> {
        self.build_seek_index_with(None)
    }

    /// [`Self::build_seek_index`] with an open-time borrowed resolver
    /// for the chained-link BOS registrations the scan performs — see
    /// [`Self::identify_codec`] for the resolution order. Private:
    /// only [`open_indexed`] can supply a borrow that is still alive.
    fn build_seek_index_with(&mut self, codecs: Option<&dyn CodecResolver>) -> Result<()> {
        self.index_scan_active = true;
        let outcome = self.scan_whole_file(codecs);
        self.index_scan_active = false;
        outcome
    }

    fn scan_whole_file(&mut self, codecs: Option<&dyn CodecResolver>) -> Result<()> {
        let saved_pos = self.input.get_mut().stream_position()?;
        let end = self.input.get_mut().total_len()?;
        if end == 0 {
            self.input.get_mut().seek(SeekFrom::Start(saved_pos))?;
            self.seek_index_built = true;
            return Ok(());
        }

        // Scan from byte 0 — every Ogg page starts with `OggS`.
        let mut cursor: u64 = 0;
        // Serials whose BOS page we've already seen *within this scan*. The
        // scan re-walks the whole file (including the initial BOS pages that
        // `open` already registered), so `state_by_serial.contains_key` cannot
        // distinguish a genuine RFC 3533 §4 serial collision from re-meeting a
        // page we registered at open time. A serial appearing as a BOS twice
        // *in this single scan* is the real violation; this set scopes the
        // collision check to the scan so the re-walk does not over-count.
        let mut bos_serials_this_scan: std::collections::HashSet<u32> =
            std::collections::HashSet::new();
        // This scan visits every page in the file exactly once, so it is the
        // authoritative source for the file-wide duplicate-serial tally. Reset
        // the counter to the scan's own findings rather than adding to whatever
        // `next_packet` (which may have partially drained the file) accumulated,
        // so a caller that runs `build_seek_index` gets the true file-wide count
        // and `open_indexed` (build immediately after open) does not double-count
        // duplicates the subsequent `next_packet` walk re-observes.
        self.duplicate_serials = 0;
        // Walk page to page inside the source's read window: only the
        // header and segment table of each page are examined.
        while cursor < end {
            let input = self.input.get_mut();
            input.seek(SeekFrom::Start(cursor))?;
            if input.peek(27 + 255)?.len() < 27 {
                break;
            }
            let window = input.buffered();
            if window[0..4] != page::CAPTURE_PATTERN {
                // Not a page: move to the next capture pattern (keeping a
                // 3-byte tail so one straddling the window is not missed).
                let skip = find_capture(window).unwrap_or(window.len() - 3);
                cursor += skip.max(1) as u64;
                continue;
            }
            {
                let page_off = cursor;
                let n_segs = window[26] as usize;
                if window.len() < 27 + n_segs {
                    // Truncated tail — we're done.
                    break;
                }
                let hdr: [u8; 27] = window[..27].try_into().expect("27 bytes");
                let lacing = window[27..27 + n_segs].to_vec();
                let flags_byte = hdr[5];
                let granule = i64::from_le_bytes(hdr[6..14].try_into().expect("8 bytes"));
                let serial = u32::from_le_bytes(hdr[14..18].try_into().expect("4 bytes"));
                let data_len: u64 = lacing.iter().map(|&v| v as u64).sum();
                self.index_record(serial, granule, page_off);

                // Chained-link discovery (RFC 3533 §4): a BOS page for an
                // unfamiliar serial encountered during the scan is the
                // start of a new logical bitstream. If we've already seen
                // any non-BOS page since the most recent link change, the
                // new BOS opens a new chained link; otherwise it joins
                // the current link's multiplex. Pre-registering the
                // stream here means a post-scan duration calculation can
                // attribute that link's last granule to a known time
                // base, even before any packet flows through the demuxer.
                let is_bos = flags_byte & page::flags::FIRST_PAGE != 0;
                if is_bos {
                    // A BOS serial seen for the SECOND time in this scan is an
                    // RFC 3533 §4 unique-serial violation. (`state_by_serial`
                    // alone can't tell this apart from re-meeting an
                    // open()-registered initial BOS, since the scan re-walks
                    // the whole file — hence the scan-scoped set.) Count it,
                    // open a new link if it followed a data page, and do NOT
                    // re-register a duplicate stream slot.
                    let is_skeleton = Some(serial) == self.skeleton_serial;
                    if !is_skeleton && !bos_serials_this_scan.insert(serial) {
                        if self.seen_nonbos_in_current_link {
                            self.next_link_index = self.next_link_index.saturating_add(1);
                            self.seen_nonbos_in_current_link = false;
                        }
                        self.duplicate_serials += 1;
                    } else if !self.state_by_serial.contains_key(&serial) {
                        // Read the page payload so we can parse the first
                        // packet for codec_id + sample_rate. Identification
                        // packets must fit in a single page per the various
                        // codec mapping RFCs, so we only need this page's
                        // data, not any continuation.
                        let page_len = 27 + n_segs + data_len as usize;
                        let whole = self.input.get_mut().peek(page_len)?;
                        if whole.len() < page_len {
                            // Truncated tail — we're done.
                            break;
                        }
                        let data = whole[27 + n_segs..].to_vec();
                        let synth = Page {
                            flags: flags_byte,
                            granule_position: granule,
                            serial,
                            seq_no: u32::from_le_bytes([hdr[18], hdr[19], hdr[20], hdr[21]]),
                            lacing: lacing.clone(),
                            data,
                        };
                        if self.seen_nonbos_in_current_link {
                            self.next_link_index = self.next_link_index.saturating_add(1);
                            self.seen_nonbos_in_current_link = false;
                        }
                        // Best-effort: ignore registration failure (a malformed
                        // BOS shouldn't abort the seek-index build).
                        // Identification order: the `open_indexed` borrowed
                        // resolver (when this scan runs at open time), the
                        // shared resolver (if any), then the built-in table.
                        let _ = self.register_stream(&synth, codecs);
                    }
                } else {
                    self.seen_nonbos_in_current_link = true;
                }

                // On to the next page.
                cursor = page_off + 27 + n_segs as u64 + data_len;
            }
        }

        self.input.get_mut().seek(SeekFrom::Start(saved_pos))?;
        self.seek_index_built = true;
        // Now that every link's BOS has been registered and every page's
        // granule is indexed, recompute total duration as the sum of
        // per-link max granule (chained playback is sequential) rather
        // than the max-over-streams (which only works for a single
        // multiplexed link).
        self.populate_duration_from_index();
        Ok(())
    }

    /// Recompute `duration_micros` from the (fully populated) seek index.
    /// For chained Ogg files (multiple links), playback is sequential —
    /// total duration is the SUM of each link's duration, where each
    /// link's duration is the max-over-its-streams of last-granule
    /// translated through that stream's time_base. For non-chained
    /// (single-link) files, the result reduces to max-over-streams,
    /// matching `populate_duration`'s near-tail scan.
    fn populate_duration_from_index(&mut self) {
        // Group serials by link_index.
        let mut by_link: HashMap<u32, Vec<u32>> = HashMap::new();
        for (serial, state) in &self.state_by_serial {
            by_link.entry(state.link_index).or_default().push(*serial);
        }
        let mut total_micros: i64 = 0;
        for serials in by_link.values() {
            let mut link_micros: i64 = 0;
            for serial in serials {
                let Some(entries) = self.seek_index.get(serial) else {
                    continue;
                };
                let last_granule = entries.last().map(|(g, _)| *g).unwrap_or(0);
                if !self.state_by_serial.contains_key(serial) {
                    continue;
                };
                let us = self.granule_to_micros_for_serial(*serial, last_granule);
                if us > link_micros {
                    link_micros = us;
                }
            }
            total_micros = total_micros.saturating_add(link_micros);
        }
        if total_micros > 0 {
            self.duration_micros.set(total_micros);
            self.duration_probed.set(true);
        }
    }

    /// Total number of indexed pages across all logical streams. Useful
    /// for tests and external profiling. Excludes pages whose granule
    /// position is `-1`.
    pub fn seek_index_len(&self) -> usize {
        self.seek_index.values().map(|v| v.len()).sum()
    }

    /// Number of page-loss "holes" the demuxer has detected so far across
    /// all logical streams (RFC 3533 §6 field 6: a stream's
    /// `page_sequence_number` increments by one per page, so a jump in the
    /// counter signals dropped pages). Each gap counts once regardless of
    /// how many consecutive pages went missing. The count only reflects
    /// pages actually consumed via `next_packet` (or absorbed during the
    /// header phase) — `build_seek_index`'s header-only scan does not run
    /// packet reassembly and therefore does not contribute.
    ///
    /// Zero for a clean file. A non-zero value tells a caller the byte
    /// stream was truncated or corrupted between pages; any packet that
    /// spanned a hole was dropped rather than spliced from mismatched
    /// halves, so the surviving packets stay individually well-formed.
    pub fn hole_count(&self) -> u64 {
        self.holes
    }

    /// Number of `continued`-flag framing inconsistencies the demuxer has
    /// detected so far (RFC 3533 §6 field 3, header_type bit 0x01). The bit
    /// declares whether a page's first segment continues a packet from the
    /// previous page ("set") or begins a fresh packet ("unset"). A page
    /// whose bit contradicts the demuxer's reassembly state — a continuation
    /// claimed with no partial packet to resume, or a fresh-packet page that
    /// silently abandons a partial the previous page promised to continue —
    /// is a framing error. The offending fragment is dropped rather than
    /// spliced, so every delivered packet stays individually well-formed.
    ///
    /// This is independent of [`hole_count`](Self::hole_count): a
    /// `page_sequence_number` gap that already cleared the pending buffer in
    /// the same page is attributed to the hole, not double-counted here. A
    /// non-zero value with a zero hole count signals corruption *within* an
    /// otherwise sequence-consistent page run (e.g. a damaged final segment
    /// that flipped a lacing terminator).
    ///
    /// Zero for a clean file. Like `hole_count`, the tally reflects only
    /// pages consumed via `next_packet` (or absorbed during the header
    /// phase); the header-only `build_seek_index` scan does not contribute.
    pub fn framing_error_count(&self) -> u64 {
        self.framing_errors
    }

    /// Number of times the demuxer had to *recapture* page sync after a
    /// parsing error. RFC 3533 §3 lists recapture as a core design
    /// requirement and §6 field 1 describes how the `OggS` magic enables it:
    /// "It helps a decoder to find the page boundaries and regain
    /// synchronisation after parsing a corrupted stream. Once the capture
    /// pattern is found, the decoder verifies page sync and integrity by
    /// computing and comparing the checksum."
    ///
    /// Each recovery — whether triggered by garbage spliced between pages
    /// (capture pattern missing at the expected offset) or by a checksum
    /// failure (the apparent page header was valid `OggS` but the body did
    /// not verify) — counts as one resync regardless of how many bytes had
    /// to be skipped. This is distinct from [`hole_count`](Self::hole_count):
    /// a sequence-number gap is a logical page-loss event, whereas a resync
    /// is the demuxer's response to *byte-level* corruption it had to walk
    /// past. The two can fire on the same file (the byte corruption
    /// destroyed N pages, so the next valid page also reports a hole), in
    /// which case both counters tick. The tally reflects pages consumed via
    /// `next_packet` (or absorbed during the header phase); the
    /// header-only `build_seek_index` scan does not contribute.
    pub fn resync_count(&self) -> u64 {
        self.resyncs
    }

    /// Number of `bitstream_serial_number` collisions detected — BOS pages
    /// whose serial was already live in the file when they arrived. RFC 3533
    /// §4 makes serial uniqueness a normative MUST: "Each grouped logical
    /// bitstream MUST have a unique serial number within the scope of the
    /// physical bitstream" and, identically, "Each chained logical bitstream
    /// MUST have a unique serial number within the scope of the physical
    /// bitstream." A conforming encoder never reuses a serial, so this is
    /// zero for every well-formed file.
    ///
    /// Two malformed shapes tick the counter:
    ///
    /// * a second grouped BOS in the same link declaring a serial an earlier
    ///   grouped BOS already claimed (a grouping violation), and
    /// * a chained link whose BOS reuses a serial a prior link already used
    ///   (a chaining violation).
    ///
    /// Rather than abort or silently splice the new bitstream's packets onto
    /// the colliding stream's stale reassembly buffer, the demuxer treats the
    /// duplicate BOS as a logical restart of that serial: it drops any partial
    /// packet the previous occupant left buffered, resets the page-sequence
    /// tracker so the restart's pages do not register as page-loss holes, and
    /// re-files the serial under the new BOS's link index. Every packet the
    /// demuxer then delivers for that serial still belongs to a single
    /// bitstream — the most recent one to claim the serial — so downstream
    /// decoders never receive a frankenpacket assembled from two streams.
    ///
    /// The tally reflects BOS pages seen via `next_packet`, the initial
    /// `open` BOS walk, or the `build_seek_index` header scan. A non-zero
    /// value lets a caller surface "this file reuses logical-stream serials,
    /// which the Ogg spec forbids" without losing the demux.
    pub fn duplicate_serial_count(&self) -> u64 {
        self.duplicate_serials
    }

    /// Per-event damage ledger: the first [`MAX_DAMAGE_EVENTS`] damage
    /// events observed on the linear demux path, in observation order.
    ///
    /// Where the aggregate counters ([`hole_count`](Self::hole_count),
    /// [`framing_error_count`](Self::framing_error_count),
    /// [`resync_count`](Self::resync_count),
    /// [`duplicate_serial_count`](Self::duplicate_serial_count)) answer
    /// "how much damage", the ledger answers "what happened, where":
    /// each entry carries its [`DamageKind`] plus the byte offset,
    /// serial, and page sequence number the observing code path had
    /// available. Two event kinds have no aggregate counter at all and
    /// are only visible here: [`DamageKind::TruncatedTail`] (the input
    /// ended inside a page and the fragment was dropped) — and the
    /// resync ledger entry records the *landing* page for every
    /// [`DamageKind::Resync`], which the bare counter cannot express.
    ///
    /// Retention is capped at [`MAX_DAMAGE_EVENTS`] so hostile inputs
    /// cannot grow memory; [`damage_event_total`](Self::damage_event_total)
    /// keeps counting past the cap. The `build_seek_index` full-file
    /// scan does not append events (it re-walks pages the linear path
    /// also visits and would double-report); its findings surface
    /// through the aggregate counters it already owns.
    pub fn damage_events(&self) -> &[DamageEvent] {
        &self.damage_events
    }

    /// Total damage events observed on the linear demux path, including
    /// events past the [`MAX_DAMAGE_EVENTS`] retention cap. Equal to
    /// `damage_events().len() as u64` until the cap is hit.
    pub fn damage_event_total(&self) -> u64 {
        self.damage_events_total
    }

    /// Append one event to the damage ledger (bounded retention).
    /// Number of packets dropped because their reassembled size passed
    /// the cap set by [`OggDemuxer::set_max_packet_bytes`].
    pub fn oversized_packet_count(&self) -> u64 {
        self.oversized_packets
    }

    /// Largest packet, in bytes, the demuxer reassembles across pages
    /// (default [`DEFAULT_MAX_PACKET_BYTES`]).
    pub fn max_packet_bytes(&self) -> usize {
        self.max_packet_bytes
    }

    /// Set the largest packet the demuxer will reassemble. A packet
    /// that grows past the cap is dropped whole — its remaining
    /// continuation pages are skipped, one
    /// [`DamageKind::OversizedPacket`] event is recorded — and demuxing
    /// continues with the next packet. Values below one page body
    /// (65 025 bytes) are raised to it.
    pub fn set_max_packet_bytes(&mut self, bytes: usize) {
        self.max_packet_bytes = bytes.max(255 * 255);
    }

    fn push_damage(
        &mut self,
        kind: DamageKind,
        byte_offset: Option<u64>,
        serial: Option<u32>,
        page_seq: Option<u32>,
    ) {
        record_damage(
            &mut self.damage_events,
            &mut self.damage_events_total,
            kind,
            byte_offset,
            serial,
            page_seq,
        );
    }

    /// Number of distinct chained links the demuxer has observed so far
    /// (RFC 3533 §4). The initial BOS section is link 0, so a single-link
    /// (multiplexed or pure-mono) file always reports `1`. A back-to-back
    /// concatenation of two independent logical bitstreams reports `2`,
    /// and so on.
    ///
    /// The tally grows as the demuxer encounters BOS-after-non-BOS pages
    /// via `next_packet` or `build_seek_index`. Before any pages have been
    /// processed past `open` this only counts links registered during the
    /// initial BOS walk, which is always `1` for any file with at least
    /// one stream. Run `build_seek_index` (or drain the file with
    /// `next_packet`) for the file-wide total.
    ///
    /// Together with [`stream_link_index`](Self::stream_link_index) and
    /// [`stream_serial`](Self::stream_serial) this lets external tooling
    /// reconstruct the RFC 3533 §4 link partitioning of the file.
    pub fn link_count(&self) -> u32 {
        // `next_link_index` is the index that WOULD be assigned to the
        // next BOS-after-non-BOS — so the number of distinct links seen
        // so far is one greater than the highest assigned index, but
        // only if any stream has been registered. With zero registered
        // streams (the impossible-in-practice empty-file case), we report
        // 0. Otherwise the count is `next_link_index + 1`, since the
        // initial BOS section is link 0 and `next_link_index` is bumped
        // EACH time a new link starts AFTER the first one.
        if self.state_by_serial.is_empty() {
            0
        } else {
            self.next_link_index.saturating_add(1)
        }
    }

    /// Chained-link index assigned to the public stream at `stream_index`
    /// (RFC 3533 §4). Streams that share a link index play concurrently
    /// (the link multiplexes them); streams in different links play
    /// sequentially. The initial BOS section is link 0; each subsequent
    /// BOS-after-non-BOS increments the counter.
    ///
    /// Returns `None` for an out-of-range index. A non-chained
    /// (single-link) file reports `Some(0)` for every stream.
    pub fn stream_link_index(&self, stream_index: u32) -> Option<u32> {
        // O(n) over registered streams — n is the count of logical
        // bitstreams, which is small (typically 1..=4) even on multiplexed
        // files, so we don't bother building a reverse map.
        self.state_by_serial
            .values()
            .find(|s| self.streams[s.public_index].index == stream_index)
            .map(|s| s.link_index)
    }

    /// Ogg `bitstream_serial_number` (RFC 3533 §6 field 5) of the public
    /// stream at `stream_index`. The serial uniquely identifies a logical
    /// bitstream within the file — every page belonging to a given stream
    /// carries the same serial in its header.
    ///
    /// Returns `None` for an out-of-range index. Exposed so external
    /// tooling can correlate `oxideav-ogg`'s `StreamInfo::index` (which is
    /// a dense `0..N` enumeration assigned in BOS-discovery order) with
    /// the raw on-wire serials a page-level scanner would observe.
    pub fn stream_serial(&self, stream_index: u32) -> Option<u32> {
        self.state_by_serial
            .iter()
            .find(|(_, s)| self.streams[s.public_index].index == stream_index)
            .map(|(serial, _)| *serial)
    }

    /// Per-stream **granuleshift** — the number of low bits of a page's
    /// `granulepos` that carry the offset-since-keyframe for a sub-seekable
    /// (keyframe-bearing) mapping, as declared by the stream's Skeleton 4.0
    /// `fisbone\0` (`docs/container/ogg/ogg-skeleton-4.0.md`: "the number of
    /// lower bits from the granulepos field that are used to provide position
    /// information for sub-seekable units (like the keyframe shift in
    /// theora)").
    ///
    /// Returns `Some(0)` for an audio mapping (Vorbis / Opus / FLAC / Speex —
    /// every packet is a random-access point) and for any stream with neither
    /// a `fisbone\0` nor a parseable Theora identification header; a Theora
    /// stream reports its fisbone-declared shift when a fisbone is present,
    /// else its ID header's `KFGSHIFT`. `None` for an out-of-range
    /// `stream_index`.
    /// Exposed alongside [`opus_pre_skip`](Self::opus_pre_skip) so callers
    /// reasoning about per-packet [`oxideav_core::packet::PacketFlags::keyframe`]
    /// — which the demuxer derives from this shift — can unpack a page's raw
    /// granule into its `(keyframe_index, offset)` halves themselves.
    pub fn stream_granuleshift(&self, stream_index: u32) -> Option<u8> {
        let serial = self.stream_serial(stream_index)?;
        Some(
            self.skeleton
                .as_ref()
                .and_then(|sk| sk.bone_for_serial(serial))
                .map(|b| b.granuleshift)
                .or_else(|| {
                    // No fisbone: a Theora stream's own identification
                    // header declares the same shift as KFGSHIFT
                    // (`docs/video/theora/Theora.pdf` §6.2).
                    self.theora_granule.get(&serial).map(|g| g.shift as u8)
                })
                .unwrap_or(0),
        )
    }

    /// Number of tracks under the Skeleton "Track order" addressing
    /// scheme (`docs/container/ogg/ogg-skeleton-message-headers.wiki`
    /// §"Track order").
    ///
    /// The wiki defines a stable way to address tracks by an index:
    /// "the means to number through the tracks is by the order in which
    /// the bos pages of the tracks appear in the Ogg stream", with the
    /// worked example listing `track[0]: Skeleton BOS`, `track[1]:
    /// Theora BOS for main video`, `track[2]: Vorbis BOS for main
    /// audio`, and so on. The count therefore includes the Skeleton
    /// logical bitstream (when present) plus every content stream.
    ///
    /// Equals [`streams().len()`](oxideav_core::Demuxer::streams) for a
    /// Skeleton-free file, and one more than that when a `fishead\0`
    /// Skeleton BOS is present (the Skeleton occupies `track[0]` but is
    /// not a content stream, so it never appears in `streams()`).
    pub fn track_order_len(&self) -> u32 {
        let content = self.streams.len() as u32;
        if self.skeleton_serial.is_some() {
            content.saturating_add(1)
        } else {
            content
        }
    }

    /// Resolve a Skeleton "Track order" index to the logical bitstream's
    /// on-wire `bitstream_serial_number`
    /// (`docs/container/ogg/ogg-skeleton-message-headers.wiki`
    /// §"Track order").
    ///
    /// Per the wiki's worked example, `track[0]` is the Skeleton BOS
    /// (when the file carries one), then each content track follows in
    /// the order its BOS page appears. Because this crate assigns each
    /// content stream's dense [`StreamInfo::index`](oxideav_core::StreamInfo)
    /// in BOS-discovery order, a Skeleton-bearing file maps
    /// `track[0] -> Skeleton serial` and `track[n] -> content stream
    /// index n-1` for `n >= 1`; a Skeleton-free file maps
    /// `track[n] -> content stream index n` directly (the wiki only
    /// reserves `track[0]` for Skeleton when Skeleton is present).
    ///
    /// Returns `None` for an out-of-range index (`>= track_order_len`).
    ///
    /// The returned serial round-trips through
    /// [`Skeleton::bone_for_serial`](crate::skeleton::Skeleton::bone_for_serial)
    /// so a caller walking `0..track_order_len()` can recover each
    /// track's per-track fisbone metadata in the spec-defined order.
    pub fn track_order_serial(&self, track_index: u32) -> Option<u32> {
        if track_index >= self.track_order_len() {
            return None;
        }
        match self.skeleton_serial {
            Some(skel) => {
                if track_index == 0 {
                    Some(skel)
                } else {
                    self.stream_serial(track_index - 1)
                }
            }
            None => self.stream_serial(track_index),
        }
    }

    /// Reverse of [`track_order_serial`](Self::track_order_serial): map a
    /// logical bitstream's on-wire serial back to its Skeleton
    /// "Track order" index
    /// (`docs/container/ogg/ogg-skeleton-message-headers.wiki`
    /// §"Track order").
    ///
    /// Passing the Skeleton stream's own serial returns `Some(0)` when a
    /// `fishead\0` Skeleton BOS is present; passing a content stream's
    /// serial returns its `track[n]` index. Returns `None` for a serial
    /// the demuxer never observed as a BOS.
    pub fn track_order_index(&self, serial: u32) -> Option<u32> {
        if self.skeleton_serial == Some(serial) {
            return Some(0);
        }
        // Content stream: find its dense public index, then offset by one
        // when a Skeleton occupies track[0].
        let public_index = self
            .state_by_serial
            .iter()
            .find(|(s, _)| **s == serial)
            .map(|(_, st)| self.streams[st.public_index].index)?;
        if self.skeleton_serial.is_some() {
            Some(public_index + 1)
        } else {
            Some(public_index)
        }
    }

    /// Number of seek requests this demuxer satisfied directly from a
    /// Skeleton 4.0 `index\0` keyframe-index packet, bypassing both the
    /// per-page seek-index `index_floor` check and the bisection
    /// fallback. The Skeleton spec
    /// (`docs/container/ogg/ogg-skeleton-4.0.md`) carries an optional
    /// per-stream `index\0` packet whose keypoints are
    /// `(byte_offset, timestamp)` pairs in sorted order; when present,
    /// [`Demuxer::seek_to`] finds the
    /// floor keypoint for the target timestamp in O(log n) and jumps
    /// straight to its byte offset.
    ///
    /// Stays at 0 when no Skeleton index is available for the requested
    /// stream's serial (every other code path keeps working — only the
    /// fast-path counter holds). A non-zero value tells callers that a
    /// previous `seek_to` returned without paying for any page scanning.
    ///
    /// When the file carries indexes for multiple concurrent streams,
    /// the fast path applies the
    /// `docs/container/ogg/ogg-skeleton-4.0.md` §"Keyframe indexes for
    /// faster seeking" multi-stream rule: "first construct the set
    /// which contains every active streams' last keypoint which has
    /// time less than or equal to the seek target time. … select the
    /// key point with the smallest byte offset." Each such successful
    /// lookup is a single tick on this counter, regardless of how many
    /// streams' indexes participated in the minimisation.
    pub fn skeleton_index_seek_count(&self) -> u64 {
        self.skeleton_index_seeks
    }

    /// Number of times a [`Demuxer::seek_to`] call attempted the
    /// Skeleton 4.0 fast path but found the per-spec validity checks
    /// failed and fell back to the page-level
    /// [`index_floor`](OggDemuxer) / bisection path.
    ///
    /// Per `docs/container/ogg/ogg-skeleton-4.0.md` §"Keyframe indexes
    /// for faster seeking" the three rejection conditions are:
    ///
    /// 1. The `fishead` BOS packet's *Segment length in bytes* field
    ///    (bytes 64..72) disagrees with the actual file size, meaning
    ///    the indexed segment has been rewritten or chained against
    ///    since the index was built.
    /// 2. After seeking to a keypoint's stored offset, the bytes there
    ///    do not start with the `OggS` capture pattern — the keypoint
    ///    no longer lands on a page boundary.
    /// 3. After seeking to a keypoint's stored offset, the page there
    ///    is from a different `bitstream_serial_number` than the
    ///    keypoint's `index\0` packet declares — the stream layout has
    ///    shifted under the index.
    ///
    /// Each rejection counts once. The seek itself still completes via
    /// the slower bisection path, so the counter is purely diagnostic.
    /// A value of 0 across a long run means every Skeleton index seen
    /// has been internally consistent with its file.
    pub fn skeleton_index_invalid_count(&self) -> u64 {
        self.skeleton_index_rejects
    }

    /// Number of [`OggDemuxer::seek_to_with_preroll`] calls that actually
    /// backed the resume offset up by at least one page to satisfy a
    /// non-zero per-track preroll.
    ///
    /// `docs/container/ogg/ogg-skeleton-4.0.md` §"How to describe the
    /// logical bitstreams within an Ogg container?" defines the fisbone
    /// **preroll** field as "the number of past content packets to take
    /// into account when decoding the current Ogg page, which is necessary
    /// for seeking (vorbis has generally 2, speex 3)". The counter stays
    /// at 0 when no fisbone records a preroll for the requested stream,
    /// when the recorded preroll is 0, or when the landed page is already
    /// at or near the stream's first content page so there is no earlier
    /// page to back up to. Each call that does move the resume offset
    /// earlier counts once, regardless of how many pages it walked back.
    pub fn preroll_seek_count(&self) -> u64 {
        self.preroll_seeks
    }

    /// Opus **pre-skip** for the content stream at `stream_index`, in 48 kHz
    /// samples, or `None` for a non-Opus stream (or an unknown index).
    ///
    /// `docs/audio/opus/rfc7845-ogg-opus.txt` §5.1 field 4 defines pre-skip
    /// as "the number of samples (at 48 kHz) to discard from the decoder
    /// output when starting playback, and also the number to subtract from a
    /// page's granule position to calculate its PCM sample position". The
    /// demuxer reads it from the `OpusHead` ID header at open time and
    /// already folds it into its own duration estimate (RFC 7845 §4.3:
    /// `PCM sample position = granule position − pre-skip`); this accessor
    /// exposes the raw value so a downstream Opus decoder can discard the
    /// same leading samples it was told to, without re-parsing the header.
    pub fn opus_pre_skip(&self, stream_index: u32) -> Option<u16> {
        let serial = self.stream_serial(stream_index)?;
        self.opus_pre_skip.get(&serial).copied()
    }

    /// Current byte position of the underlying input.
    ///
    /// After a [`Demuxer::seek_to`] or
    /// [`OggDemuxer::seek_to_with_preroll`] call this is the page boundary
    /// the next [`Demuxer::next_packet`]
    /// read resumes from, so callers (and a preroll-aware caller comparing
    /// the two seek variants) can observe where the resume offset landed.
    pub fn input_position(&mut self) -> Result<u64> {
        Ok(self.input.get_mut().stream_position()?)
    }

    /// Seek as [`Demuxer::seek_to`] does,
    /// then move the resume byte offset earlier so that a decoder reading
    /// forward from it sees at least `preroll` content packets of the
    /// requested stream **before** the page `seek_to` would have landed on.
    ///
    /// `docs/container/ogg/ogg-skeleton-4.0.md` §"How to describe the
    /// logical bitstreams within an Ogg container?" specifies a per-track
    /// **preroll**: "the number of past content packets to take into
    /// account when decoding the current Ogg page, which is necessary for
    /// seeking (vorbis has generally 2, speex 3)". A decoder that resumes
    /// exactly on the landed page is missing that warm-up context; codecs
    /// with inter-packet state (window overlap, prediction) therefore
    /// produce incorrect output for the first packets after a bare
    /// `seek_to`. This method consumes the preroll the stream's Skeleton
    /// fisbone declares (looked up by the stream's on-wire serial via
    /// [`Skeleton::bone_for_serial`](crate::skeleton::Skeleton::bone_for_serial))
    /// and rewinds to an earlier page boundary so those packets are
    /// available.
    ///
    /// The returned granule is identical to what [`Demuxer::seek_to`]
    /// would return — the *decode target* is unchanged; the earlier
    /// pages are warm-up the caller is expected to decode and discard
    /// (the spec's "take into account when decoding" packets) until it
    /// reaches the target granule.
    ///
    /// Behaves exactly like `seek_to` (same input position, same return
    /// value) when:
    ///   * the file has no Skeleton, or no fisbone for this stream's
    ///     serial;
    ///   * the fisbone's `preroll` is 0 (the audio mappings without
    ///     inter-packet warm-up, and the common encoder default); or
    ///   * the landed page is already the stream's first content page (or
    ///     within fewer than `preroll` content packets of it), so there
    ///     is no earlier page to back up to.
    pub fn seek_to_with_preroll(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        // Resolve the serial first so we can read the preroll before the
        // seek perturbs any state.
        let wanted_serial = self.serial_for_stream(stream_index).ok_or_else(|| {
            Error::unsupported(format!("Ogg: no logical stream for index {stream_index}"))
        })?;
        let preroll = self.preroll_for_serial(wanted_serial);
        let num_headers = self.num_headers_for_serial(wanted_serial);

        // Run the standard seek. This sets the input position to the
        // landed page boundary, flushes per-stream state, and returns the
        // landed granule.
        let landed_granule = self.seek_to(stream_index, pts)?;
        if preroll == 0 {
            return Ok(landed_granule);
        }
        // After `seek_to`, the input cursor sits at the landed page
        // boundary; that offset is the target the decoder must reach.
        let landed_off = self.input.get_mut().stream_position()?;
        if landed_off == 0 {
            // Already at the very start of the file — no earlier page.
            return Ok(landed_granule);
        }

        // Collect every page of the requested stream that starts strictly
        // before the landed offset, in file order, alongside the number
        // of content packets each page terminates. The resume page is the
        // earliest page such that the content-packet count from it (up to,
        // but excluding, the landed page) is at least `preroll`.
        // `collect_stream_pages_until` walks the input forward and leaves
        // the cursor mid-file, so every no-back-up path below must restore
        // the cursor to `landed_off` (the page `seek_to` chose) before
        // returning — otherwise the next `next_packet` would resume from a
        // stale position.
        let pages = self.collect_stream_pages_until(wanted_serial, landed_off, num_headers)?;
        if pages.is_empty() {
            // No earlier content page of this stream — `seek_to`'s
            // landing stands.
            self.input.get_mut().seek(SeekFrom::Start(landed_off))?;
            return Ok(landed_granule);
        }
        let mut acc: u64 = 0;
        let mut resume_off = pages.last().map(|&(off, _)| off).unwrap_or(landed_off);
        for &(off, terminated) in pages.iter().rev() {
            resume_off = off;
            acc = acc.saturating_add(terminated as u64);
            if acc >= preroll as u64 {
                break;
            }
        }

        if resume_off >= landed_off {
            // Nothing earlier to move to (shouldn't happen given the
            // strict-`<` collection, but keep the contract defensive).
            self.input.get_mut().seek(SeekFrom::Start(landed_off))?;
            return Ok(landed_granule);
        }

        // Re-seek to the earlier resume page and re-flush demuxer state so
        // forward reads start cleanly from the preroll pages.
        self.input.get_mut().seek(SeekFrom::Start(resume_off))?;
        self.reset_after_seek();
        self.preroll_seeks = self.preroll_seeks.saturating_add(1);
        Ok(landed_granule)
    }

    /// Keyframe-aware seek for a sub-seekable (keyframe-bearing) mapping.
    ///
    /// A bare [`Demuxer::seek_to`] lands on the page whose *frame number*
    /// floors the target — but a Theora-style codec cannot begin decoding at
    /// an arbitrary inter-frame: it must resume from the last keyframe at or
    /// before the target. The granule packing encodes exactly that keyframe:
    /// `docs/container/ogg/ogg-skeleton-4.0.md` defines the granuleshift as
    /// the count of low bits holding "position information for sub-seekable
    /// units (like the keyframe shift in theora)", so a page's granule splits
    /// into a keyframe index `g >> shift` (high bits) and an
    /// offset-since-keyframe `g & ((1 << shift) - 1)` (low bits). This method
    /// runs the normal `seek_to`, reads the landed page's keyframe index, and
    /// — when the landing isn't already on that keyframe — re-seeks to the
    /// keyframe's own frame so forward decoding starts on an intra page.
    ///
    /// The returned granule is the **keyframe page's** on-wire granule (its
    /// offset half is zero), and the input is positioned at that page, so the
    /// caller decodes forward from the keyframe and discards frames until it
    /// reaches the originally-requested `pts`. (This differs from
    /// [`seek_to_with_preroll`](Self::seek_to_with_preroll), whose return
    /// value is unchanged from `seek_to` because audio preroll is a fixed
    /// *count* of warm-up packets rather than a keyframe boundary.)
    ///
    /// Behaves exactly like `seek_to` (same input position, same return
    /// value) when the stream has granuleshift 0 — every audio mapping, where
    /// each packet is already an independent random-access point — or when the
    /// landed page is itself a keyframe. Returns the same `Error::Unsupported`
    /// as `seek_to` for a Theora stream lacking both a parseable
    /// identification header and a usable Skeleton fisbone.
    pub fn seek_to_keyframe(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        let serial = self.serial_for_stream(stream_index).ok_or_else(|| {
            Error::unsupported(format!("Ogg: no logical stream for index {stream_index}"))
        })?;
        // Resolve the granuleshift + frame rate before the seek perturbs state.
        let bone = self
            .skeleton
            .as_ref()
            .and_then(|s| s.bone_for_serial(serial));
        let id_gran = self.theora_granule.get(&serial).copied();
        let shift = bone
            .map(|b| b.granuleshift as u32)
            .or(id_gran.map(|g| g.shift))
            .unwrap_or(0);
        let rate = bone.map(|b| (b.granule_rate.numerator, b.granule_rate.denominator));
        let stream_tb = self.streams[stream_index as usize].time_base;

        let landed = self.seek_to(stream_index, pts)?;

        // granuleshift 0 (audio, or no shift source): every page is already a
        // random-access point. A `-1` landed granule (should not occur for a
        // successful seek) likewise passes through.
        if shift == 0 || shift >= 63 || landed < 0 {
            return Ok(landed);
        }
        let mask = (1i64 << shift) - 1;
        if landed & mask == 0 {
            // The landed page is itself the keyframe — nothing to back up to.
            return Ok(landed);
        }
        // Translate the landed granule's keyframe half back into a pts in
        // the stream's time-base so we can re-seek to it.
        let keyframe_pts = if let Some((gr_num, gr_den)) = rate {
            // Fisbone-derived rate: `frame_tb` is the time-base in which
            // one tick is one frame (1 frame = gr_den / gr_num seconds);
            // rescaling the keyframe's frame number from it into the
            // stream's time-base yields the keyframe's pts.
            if gr_num <= 0 || gr_den <= 0 {
                return Ok(landed);
            }
            let keyframe_frame = landed >> shift;
            let frame_tb = TimeBase::new(gr_den, gr_num);
            frame_tb.rescale(keyframe_frame, stream_tb)
        } else if let Some(g) = id_gran {
            // ID-header-derived stream: the stream time-base is one tick
            // per frame, so the keyframe's 0-based frame index IS its pts.
            match g.keyframe_index(landed) {
                Some(k) => k,
                None => return Ok(landed),
            }
        } else {
            // No usable rate to translate with — fall back to the
            // frame-floor landing.
            return Ok(landed);
        };
        // Re-seek to the keyframe. The frame-floor bisection lands on the
        // page whose frame number is `<= keyframe_frame`; since the keyframe
        // is an exact frame on the wire, that is the keyframe page itself.
        self.seek_to(stream_index, keyframe_pts)
    }

    /// Look up the requested stream's on-wire serial number.
    fn serial_for_stream(&self, stream_index: u32) -> Option<u32> {
        for (serial, state) in &self.state_by_serial {
            if self.streams[state.public_index].index == stream_index {
                return Some(*serial);
            }
        }
        None
    }

    /// Per-track preroll for `serial`, read from its Skeleton fisbone.
    /// Returns 0 when there is no Skeleton, no fisbone for the serial, or
    /// the fisbone records preroll 0 — every "behave like `seek_to`" path.
    fn preroll_for_serial(&self, serial: u32) -> u32 {
        self.skeleton
            .as_ref()
            .and_then(|s| s.bone_for_serial(serial))
            .map(|b| b.preroll)
            .unwrap_or(0)
    }

    /// Per-track header-packet count for `serial`, read from its Skeleton
    /// fisbone (`Number of header packets`, bytes 16..20 of `fisbone\0`).
    /// Returns 0 when there is no Skeleton or no fisbone for the serial.
    /// Used to exclude the codec's identification / comment / setup
    /// header packets from the preroll content-packet count — the spec's
    /// preroll counts "past *content* packets", not headers.
    fn num_headers_for_serial(&self, serial: u32) -> u32 {
        self.skeleton
            .as_ref()
            .and_then(|s| s.bone_for_serial(serial))
            .map(|b| b.num_headers)
            .unwrap_or(0)
    }

    /// Convert a logical stream's raw on-wire `granulepos` into a duration
    /// in microseconds.
    ///
    /// For an audio mapping (Vorbis / Opus / FLAC / Speex) the granulepos
    /// *is* the granule value — a monotone sample count — and the stream's
    /// time-base is the granule rate (`1/sample_rate`), so the raw value
    /// converts directly through `time_base.seconds_of`.
    ///
    /// Theora is the exception. Its granulepos is **not** a plain frame
    /// count: it is `(keyframe_idx << shift) | frame_offset` per
    /// `docs/container/ogg/ogg-skeleton-4.0.md` §"What decoding-related
    /// information is needed?" (granuleshift = "the number of lower bits
    /// from the granulepos field that are used to provide position
    /// information for sub-seekable units (like the keyframe shift in
    /// theora)"), and the demuxer stamps Theora streams with the
    /// `1/1_000_000` placeholder time-base because Ogg framing alone never
    /// reveals the frame rate. Both facts make the raw `time_base.seconds_of`
    /// path wrong for Theora — it neither unpacks the keyframe shift nor
    /// divides by the real frame rate.
    ///
    /// The Skeleton `fisbone\0` carries both missing pieces: its
    /// `granuleshift` and `granule_rate`. When a fisbone is present for the
    /// serial, [`FisBone::granule_to_seconds`] performs the full two-step
    /// mapping the §"What decoding-related information is needed?" section
    /// defines — `extract_granules` (undo the shift) then `granules /
    /// granulerate` — so the duration is the page's real playback time
    /// regardless of codec. A `granuleshift == 0` fisbone (every audio
    /// mapping, plus a Theora encoder that left the shift unset) collapses
    /// the extraction to a pass-through, so the fisbone path also returns
    /// the right answer for audio when one happens to be present.
    ///
    /// Streams with no Skeleton, no fisbone for the serial, or a fisbone
    /// whose `granule_rate` is unusable (`None` from `granule_to_seconds`)
    /// fall back to the stream's own time-base — the prior behaviour,
    /// correct for the audio mappings whose time-base is already the
    /// granule rate.
    /// Anchor each stream's `start_time` onto the playback timeline the
    /// Skeleton fishead defines.
    ///
    /// `docs/container/ogg/ogg-skeleton-4.0.md` §"What decoding-related
    /// information is needed?" defines the fishead **basetime** as "a
    /// mapping for granule position 0 (for all logical bitstreams) to a
    /// playback time" — the motivating example being analog video that
    /// "actually starts at a time of 1 hour" and wants to "retain this
    /// mapping on digitizing their content". For a remuxed substream the
    /// per-track **basegranule** further shifts where that track's own data
    /// begins; [`Skeleton::stream_start_seconds`] combines both
    /// (`basetime + basegranule / granulerate`).
    ///
    /// Without this, every stream reports `start_time = 0` regardless of
    /// the fishead anchor, so a player has no way to place the content on
    /// the intended timeline. We translate the seconds value into the
    /// stream's own `time_base` ticks (the unit `start_time` is expressed
    /// in) and store it. Streams with no Skeleton, no fisbone, an unusable
    /// granule rate, or a zero/absent basetime+basegranule keep their
    /// `start_time = 0` default — the un-cut, un-anchored common case.
    ///
    /// Only `start_time` is touched; the duration accumulator stays
    /// basetime-free (see [`Self::granule_to_micros_for_serial`]) so
    /// `duration == end - start` holds.
    fn anchor_start_times_from_skeleton(&mut self) {
        let Some(sk) = self.skeleton.as_ref() else {
            return;
        };
        // Snapshot (public_index, serial) pairs first so we can borrow
        // `self.streams` mutably below without aliasing `self.skeleton`.
        let anchors: Vec<(usize, f64)> = self
            .state_by_serial
            .iter()
            .filter_map(|(serial, state)| {
                sk.stream_start_seconds(*serial)
                    .filter(|s| *s != 0.0)
                    .map(|secs| (state.public_index, secs))
            })
            .collect();
        for (public_index, secs) in anchors {
            let Some(stream) = self.streams.get_mut(public_index) else {
                continue;
            };
            // Convert the seconds anchor into the stream's own time_base
            // ticks (the unit `start_time` is expressed in). `seconds_of(1)`
            // is the duration of one tick; dividing recovers the tick count.
            let tick = stream.time_base.seconds_of(1);
            if tick > 0.0 {
                stream.start_time = Some((secs / tick).round() as i64);
            }
        }
    }

    fn granule_to_micros_for_serial(&self, serial: u32, granule: i64) -> i64 {
        let Some(state) = self.state_by_serial.get(&serial) else {
            return 0;
        };
        // Opus pre-skip: the on-wire granule counts 48 kHz samples *including*
        // the encoder-delay padding, so the playback-relevant sample count is
        // `granule − pre-skip` (RFC 7845 §4.3). Subtract it before any
        // time conversion. The `-1` "no packets finish on this page" sentinel
        // is left untouched (it is not a sample count); a granule below the
        // pre-skip clamps to 0 — for an EOS page RFC 7845 §4.5 makes that a
        // legal "stream shorter than pre-skip" edge we report as zero-length
        // rather than negative.
        let granule = match self.opus_pre_skip.get(&serial) {
            Some(&ps) if granule >= 0 => (granule - ps as i64).max(0),
            _ => granule,
        };
        // This is the **track-relative** granule→time used by the duration
        // accumulator: it measures elapsed playback from the track's granule
        // 0, NOT the file-absolute playback time. The fishead basetime — the
        // spec's "mapping for granule position 0 (for all logical
        // bitstreams) to a playback time" (`docs/container/ogg/
        // ogg-skeleton-4.0.md`) — is a *timeline anchor*, not part of a
        // duration: a stream that runs granule 0..N is N/rate seconds long
        // regardless of where granule 0 sits on the playback clock. The
        // basetime is therefore applied to each stream's `start_time`
        // (see `register_stream`), and the duration here stays basetime-free
        // so duration == end - start.
        if let Some(secs) = self
            .skeleton
            .as_ref()
            .and_then(|s| s.bone_for_serial(serial))
            .and_then(|b| b.granule_to_seconds(granule))
        {
            return (secs * 1_000_000.0) as i64;
        }
        // Theora with a parsed ID header: the raw granule is the packed
        // (keyframe, offset) pair, not a frame count — unpack it first
        // (spec §A.2.3). The granule marks the END of the last frame's
        // display interval, so the elapsed time is the frame *count*
        // over the FRN/FRD rate (the stream time base is FRD/FRN
        // seconds per frame).
        if let Some(g) = self.theora_granule.get(&serial) {
            if let Some(count) = g.frame_count(granule) {
                let stream = &self.streams[state.public_index];
                return (stream.time_base.seconds_of(count) * 1_000_000.0) as i64;
            }
            // A granule below the stream's counting origin (e.g. the
            // header pages' granule 0) marks no elapsed content.
            if granule >= 0 {
                return 0;
            }
        }
        let stream = &self.streams[state.public_index];
        (stream.time_base.seconds_of(granule) * 1_000_000.0) as i64
    }

    /// Walk pages of `serial` from the start of the file up to (but not
    /// including) `until_off`, returning each *content* page's `(offset,
    /// terminated_packet_count)` in file order.
    ///
    /// `terminated_packet_count` is the number of packets that *end* on
    /// the page (a trailing 255-lacing partial that continues into the
    /// next page is not counted as terminated here) — the unit the spec's
    /// preroll field is measured in ("past content packets"). The first
    /// `skip_headers` terminated packets of the stream are the codec's
    /// header packets (id / comment / setup); pages are not collected
    /// until that many packets have terminated, and a page straddling the
    /// header→content boundary contributes only its content packets.
    /// Pages whose serial differs, or whose offset is `>= until_off`, are
    /// skipped. The scan reads only page headers + segment tables, never
    /// page bodies.
    fn collect_stream_pages_until(
        &mut self,
        serial: u32,
        until_off: u64,
        skip_headers: u32,
    ) -> Result<Vec<(u64, u32)>> {
        let mut out: Vec<(u64, u32)> = Vec::new();
        // Number of this stream's terminated packets consumed so far, used
        // to step past the `skip_headers` header packets.
        let mut packets_seen: u32 = 0;
        let mut cursor: u64 = 0;
        while cursor < until_off {
            self.input.get_mut().seek(SeekFrom::Start(cursor))?;
            let mut hdr = [0u8; 27];
            let mut filled = 0usize;
            while filled < 27 {
                match self.input.get_mut().read(&mut hdr[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            if filled < 27 || hdr[0..4] != page::CAPTURE_PATTERN {
                break;
            }
            let page_serial = u32::from_le_bytes([hdr[14], hdr[15], hdr[16], hdr[17]]);
            let n_segs = hdr[26] as usize;
            let mut lacing = vec![0u8; n_segs];
            let mut lfilled = 0usize;
            while lfilled < n_segs {
                match self.input.get_mut().read(&mut lacing[lfilled..]) {
                    Ok(0) => break,
                    Ok(n) => lfilled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            if lfilled < n_segs {
                break;
            }
            let data_len: u64 = lacing.iter().map(|&v| v as u64).sum();
            // A packet terminates on this page for every lacing segment
            // < 255 (the same rule `Page::packet_segments` uses).
            let terminated = lacing.iter().filter(|&&v| v < 255).count() as u32;
            if page_serial == serial {
                // Skip the codec's header packets so only *content*
                // packets feed the preroll count.
                let before = packets_seen;
                packets_seen = packets_seen.saturating_add(terminated);
                if packets_seen > skip_headers {
                    // Number of content packets that ended on this page:
                    // everything past the header threshold.
                    let content_here = packets_seen - before.max(skip_headers);
                    out.push((cursor, content_here));
                }
            }
            let next_off = cursor + 27 + n_segs as u64 + data_len;
            if next_off <= cursor {
                break;
            }
            cursor = next_off;
        }
        Ok(out)
    }

    /// Lazily validate the Skeleton 4.0 BOS `Segment length in bytes`
    /// field against the actual file length, caching the result.
    ///
    /// Returns `true` if the index is allowed to fire at the file level:
    ///   * no Skeleton state is recorded, or
    ///   * the recorded `fishead` is a 3.0 header (no segment_length
    ///     field at all — fall back to per-seek keypoint validation), or
    ///   * a 4.0 header has `segment_length = 0` (encoder opted out of
    ///     this check), or
    ///   * the recorded segment_length equals the file size.
    ///
    /// Returns `false` only when a 4.0 fishead recorded a non-zero
    /// segment_length and that length doesn't match the file. Per the
    /// 4.0 spec ("if it doesn't match the length stored in the Skeleton
    /// header packet, you know that either the index is out of date,
    /// or the file has been chained since indexing") that is a hard
    /// disqualification of the entire Skeleton index — every index in
    /// every fisbone is treated as untrusted, and seeks fall through to
    /// bisection.
    fn skeleton_segment_length_check(&mut self, file_size: u64) -> bool {
        if let Some(cached) = self.skeleton_segment_length_ok {
            return cached;
        }
        let declared = match self.skeleton.as_ref().and_then(|s| s.head.as_ref()) {
            // No Skeleton, no head, or 3.0 head (no segment_length field):
            // there's nothing to disprove at the file level.
            None => {
                self.skeleton_segment_length_ok = Some(true);
                return true;
            }
            Some(h) => match h.segment_length {
                // 3.0 header (no field), or a 4.0 encoder that opted out
                // by writing 0 — nothing to check.
                None | Some(0) => {
                    self.skeleton_segment_length_ok = Some(true);
                    return true;
                }
                Some(d) => d,
            },
        };
        // A declared length longer than the whole file is impossible: the
        // indexed segment cannot extend past EOF. Hard-disqualify.
        if declared > file_size {
            self.skeleton_segment_length_ok = Some(false);
            return false;
        }
        // Exact match: the indexed segment is the whole (single-link) file.
        // This is the unchained common case.
        if declared == file_size {
            self.skeleton_segment_length_ok = Some(true);
            return true;
        }
        // `declared < file_size`. Per `docs/container/ogg/ogg-skeleton-4.0.md`
        // §"When using the index to seek …": the index is invalid if "The
        // segment doesn't end at the segment length offset stored in the
        // Skeleton BOS packet (note that a new \"link\" in a \"chain\" can
        // start at the end of the segment)". So a shorter-than-file declared
        // length is NOT automatically a mismatch — it is valid precisely
        // when the indexed segment ends at `declared` and a *new link* (a
        // fresh `OggS` BOS page) begins exactly there. We verify that an
        // Ogg page starts at byte `declared`; if so the chain boundary is
        // where the spec says it should be and the index stays trusted.
        // Anything else (no page boundary at `declared`) means the segment
        // has been modified since indexing — fall through to bisection.
        let ok = self.page_begins_at(declared);
        self.skeleton_segment_length_ok = Some(ok);
        ok
    }

    /// Return `true` if an Ogg page (the `OggS` capture pattern) begins at
    /// exactly `offset`. Only the 4-byte capture pattern is read; the page
    /// header, segment table and body are not consulted. Returns `false` on
    /// any I/O error or short read so a transient failure degrades to a
    /// bisection fall-back rather than surfacing as a seek error. Used by
    /// the Skeleton 4.0 segment-length chained-file check
    /// (`docs/container/ogg/ogg-skeleton-4.0.md`: "a new \"link\" in a
    /// \"chain\" can start at the end of the segment").
    fn page_begins_at(&mut self, offset: u64) -> bool {
        if self.input.get_mut().seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        let mut magic = [0u8; 4];
        let mut filled = 0usize;
        while filled < magic.len() {
            match self.input.get_mut().read(&mut magic[filled..]) {
                Ok(0) => return false,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        magic == page::CAPTURE_PATTERN
    }

    /// Verify that the bytes at `offset` start an Ogg page whose
    /// `bitstream_serial_number` equals `expected_serial`. Used to
    /// implement the Skeleton 4.0 per-seek validity check ("after a
    /// seek to a keypoint's offset, you don't land exactly on a page
    /// boundary" / "you don't land on a page which belongs to that
    /// keypoint's stream"; `docs/container/ogg/ogg-skeleton-4.0.md`).
    ///
    /// Only the 27-byte page header is read; the segment table and
    /// body are not consulted. Returns `false` on any I/O error so the
    /// caller falls back to bisection without surfacing transient
    /// failures as seek errors.
    fn verify_keypoint_landing(&mut self, offset: u64, expected_serial: u32) -> bool {
        if self.input.get_mut().seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        let mut hdr = [0u8; 27];
        let mut filled = 0usize;
        while filled < hdr.len() {
            match self.input.get_mut().read(&mut hdr[filled..]) {
                Ok(0) => return false,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        if hdr[0..4] != page::CAPTURE_PATTERN {
            return false;
        }
        let serial = u32::from_le_bytes([hdr[14], hdr[15], hdr[16], hdr[17]]);
        serial == expected_serial
    }

    /// Look up the rightmost keypoint with timestamp `<= target_index_ts`
    /// in a single [`SkelIndex`], returning `(byte_offset, kp_timestamp)`
    /// when one exists. Used as the inner step of both the single-stream
    /// floor lookup and the multi-stream minimum-offset minimisation
    /// (`docs/container/ogg/ogg-skeleton-4.0.md` §"Keyframe indexes for
    /// faster seeking" — "first construct the set which contains every
    /// active streams' last keypoint which has time less than or equal
    /// to the seek target time").
    fn keypoint_floor(index: &SkelIndex, target_index_ts: i64) -> Option<(u64, i64)> {
        if index.timestamp_denominator <= 0 || index.keypoints.is_empty() {
            return None;
        }
        let kps = &index.keypoints;
        let i = match kps.binary_search_by(|kp| kp.timestamp.cmp(&target_index_ts)) {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let kp = kps[i];
        Some((kp.offset, kp.timestamp))
    }

    /// Resolve `(byte_offset, returned_granule)` from the Skeleton 4.0
    /// keyframe-index packets when seeking on `serial`. `target_pts` is
    /// the seek target in the stream's own time-base units (same as the
    /// public [`Demuxer::seek_to`]
    /// contract). `time_base` is the requested stream's time base, used
    /// to convert `target_pts` into each index's `timestamp_denominator`
    /// units.
    ///
    /// Per `docs/container/ogg/ogg-skeleton-4.0.md` §"Keyframe indexes
    /// for faster seeking": "first construct the set which contains
    /// every active streams' last keypoint which has time less than or
    /// equal to the seek target time. This tells you a known point on
    /// every stream which lies before the seek target. Then from that
    /// set of key points, select the key point with the smallest byte
    /// offset." A seek that only consulted the requested stream's index
    /// would land past one or more other concurrent streams' required
    /// keyframes; selecting the minimum offset across every active
    /// stream's index guarantees decoding can resume cleanly for every
    /// multiplexed stream after the seek.
    ///
    /// Returns `None` if any of:
    ///   * no Skeleton state is recorded;
    ///   * no `index\0` packet was emitted for `serial` (this is the
    ///     anchor — without an index for the requested stream we have
    ///     no way to map back into its granule space);
    ///   * the requested serial's index is empty or has non-positive
    ///     timestamp_denominator;
    ///   * every keypoint in the requested serial's index sits past
    ///     `target_pts`.
    ///
    /// On `Some`, the returned `byte_offset` is the minimum across
    /// every active stream's index that resolved a floor keypoint at
    /// the seek target time; `winning_serial` identifies which stream
    /// owns that keypoint (used by the per-keypoint validity check at
    /// the call site to verify the byte at `byte_offset` is an `OggS`
    /// page belonging to that serial); `granule` is in the requested
    /// stream's time-base units (the result of seeking to the requested
    /// stream's own floor keypoint, even if a different stream's index
    /// won the minimisation).
    /// Build a [`SeekKey::TheoraFrame`] strategy for the Theora stream
    /// whose serial is `serial`, given the user's `pts` in the stream's
    /// `time_base` units. Returns `None` when the prerequisites for
    /// Theora granule translation are missing — no Skeleton was parsed,
    /// no `fisbone\0` was emitted for this serial, the fisbone's
    /// `granule_rate` numerator/denominator is non-positive, or the
    /// fisbone's `granuleshift` is zero (which collapses the Theora
    /// granule packing to a raw frame count; without a non-zero shift
    /// we have no way to tell whether the encoder was running with a
    /// shift of zero or simply forgot to set it, so the conservative
    /// choice is `None` and the caller returns `Unsupported`).
    ///
    /// On `Some`, the returned key's `target_key` is the absolute
    /// Theora frame number at or before `pts`: the user's `pts` is
    /// rescaled from `time_base` (microseconds, in practice) into
    /// frame-rate units `(gr_den, gr_num)` via [`TimeBase::rescale`].
    /// The bisection then compares each page's
    /// `(g >> shift) + (g & mask)` against this target frame number.
    fn theora_seek_key(&self, serial: u32, pts: i64, time_base: TimeBase) -> Option<SeekKey> {
        let bone = self.skeleton.as_ref()?.bone_for_serial(serial)?;
        let shift = bone.granuleshift as u32;
        if shift == 0 {
            return None;
        }
        let gr_num = bone.granule_rate.numerator;
        let gr_den = bone.granule_rate.denominator;
        if gr_num <= 0 || gr_den <= 0 {
            return None;
        }
        // Rescale `pts` (in `time_base` units) into "frames" by
        // converting to a time base of `1 frame = gr_den / gr_num
        // seconds`. `TimeBase::new(gr_den, gr_num)` rounds half-away-
        // from-zero, which can shift `target_frame` by one tick at the
        // boundary; that's within the seek_to contract ("greatest page
        // whose granule is at or below the target" lands on the nearest
        // page either way).
        let target_frame = time_base.rescale(pts, TimeBase::new(gr_den, gr_num));
        Some(SeekKey::theora_frame(target_frame, shift))
    }

    /// Build the Theora seek axis from the stream's own identification
    /// header (`docs/video/theora/Theora.pdf` §6.2 KFGSHIFT + FRN/FRD),
    /// needing no Skeleton at all — the common case for real
    /// Theora-in-Ogg files. `None` when the BOS ID header didn't parse
    /// (the fisbone-based [`Self::theora_seek_key`] then gets its
    /// chance).
    ///
    /// The stream's `time_base` is one tick per frame when the ID
    /// header parsed (see `register_stream`), so the user's `pts` is
    /// already the target 0-based frame index; the rescale below is an
    /// identity in that case and only defends against callers that
    /// rebuilt `StreamInfo` with a different base. A `KFGSHIFT` of 0 is
    /// accepted here — unlike a zero fisbone `granuleshift` (which is
    /// indistinguishable from "field never set"), the ID header is
    /// authoritative: zero genuinely means the whole granule is the
    /// frame half.
    fn theora_seek_key_from_id(
        &self,
        serial: u32,
        pts: i64,
        time_base: TimeBase,
    ) -> Option<SeekKey> {
        let gran = *self.theora_granule.get(&serial)?;
        let state = self.state_by_serial.get(&serial)?;
        let stream_tb = self.streams[state.public_index].time_base;
        let target_frame = time_base.rescale(pts, stream_tb);
        Some(SeekKey::theora_frame_biased(target_frame, gran))
    }

    fn skeleton_index_seek(
        &self,
        serial: u32,
        target_pts: i64,
        time_base: TimeBase,
    ) -> Option<SkeletonIndexSeek> {
        let sk = self.skeleton.as_ref()?;
        let primary = sk.index_for_serial(serial)?;

        // Convert target_pts into the requested stream's index unit so
        // we can look up its floor keypoint (which fixes the returned
        // granule).
        let primary_tb = TimeBase::new(1, primary.timestamp_denominator);
        let primary_target_ts = time_base.rescale(target_pts, primary_tb);
        let (primary_off, primary_kp_ts) = Self::keypoint_floor(primary, primary_target_ts)?;

        // Translate the keypoint's index-unit timestamp back into a
        // stream-granule value so the public seek_to contract
        // ("returns the actual granule landed on") still holds.
        let returned_granule = primary_tb.rescale(primary_kp_ts, time_base);

        // Multi-stream minimisation: every other index in the Skeleton
        // contributes a candidate offset. Iterate, rescale into that
        // stream's own timestamp_denominator, find its floor keypoint,
        // and track the minimum byte offset across all candidates.
        let mut min_off = primary_off;
        let mut winning_serial = serial;
        for other in &sk.indexes {
            if other.serial == serial {
                continue;
            }
            // Reject pathological denominators defensively — a 0 or
            // negative denominator is undefined for rescale and would
            // be rejected by the inner floor lookup too.
            if other.timestamp_denominator <= 0 {
                continue;
            }
            let other_tb = TimeBase::new(1, other.timestamp_denominator);
            let other_target_ts = time_base.rescale(target_pts, other_tb);
            if let Some((cand_off, _)) = Self::keypoint_floor(other, other_target_ts)
                && cand_off < min_off
            {
                min_off = cand_off;
                winning_serial = other.serial;
            }
            // A stream whose index has no keypoint at or before the
            // target time is silently skipped — the spec says "every
            // ACTIVE stream's last keypoint" and we can't prove the
            // stream is inactive at this offset without re-scanning,
            // so falling back to the primary anchor when no floor
            // exists is the safe choice.
        }

        Some(SkeletonIndexSeek {
            byte_offset: min_off,
            winning_serial,
            returned_granule,
        })
    }

    /// Handle a BOS page whose `bitstream_serial_number` is already live in
    /// `state_by_serial` — a violation of the RFC 3533 §4 unique-serial MUST.
    /// Returns `true` if this was a collision (so the caller skips the normal
    /// fresh-registration path), `false` if `serial` is genuinely new.
    ///
    /// On a collision the existing logical stream is *restarted in place*: its
    /// pending partial-packet buffer is dropped and its page-sequence tracker
    /// reset (so the duplicate BOS's pages are not mis-read as the old
    /// occupant's continuation or as a page-loss hole), and the stream is
    /// re-filed under `new_link_index` so link diagnostics follow the serial
    /// to the link that now owns it. The public `StreamInfo` entry and codec
    /// parameters are left untouched: the colliding bitstream is, by the spec
    /// violation, indistinguishable at the container layer from the original,
    /// so we keep the single stream slot and just refuse to splice the two
    /// bitstreams' bytes together. The Skeleton bitstream's serial never
    /// collides through this path (it is recorded separately), so a `fishead`
    /// re-declaration is not treated here.
    fn restart_serial_on_duplicate_bos(
        &mut self,
        bos_page: &Page,
        new_link_index: u32,
        codecs: Option<&dyn CodecResolver>,
    ) -> bool {
        let serial = bos_page.serial;
        if Some(serial) == self.skeleton_serial {
            return false;
        }
        if !self.state_by_serial.contains_key(&serial) {
            return false;
        }
        // Re-arm header capture so the restarted bitstream's identification /
        // comment / setup packets are re-read as headers (not emitted as
        // content frames), exactly as a fresh registration would. The codec
        // is taken from the duplicate BOS's own first packet — a chained link
        // may legally reuse a serial for a *different* codec, so we must not
        // assume the original stream's header count still applies.
        let header_count = bos_page
            .packet_segments()
            .first()
            .map(|seg| {
                let first = &bos_page.data[seg.data.clone()];
                codec_id::header_packet_count_from_first(&self.identify_codec(codecs, first), first)
            })
            .unwrap_or(0);
        // The `build_seek_index` header scan, when it has run, is the
        // authoritative file-wide source for the duplicate-serial tally
        // (it visits every page exactly once). Only the incremental
        // `next_packet` / `open`-walk path counts here, so the two walkers
        // never double-count the same collision. The state reset below
        // always runs — it is required for correct reassembly regardless of
        // which walker observed the duplicate.
        if !self.seek_index_built {
            self.duplicate_serials += 1;
            self.push_damage(
                DamageKind::DuplicateSerial,
                None,
                Some(serial),
                Some(bos_page.seq_no),
            );
        }
        let state = self
            .state_by_serial
            .get_mut(&serial)
            .expect("serial presence checked above");
        state.pending.clear();
        state.pending_valid = false;
        state.last_seq = None;
        state.link_index = new_link_index;
        state.headers_remaining = header_count;
        state.header_packets.clear();
        // The caller re-arms `bos_processed` after this returns; reset it here
        // so the restarted occupant's BOS is treated as freshly seen.
        state.bos_processed = false;
        true
    }

    /// Read pages until we leave the Beginning-Of-Stream section, registering
    /// every logical bitstream we discover. The pages we read are queued so
    /// `next_packet` can drain them in order.
    fn read_bos_section(&mut self, codecs: Option<&dyn CodecResolver>) -> Result<()> {
        loop {
            let page = match self.read_page()? {
                Some(p) => p,
                None => {
                    self.eof_reached = true;
                    break;
                }
            };
            let is_bos = page.is_first();
            if is_bos && !self.state_by_serial.contains_key(&page.serial) {
                // Register each NEW serial's stream. A BOS reusing a serial
                // already registered in this same initial bos section is an
                // RFC 3533 §4 grouping violation; we do NOT register a second
                // `StreamInfo` for it here. The page is still queued, and
                // `process_page` (the single drain authority) recognises the
                // duplicate when it sees this serial's BOS for the second
                // time and counts / restarts it there.
                self.register_stream(&page, codecs)?;
            }
            self.page_queue.push_back((self.last_page_off, page));
            if !is_bos {
                // The first non-BOS page marks the end of the BOS section.
                break;
            }
        }
        if self.streams.is_empty() {
            return Err(Error::invalid("Ogg file contains no logical streams"));
        }
        Ok(())
    }

    fn register_stream(
        &mut self,
        bos_page: &Page,
        codecs: Option<&dyn CodecResolver>,
    ) -> Result<()> {
        // The BOS page's first packet is the identification packet for the
        // codec. Identification packets must fit in a single BOS page (RFC
        // 5334 / codec mapping conventions).
        let segs = bos_page.packet_segments();
        if segs.is_empty() {
            return Err(Error::invalid("Ogg BOS page has no packets"));
        }
        let first = &bos_page.data[segs[0].data.clone()];
        // A non-fishead BOS reusing the Skeleton bitstream's own serial is an
        // RFC 3533 §4 unique-serial violation ("Each grouped logical bitstream
        // MUST have a unique serial number within the scope of the physical
        // bitstream"). It must NOT register a public content stream: every
        // subsequent page carrying this serial is routed to the Skeleton
        // metadata path (the serial identifies the Skeleton bitstream), so the
        // registered stream would be a phantom — a `streams()` entry that can
        // never receive a single packet — and the Skeleton "Track order"
        // serial↔index mapping would stop round-tripping (the serial resolves
        // to track 0, the Skeleton, while the phantom occupies a content
        // track). Refuse the registration; `process_page` (the single drain
        // authority) counts the violation on `duplicate_serial_count`.
        if Some(bos_page.serial) == self.skeleton_serial && !skeleton::is_fishead(first) {
            return Ok(());
        }
        // Skeleton BOS — `fishead\0` ident packet, Skeleton 3.0 / 4.0
        // (`docs/container/ogg/ogg-skeleton-{3,4}.0.md`). The Skeleton
        // logical bitstream has no content packets and is described as
        // ALWAYS the first BOS in the file; do not register it as a
        // public stream. Instead, parse the fishead and stash the serial
        // so subsequent fisbone / index packets can be routed away from
        // the regular packet-reassembly path.
        if skeleton::is_fishead(first) {
            // Re-encountering an already-recorded Skeleton BOS — for
            // example because `build_seek_index` re-walks every page
            // header in the file after `open` already drained the
            // header section — must not clobber the populated
            // `Skeleton` state with a fresh empty one (the previously
            // pushed `fisbone` / `index` packets would be lost,
            // turning the codec-aware seek path into a fall-through
            // `Unsupported` for any subsequent Theora seek). Idempotent
            // re-registration: the second time we see the Skeleton BOS
            // we already have `skeleton_serial == Some(this serial)`
            // and `skeleton.is_some()`, so just refresh
            // `skeleton_last_seq` and return.
            if self.skeleton_serial == Some(bos_page.serial) && self.skeleton.is_some() {
                self.skeleton_last_seq = Some(bos_page.seq_no);
                return Ok(());
            }
            // A SECOND `fishead\0` BOS on a *different* serial while a
            // Skeleton is already recorded is a spec violation — the 3.0 /
            // 4.0 encapsulation order makes the (single) Skeleton BOS "the
            // very first BOS page in the Ogg stream". Keep the first
            // Skeleton rather than letting a later fishead clobber its
            // accumulated fisbone / index state (matching how
            // `process_skeleton_page` ignores an in-stream second fishead
            // packet). The impostor stream's pages are simply skipped as
            // unknown-serial pages.
            if self.skeleton.is_some() {
                return Ok(());
            }
            let head = FisHead::parse(first)?;
            let mut sk = Skeleton::new();
            sk.serial = Some(bos_page.serial);
            sk.set_head(head);
            self.skeleton = Some(sk);
            self.skeleton_serial = Some(bos_page.serial);
            self.skeleton_last_seq = Some(bos_page.seq_no);
            return Ok(());
        }
        let codec_id = self.identify_codec(codecs, first);
        let public_index = self.streams.len();
        let mut params = guess_params(&codec_id, first)?;
        params.extradata = first.to_vec();

        // Opus carries its pre-skip in the OpusHead ID header (bytes 10..12,
        // LE u16, RFC 7845 §5.1 field 4). Record it per-serial so the
        // granule→time mapping can subtract it (RFC 7845 §4.3:
        // `PCM sample position = granule position − pre-skip`).
        if codec_id.as_str() == "opus"
            && let Some(ps) = opus_pre_skip(first)
        {
            self.opus_pre_skip.insert(bos_page.serial, ps);
        }

        // Theora carries the container mapping's granule-position codec
        // (KFGSHIFT split + VREV counting origin) in its ID header
        // (`docs/video/theora/Theora.pdf` §6.2 / §A.2.3). Record it
        // per-serial when the header parses; an unparseable header
        // degrades to the historical raw-granule handling so hostile or
        // truncated BOS packets cannot abort the whole demux.
        let theora_id = if codec_id.as_str() == "theora" {
            TheoraIdHeader::parse(first).ok()
        } else {
            None
        };
        if let Some(id) = theora_id.as_ref() {
            self.theora_granule.insert(bos_page.serial, id.granule());
        }

        let time_base = match codec_id.as_str() {
            // Vorbis / FLAC / Speex all carry a sample-count granule
            // (Vorbis I §4.3; FLAC RFC 9639 §10.1 "the number of the last
            // sample"; Speex manual §7.3 "the granulepos is the number of
            // the last sample encoded in that packet"), so the native
            // granule unit is `1/sample_rate` once the ID header reveals the
            // rate. Without a rate we cannot translate the granule to a time
            // and fall back to the 1 µs placeholder.
            "vorbis" | "flac" | "speex" => {
                if let Some(sr) = params.sample_rate {
                    TimeBase::new(1, sr as i64)
                } else {
                    TimeBase::new(1, 1_000_000)
                }
            }
            // Opus uses a 48 kHz timebase regardless of input sample rate.
            "opus" => TimeBase::new(1, 48_000),
            // Theora is fixed-frame-rate (spec §6.2 step 12: "Frames are
            // sampled at the constant rate of FRN/FRD frames per second.
            // The presentation time of the first frame is at zero
            // seconds."), so one tick = one frame and per-packet pts are
            // 0-based absolute frame indices. Falls back to the 1 µs
            // placeholder when the ID header didn't parse.
            "theora" => match theora_id.as_ref() {
                Some(id) => TimeBase::new(id.frd as i64, id.frn as i64),
                None => TimeBase::new(1, 1_000_000),
            },
            _ => TimeBase::new(1, 1_000_000),
        };

        self.streams.push(StreamInfo {
            index: public_index as u32,
            time_base,
            duration: None,
            start_time: Some(0),
            params,
        });
        self.state_by_serial.insert(
            bos_page.serial,
            LogicalStream {
                public_index,
                pending: Vec::new(),
                headers_remaining: codec_id::header_packet_count_from_first(&codec_id, first),
                header_packets: Vec::new(),
                granule_seen: 0,
                link_index: self.next_link_index,
                last_seq: None,
                pending_valid: false,
                bos_processed: false,
                discarding: false,
                headers_abandoned: false,
                contiguous: true,
                first_data_page_off: None,
                theora_next_frame: None,
            },
        );
        Ok(())
    }

    fn read_page(&mut self) -> Result<Option<Page>> {
        // The whole page is examined inside the source's read window
        // before a single byte is consumed, so every outcome below —
        // lost capture, failed checksum, input ending mid-page — is
        // resolved without seeking the underlying source. A live
        // (unseekable) input therefore demuxes exactly like a file.
        //
        // An input that ends *inside* a page — a partially transferred
        // file — is a truncated tail, not an error: every complete page
        // before the cut was already delivered, so the fragment is
        // dropped, the event is recorded on the damage ledger
        // ([`DamageKind::TruncatedTail`]), and demux ends as a normal
        // EOF.
        let input = self.input.get_mut();
        input.retry_end();
        let page_off = input.position();
        let head = input.peek(27)?;
        let got = head.len();
        if got == 0 {
            return Ok(None);
        }
        if got < 27 {
            // Fewer than a header's worth of bytes remain. When they
            // start like a page, the file was cut mid-header; otherwise
            // it is trailing junk (same silent outcome as a failed
            // resync scan over a longer junk tail).
            let looks_like_page = head[..got.min(4)] == page::CAPTURE_PATTERN[..got.min(4)];
            input.consume(got);
            if looks_like_page {
                self.push_damage(DamageKind::TruncatedTail, Some(page_off), None, None);
            }
            return Ok(None);
        }
        if head[0..4] != page::CAPTURE_PATTERN {
            // RFC 3533 §3 "recapture after a parsing error" / §6 field 1: the
            // bytes here are not an `OggS` capture pattern. Rather than abort
            // the whole stream, scan forward for the next valid page and
            // resume there. Nothing was consumed, so the scanner examines
            // every byte (the bad capture may overlap a genuine `OggS`).
            return self.resync_to_next_page();
        }
        let claimed_serial = u32::from_le_bytes(head[14..18].try_into().expect("4 bytes"));
        let claimed_seq = u32::from_le_bytes(head[18..22].try_into().expect("4 bytes"));
        let n_segs = head[26] as usize;
        let table = input.peek(27 + n_segs)?;
        let total = if table.len() == 27 + n_segs {
            27 + n_segs + table[27..].iter().map(|&v| v as usize).sum::<usize>()
        } else {
            usize::MAX
        };
        let bytes = if total == usize::MAX {
            &[][..]
        } else {
            input.peek(total)?
        };
        if bytes.len() != total {
            // Input ends inside the segment table or the page body:
            // truncated tail. Swallow the fragment so the next call
            // reports a clean end of input.
            loop {
                let rest = input.peek(crate::source::MAX_PEEK)?.len();
                if rest == 0 {
                    break;
                }
                input.consume(rest);
            }
            self.push_damage(
                DamageKind::TruncatedTail,
                Some(page_off),
                Some(claimed_serial),
                Some(claimed_seq),
            );
            return Ok(None);
        }

        match Page::parse(bytes) {
            Ok((page, consumed)) => {
                debug_assert_eq!(consumed, total);
                input.consume(total);
                self.last_page_off = page_off;
                // Opportunistically populate the seek index from any page we
                // read during normal demux flow, so a subsequent seek can
                // start its search from the already-scanned range.
                self.index_record(page.serial, page.granule_position, page_off);
                Ok(Some(page))
            }
            Err(Error::InvalidData(_)) | Err(Error::Unsupported(_)) => {
                // The `OggS` magic matched but the page is unusable:
                //
                //  * `InvalidData` — the checksum did not match; the page
                //    header or body is corrupt (RFC 3533 §6 field 1: "the
                //    decoder verifies page sync and integrity by computing
                //    and comparing the checksum"). A false-positive capture
                //    pattern inside an earlier page's payload reaches here
                //    too.
                //  * `Unsupported` — the `stream_structure_version` byte is
                //    not 0, the only version RFC 3533 §6 field 2 specifies.
                //    A single flipped version bit would otherwise abort the
                //    whole demux even though every other page is intact, so
                //    it is treated exactly like the corruption it almost
                //    certainly is.
                //
                // Recapture either way: step PAST this `OggS` (one byte
                // forward, so the scanner doesn't re-lock onto the same bad
                // capture) and search for the next page whose checksum
                // validates. The recovery lands on the resync counter and
                // the damage ledger.
                input.consume(1);
                self.resync_to_next_page()
            }
            // Any other error from a capture-pattern-bearing header is
            // genuine corruption we don't try to paper over here;
            // propagate it.
            Err(e) => Err(e),
        }
    }

    /// Scan forward from the current position for the next byte offset
    /// at which a complete, checksum-valid Ogg page begins, consume that
    /// page, and return it.
    ///
    /// This is the implementation of RFC 3533 §3 "recapture after a parsing
    /// error": when a read lands on bytes that are not a valid page (garbage
    /// inserted between pages, or a page whose CRC fails), the demuxer walks
    /// the input looking for the `OggS` capture pattern, then attempts a
    /// full [`Page::parse`] (including CRC verification) at that offset.
    /// The first candidate that parses cleanly is the resync target;
    /// candidates whose checksum fails (false-positive captures sitting
    /// inside packet payloads) are skipped and the search continues from
    /// the byte after them. Returns `Ok(None)` at EOF if no valid page
    /// remains.
    ///
    /// The scan works inside the source's read window: no seek reaches
    /// the underlying source and nothing is allocated per candidate. A
    /// candidate costs one checksum over the bytes its own header
    /// claims, so the work is linear in the garbage length with a
    /// constant bounded by one maximum page.
    ///
    /// Each successful recovery increments [`OggDemuxer::resync_count`].
    fn resync_to_next_page(&mut self) -> Result<Option<Page>> {
        use crate::source::MAX_PEEK;
        loop {
            let input = self.input.get_mut();
            let window = input.peek(MAX_PEEK)?;
            if window.len() < 4 {
                // Fewer than a capture pattern's worth of bytes remain.
                let rest = window.len();
                input.consume(rest);
                return Ok(None);
            }
            let Some(at) = find_capture(window) else {
                // No capture in this window. Keep a 3-byte tail so an
                // `OggS` straddling the refill boundary is not missed.
                let len = window.len();
                let at_end = len < MAX_PEEK;
                input.consume(if at_end { len } else { len - 3 });
                if at_end {
                    return Ok(None);
                }
                continue;
            };
            input.consume(at);
            let candidate_off = input.position();
            let window = input.peek(MAX_PEEK)?;
            match Page::parse(window) {
                Ok((page, consumed)) => {
                    input.consume(consumed);
                    self.last_page_off = candidate_off;
                    self.resyncs += 1;
                    self.push_damage(
                        DamageKind::Resync,
                        Some(candidate_off),
                        Some(page.serial),
                        Some(page.seq_no),
                    );
                    self.index_record(page.serial, page.granule_position, candidate_off);
                    return Ok(Some(page));
                }
                Err(_) => {
                    // False-positive capture (bad CRC, unknown version, or
                    // the input ends inside it): skip this `OggS` and keep
                    // scanning from the next byte.
                    input.consume(1);
                }
            }
        }
    }

    /// After the BOS section, keep reading pages and absorbing header packets
    /// until every logical stream has gathered all of its expected setup
    /// packets (3 for Vorbis, 2 for Opus, …). Audio/video packets read in the
    /// process are still queued; they'll be delivered by `next_packet` later.
    ///
    /// The wait is bounded by [`HEADER_SECTION_MAX_PAGES`]: a hostile file
    /// that dangles the completion condition forever — a `fishead\0` BOS
    /// whose Skeleton EOS page never arrives, or a stream whose declared
    /// header count is never satisfied — would otherwise make `open()`
    /// buffer every content packet of the entire file in `out_queue`
    /// (memory proportional to the file size before the caller has read a
    /// single packet). Past the budget the collection stops best-effort,
    /// exactly like the EOF path: whatever headers arrived are used, the
    /// input cursor stays where it is, and `next_packet` continues from
    /// there. Conforming files are unaffected — a real header section is
    /// tens of pages at most (the Skeleton EOS must precede any content
    /// data page per `ogg-skeleton-{3,4}.0.md`).
    fn read_until_headers_collected(&mut self, codecs: Option<&dyn CodecResolver>) -> Result<()> {
        let mut pages_consumed = 0usize;
        loop {
            let any_pending = self
                .state_by_serial
                .values()
                .any(|s| s.headers_remaining > 0);
            // If a Skeleton stream is present, keep reading until its
            // EOS page has been seen too: Skeleton's fisbones / 4.0
            // index packets are interleaved with content streams'
            // secondary headers, so a "content streams done" exit may
            // skip some of them. The Skeleton EOS page is guaranteed
            // (per `ogg-skeleton-{3,4}.0.md`) to come BEFORE any content
            // data page, so once it lands we know every fisbone /
            // index packet is in.
            let skeleton_pending = self.skeleton_serial.is_some() && !self.skeleton_eos_seen;
            if !any_pending && !skeleton_pending {
                return Ok(());
            }
            if pages_consumed >= HEADER_SECTION_MAX_PAGES {
                // Budget exhausted before the header section closed — a
                // malformed (or hostile) file. Stop best-effort, same as
                // the EOF path below.
                return Ok(());
            }
            // Drain queued pages from the BOS phase first; only then read more.
            let (page_off, page) = if let Some(p) = self.page_queue.pop_front() {
                p
            } else {
                match self.read_page()? {
                    Some(p) => (self.last_page_off, p),
                    None => return Ok(()), // EOF before all headers — best-effort.
                }
            };
            pages_consumed += 1;
            self.process_page(page, page_off, codecs)?;
        }
    }

    /// Build codec-specific extradata for each stream from its accumulated
    /// header packets and write it back to the stream's `CodecParameters`.
    fn populate_extradata(&mut self) {
        for state in self.state_by_serial.values() {
            let codec_id = self.streams[state.public_index].params.codec_id.clone();
            let extra = build_codec_private(&codec_id, &state.header_packets);
            if !extra.is_empty() {
                self.streams[state.public_index].params.extradata = extra;
            }
        }
    }

    /// Pull the Vorbis-comment block out of whichever stream carries it
    /// (Vorbis packet #2, Opus packet #2, Theora packet #2) and expose it
    /// as container metadata.
    fn populate_metadata(&mut self) {
        // Snapshot (codec_id, header_packets) per stream first so the shared
        // `parse_codec_comment` helper can borrow `self.metadata` mutably
        // without aliasing the `self.state_by_serial` / `self.streams` reads.
        let per_stream: Vec<(CodecId, Vec<Vec<u8>>)> = self
            .state_by_serial
            .values()
            .map(|state| {
                (
                    self.streams[state.public_index].params.codec_id.clone(),
                    state.header_packets.clone(),
                )
            })
            .collect();
        for (codec_id, packets) in per_stream {
            parse_codec_comment(&codec_id, &packets, &mut self.metadata);
        }
    }

    /// Read the end of the input and derive the total duration from the
    /// last granule position of each known logical stream.
    ///
    /// Runs at most once, and only when the caller asks for the
    /// duration ([`Demuxer::duration_micros`]) — `open` never touches
    /// the end of the input, so a live or otherwise unseekable source
    /// opens without a single seek. On a source that cannot seek the
    /// probe fails quietly and the duration stays unknown.
    ///
    /// Only complete pages whose checksum verifies are trusted, so
    /// trailing garbage or a capture pattern inside a packet body
    /// cannot forge a duration.
    fn probe_duration(&self) {
        if self.duration_probed.replace(true) {
            return;
        }
        let Ok(mut input) = self.input.try_borrow_mut() else {
            return;
        };
        let Ok((_, buf)) = input.read_tail(DURATION_PROBE_BYTES) else {
            return;
        };
        drop(input);
        let mut last_granule_by_serial: HashMap<u32, i64> = HashMap::new();
        let mut i = 0usize;
        while i + 27 <= buf.len() {
            let Some(at) = find_capture(&buf[i..]) else {
                break;
            };
            i += at;
            match Page::parse(&buf[i..]) {
                Ok((page, consumed)) => {
                    if page.granule_position >= 0 {
                        last_granule_by_serial.insert(page.serial, page.granule_position);
                    }
                    i += consumed;
                }
                Err(_) => i += 1,
            }
        }
        // Pick the longest duration across streams in their own time base.
        let mut best_micros = 0i64;
        *self.tail_granules.borrow_mut() = last_granule_by_serial.clone();
        for (serial, granule) in last_granule_by_serial {
            if !self.state_by_serial.contains_key(&serial) {
                continue;
            }
            let us = self.granule_to_micros_for_serial(serial, granule);
            if us > best_micros {
                best_micros = us;
            }
        }
        if self.duration_micros.get() == 0 {
            self.duration_micros.set(best_micros);
        }
    }

    /// Make sure the header packets of the stream about to be sought
    /// (and of every stream in the same chain link) are in hand.
    ///
    /// Two situations leave them outstanding:
    ///
    /// * the link's BOS pages were just read and its remaining header
    ///   pages are the next thing in the input — keep reading until
    ///   they are complete;
    /// * the stream was registered by the [`build_seek_index`] scan and
    ///   never demuxed — go to its BOS page (the lowest offset the scan
    ///   recorded for it) and read its header pages from there.
    ///
    /// Either walk is bounded by [`HEADER_SECTION_MAX_PAGES`]. Content
    /// packets met on the way are discarded by the seek that follows.
    ///
    /// [`build_seek_index`]: OggDemuxer::build_seek_index
    fn collect_headers_before_seek(&mut self, wanted_serial: u32) -> Result<()> {
        let Some(link) = self
            .state_by_serial
            .get(&wanted_serial)
            .map(|s| s.link_index)
        else {
            return Ok(());
        };
        let pending = |me: &Self, started: bool| {
            me.state_by_serial
                .iter()
                .filter(|(_, s)| {
                    s.link_index == link
                        && s.headers_remaining > 0
                        && !s.headers_abandoned
                        && s.bos_processed == started
                })
                .map(|(&serial, _)| serial)
                .collect::<Vec<u32>>()
        };
        // Streams never demuxed: restart from the earliest of their BOS
        // pages.
        let unread = pending(self, false);
        let bos_off = unread
            .iter()
            .filter_map(|serial| self.seek_index.get(serial))
            .filter_map(|entries| entries.iter().map(|&(_, off)| off).min())
            .min();
        if let Some(off) = bos_off {
            self.input.get_mut().seek(SeekFrom::Start(off))?;
            self.reset_after_seek();
            for serial in &unread {
                if let Some(state) = self.state_by_serial.get_mut(serial) {
                    state.discarding = false;
                }
            }
        }
        let outstanding = |me: &Self| {
            me.state_by_serial
                .values()
                .any(|s| s.link_index == link && s.headers_remaining > 0 && !s.headers_abandoned)
        };
        let mut budget = HEADER_SECTION_MAX_PAGES;
        while budget > 0 && outstanding(self) {
            budget -= 1;
            let (page_off, page) = match self.page_queue.pop_front() {
                Some(p) => p,
                None => match self.read_page()? {
                    Some(p) => (self.last_page_off, p),
                    None => break,
                },
            };
            // A page of a stream that is not part of this walk is
            // skipped unprocessed when the walk started from a BOS page
            // (it was demuxed before, or will be after the seek).
            if bos_off.is_some() && !unread.contains(&page.serial) {
                continue;
            }
            self.process_page(page, page_off, None)?;
        }
        // Headers that did not turn up within the budget never will on a
        // later attempt either: do not pay for the walk again.
        for state in self.state_by_serial.values_mut() {
            if state.link_index == link && state.headers_remaining > 0 {
                state.headers_abandoned = true;
            }
        }
        Ok(())
    }

    /// Drop every piece of reassembly state after the input position
    /// jumped. The first page read afterwards may open with the tail of
    /// a packet whose head lies before the landing point and its
    /// sequence number follows nothing we have seen: neither is damage,
    /// so the per-stream trackers are re-armed rather than left to
    /// report a hole or an orphaned continuation.
    fn reset_after_seek(&mut self) {
        self.page_queue.clear();
        self.out_queue.clear();
        for state in self.state_by_serial.values_mut() {
            state.pending.clear();
            state.pending_valid = false;
            state.discarding = true;
            state.last_seq = None;
            state.granule_seen = 0;
            state.theora_next_frame = None;
            state.contiguous = false;
        }
        self.skeleton_pending.clear();
        self.skeleton_last_seq = None;
        self.eof_reached = false;
    }

    /// Seek-probe primitive: starting at byte offset `from`, find the
    /// next page that tells a seek on `wanted` something.
    ///
    /// The first page is located by capture pattern and accepted only
    /// when its checksum verifies (a capture pattern inside a packet
    /// body must not steer a seek); pages that follow it back-to-back
    /// are walked by header alone. The walk stops at `limit`, or after
    /// [`SEEK_PROBE_SCAN_BYTES`] without a decisive page.
    ///
    /// Works inside the source's read window, so consecutive probes
    /// close to one another cost no I/O at all.
    fn probe_from(
        &mut self,
        from: u64,
        limit: u64,
        wanted: u32,
        wanted_link: u32,
    ) -> Result<SeekProbe> {
        let scan_end = limit.min(from.saturating_add(SEEK_PROBE_SCAN_BYTES));
        if from >= scan_end {
            return Ok(SeekProbe::Nothing);
        }
        self.input.get_mut().seek(SeekFrom::Start(from))?;
        // True while the cursor is known to sit on a page boundary
        // reached by walking from a checksum-verified page.
        let mut aligned = false;
        loop {
            let input = self.input.get_mut();
            let off = input.position();
            if off >= scan_end {
                return Ok(SeekProbe::Nothing);
            }
            // Header plus the largest segment table; whatever else the
            // refill brought along is examined in place.
            if input.peek(27 + 255)?.len() < 27 {
                return Ok(SeekProbe::Nothing);
            }
            let window = input.buffered();
            if window[0..4] != page::CAPTURE_PATTERN {
                aligned = false;
                let len = window.len();
                let skip = find_capture(window).unwrap_or(len - 3);
                input.consume(skip);
                continue;
            }
            let n_segs = window[26] as usize;
            if window.len() < 27 + n_segs {
                // The input ends inside this candidate's segment table.
                if aligned {
                    return Ok(SeekProbe::Nothing);
                }
                input.consume(1);
                continue;
            }
            let page_len = 27
                + n_segs
                + window[27..27 + n_segs]
                    .iter()
                    .map(|&v| v as usize)
                    .sum::<usize>();
            let flags_byte = window[5];
            let version = window[4];
            let granule = i64::from_le_bytes(window[6..14].try_into().expect("8 bytes"));
            let serial = u32::from_le_bytes(window[14..18].try_into().expect("4 bytes"));
            if !aligned {
                let whole = input.peek(page_len)?;
                if whole.len() < page_len
                    || version != 0
                    || crate::crc::validate_page_crc(whole) != Some(true)
                {
                    input.consume(1);
                    continue;
                }
                aligned = true;
            }
            let end = off + page_len as u64;
            input.seek(SeekFrom::Start(end))?;
            self.index_record(serial, granule, off);
            if serial == wanted {
                if granule >= 0 {
                    return Ok(SeekProbe::Wanted {
                        off,
                        granule,
                        end,
                        bos: flags_byte & page::flags::FIRST_PAGE != 0,
                    });
                }
                continue;
            }
            // A page of another logical bitstream. When that bitstream
            // belongs to a different chain link, the wanted one lies
            // wholly on one side of it (RFC 3533 §4: chained bitstreams
            // do not overlap).
            if let Some(other) = self.state_by_serial.get(&serial)
                && other.link_index != wanted_link
            {
                return Ok(if other.link_index < wanted_link {
                    SeekProbe::EarlierLink { end }
                } else {
                    SeekProbe::LaterLink
                });
            }
        }
    }

    /// Drain the next packet from the queued pages, possibly reading more.
    fn drain_next(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(p) = self.out_queue.pop_front() {
                return Ok(Some(p));
            }
            // Need to consume another page.
            let (page_off, page) = match self.page_queue.pop_front() {
                Some(p) => p,
                None => match self.read_page()? {
                    Some(p) => (self.last_page_off, p),
                    None => {
                        self.eof_reached = true;
                        return Ok(None);
                    }
                },
            };
            // Post-open path: the open-time borrowed resolver is gone;
            // `identify_codec` still consults the demuxer-held shared
            // resolver (when opened via `open_shared`) before the
            // built-in table.
            self.process_page(page, page_off, None)?;
        }
    }

    /// Absorb a Skeleton-stream page: reassemble packets across page
    /// boundaries (same 255-lacing rule as content streams), dispatch
    /// each completed packet to [`FisHead::parse`] / [`FisBone::parse`] /
    /// [`SkelIndex::parse`] based on its leading magic, and append the
    /// parsed result to `self.skeleton`. Empty packets (the Skeleton
    /// EOS marker per `ogg-skeleton-{3,4}.0.md`) are ignored.
    ///
    /// Skeleton packets that fail to parse are silently dropped: a
    /// malformed Skeleton must not abort the whole demux because the
    /// content streams are still well-formed on their own.
    fn process_skeleton_page(&mut self, page: Page) {
        // RFC 3533 §6 field 6: detect dropped pages on the Skeleton
        // stream too so a hole inside a partial fisbone discards the
        // partial bytes rather than splicing them with an unrelated
        // tail.
        let hole = !page.is_first()
            && matches!(
                self.skeleton_last_seq,
                Some(prev) if page.seq_no != prev.wrapping_add(1)
            );
        if hole {
            self.holes += 1;
            record_damage(
                &mut self.damage_events,
                &mut self.damage_events_total,
                DamageKind::Hole,
                None,
                Some(page.serial),
                Some(page.seq_no),
            );
            self.skeleton_pending.clear();
        }
        let was_continued = page.is_continued();
        let segs = page.packet_segments();
        let mut completed: Vec<Vec<u8>> = Vec::new();
        for (i, seg) in segs.iter().enumerate() {
            let payload = &page.data[seg.data.clone()];
            if i == 0 && was_continued {
                // Tail of a fisbone / index packet from the previous page.
                self.skeleton_pending.extend_from_slice(payload);
            } else {
                // Fresh packet starts here.
                self.skeleton_pending.clear();
                self.skeleton_pending.extend_from_slice(payload);
            }
            if seg.terminated {
                completed.push(std::mem::take(&mut self.skeleton_pending));
            }
        }
        if let Some(sk) = self.skeleton.as_mut() {
            for packet in completed {
                if packet.is_empty() {
                    // The Skeleton EOS marker is an empty packet per the
                    // 3.0 / 4.0 spec (`docs/container/ogg/ogg-skeleton-3.0.md`
                    // §"Ogg Skeleton version 3.0 Format Specification":
                    // "Its eos page is included into the stream before any
                    // data pages of the other logical bitstreams appear and
                    // contains a packet of length 0."). Nothing to record.
                    continue;
                }
                if skeleton::is_fisbone(&packet) {
                    if let Ok(bone) = FisBone::parse(&packet) {
                        sk.push_bone(bone);
                    }
                } else if skeleton::is_index(&packet) {
                    if let Ok(idx) = SkelIndex::parse(&packet) {
                        sk.push_index(idx);
                    }
                } else if skeleton::is_fishead(&packet) {
                    // The BOS fishead packet was already parsed and
                    // stashed in `register_stream`; a second fishead
                    // would be a spec violation (one Skeleton stream
                    // per file). Silently ignore to keep the demuxer
                    // generous.
                } else {
                    // Unknown Skeleton packet — silently skip. The
                    // I-D allows for forward-compatible extensions.
                }
            }
        }
        self.skeleton_last_seq = Some(page.seq_no);
        if page.is_last() {
            self.skeleton_eos_seen = true;
        }
    }

    fn process_page(
        &mut self,
        page: Page,
        page_off: u64,
        codecs: Option<&dyn CodecResolver>,
    ) -> Result<()> {
        // RFC 3533 §4 + Vorbis I §A.2: chained Ogg streams concatenate
        // independent logical bitstreams back-to-back, each with its own
        // BOS page. A BOS page that arrives AFTER any non-BOS page in the
        // current link starts a new chained link; BOS pages arriving while
        // `seen_nonbos_in_current_link` is still false join the current
        // link's BOS section (multiplex within one link). Either way the
        // (re)registered stream inherits the link index current at its BOS.
        //
        // BOS-page handling — three cases for a `is_first()` page (the
        // Skeleton bitstream's BOS is handled by its own path and excluded
        // here):
        //
        //  * unknown serial — a NEW logical bitstream begins (a chained
        //    link's first BOS, or a grouped BOS in the initial section);
        //    register it so its identification packet is captured as a
        //    header, not delivered as data.
        //  * known serial whose BOS we have NOT yet processed — the expected
        //    re-processing of an initial-section BOS that `read_bos_section`
        //    already registered and queued. Mark it processed; otherwise do
        //    nothing special (its headers are captured by the loop below).
        //  * known serial whose BOS we HAVE processed — an RFC 3533 §4
        //    unique-serial violation (a second grouped or chained BOS reusing
        //    the serial). It must NOT fall through to the reassembly loop with
        //    the prior occupant's state, which would splice the two
        //    bitstreams' packets together. Restart the serial in place (drop
        //    its stale buffer, reset its sequence tracker, re-arm header
        //    capture, re-file it under the new link) and count the violation.
        let is_skeleton_bos = Some(page.serial) == self.skeleton_serial;
        if page.is_first() && !is_skeleton_bos {
            let known = self.state_by_serial.contains_key(&page.serial);
            let is_duplicate = known
                && self
                    .state_by_serial
                    .get(&page.serial)
                    .map(|s| s.bos_processed)
                    .unwrap_or(false);
            // A new bitstream's BOS, or a duplicate BOS, that follows at least
            // one data page in the current link opens a new chained link. The
            // expected re-processing of an already-known, not-yet-processed
            // initial BOS does not (it is still the current link).
            if (!known || is_duplicate) && self.seen_nonbos_in_current_link {
                self.next_link_index = self.next_link_index.saturating_add(1);
                self.seen_nonbos_in_current_link = false;
            }
            if !known {
                self.register_stream(&page, codecs)?;
            } else if is_duplicate {
                self.restart_serial_on_duplicate_bos(&page, self.next_link_index, codecs);
            }
            // Mark this serial's BOS as processed so a later BOS for the same
            // serial is recognised as the duplicate it is. (After a restart,
            // `restart_serial_on_duplicate_bos` reset the flag, so this line
            // re-arms it for the restarted occupant.)
            if let Some(s) = self.state_by_serial.get_mut(&page.serial) {
                s.bos_processed = true;
            }
        } else if page.is_first() && is_skeleton_bos {
            // A BOS page on the Skeleton bitstream's own serial. Two cases:
            //
            //  * its first packet is a `fishead\0` — the expected idempotent
            //    re-registration (`register_stream` refreshes
            //    `skeleton_last_seq` and returns); route to the Skeleton path
            //    below as before.
            //  * its first packet is NOT a fishead — a content BOS reusing
            //    the Skeleton's serial, an RFC 3533 §4 unique-serial
            //    violation. `register_stream` refuses to create the phantom
            //    content stream (see its guard); count the violation here so
            //    `duplicate_serial_count` surfaces it. The page still routes
            //    to the Skeleton path below, whose packet dispatch skips the
            //    unrecognised payload.
            let first_is_fishead = page
                .packet_segments()
                .first()
                .map(|seg| skeleton::is_fishead(&page.data[seg.data.clone()]))
                .unwrap_or(false);
            if first_is_fishead {
                if !self.state_by_serial.contains_key(&page.serial) {
                    self.register_stream(&page, codecs)?;
                }
            } else if !self.seek_index_built {
                // Same walker convention as `restart_serial_on_duplicate_bos`:
                // the `build_seek_index` scan owns the tally once it has run.
                self.duplicate_serials += 1;
                self.push_damage(
                    DamageKind::DuplicateSerial,
                    None,
                    Some(page.serial),
                    Some(page.seq_no),
                );
            }
        } else if !page.is_first() {
            self.seen_nonbos_in_current_link = true;
        }
        // Route subsequent Skeleton stream pages (fisbones, 4.0
        // indexes, the EOS-empty packet) through the metadata path —
        // they are not content packets and would otherwise hit the
        // `Unknown serial` skip below.
        if Some(page.serial) == self.skeleton_serial {
            self.process_skeleton_page(page);
            return Ok(());
        }
        // Resolve this serial's codec id and granuleshift before taking the
        // mutable `state_by_serial` borrow below — both `self.streams[..]` and
        // `self.skeleton` are read here and would otherwise alias the
        // `&mut stream`. The granuleshift is the per-track packing the
        // Skeleton 4.0 fisbone declares ("the number of lower bits from the
        // granulepos field that are used to provide position information for
        // sub-seekable units (like the keyframe shift in theora)",
        // `docs/container/ogg/ogg-skeleton-4.0.md`). Audio mappings declare 0;
        // Theora declares the keyframe shift.
        if !self.state_by_serial.contains_key(&page.serial) {
            // Unknown serial that isn't a BOS — skip silently.
            return Ok(());
        }
        // The Theora identification header is the authoritative source
        // for the granule packing (`docs/video/theora/Theora.pdf` §6.2
        // KFGSHIFT); a Skeleton fisbone's `granuleshift` covers streams
        // whose ID header didn't parse.
        let theora_gran = self.theora_granule.get(&page.serial).copied();
        let page_granuleshift = self
            .skeleton
            .as_ref()
            .and_then(|sk| sk.bone_for_serial(page.serial))
            .map(|b| b.granuleshift as u32)
            .or(theora_gran.map(|g| g.shift))
            .unwrap_or(0);
        let stream = self
            .state_by_serial
            .get_mut(&page.serial)
            .expect("serial present: checked above");
        let public_index = stream.public_index;
        let stream_idx = self.streams[public_index].index;
        let time_base = self.streams[public_index].time_base;
        let segs = page.packet_segments();
        let was_continued = page.is_continued();

        // RFC 3533 §6 field 6: page_sequence_number "is increasing on each
        // logical bitstream separately" so "the decoder can identify page
        // loss." A non-BOS page whose seq_no isn't exactly last_seq+1 means
        // one or more pages were dropped between them — a "hole". The
        // counter is a wrapping u32, so the only legal successor of `prev`
        // is `prev.wrapping_add(1)`. A BOS page legitimately restarts the
        // counter (typically at 0) and is never treated as a hole.
        let hole = !page.is_first()
            && match stream.last_seq {
                Some(prev) => page.seq_no != prev.wrapping_add(1),
                None => false,
            };
        if hole {
            self.holes += 1;
            record_damage(
                &mut self.damage_events,
                &mut self.damage_events_total,
                DamageKind::Hole,
                None,
                Some(page.serial),
                Some(page.seq_no),
            );
            // Any packet bytes buffered from before the gap can never be
            // completed: the page(s) that carried the rest are gone. Drop
            // them so we don't splice unrelated halves into one packet.
            stream.pending.clear();
            stream.pending_valid = false;
        }

        // RFC 3533 §6 field 3 (header_type bit 0x01): the `continued` bit is
        // a normative declaration about reassembly — "set: page contains data
        // of a packet continued from the previous page; unset: page contains
        // a fresh packet." Cross-check it against our own pending state to
        // catch framing inconsistencies the `page_sequence_number` counter
        // can't see (e.g. a corrupted final segment that flipped a lacing
        // terminator within an otherwise sequence-consistent run). We skip
        // this check entirely when a hole was just detected on this page:
        // the hole already cleared `pending` and is the more specific
        // explanation, so the mismatch must not be double-counted.
        //
        // A BOS page is exempt — it always starts a stream's first packet,
        // never continues one, and its `continued` bit is conventionally
        // unset. (A continued+BOS page would be self-contradictory, but the
        // BOS path registers the stream and treats its first packet as a
        // header regardless, so there is no partial to mis-splice.)
        if !hole && !page.is_first() {
            let have_pending = !stream.pending.is_empty() && stream.pending_valid;
            if was_continued && !have_pending && stream.discarding {
                // The continuation's head was dropped on purpose (seek
                // landing or packet-size cap); nothing to report.
            } else if was_continued && !have_pending {
                // Page claims to continue a packet we are not holding. Its
                // leading segment is an orphaned continuation tail (the head
                // either never arrived or already terminated). The
                // reassembly loop below discards it via `pending_valid`;
                // record the inconsistency here so it is visible.
                self.framing_errors += 1;
                record_damage(
                    &mut self.damage_events,
                    &mut self.damage_events_total,
                    DamageKind::FramingError,
                    None,
                    Some(page.serial),
                    Some(page.seq_no),
                );
            } else if !was_continued && have_pending {
                // Previous page ended on a 255-lacing segment (promising a
                // continuation) but this page declares a fresh packet,
                // abandoning the partial. The reassembly loop's fresh-packet
                // branch drops the orphaned head defensively; count it.
                self.framing_errors += 1;
                record_damage(
                    &mut self.damage_events,
                    &mut self.damage_events_total,
                    DamageKind::FramingError,
                    None,
                    Some(page.serial),
                    Some(page.seq_no),
                );
            }
        }

        // Collect every packet that terminates on this page; the page's
        // granule_position applies to the last such packet (per RFC 3533).
        // `pending_valid` tracks whether the bytes accumulating in `pending`
        // form the contiguous tail of a real packet (vs. an orphaned
        // continuation fragment whose head was lost to a hole).
        let mut completed: Vec<Vec<u8>> = Vec::with_capacity(segs.len());
        for (i, seg) in segs.iter().enumerate() {
            let payload = &page.data[seg.data.clone()];
            if i == 0 && was_continued {
                // Leading segment continues a packet from the previous page.
                // Only append if we actually hold that packet's valid head;
                // otherwise this fragment is the unrecoverable tail of a
                // packet orphaned by a page-loss hole and must be discarded.
                if stream.pending_valid
                    && stream.pending.len() + payload.len() > self.max_packet_bytes
                {
                    // The packet outgrew the reassembly cap: a forged
                    // lacing run that never terminates, or a stream this
                    // demuxer was told not to buffer. Drop it whole and
                    // skip the rest of it without further reports.
                    stream.pending = Vec::new();
                    stream.pending_valid = false;
                    stream.discarding = true;
                    self.oversized_packets += 1;
                    record_damage(
                        &mut self.damage_events,
                        &mut self.damage_events_total,
                        DamageKind::OversizedPacket,
                        Some(page_off),
                        Some(page.serial),
                        Some(page.seq_no),
                    );
                } else if stream.pending_valid {
                    stream.pending.extend_from_slice(payload);
                } else {
                    // Orphaned continuation: ensure the buffer is empty and
                    // leave it invalid so the fragment is dropped, not
                    // emitted, when it terminates.
                    stream.pending.clear();
                }
            } else {
                // A fresh packet starts here. Any leftover bytes in
                // `pending` at this point would be a partial packet the
                // previous page left unterminated AND that this page does
                // not continue (continuation bit unset, or this is not the
                // first segment) — that's a framing inconsistency, so drop
                // them defensively.
                stream.pending.clear();
                stream.pending.extend_from_slice(payload);
                stream.pending_valid = true;
                stream.discarding = false;
            }
            if seg.terminated {
                stream.discarding = false;
                // A packet assembled from an orphaned continuation
                // fragment (head lost to a hole) is garbage: drop it.
                if stream.pending_valid {
                    completed.push(std::mem::take(&mut stream.pending));
                } else {
                    stream.pending.clear();
                }
                // The next packet (if any) on this page starts fresh.
                stream.pending_valid = false;
            }
        }
        // Invariant after the loop: if `pending` is non-empty it holds the
        // unterminated tail of a packet that began on this page (or extended
        // a valid one), so `pending_valid` is already true — the next page's
        // leading continuation segment may safely append to it. An orphaned
        // continuation fragment was cleared above, leaving `pending` empty
        // and `pending_valid` false, so its missing-head tail is never
        // mistaken for a resumable packet.
        let last_idx = completed.len().checked_sub(1);
        let mut headers_just_completed = false;
        // Theora per-packet frame indexing, for streams whose ID header
        // parsed (spec §A.2.2–§A.2.3): every data packet codes exactly
        // one frame and every page on which a packet finishes MUST carry
        // the granule of the last frame finishing there, so the page's
        // granule anchors 0-based frame indices for *all* of its data
        // packets (counted backwards from the last one). Pages that
        // non-conformantly omit the granule fall back to the running
        // `theora_next_frame` counter carried from the previous anchor.
        let header_take = stream.headers_remaining.min(completed.len());
        let data_count = (completed.len() - header_take) as i64;
        // RFC 7845 §4.4: the EOS granule delta is the number of decoded
        // samples to retain across this page, before applying pre-skip.
        let mut opus_remaining = (page.is_last()
            && self.opus_pre_skip.contains_key(&page.serial)
            && page.granule_position >= stream.granule_seen)
            .then(|| page.granule_position - stream.granule_seen);
        let mut theora_frame: Option<i64> = None;
        let mut theora_page_kf: Option<i64> = None;
        if let Some(g) = theora_gran
            && data_count > 0
        {
            let anchor = if page.granule_position >= 0 {
                g.frame_index(page.granule_position)
            } else {
                None
            };
            theora_frame = anchor
                .map(|last| last - (data_count - 1))
                .or(stream.theora_next_frame);
            theora_page_kf = if page.granule_position >= 0 {
                g.keyframe_index(page.granule_position)
            } else {
                None
            };
            stream.theora_next_frame = theora_frame.map(|f| f + data_count);
        }
        for (i, data) in completed.into_iter().enumerate() {
            if stream.headers_remaining > 0 {
                stream.header_packets.push(data);
                stream.headers_remaining -= 1;
                if stream.headers_remaining == 0 {
                    headers_just_completed = true;
                }
                continue;
            }
            if stream.contiguous && stream.first_data_page_off.is_none() {
                stream.first_data_page_off = Some(page_off);
            }
            let is_last = Some(i) == last_idx;
            let (pts, keyframe) = if let Some(g) = theora_gran {
                // Theora with a parsed ID header: pts is the 0-based
                // absolute frame index (the stream time base is one
                // frame per tick), assigned to EVERY data packet via the
                // page's granule anchor. The keyframe flag is proven for
                // the frame the anchor's upper half names (its
                // offset-since-keyframe is zero exactly there); frames
                // preceding it on the same page cannot be proven
                // keyframes from framing alone — a page holding several
                // keyframes only names the last — so they stay `false`.
                let frame = theora_frame;
                if let Some(f) = theora_frame {
                    theora_frame = Some(f + 1);
                }
                let kf = frame.is_some() && frame == theora_page_kf
                    || frame.is_none()
                        && is_last
                        && page.granule_position >= 0
                        && g.is_keyframe(page.granule_position);
                (frame, kf)
            } else {
                // pts on the last-on-page packet carries the page's granule
                // (Ogg's only timing signal); intermediate packets get None.
                // Container-aware muxers that need per-packet pts should derive
                // them from codec-specific knowledge (e.g. Opus TOC parsing).
                let pts = if is_last && page.granule_position >= 0 {
                    Some(page.granule_position)
                } else {
                    None
                };
                // Keyframe flag (RFC 3533 carries no per-packet keyframe bit; the
                // only random-access signal is the granuleshift-packed granulepos).
                //
                // * Audio mappings (granuleshift 0) — every packet is an
                //   independent random-access point, so every packet is a keyframe.
                // * Theora-style packed granule (granuleshift > 0) — only the
                //   last-on-page packet carries a granule, and it is a keyframe
                //   iff its offset-since-keyframe (the low `shift` bits) is zero
                //   (`granule_is_keyframe`). A non-granule-bearing packet on such a
                //   track cannot be proven a keyframe from framing alone, so it is
                //   flagged `false` rather than mislabelled random-access.
                let keyframe = if page_granuleshift == 0 {
                    true
                } else if is_last && page.granule_position >= 0 {
                    granule_is_keyframe(page.granule_position, page_granuleshift)
                } else {
                    false
                };
                (pts, keyframe)
            };
            let mut pkt = Packet::new(stream_idx, time_base, data);
            if let Some(remaining) = &mut opus_remaining {
                if let Some(decoded) = opus_packet_samples(&pkt.data) {
                    let keep = decoded.min(*remaining);
                    if keep < decoded {
                        pkt.duration = Some(keep);
                    }
                    *remaining -= keep;
                } else {
                    // Without a usable TOC the remaining packet boundaries
                    // in this page are unknown. Preserve the raw granule.
                    opus_remaining = None;
                }
            }
            pkt.pts = pts;
            pkt.dts = pts;
            pkt.flags.keyframe = keyframe;
            pkt.flags.unit_boundary = is_last;
            self.out_queue.push_back(pkt);
        }

        if data_count > 0 && page.granule_position >= 0 {
            stream.granule_seen = page.granule_position;
        }
        // Record this page's sequence number so the next page on this stream
        // can be checked for continuity (RFC 3533 §6 field 6 page loss).
        stream.last_seq = Some(page.seq_no);

        // For chained streams whose headers complete after the initial
        // open() phase, rebuild extradata + metadata now so downstream
        // codec decoders see the same payload they would for a non-chained
        // stream. (`populate_extradata`/`populate_metadata` only run once
        // at open time and would otherwise leave the new stream with just
        // its identification packet in `extradata`.)
        if headers_just_completed {
            self.populate_extradata_for(public_index);
            self.populate_metadata_for(public_index);
        }
        Ok(())
    }

    /// Rebuild `params.extradata` for a single stream from its accumulated
    /// header packets. Used both during initial open and when a chained
    /// stream's headers complete mid-file.
    fn populate_extradata_for(&mut self, public_index: usize) {
        let codec_id = self.streams[public_index].params.codec_id.clone();
        let header_packets: Vec<Vec<u8>> = match self
            .state_by_serial
            .values()
            .find(|s| s.public_index == public_index)
        {
            Some(s) => s.header_packets.clone(),
            None => return,
        };
        let extra = build_codec_private(&codec_id, &header_packets);
        if !extra.is_empty() {
            self.streams[public_index].params.extradata = extra;
        }
    }

    /// Pull Vorbis-comment metadata out of the second header packet for the
    /// given stream and append it to the demuxer's metadata list.
    fn populate_metadata_for(&mut self, public_index: usize) {
        let codec_id = self.streams[public_index].params.codec_id.clone();
        // Take the stream's full header-packet list — FLAC's comment block can
        // be in any post-mapping header packet, not just the second — so the
        // chained / mid-file path covers every mapping the open-time
        // `populate_metadata` does (previously only vorbis/opus/theora,
        // dropping a chained Speex or FLAC link's tags).
        let header_packets: Option<Vec<Vec<u8>>> = self
            .state_by_serial
            .values()
            .find(|s| s.public_index == public_index)
            .map(|s| s.header_packets.clone());
        let Some(packets) = header_packets else {
            return;
        };
        parse_codec_comment(&codec_id, &packets, &mut self.metadata);
    }
}

/// Parse a logical bitstream's Vorbis-comment-style tags out of its captured
/// header packets and append them to `out`. Shared by the open-time
/// [`OggDemuxer::populate_metadata`] sweep and the per-stream
/// [`OggDemuxer::populate_metadata_for`] path used when a chained link's
/// headers complete mid-file, so every mapping behaves identically in both
/// the single-link and chained cases.
fn parse_codec_comment(codec_id: &CodecId, packets: &[Vec<u8>], out: &mut Vec<(String, String)>) {
    match codec_id.as_str() {
        "vorbis" if packets.len() >= 2 => {
            // 2nd packet starts with 0x03 "vorbis" (7 bytes) then the comment body.
            let p = &packets[1];
            if p.len() > 7 && &p[1..7] == b"vorbis" {
                parse_vorbis_comment(&p[7..], out);
            }
        }
        "opus" if packets.len() >= 2 => {
            // 2nd packet is OpusTags: 8-byte "OpusTags" magic, then the comment body.
            let p = &packets[1];
            if p.len() > 8 && &p[..8] == b"OpusTags" {
                parse_vorbis_comment(&p[8..], out);
            }
        }
        "theora" if packets.len() >= 2 => {
            // 2nd packet: 0x81 "theora" (7 bytes) then comment body.
            let p = &packets[1];
            if p.len() > 7 && &p[1..7] == b"theora" {
                parse_vorbis_comment(&p[7..], out);
            }
        }
        "speex" if packets.len() >= 2 => {
            // The Speex comment header is the 2nd packet. Unlike
            // Vorbis/Theora/Opus it carries no magic prefix: the Speex manual
            // §7.3 (`docs/audio/speex/speex-manual.pdf`) states "the second
            // packet contains the Speex comment header. The format used is the
            // Vorbis comment format" — i.e. the bare vorbis_comment structure
            // (vendor length + vendor + comment count + comments), with no
            // `0x03 "vorbis"`-style identifier and no trailing framing bit.
            // Parse it directly.
            parse_vorbis_comment(&packets[1], out);
        }
        "flac" => {
            // FLAC-in-Ogg carries each metadata block in its own header packet
            // after the mapping packet (RFC 9639 §10.1,
            // `docs/audio/flac/rfc9639-flac.pdf`). The Vorbis-comment block is
            // one of them: a 4-byte metadata block header (§8.1 — low 7 bits of
            // byte 0 are the block type; 4 = Vorbis comment) directly followed
            // by the standard vorbis_comment payload (vendor length + vendor +
            // comment count + …, with no `0x03 "vorbis"` prefix and no trailing
            // framing bit). Skip the mapping packet (index 0) and scan the
            // remaining header packets for the type-4 block.
            for p in packets.iter().skip(1) {
                if p.len() >= 4 && (p[0] & 0x7F) == 4 {
                    parse_vorbis_comment(&p[4..], out);
                    break;
                }
            }
        }
        _ => {}
    }
}

impl Demuxer for OggDemuxer {
    fn format_name(&self) -> &str {
        "ogg"
    }

    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    fn next_packet(&mut self) -> Result<Packet> {
        if let Some(p) = self.drain_next()? {
            return Ok(p);
        }
        Err(Error::Eof)
    }

    fn seek_to(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        if stream_index as usize >= self.streams.len() {
            return Err(Error::invalid(format!(
                "Ogg: stream index {stream_index} out of range"
            )));
        }

        // Find the serial for the requested stream.
        let mut wanted_serial: Option<u32> = None;
        for (serial, state) in &self.state_by_serial {
            if self.streams[state.public_index].index == stream_index {
                wanted_serial = Some(*serial);
                break;
            }
        }
        let wanted_serial = wanted_serial.ok_or_else(|| {
            Error::unsupported(format!("Ogg: no logical stream for index {stream_index}"))
        })?;

        // Build the codec-aware comparison axis for the bisection.
        //
        // For Vorbis / FLAC / Speex the stream's `time_base` already
        // matches the native granule unit (samples/Hz), so `pts` *is* the
        // target granule and every page's raw `granule_position` is the
        // comparison key — `target_key == pts`, `key_of(g) == g`.
        //
        // Opus is the same axis with a per-stream bias: its pages carry
        // `PCM position + pre-skip` (RFC 7845 §4.3,
        // `docs/audio/opus/rfc7845-ogg-opus.txt`), so `key_of(g) == g −
        // pre-skip` lines the page side up with the PCM-position `pts`.
        // A seek without this bias would land `pre-skip / 48000` s early.
        //
        // Theora packs a keyframe index and a per-keyframe offset into a
        // single granule value (`(kf << shift) | offset`) so the raw
        // granule isn't a usable comparison axis on its own. When a
        // Skeleton 4.0 `fisbone\0` is present for the stream's serial,
        // `bone.granuleshift` and `bone.granule_rate` give us enough to
        // translate: the comparison key is the frame number
        // `(g >> shift) + (g & mask)` and the target is the frame
        // number that corresponds to `pts` under the stream's time-base
        // (rescaled into frame-rate units via `TimeBase::rescale`).
        //
        // Theora's encoded granule values are strictly monotonic with the
        // frame number across a single logical stream (see the
        // implementation comment block on `index_floor_by` and on
        // `theora_frame_no` for the proof), so a binary search by frame
        // number is well-defined on the raw-granule-sorted seek index.
        //
        // Theora without a Skeleton fisbone, and any other unrecognised
        // codec, still returns `Unsupported` — there's no codec-agnostic
        // way to translate `pts` into a granule key without the
        // fisbone's `granuleshift` + `granule_rate`. This keeps the same
        // public contract for the pre-Skeleton cases the round 199
        // change covered.
        let codec_id = self.streams[stream_index as usize].params.codec_id.clone();
        let stream_tb_for_key = self.streams[stream_index as usize].time_base;
        let seek_key: SeekKey = match codec_id.as_str() {
            // Opus pages carry `PCM position + pre-skip` (RFC 7845 §4.3), so
            // the bisection axis offsets each page granule by the stream's
            // pre-skip to compare against the PCM-position `pts`. The other
            // audio mappings have no such bias (`identity` == offset 0).
            "opus" => SeekKey::identity_offset(
                pts,
                self.opus_pre_skip
                    .get(&wanted_serial)
                    .map(|&p| p as i64)
                    .unwrap_or(0),
            ),
            "vorbis" | "flac" | "speex" => SeekKey::identity(pts),
            // The identification header is the preferred axis source
            // (authoritative KFGSHIFT + version bias, no Skeleton
            // needed); a fisbone-derived axis covers streams whose ID
            // header didn't parse.
            "theora" => match self
                .theora_seek_key_from_id(wanted_serial, pts, stream_tb_for_key)
                .or_else(|| self.theora_seek_key(wanted_serial, pts, stream_tb_for_key))
            {
                Some(key) => key,
                None => {
                    return Err(Error::unsupported(format!(
                        "Ogg: seek_to on stream {stream_index} ({}) requires a parseable identification header or a Skeleton fisbone with non-zero granuleshift and granule_rate",
                        codec_id.as_str()
                    )));
                }
            },
            _ => {
                return Err(Error::unsupported(format!(
                    "Ogg: seek_to not implemented for codec {}",
                    codec_id.as_str()
                )));
            }
        };
        let target_key = seek_key.target_key;

        // A seek abandons the current read position, so any header
        // packets still outstanding must be gathered first: they are the
        // only copy of the stream's setup data.
        self.collect_headers_before_seek(wanted_serial)?;

        // Opus needs 80 ms of decoded-and-discarded audio before the
        // target for its decoder to converge, so the landing point is
        // searched 80 ms earlier. (Vorbis needs one packet of overlap,
        // which landing on the page *before* the one covering the
        // target always provides: that page ends at least one packet.)
        let target_key = if codec_id.as_str() == "opus" {
            target_key.saturating_sub(OPUS_PREROLL_SAMPLES)
        } else {
            target_key
        };

        let file_size = self.input.get_mut().total_len()?;
        if file_size == 0 {
            return Err(Error::unsupported("Ogg: empty input"));
        }

        // Fastest path: if a Skeleton 4.0 `index\0` packet was parsed for
        // this stream's serial, look up its floor keypoint by timestamp
        // and jump straight there. No bisection, no `build_seek_index`
        // pre-scan, no per-page tightening — the index promises the
        // keypoint is a valid seek target (per
        // `docs/container/ogg/ogg-skeleton-4.0.md`). Falls through to
        // the page-level search below when no Skeleton index is
        // available for this stream's serial, OR when the index fails
        // the three per-spec validity checks:
        //
        //   1. the `fishead` `Segment length in bytes` is consistent with
        //      the file — it equals the file size (single-link file), or,
        //      for a chained file, names a shorter length at which a new
        //      link's `OggS` BOS page begins ("a new \"link\" in a
        //      \"chain\" can start at the end of the segment") — a one-shot
        //      lazy check on the first seek call;
        //   2. the keypoint's stored offset lands on an `OggS` page
        //      boundary;
        //   3. that page's `bitstream_serial_number` equals the
        //      keypoint's stream serial.
        //
        // Per the spec ("Be aware that you cannot assume that any or all
        // Ogg files will contain keyframe indexes, so when implementing
        // Ogg seeking, you must gracefully fall-back to a bisection
        // search or other seek algorithm when the index is not present,
        // or when it is invalid.") a failed check is silent — the
        // fall-through search still returns the right answer, just
        // more slowly. `skeleton_index_invalid_count()` exposes the
        // running tally of rejections for diagnostics.
        let stream_time_base = self.streams[stream_index as usize].time_base;
        if self.skeleton_segment_length_check(file_size) {
            if let Some(SkeletonIndexSeek {
                byte_offset,
                winning_serial,
                returned_granule,
            }) = self.skeleton_index_seek(wanted_serial, pts, stream_time_base)
            {
                // Per the Skeleton 4.0 multi-stream minimisation rule
                // (`docs/container/ogg/ogg-skeleton-4.0.md`
                // §"Keyframe indexes for faster seeking"), the winning
                // keypoint may belong to a stream OTHER than the one
                // the user asked to seek on. The per-spec validity
                // check ("you don't land on a page which belongs to
                // that keypoint's stream") therefore tests against
                // `winning_serial`, not against the user-requested
                // `wanted_serial`. The returned granule still belongs
                // to the requested stream's time base.
                if self.verify_keypoint_landing(byte_offset, winning_serial) {
                    self.input.get_mut().seek(SeekFrom::Start(byte_offset))?;
                    self.reset_after_seek();
                    self.skeleton_index_seeks = self.skeleton_index_seeks.saturating_add(1);
                    return Ok(returned_granule);
                } else {
                    // Per-keypoint validity check failed: the bytes at
                    // `off` are not an `OggS` page belonging to the
                    // requested serial. The seek MUST still complete via
                    // the page search below.
                    self.skeleton_index_rejects = self.skeleton_index_rejects.saturating_add(1);
                }
            }
        } else {
            // Segment-length disagreement: per spec the whole Skeleton
            // index is untrusted. Count one rejection regardless of
            // whether a floor keypoint would have been found, so the
            // diagnostic counter reflects "we skipped the fast path
            // because of this file's BOS-level mismatch".
            if self
                .skeleton
                .as_ref()
                .and_then(|s| s.index_for_serial(wanted_serial))
                .is_some()
            {
                self.skeleton_index_rejects = self.skeleton_index_rejects.saturating_add(1);
            }
        }

        // ── Page search ────────────────────────────────────────────
        //
        // Goal: the LAST page of the wanted stream that ends a packet
        // (granule ≥ 0), carries content (not a header page), and whose
        // key is ≤ the target. Demuxing resumes at that page, so the
        // packets ending on it are the pre-roll and the next page of the
        // stream is the one whose packets cover the target.
        //
        // Invariants, with keys non-decreasing along the stream:
        //   * every qualifying page that starts before `lo` is already
        //     summarised by `landed`;
        //   * no qualifying page starts at or after `hi`.
        //
        // Each round picks a byte offset inside `[lo, hi)` and probes
        // forward from it. The guess is a linear interpolation between
        // the two keys bracketing the target (bitrates are locally
        // steady, so it usually lands within a page or two), falling
        // back to the midpoint whenever a round fails to halve the
        // interval — which bounds the rounds by log2 of the file size.
        // A short final walk settles the last few pages.
        let (wanted_link, data_floor) = self
            .state_by_serial
            .get(&wanted_serial)
            .map(|s| (s.link_index, s.first_data_page_off))
            .unwrap_or((0, None));
        // A page qualifies as a landing point only when it carries
        // content. With the stream's first content page known that is an
        // offset test; otherwise header pages are recognised by the BOS
        // flag and their zero granule.
        let landable = |off: u64, granule: i64, bos: bool| match data_floor {
            Some(floor) => off >= floor,
            None => !bos && granule > 0,
        };

        let mut lo: u64 = data_floor.unwrap_or(0);
        let mut hi: u64 = file_size;
        // Best-so-far landing: (page offset, granule).
        let mut landed: Option<(u64, i64)> = None;
        // Key anchors bracketing the target: (offset, key).
        let mut below: Option<(u64, i64)> = Some((lo, seek_key.key_of(0)));
        let mut above: Option<(u64, i64)> = None;

        // Seed both sides from pages already seen (linear demux so far,
        // earlier seeks, or a full `build_seek_index` scan).
        if let Some(entries) = self.seek_index.get(&wanted_serial) {
            let split = entries.partition_point(|&(g, _)| seek_key.key_of(g) <= target_key);
            if let Some(&(g, off)) = entries[..split]
                .iter()
                .rev()
                .find(|&&(g, off)| off >= lo && landable(off, g, false))
            {
                landed = Some((off, g));
                below = Some((off, seek_key.key_of(g)));
                // Re-probing from the page itself is free of false
                // captures and costs nothing extra.
                lo = off;
            }
            if let Some(&(g, off)) = entries[split..].iter().find(|&&(_, off)| off >= lo) {
                hi = hi.min(off);
                above = Some((off, seek_key.key_of(g)));
            }
            if self.seek_index_built
                && let Some((off, g)) = landed
            {
                // The index is dense: nothing better exists.
                self.input.get_mut().seek(SeekFrom::Start(off))?;
                self.reset_after_seek();
                return Ok(g);
            }
        }
        if above.is_none() {
            // The stream's final granule (from the end-of-input probe the
            // duration query also uses) anchors the upper side.
            self.probe_duration();
            if let Some(&g) = self.tail_granules.borrow().get(&wanted_serial) {
                above = Some((file_size, seek_key.key_of(g)));
            }
        }

        // Consecutive rounds that made poor progress; two in a row hand
        // the next round to plain bisection.
        let mut poor_rounds = 0u32;
        // After an interpolated probe overshoots, the page being looked for starts a
        // little before it: step back from the upper bound, widening the
        // step each time, instead of guessing afresh.
        let mut step_back: Option<u64> = None;
        let mut rounds = 0u32;
        while hi > lo && hi - lo > SEEK_LINEAR_SPAN && rounds < 128 {
            rounds += 1;
            let span = hi - lo;
            let interpolated = match (below, above) {
                (Some((lo_off, lo_key)), Some((hi_off, hi_key)))
                    if poor_rounds < 2 && hi_key > lo_key && hi_off > lo_off =>
                {
                    let frac =
                        ((target_key - lo_key) as f64 / (hi_key - lo_key) as f64).clamp(0.0, 1.0);
                    let est = lo_off as f64 + frac * (hi_off - lo_off) as f64;
                    Some((est as u64).saturating_sub(SEEK_GUESS_BACKOFF))
                }
                _ => None,
            };
            let guess = match (step_back, interpolated) {
                (Some(step), _) => {
                    step_back = Some(step.saturating_mul(4));
                    hi.saturating_sub(step).max(lo)
                }
                (None, Some(guess)) => guess.clamp(lo, hi - 1),
                (None, None) => lo + span / 2,
            };
            let bisecting = step_back.is_none() && interpolated.is_none();
            if bisecting {
                poor_rounds = 0;
            }
            if guess == lo {
                // The page being looked for is expected right above the
                // lower bound: walk forward from it.
                step_back = None;
                let stop = hi.min(lo + SEEK_LINEAR_SPAN);
                let mut pos = lo;
                loop {
                    match self.probe_from(pos, stop, wanted_serial, wanted_link)? {
                        SeekProbe::Wanted {
                            off,
                            granule,
                            end,
                            bos,
                        } => {
                            let key = seek_key.key_of(granule);
                            if landable(off, granule, bos) && key > target_key {
                                hi = lo;
                                break;
                            }
                            if landable(off, granule, bos) {
                                landed = Some((off, granule));
                                below = Some((off, key));
                            }
                            pos = end;
                            lo = end;
                        }
                        SeekProbe::EarlierLink { end } => {
                            pos = end;
                            lo = end;
                        }
                        SeekProbe::LaterLink => {
                            hi = lo;
                            break;
                        }
                        SeekProbe::Nothing => {
                            // The walk ran its length without meeting the
                            // target: the estimate was off.
                            lo = lo.max(stop);
                            poor_rounds += 1;
                            break;
                        }
                    }
                }
                hi = hi.max(lo);
                continue;
            }
            let stepping = step_back.is_some();
            match self.probe_from(guess, hi, wanted_serial, wanted_link)? {
                SeekProbe::Wanted {
                    off,
                    granule,
                    end,
                    bos,
                } => {
                    let key = seek_key.key_of(granule);
                    if landable(off, granule, bos) && key > target_key {
                        hi = guess;
                        above = Some((off, key));
                        if !stepping && !bisecting {
                            step_back = Some(SEEK_GUESS_BACKOFF);
                        }
                    } else {
                        if landable(off, granule, bos) {
                            landed = Some((off, granule));
                            below = Some((off, key));
                        }
                        lo = end;
                        step_back = None;
                    }
                }
                SeekProbe::EarlierLink { end } => {
                    lo = end;
                    step_back = None;
                }
                SeekProbe::LaterLink | SeekProbe::Nothing => {
                    hi = guess;
                    step_back = None;
                }
            }
            hi = hi.max(lo);
            // An interpolated probe that neither halved the interval nor
            // closed in on the target from below made poor progress.
            if !stepping && !bisecting {
                let closed_in = step_back.is_none()
                    && below.is_some_and(|(off, _)| off >= guess)
                    && landed.is_some_and(|(off, _)| off >= guess);
                if (hi - lo) <= span / 2 || closed_in {
                    poor_rounds = 0;
                } else if step_back.is_none() {
                    poor_rounds += 1;
                }
            }
        }

        // Final walk over what is left of the interval.
        let mut pos = lo;
        while pos < hi {
            match self.probe_from(pos, hi, wanted_serial, wanted_link)? {
                SeekProbe::Wanted {
                    off,
                    granule,
                    end,
                    bos,
                } => {
                    if landable(off, granule, bos) {
                        if seek_key.key_of(granule) > target_key {
                            break;
                        }
                        landed = Some((off, granule));
                    }
                    pos = end;
                }
                SeekProbe::EarlierLink { end } => pos = end,
                SeekProbe::LaterLink => break,
                SeekProbe::Nothing => {
                    // Nothing decisive within one probe's reach; keep
                    // going until the interval is exhausted.
                    pos = pos.saturating_add(SEEK_PROBE_SCAN_BYTES);
                }
            }
        }

        if landed.is_none() {
            // The target precedes the stream's first content page: the
            // best available answer is that first page.
            let mut pos = data_floor.unwrap_or(0);
            while pos < file_size {
                match self.probe_from(pos, file_size, wanted_serial, wanted_link)? {
                    SeekProbe::Wanted {
                        off,
                        granule,
                        end,
                        bos,
                    } => {
                        if landable(off, granule, bos) {
                            landed = Some((off, granule));
                            break;
                        }
                        pos = end;
                    }
                    SeekProbe::EarlierLink { end } => pos = end,
                    SeekProbe::LaterLink => break,
                    SeekProbe::Nothing => pos = pos.saturating_add(SEEK_PROBE_SCAN_BYTES),
                }
            }
        }

        let (landed_off, landed_granule) = landed.ok_or_else(|| {
            Error::unsupported(format!(
                "Ogg: no seekable page found for stream {stream_index}"
            ))
        })?;

        // Position the input on the page boundary and flush all buffered
        // demuxer state so playback resumes cleanly.
        self.input.get_mut().seek(SeekFrom::Start(landed_off))?;
        self.reset_after_seek();

        Ok(landed_granule)
    }

    fn metadata(&self) -> &[(String, String)] {
        &self.metadata
    }

    fn duration_micros(&self) -> Option<i64> {
        self.probe_duration();
        let micros = self.duration_micros.get();
        if micros > 0 { Some(micros) } else { None }
    }
}

/// Parse a Vorbis-comment payload. The input does NOT include any codec
/// magic prefix — the caller must strip it first. Appends (lowercase key,
/// value) pairs to `out`.
fn parse_vorbis_comment(buf: &[u8], out: &mut Vec<(String, String)>) {
    let mut i = 0usize;
    if buf.len() < 4 {
        return;
    }
    let vlen = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    i += 4;
    if i + vlen > buf.len() {
        return;
    }
    let vendor = String::from_utf8_lossy(&buf[i..i + vlen]).to_string();
    i += vlen;
    if !vendor.is_empty() {
        out.push(("vendor".into(), vendor));
    }
    if i + 4 > buf.len() {
        return;
    }
    let n = u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]) as usize;
    i += 4;
    for _ in 0..n {
        if i + 4 > buf.len() {
            break;
        }
        let clen = u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]) as usize;
        i += 4;
        if i + clen > buf.len() {
            break;
        }
        let entry = &buf[i..i + clen];
        i += clen;
        if let Some(eq) = entry.iter().position(|&b| b == b'=') {
            let key = String::from_utf8_lossy(&entry[..eq])
                .to_ascii_lowercase()
                .trim()
                .to_string();
            let value = String::from_utf8_lossy(&entry[eq + 1..]).trim().to_string();
            if !key.is_empty() && !value.is_empty() {
                out.push((key, value));
            }
        }
    }
}

/// Build initial codec parameters from a known identification packet.
fn guess_params(codec_id: &CodecId, first: &[u8]) -> Result<CodecParameters> {
    let mut p = match codec_id.as_str() {
        "vorbis" => CodecParameters::audio(codec_id.clone()),
        "opus" => CodecParameters::audio(codec_id.clone()),
        "flac" => CodecParameters::audio(codec_id.clone()),
        "theora" => CodecParameters::video(codec_id.clone()),
        "speex" => CodecParameters::audio(codec_id.clone()),
        _ => {
            let mut p = CodecParameters::audio(codec_id.clone());
            p.media_type = MediaType::Unknown;
            p
        }
    };

    // A malformed identification header degrades the stream description
    // (bare codec id, no rate / channels) instead of failing the whole
    // container: the other logical bitstreams of a multiplexed or
    // chained file are still perfectly readable.
    let parsed = match codec_id.as_str() {
        "vorbis" => parse_vorbis_id(&mut p, first),
        "opus" => parse_opus_id(&mut p, first),
        "speex" => parse_speex_id(&mut p, first),
        "flac" => parse_flac_id(&mut p, first),
        "theora" => {
            parse_theora_id_params(&mut p, first);
            Ok(())
        }
        _ => Ok(()),
    };
    if parsed.is_err() {
        let media_type = p.media_type;
        p = CodecParameters::audio(codec_id.clone());
        p.media_type = media_type;
    }
    Ok(p)
}

/// Populate video `CodecParameters` from a Theora identification header
/// (`docs/video/theora/Theora.pdf` §6.2).
///
/// Best-effort by design: a header that fails [`TheoraIdHeader::parse`]
/// leaves the parameters bare (codec id + media type only) rather than
/// erroring, so a hostile or truncated BOS packet degrades the stream
/// description instead of aborting the whole container open. The
/// dimensions reported are the *picture region* (`PICW`/`PICH` — what a
/// player displays), falling back to the coded frame size
/// (`FMBW`/`FMBH` × 16) when the picture region is zero-sized.
fn parse_theora_id_params(p: &mut CodecParameters, packet: &[u8]) {
    let Ok(id) = TheoraIdHeader::parse(packet) else {
        return;
    };
    let (w, h) = if id.picw > 0 && id.pich > 0 {
        (id.picw, id.pich)
    } else {
        (u32::from(id.fmbw) * 16, u32::from(id.fmbh) * 16)
    };
    p.width = Some(w);
    p.height = Some(h);
    p.frame_rate = Some(oxideav_core::Rational::new(id.frn as i64, id.frd as i64));
    // Spec Table 6.4: PF 0 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4 (1 reserved).
    p.pixel_format = match id.pf {
        0 => Some(oxideav_core::PixelFormat::Yuv420P),
        2 => Some(oxideav_core::PixelFormat::Yuv422P),
        3 => Some(oxideav_core::PixelFormat::Yuv444P),
        _ => None,
    };
    if id.nombr > 0 {
        p.bit_rate = Some(u64::from(id.nombr));
    }
}

fn parse_vorbis_id(p: &mut CodecParameters, packet: &[u8]) -> Result<()> {
    if packet.len() < 30 {
        return Err(Error::invalid("Vorbis identification header too short"));
    }
    // packet[0]=0x01, packet[1..7]="vorbis", packet[7..11]=version (must be 0).
    let version = u32::from_le_bytes([packet[7], packet[8], packet[9], packet[10]]);
    if version != 0 {
        return Err(Error::unsupported(format!(
            "unsupported Vorbis version {version}"
        )));
    }
    let channels = packet[11];
    let sample_rate = u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
    let _br_max = i32::from_le_bytes([packet[16], packet[17], packet[18], packet[19]]);
    let br_nom = i32::from_le_bytes([packet[20], packet[21], packet[22], packet[23]]);
    let _br_min = i32::from_le_bytes([packet[24], packet[25], packet[26], packet[27]]);
    if channels == 0 || sample_rate == 0 {
        return Err(Error::invalid("Vorbis ID header has zero channels or rate"));
    }
    p.channels = Some(channels as u16);
    p.sample_rate = Some(sample_rate);
    if br_nom > 0 {
        p.bit_rate = Some(br_nom as u64);
    }
    Ok(())
}

/// Decoded samples per channel at 48 kHz from the Opus TOC (RFC 6716
/// §3.1 Table 2 and §3.2.5). For multistream, the first stream suffices
/// because all streams in an Ogg packet have the same duration.
fn opus_packet_samples(packet: &[u8]) -> Option<i64> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    let samples = match config {
        0..=11 => [480, 960, 1920, 2880][(config & 3) as usize],
        12..=15 => 480 << (config & 1),
        _ => 120 << (config & 3),
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => i64::from(packet.get(1)? & 0x3f),
    };
    let total = frames * samples;
    (1..=5760).contains(&total).then_some(total)
}

/// Read the Opus **pre-skip** from an `OpusHead` identification packet.
///
/// `docs/audio/opus/rfc7845-ogg-opus.txt` §5.1 field 4: the pre-skip is a
/// 16-bit little-endian unsigned value at byte offset 10..12 of the header
/// (after the 8-byte `"OpusHead"` magic, the 1-byte version, and the
/// 1-byte output channel count). Returns `None` if `packet` is too short
/// to reach the field (a malformed or truncated header), in which case the
/// caller treats the stream as pre-skip-free.
fn opus_pre_skip(packet: &[u8]) -> Option<u16> {
    if packet.len() < 12 {
        return None;
    }
    Some(u16::from_le_bytes([packet[10], packet[11]]))
}

fn parse_opus_id(p: &mut CodecParameters, packet: &[u8]) -> Result<()> {
    if packet.len() < 19 {
        return Err(Error::invalid("Opus identification header too short"));
    }
    let channels = packet[9];
    let input_rate = u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
    p.channels = Some(channels as u16);
    // Opus always decodes to 48 kHz; "input_sample_rate" is informational.
    p.sample_rate = Some(if input_rate > 0 { input_rate } else { 48_000 });
    Ok(())
}

/// Parse the **Ogg/Speex identification header** (the first packet of a
/// Speex-in-Ogg logical bitstream) for `rate`, `nb_channels`, and `bitrate`.
///
/// Per the Speex manual §7.3 / table 7.1
/// (`docs/audio/speex/speex-manual.pdf`) the header is a fixed 80-byte
/// struct whose integer fields are all little-endian:
///
/// | offset | size | field                    |
/// |--------|------|--------------------------|
/// | 0      | 8    | `speex_string` (`"Speex "`)|
/// | 8      | 20   | `speex_version`          |
/// | 28     | 4    | `speex_version_id`       |
/// | 32     | 4    | `header_size`            |
/// | 36     | 4    | `rate`                   |
/// | 40     | 4    | `mode`                   |
/// | 44     | 4    | `mode_bitstream_version` |
/// | 48     | 4    | `nb_channels`            |
/// | 52     | 4    | `bitrate`                |
/// | 56     | 4    | `frame_size`             |
/// | 60     | 4    | `vbr`                    |
/// | 64     | 4    | `frames_per_packet`      |
/// | 68     | 4    | `extra_headers`          |
/// | 72     | 4    | `reserved1`              |
/// | 76     | 4    | `reserved2`              |
///
/// `bitrate` is informational and signed (the manual encodes a `-1`
/// "unknown" sentinel as the encoder's default); only a strictly-positive
/// value is surfaced. `nb_channels` other than 1 or 2 is clamped to a sane
/// 1/2 because Speex itself only supports mono and stereo, and a corrupt
/// field must not propagate an absurd channel count downstream.
fn parse_speex_id(p: &mut CodecParameters, packet: &[u8]) -> Result<()> {
    // We need to reach `nb_channels` (offset 48..52) at minimum; the full
    // 80-byte header is the norm but we read only the fields we surface.
    if packet.len() < 52 {
        return Err(Error::invalid("Speex identification header too short"));
    }
    let rate = u32::from_le_bytes([packet[36], packet[37], packet[38], packet[39]]);
    let nb_channels = u32::from_le_bytes([packet[48], packet[49], packet[50], packet[51]]);
    if rate == 0 {
        return Err(Error::invalid("Speex ID header has zero sample rate"));
    }
    p.sample_rate = Some(rate);
    // Speex is mono or stereo only (manual §7.3). Treat any other value as a
    // corrupt field and clamp rather than report e.g. 65535 channels.
    p.channels = Some(if nb_channels == 2 { 2 } else { 1 });
    if packet.len() >= 56 {
        let bitrate = i32::from_le_bytes([packet[52], packet[53], packet[54], packet[55]]);
        if bitrate > 0 {
            p.bit_rate = Some(bitrate as u64);
        }
    }
    Ok(())
}

/// Parse the **FLAC-in-Ogg mapping packet** (the first packet of a
/// FLAC-in-Ogg logical bitstream) for `sample_rate` and `channels`,
/// reading the embedded STREAMINFO block.
///
/// RFC 9639 §10.1 (`docs/audio/flac/rfc9639-flac.pdf`, Table 24) lays the
/// mapping packet out as `0x7F "FLAC"` (5) + 2-byte mapping version +
/// 2-byte BE header-packet count + `"fLaC"` (4) + a 4-byte metadata block
/// header + the 34-byte STREAMINFO block. STREAMINFO therefore begins at
/// packet offset 17.
///
/// Within STREAMINFO (RFC 9639 §8.2, Table 3) the fields are bit-packed
/// big-endian: `u(16)` min block size, `u(16)` max block size, `u(24)` min
/// frame size, `u(24)` max frame size — i.e. 10 bytes — then `u(20)` sample
/// rate, `u(3)` (channels − 1), `u(5)` (bits per sample − 1). The
/// rate/channel/depth triple is the 4 bytes at STREAMINFO offset 10
/// (packet offset 27): the top 20 bits are the sample rate, the next 3 are
/// channels − 1, the next 5 are bits-per-sample − 1.
fn parse_flac_id(p: &mut CodecParameters, packet: &[u8]) -> Result<()> {
    // STREAMINFO starts at offset 17; we need through its byte 13 (the
    // rate/channels/bps triple ends at STREAMINFO offset 14 == packet 31).
    const STREAMINFO_OFF: usize = 17;
    if packet.len() < STREAMINFO_OFF + 14 {
        // Not enough bytes for STREAMINFO's rate/channel/depth field; leave
        // the params unpopulated rather than erroring — the mapping packet
        // is otherwise well-formed and downstream FLAC decode still works
        // off the raw header packets in `extradata`.
        return Ok(());
    }
    let si = &packet[STREAMINFO_OFF..];
    // Bytes 10..14 of STREAMINFO hold sample_rate(20) | channels-1(3) |
    // bps-1(5) | high 4 bits of total-samples. Read 4 bytes big-endian.
    let packed = u32::from_be_bytes([si[10], si[11], si[12], si[13]]);
    let sample_rate = packed >> 12; // top 20 bits
    let channels = ((packed >> 9) & 0x07) + 1; // next 3 bits, stored as (n-1)
    if sample_rate != 0 {
        p.sample_rate = Some(sample_rate);
    }
    p.channels = Some(channels as u16);
    Ok(())
}

/// Build the per-codec setup blob ("CodecPrivate" in Matroska, "esds"-equivalent
/// in MP4, etc.) from the header packets gathered out of an Ogg stream.
///
/// - Vorbis / Theora: Xiph-laced concatenation of all 3 header packets
///   (id, comment, setup) — one count byte (N-1) + Xiph-style sizes for the
///   first N-1 packets + packets concatenated. This is the layout the
///   corresponding decoders consume via `parse_xiph_extradata`.
/// - Opus: just the OpusHead identification packet (OpusTags discarded).
/// - Anything else: concatenate the headers and let the codec sort it out.
fn build_codec_private(codec_id: &CodecId, packets: &[Vec<u8>]) -> Vec<u8> {
    match codec_id.as_str() {
        "vorbis" | "theora" if packets.len() == 3 => xiph_lace_three(packets),
        "opus" => packets.first().cloned().unwrap_or_default(),
        _ => packets.iter().flatten().copied().collect(),
    }
}

/// Xiph-lace three header packets into the single-blob extradata format used
/// by Vorbis and Theora in MP4/MKV (and consumed by our per-codec decoders).
fn xiph_lace_three(packets: &[Vec<u8>]) -> Vec<u8> {
    debug_assert_eq!(packets.len(), 3);
    let mut out = Vec::with_capacity(
        1 + packets[0].len() / 255
            + 1
            + packets[1].len() / 255
            + 1
            + packets.iter().map(|p| p.len()).sum::<usize>(),
    );
    out.push(0x02); // 3 packets - 1
    out.extend(xiph_lace_size(packets[0].len()));
    out.extend(xiph_lace_size(packets[1].len()));
    out.extend_from_slice(&packets[0]);
    out.extend_from_slice(&packets[1]);
    out.extend_from_slice(&packets[2]);
    out
}

fn xiph_lace_size(mut n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n / 255 + 1);
    while n >= 255 {
        v.push(255);
        n -= 255;
    }
    v.push(n as u8);
    v
}

/// Append one event to a damage ledger with bounded retention — the
/// free-function form of [`OggDemuxer::push_damage`], callable while a
/// disjoint field of the demuxer (e.g. a `state_by_serial` entry) is
/// mutably borrowed.
fn record_damage(
    events: &mut Vec<DamageEvent>,
    total: &mut u64,
    kind: DamageKind,
    byte_offset: Option<u64>,
    serial: Option<u32>,
    page_seq: Option<u32>,
) {
    *total += 1;
    if events.len() < MAX_DAMAGE_EVENTS {
        events.push(DamageEvent {
            kind,
            byte_offset,
            serial,
            page_seq,
        });
    }
}

#[cfg(test)]
mod granule_tests {
    use super::{granule_is_keyframe, opus_packet_samples, theora_frame_no};

    #[test]
    fn opus_duration_rejects_missing_or_impossible_toc_counts() {
        for packet in [&[][..], &[3], &[3, 0], &[3, 13], &[0xfb, 7]] {
            assert_eq!(opus_packet_samples(packet), None);
        }
        assert_eq!(opus_packet_samples(&[3, 0x80 | 12]), Some(5760));
        assert_eq!(opus_packet_samples(&[0xfa, 0]), Some(1920));
    }

    #[test]
    fn shift_zero_is_always_keyframe() {
        // Audio mappings declare granuleshift 0; every packet is a
        // random-access point.
        assert!(granule_is_keyframe(0, 0));
        assert!(granule_is_keyframe(1024, 0));
        assert!(granule_is_keyframe(i64::MAX, 0));
    }

    #[test]
    fn negative_sentinel_is_keyframe() {
        // The RFC 3533 §6 "-1" no-packet-finishes sentinel passes through as a
        // conservative random-access point (no granule-bearing packet is ever
        // delivered for it, but the helper must not under-report).
        assert!(granule_is_keyframe(-1, 6));
        assert!(granule_is_keyframe(-1, 0));
    }

    #[test]
    fn theora_shift_offset_zero_is_keyframe() {
        // shift = 6: keyframe iff the low 6 bits (offset since keyframe) == 0.
        // (0<<6)|0 == 0, (128<<6)|0 == 8192 -> keyframes.
        assert!(granule_is_keyframe(0, 6));
        assert!(granule_is_keyframe(8192, 6));
        // (0<<6)|30 == 30, (64<<6)|32 == 4128 -> inter frames.
        assert!(!granule_is_keyframe(30, 6));
        assert!(!granule_is_keyframe(4128, 6));
    }

    #[test]
    fn degenerate_shift_is_keyframe_not_overflow() {
        // shift >= 63 leaves no room for a keyframe index; treat as a
        // random-access point rather than overflowing the 1<<shift mask.
        assert!(granule_is_keyframe(123, 63));
        assert!(granule_is_keyframe(123, 64));
    }

    #[test]
    fn keyframe_decision_agrees_with_frame_extraction() {
        // A frame is a keyframe exactly when its absolute frame number equals
        // the keyframe index it counts from, i.e. its offset half is zero.
        for shift in [1u32, 4, 6, 10] {
            for kf in [0i64, 1, 5, 200] {
                let mask = (1i64 << shift) - 1;
                for off in [0i64, 1, mask] {
                    let g = (kf << shift) | off;
                    let is_kf = granule_is_keyframe(g, shift);
                    assert_eq!(is_kf, off == 0, "g={g} shift={shift}");
                    if is_kf {
                        // The keyframe's absolute frame number is the kf index.
                        assert_eq!(theora_frame_no(g, shift), kf);
                    }
                }
            }
        }
    }
}
