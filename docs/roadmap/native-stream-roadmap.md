# Native stream implementation roadmap

This roadmap evolves Grab's native HLS/DASH support while retaining the existing
resource writer, destination-side `.part` files, XDG staging, checkpoint journal,
resume validation, bounded streaming HTTP client, URL-host guards, and final
publication path. Parser and media-format crates should be reused where they
provide a maintained, typed API; protocol planning and download lifecycle remain
owned by Grab.

## Constraints

- Static HLS segments remain sequential.
- Do not add automatic retries to native HLS or DASH transfers.
- Do not replace Grab's resource staging, ordered writer, journal, recovery, or
  destination publication with another downloader's temporary-file scheme.
- Keep all manifest, index, resource-count, and byte-size inputs bounded.
- Reject malformed, unsupported, encrypted, or ambiguous structures to yt-dlp
  rather than guessing at byte offsets or media continuity.
- Every new addressing mode must use Grab's existing byte-range response
  validation, per-origin host guard, staging writer, and resume identity.

## Native HLS supported profile

The native HLS path covers multivariant master playlists with selectable video
variants and external audio/subtitle renditions; static VOD and EVENT media
playlists; ordinary non-low-latency live capture; MPEG-TS and fragmented-MP4
media with initialization maps; explicit and valid implicit byte ranges;
discontinuities; and identity AES-128 keys (including key rotation and
`METHOD=NONE` resets). Master-playlist `EXT-X-SESSION-KEY` hints are accepted
only for AES-128 with an explicit or implicit identity key format; Grab never
fetches or substitutes these hints for the selected media playlist's
authoritative `EXT-X-KEY`.

When a selected variant uses a separate audio rendition, Grab passes the
video and audio media playlists as separate FFmpeg inputs and uses `-copyts`
for both. Without it, FFmpeg rebases each input independently and can erase
an intentional source timestamp offset. The same option is used when the static
destination-part fast path supplies raw concatenated rendition tracks. Program
date-time metadata remains in the local media playlists; it is not treated as
an instruction to rewrite media timestamps.

HLS ad-insertion metadata is not used to filter content. `EXT-X-CUE-OUT`,
`EXT-X-CUE-OUT-CONT`, `EXT-X-CUE-IN`, OATCLS-SCTE35 and asset markers are
inert while planning native media resources: every listed media segment remains
in the fetch plan and the local FFmpeg playlist. The regenerated local playlist
does not promise to preserve the original opaque cue metadata. DASH SCTE-35
event metadata is likewise not used to reject or remove media segments.

HLS caption and subtitle handling follows the media representation:
CEA-608 (`CC1`–`CC4`) and CEA-708 (`SERVICE1`–`SERVICE63`) are declared
through closed-caption rendition groups but remain in-band with the video
segments, so the native finalizer keeps them with the copied video stream.
External WebVTT text playlists retain the text-to-`mov_text` MP4 path and the
existing SRT sidecar fallback. Subtitle playlists with `EXT-X-MAP` are
treated as fMP4 regardless of their subtitle sample entry: the original
subtitle codec is stream-copied into MP4, or kept in an MP4 sidecar when the
selected output container cannot represent that fMP4 track. This avoids
forcing IMSC1 text or CMAF WVTT through an SRT decoder. Live external HLS
subtitle renditions are captured alongside the media: their playlist reloads
through the same live journal, normalized WebVTT cues are appended to a
bounded sidecar for standard playlists, and LL-HLS subtitle parts stay in the
staged playlist consumed at finalization. In-band closed captions remain part
of the live video stream.

HLS master previews do not fetch selected child playlists a second time just
to choose an output suffix, because child URLs may be one-shot. Instead, Grab
chooses MP4 only when the selected variant's CODECS declaration contains
recognized MP4 sample-entry families and any referenced separate audio or
subtitle group has a declared compatible codec. Missing or unknown codec
metadata retains the MKV
default. CODECS describes codec formats, not whether child segments use fMP4
or MPEG-TS, so this is a conservative mux-compatibility decision rather than
a claim that the master playlist identifies the segment container.
The current sample-entry allowlist is limited to codec tags supported by the
app's minimum FFmpeg MP4 muxer: AVC/HEVC (including `dvh1`), AV1 and VP9
video; AAC, AC-3/E-AC-3, ALAC and FLAC audio; and IMSC1/TTML (`stpp`)
subtitles. fMP4 WebVTT (`wvtt`) remains outside the MP4 allowlist because the
minimum FFmpeg MP4 muxer does not register that sample entry.
Less common or unsupported identifiers, including unknown sample types,
remain on the MKV fallback rather than being guessed as MP4-compatible.

This is a deliberately bounded profile, not a claim of support for every HLS
extension. Genuinely unrecognized tags are ignored as required by RFC 8216
Section 6.3.1; recognized but unsupported semantic tags and unsupported
resource-affecting extensions fall back to yt-dlp. This includes
VIDEO groups with unmatched variant references or more than one URI-less
member, non-identity or mixed KEYFORMAT encryption contexts (the native key
model supports identity AES-128 only), and extensions with unmet REQ-prefixed
attributes. Unknown EXT-X-MEDIA TYPE values are deliberately rejected rather
than discarded: they can affect rendition-group semantics and must not be
silently omitted from selection. Complete static VOD/EVENT playlists may omit
well-formed EXT-X-GAP segments from the local resource plan only when their
encryption IV semantics remain stable. Live snapshots omit gap segments
while keeping source-sequence staging names, so sliding windows reconcile
across gaps; a snapshot whose every segment is a gap still fails planning.
Completed LL-HLS playlists omit gap parts while keeping source part
indexing. Live LL-HLS snapshots retain gap segments/parts as EXT-X-GAP
journal units in the staged playlist (no fetched resource), keeping unit
contiguity across snapshots and restarts.

Mainstream Apple codec metadata is retained on selected variants: H.264
(avc1), HEVC (hvc1), AAC-LC (mp4a.40.2), E-AC-3 (ec-3) and AC-3
(ac-3) identifiers remain available for stream selection and profile
verification. VIDEO-RANGE accepts the Apple SDR, HLG and PQ values; unknown
values fall back instead of being silently discarded. Variants declaring HDCP-LEVEL other than
NONE, or a zero BANDWIDTH, are skipped during master planning; the
master falls back only when no usable variant remains. Native finalization uses
FFmpeg stream copy and does not transcode unsupported codecs. FFmpeg/ffprobe
integration fixtures cover AVC/AAC SDR, HEVC/E-AC-3 PQ and AVC/AC-3 fallback
when the corresponding encoders are present on the test host. This matrix does
not claim Dolby Vision, AV1, or spatial-video verification.

For complete HLS presentations, `EXT-X-START` is a playback hint: all listed
segments are retained and the hint is omitted from the local playlist. In an
ordinary live window a negative `TIME-OFFSET` is applied as the join point:
leading window segments are skipped and the discontinuity sequence is rebased
to the first kept segment. LL-HLS keeps the full advertised window (below).
`EXT-X-CONTENT-STEERING` is ignored: Grab does not fetch the steering
manifest, select a Pathway, or apply pathway-driven host or URI rewriting.
The variants a master advertises are downloaded directly as listed, which
is the correct semantics for a recorder (steering only reprioritizes
redundant pathways for playback). Variants differing only by pathway
collapse to the first advertised URI; if that pathway is dead the
download fails instead of switching pathways like a steering client.
Media-playlist NAME/VALUE and QUERYPARAM variable substitution is supported
for ordinary HLS and LL-HLS. Master-playlist
NAME/VALUE and QUERYPARAM variables are expanded in variant and rendition
URIs. Child media playlists may import explicitly named parent variables with
EXT-X-DEFINE:IMPORT; the selected variable scope is carried through video,
audio, subtitle, and LL-HLS reload planning. Undefined imports, duplicate
definitions, and unsupported IMPORT attributes remain on yt-dlp fallback.
I-frame-only media playlists, non-identity
session-key formats, all SAMPLE-AES key methods, and unsupported encryption
remain on fallback. Identity AES-128 keys in ordinary HLS continue to use the
existing bounded key-resource path; no license or CDM acquisition is added.

Deliberate RFC 8216 deviations in the native path:

- Native intake is HTTPS-only. Plain-HTTP HLS (which RFC 8216 requires
  clients to support) and URLs with userinfo stay on the yt-dlp fallback;
  this is a deliberate credential/MITM posture, not an oversight.
- Under-declared `EXT-X-VERSION` values are tolerated (a playlist declaring
  version 3 but carrying `EXT-X-MAP` is still planned, and the local
  playlist is rewritten at the computed minimum version). Versions above 13
  are rejected by the native planner.
- An `EXT-X-MAP` `BYTERANGE` without an explicit offset is rejected; the
  implicit-offset definition only covers media segments.
- Live reload scheduling caps the effective target duration at 60 s for
  poll/stall decisions, so for very long segments Grab may poll sooner than
  RFC 8216 Section 6.3.4's minimum wait. The unchanged-playlist interval
  remains one-half of the (capped) target duration.
- Packed-audio renditions are outside the supported profile except ADTS
  AAC, MP3, AC-3, and E-AC-3 segments, which FFmpeg demuxes by URL
  extension. No ID3 PRIV first-sample timestamp handling is implemented.

## Native Low-Latency HLS supported profile

LL-HLS media playlists are parsed with broadcast-hls; Grab retains ownership of
network requests, per-origin guards, part scheduling, staging, recovery, and
FFmpeg finalization. Confirmed EXT-X-PART resources are recorded as stable
(media sequence, part index) units. A complete parent segment is recognized
as closure of already captured parts only when the part indexes begin at zero,
remain contiguous, and their durations and initialization map match the parent.
An initialization map remains active across segments and snapshots.

Blocking reload uses _HLS_msn and, only when an open part index exists,
_HLS_part. Delta updates use _HLS_skip=YES only when CAN-SKIP-UNTIL is
advertised; SKIPPED-SEGMENTS advances the first visible media sequence, and
the omitted prefix must be covered by the committed capture before new media is
accepted. Sliding windows retain stable part identities. A single failed
blocking request is not retried in-place; the normal next-poll schedule resumes
capture. Preload hints remain speculative and are not fetched until the part is
confirmed in a later playlist. LL-HLS `EXT-X-PROGRAM-DATE-TIME` anchors are
retained on the first captured unit of each closed or open segment; malformed
or unanchored date-time tags fall back rather than being dropped. Native LL-HLS
enforces the draft minimum `PART-HOLD-BACK >= 2 * PART-TARGET` (Apple's
authoring profile recommends three Part Targets). Single-init fMP4 live
tracks (one staged EXT-X-MAP, no encryption) also write destination parts
during capture — init first, then committed parts in order — like plain
MPEG-TS tracks, so the destination file grows while recording; a
mid-capture init-map change ends capture and finalizes from the completed
destination parts instead of publishing a partial part.

Grab does not implement the Appendix C Age-header tune-in algorithm: the
first plain fetch plus the first blocking successor request reconciles CDN
staleness without it. Without CAN-BLOCK-RELOAD, LL-HLS polls run at Part
Target cadence rather than the Section 6.4 target-duration regime.
Rendition-report attributes follow HLS2's omission rule: an omitted LAST-MSN
is inferred from the carrying playlist's last unit (Grab conservatively uses
its last committed unit), an explicit LAST-PART is still honored, and an
inferred target is only used when it is ahead of the peer's committed unit.
LL-HLS delivery runs over HTTP/1.1 (the reqwest
http2 feature is disabled); the Appendix B HTTP/2 priority profile is not
required for recording.

This LL-HLS profile remains deliberately bounded. The first captured part must
be independently decodable (or covered by EXT-X-INDEPENDENT-SEGMENTS).
CMAF part capture without a known EXT-X-MAP, unsupported encryption
for partial/delta LL-HLS (complete segment playlists without parts can use the
ordinary AES-128 path), incomplete continuity, a gap parent that still carries
parts, and unknown required attributes remain on yt-dlp fallback. GAP segments
without parts, and GAP parts, are retained as EXT-X-GAP journal units in
live snapshots and omitted from completed playlists. Ad-insertion markers and
`EXT-X-DATERANGE` are inert metadata: they never remove or retime media.
EXT-X-START is treated as a playback-position hint: LL-HLS recording retains
the full advertised live window rather than trimming media units to that hint.
Mapless parts are identified from playlist structure and passed to FFmpeg
as part of the completed assembled transport stream; Grab does not inspect
transport packets per resource. Native LL-HLS does not strip ad markers or
schedule ad-marked media. DRM, license acquisition, and CDM support remain
unplanned.

LL-HLS reconciliation keeps an incremental unit-position and per-media-sequence
part-run index. Normal polls verify only resources in the current playlist
snapshot; a full staged-resource integrity pass runs on restoration, every
60 seconds during capture, and on an ENDLIST snapshot. The part-aware recording
limit is 250,000 units, with the existing 32 MiB local-playlist serialization
limit still applying. A delta update that no longer overlaps the committed tail
is rejected and the already captured prefix is preserved; expired source media
is never silently skipped.

## Native Low-Latency DASH supported profile

> Current DASH status and plan: [dash.md](dash.md).

The LL-DASH path reuses broadcast-dash for typed MPD parsing and Grab's existing
dynamic SegmentTemplate planner, guarded HTTP client, streamed resource writer,
staging, live journal, recovery, and FFmpeg finalization. No separate DASH
downloader is introduced.

The supported profile is a dynamic MPD with HTTPS SegmentTemplate
addressing, an explicit MP4 or WebM audio/video MIME type, and an optional
initialization resource. Both single-Period and multi-Period presentations
are accepted: a Period boundary starts a new journal epoch, and each Period
keeps its own initialization generation. SegmentTemplate availability
attributes use normal inheritance: a value on a lower-level SegmentTemplate
overrides the inherited value. Availability offsets must be finite; a
negative offset moves a segment's
availability edge later and is applied with saturating arithmetic. The expanded
resource window is bounded by the existing DASH segment-count and recording
byte limits. SegmentTemplate availabilityTimeComplete=false requires an
explicit MP4 or WebM audio/video MIME type; without a positive offset the
segments stay incomplete and are read with Grab's bounded streaming transfer.
The Initialization element is optional for self-describing fMP4 or
WebM/Matroska media, while MPEG-TS and other ambiguous shapes stay on fallback.
WebM media is appended to the same journal and demuxed as Matroska at
finalization; complete or multi-Period WebM stays on fallback. The effective
offset is evaluated against every refreshed MPD without making representation
identity depend on the current offset or segment-duration window. Existing
policy-sensitive live keys are accepted as migration aliases, and restored
capture state is rewritten using the policy-independent key.

Grab streams the HTTP response body as it arrives into its owned staging
.part file. For LL-DASH, initialization is fetched first, then available media
segments are requested oldest-first with one active request per rendition.
This drains the retained backlog before waiting for progressively delivered
tail segments, avoiding time-shift-window starvation. The live journal commits
a segment only after its full response has completed and retains presentation
order regardless of fetch order. A stopped or interrupted in-progress
response is not treated as committed media; a later resume starts that segment
request again. Native transfers still have no automatic retries.

Finite BaseURL availabilityTimeOffset values are summed across MPD,
Period, AdaptationSet, and Representation levels for dynamic SegmentTemplate
and the bounded dynamic SegmentList profile. Infinite or overflowing offsets,
static offsets, BaseURL availabilityTimeComplete=false, and unsupported BaseURL
metadata remain on yt-dlp fallback. Static LL-DASH, indexed SegmentBase, and
static SegmentList extensions beyond the existing explicit-resource profile
also remain on fallback. Static SegmentList presentationTimeOffset is applied to the
track timestamp mapping; dynamic SegmentList PTO remains on fallback. Dynamic
SegmentList is limited to a single MP4 Period with a separate initialization
resource, a zero-origin explicit SegmentTimeline containing one entry per
SegmentURL, default startNumber, contiguous equal-duration segments, and a
bounded live window. Sliding lists with non-default startNumber, implicit
timeline times, repeats, gaps, variable durations, missing initialization, or
non-MP4 tracks remain on fallback. Resource windows that exceed the planner
limits, DRM, and unsupported addressing also remain on yt-dlp fallback. Unknown
or conflicting presentation semantics are not silently stripped.

## Phases

### 1. Static DASH single-file SegmentBase — implemented

Support a static single-period MP4 representation addressed by a plain
`SegmentBase` `BaseURL` with no index. The whole media file is downloaded and
non-zero `SegmentBase@presentationTimeOffset` values are retained for per-track
timestamp alignment during finalization.

Indexed `SegmentBase` (`indexRange`/`indexRangeExact`, `Initialization`
children, and `RepresentationIndex`) remains on yt-dlp fallback.

### 2. Static multi-period DASH — implemented

Model each Period as an explicit sub-plan with independent inherited
BaseURL/addressing/timing. Create stable identities that include period identity
and addressing, and preserve period order for track assembly. Handle initialization
changes at Period boundaries explicitly; do not concatenate incompatible
initialization sections into one track. Keep unsupported transitions on yt-dlp
fallback.

Acceptance: ordered multi-period video/audio plans, period-local initialization,
time/byte-range validation, representation selection stable across MPD reorder,
and fixtures covering discontinuities and differing codec/init metadata.

### 3a. Fragmented-MP4 WVTT extraction — implemented bounded profile

The selected static DASH WVTT representation is assembled through the existing
destination-part writer, then decoded separately from DASH planning and FFmpeg
muxing. Use mp4box sample tables for sample offsets and presentation timestamps.
Preserve WebVTT cue identifiers, settings, and payloads; normalize cue times to
a private WebVTT staging file. FFmpeg remains responsible for sidecar conversion
and embedded output.

The initial timestamp mapping is intentionally limited to a single zero-origin
Period using SegmentTemplate with no presentation-time offset. Non-zero Period
starts, non-zero presentation-time offsets, multi-Period presentations, other
addressing modes, edit lists, malformed or unsupported sample boxes, and
explicit cue-time extensions remain on yt-dlp fallback. Bound the assembled
track to 64 MiB, fragment sample count to 50,000, individual samples to 256 KiB,
total sample payload to 48 MiB, cue count to 50,000, cue text to 12 MiB, and
normalized output to 16 MiB. Empty cues are ignored; an entirely empty subtitle
track does not block media finalization.

Acceptance: parser tests for cue box parsing, timestamp normalization, empty
cues, malformed boxes, bounds, timestamp eligibility, and sidecar/embedded
FFmpeg handling.

### 3b. Fragmented-MP4 STPP extraction — implemented bounded profile

The selected static DASH STPP representation uses the existing destination-part
writer and is parsed with the project's existing mp4box and quick-xml
dependencies. STPP sample entries must declare the supported TTML namespace,
the subtitle handler must be subt, and the track must contain one fragmented
STPP sample description. Tracks with edit lists, subsample resources, auxiliary
MIME types, or unsupported sample-entry extensions remain on yt-dlp fallback.

TTML timing is accepted only with media timeBase (the TTML default when the
attribute is absent). Cue times are interpreted on the track presentation
timeline, not relative to the containing sample or DASH segment. Each sample's
document is clipped to its MP4 presentation interval [PTS, PTS + duration);
adjacent repeated cues are coalesced. The accepted XML subset is limited to
untimed, zero-origin body/div containers; plain p text with optional span and
br children; and begin/end/dur expressed as millisecond-accurate clock-time or
h, m, s, and ms offset-time. Empty documents are valid. TTML styling, regions, non-empty head metadata, external images,
inherited/container timing, sequential time containers, frame/tick/wallclock
expressions, CDATA, custom entities, and unsupported XML constructs remain on
yt-dlp fallback. An absent or empty head is accepted; non-empty head content is
rejected rather than silently discarded. The native parser does not attempt to
render TTML layout or styles.

Bounds: assembled track 64 MiB; 50,000 samples; 256 KiB per sample; 48 MiB
total sample payload; 16 KiB sample-entry metadata; XML depth 32 and 20,000
elements per document; 50,000 cues; 12 MiB cue text; 16 MiB normalized output.
FFmpeg continues to consume the normalized WebVTT sidecar for sidecar and
embedded subtitle finalization.

Acceptance: tests for sample timeline clipping and duplicate sample snapshots,
timeBase and time-expression validation, namespace/element restrictions,
whitespace/entities, malformed or oversized XML, sample and output bounds,
and unchanged WVTT and FFmpeg finalization paths.

### 4. Explicit-key and DRM expansion — shelved

This phase is shelved and is not part of the native-stream completion PR. No
native DASH CENC/CBCS decryption expansion, user-supplied CENC keys, license
acquisition, Widevine/PlayReady device-file support, or CDM integration is
included. Shelving this phase adds no native DRM path.

### 5. DASH presentation-time offsets — implemented bounded profile

Static `SegmentTemplate` and `SegmentBase` `presentationTimeOffset` values are
converted using each representation's timescale and Period start, then applied
to that track's FFmpeg input with `-itsoffset`. Video and audio are offset
independently; a non-zero Period start with zero PTO is handled by the same
mapping. Zero-origin tracks omit the FFmpeg option and retain the existing
finalization argument sequence. Static `SegmentList@presentationTimeOffset`
uses the same per-track mapping. Dynamic non-zero PTO remains on yt-dlp
fallback. Existing single-Period dynamic Period-start handling is unchanged
and does not receive the new static mux offsets.

Multi-Period template sources must produce one identical effective timestamp
offset across all Periods; otherwise the planner rejects the presentation.
WVTT/STPP normalization retains its zero-origin restriction and falls back when
the selected subtitle track cannot be mapped without a separate timestamp
transformation.

Acceptance covers per-representation video/audio offsets, Period-start
mapping, SegmentBase and static SegmentList PTO, zero-origin behavior, and
FFmpeg/ffprobe validation that independently offset video and audio start within
one video frame.

### 6. Broader DASH index addressing — evaluated, not implemented

Indexed `SegmentBase` addressing (`indexRange`/`indexRangeExact`,
`Initialization` children, and `RepresentationIndex`) remains on yt-dlp
fallback. Native DASH downloads only a plain single-file `SegmentBase` without
an index.

`BaseURL@byteRange` remains unsupported. ISO/IEC 23009-1 Annex E defines it
as an alternate byte-range URL template for regular GET requests when HTTP
partial GET is unavailable or not honored. Grab deliberately does not retry a
failed native resource request or add an alternate request path, so this
fallback-only optimization is not implemented. Ordinary DASH byte ranges
continue to use Grab's strict HTTP Range and Content-Range validation.

### 7. Dynamic DASH SegmentList — implemented bounded profile

Dynamic SegmentList is supported only for a single MP4 Period with a separate
initialization resource, a zero-origin explicit SegmentTimeline containing one
entry per SegmentURL, default startNumber, contiguous equal-duration segments,
and a bounded live window. Segment sequence numbers are derived from the
zero-origin timeline, allowing the existing live journal to detect missing or
changed resources across MPD refreshes.

Sliding lists with non-default startNumber, implicit timeline times, repeats,
gaps, variable durations, duration-mode addressing, non-zero
presentationTimeOffset, SegmentList-level availabilityTimeComplete,
eptDelta/pbDelta, missing initialization, non-MP4 tracks, and other unsupported
SegmentList addressing remain on yt-dlp fallback. Finite SegmentList-level
availabilityTimeOffset values use normal inheritance, with a lower-level value
overriding its parent. Finite BaseURL-level availabilityTimeOffset values are
summed across MPD, Period, AdaptationSet, and Representation levels; the two
effective offsets are added for the bounded dynamic profile. No automatic
native transfer retries are introduced.

Acceptance covers explicit timeline mapping, time-shift window selection,
stable sequence identity, initialization identity, and conservative rejection
of ambiguous or unsupported timeline forms.

