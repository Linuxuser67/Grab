# DASH roadmap

This file is the current plan for Grab's native DASH support. It supersedes the
DASH phases in [native-stream-roadmap.md](native-stream-roadmap.md), which keep
their historical record. Like every native path, DASH reuses Grab's ordered
resource writer, destination-side parts, XDG staging, checkpoint journal, resume
validation, guarded HTTP clients and final publication; no separate downloader
is introduced.

## Supported now

- **Presentation shapes**: static single- and multi-Period, dynamic single- and
  multi-Period live capture, Period continuity, and initialization changes at
  Period boundaries or within a Period.
- **Addressing**: `SegmentTemplate` (static, dynamic and LL-DASH with
  availability offsets), `SegmentList` (static; dynamic with
  `SegmentTimeline`, `@duration`, `@startNumber`, `presentationTimeOffset` and
  `@r` repeats), and `SegmentBase` (plain whole-file and indexed `SIDX`
  expansion from an inline `indexRange` or a separate `RepresentationIndex`),
  including byte ranges and initialization maps.
- **Selection**: video/audio/subtitle identities, roles, labels, language,
  essential properties, trick-mode filtering, default audio/subtitle flags, and
  inherited `RequestParam` query parameters.
- **Network**: `Location` refresh with stale `publishTime` rejection, direct and
  network `UTCTiming`, one-shot browser-fingerprint retry for manifests,
  resources, direct transfers and the direct-resource probe, one shared lookup
  deadline, and a capped HLS probe prefix.
- **Containers**: MP4 and MPEG-TS; WebM is muxed as Matroska (static
  single-Period presentations and low-latency live captures).
- **Subtitles**: fragmented-MP4 WVTT and STPP extraction within their bounded
  profiles, plus bounded WebM/Matroska `S_TEXT/WEBVTT` extraction (static
  single-Period presentations; other Matroska subtitle codecs stay on fallback).
- **Content steering**: deliberately ignored. The presentation's own BaseURL is
  authoritative; steering only reprioritizes redundant pathways for playback.
- **Bitstream switching**: deliberately ignored. `BitstreamSwitching` /
  `@bitstreamSwitching` only signals that Representations in the set share an
  initialization and can be switched; it does not change how one selected
  Representation is downloaded.

## In review

- **XLink**: merge linked `Period` and `AdaptationSet` elements through the
  guarded client, honour `resolve-to-zero`, and bound depth, link count, bytes
  and one deadline before the normal dual-pass pipeline runs.

## Next, in priority order

### 1. MPD Patch (`PatchLocation`)

Fetch the bounded patch document and apply its add/replace/remove operations to
the MPD, then re-parse. Reuse the merge-then-reparse machinery XLink needs.
Acceptance: a patched MPD plans like the equivalent full MPD; unknown
selectors, cycles, oversized patches and failed fetches fall back instead of
guessing.

### 2. Index addressing completion

- `SegmentTemplate@index` through the existing `SIDX` expansion.
- `BaseURL@byteRange` as a whole-file ranged resource.

Acceptance: ranged index requests validate `Content-Range` like every other
native resource; absent or malformed indexes stay on fallback.

### 3. EventStream chapters

Derive chapter and ad markers from SCTE-35 `EventStream` events, mirroring the
HLS date-range chapters. An earlier attempt was closed; revive or redo it only
after deciding why it was closed. Acceptance: events with and without duration,
`presentationTimeOffset` and timescale mapping, and inert unknown schemes.

### 4. Broader subtitles

Extend native subtitle handling beyond the current WVTT/STPP profiles, for
example Matroska subtitle tracks from WebM presentations and additional sidecar
formats. Acceptance: unchanged muxing for existing profiles, bounded parsing
for new ones, and fallback for unsupported layouts.

### 5. Long tail

- `Preselection`/`Subset` selection (`preselectionComponents`).
- `SegmentURL@indexRange` / `SegmentList@indexRange`.
- `SegmentSequenceProperties` (`@k`, `@endSubNumber`).

Each item earns support only with a real-world fixture and a bounded plan;
otherwise it stays on fallback.

### 6. Representation-level roles

Blocked upstream: the broadcast-dash model does not carry `Role` on
`Representation`. Grab can add this after the crate exposes it.

## Not planned

- **DRM/CENC/CDM**: shelved. No native decryption, user-supplied keys, license
  acquisition or CDM integration.
- **Content steering**: ignored by policy, pinned by a test.

## Rules for every item

Keep every manifest, index, resource-count and byte input bounded. Use one
deadline shared with the lookup so retries cannot delay it. Reject malformed,
unsupported, encrypted or ambiguous structures to yt-dlp rather than guessing
at byte offsets or media continuity. Go through the guarded HTTPS client and
keep the existing staging, journaling, resume identity and destination
publication. Every phase ships tests with its change.
