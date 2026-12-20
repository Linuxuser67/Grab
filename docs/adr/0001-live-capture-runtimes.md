# ADR 0001: HLS/DASH runtime crates for live capture

Status: accepted (2026-12-20)

## Context

The rust-broadcast workspace ships sans-IO engines on top of the playlist
parsers Grab already uses (`broadcast-hls`, `broadcast-dash`):
`hls-runtime` (playback client + live origin), `dash-runtime` (DASH client
and live-origin ingest), `dvr-runtime` (on-disk DVR archive) and
`buffering-runtime` (playout buffer controller). This ADR records whether
Grab's live-capture engine should adopt any of them.

Grab's capture engine, as it exists today, owns:

- a durable per-rendition journal: a local VOD media playlist plus a
  provenance stamp, restored on resume with segment identities,
  discontinuity epochs, part/parent reconciliation and a bounded byte
  budget (`HlsLiveAccumulator`);
- growing destination parts: AES-128 decrypt-and-append in place, retired to
  the staged playlist on failure, with finish and unrecoverable markers so a
  retry finalizes instead of resuming;
- source polling with blocking reload, delta updates, rendition reports and
  guarded child hosts;
- cross-rendition discontinuity timeline validation and FFmpeg
  finalization.

## Options considered

**hls-runtime 0.18.2 / dash-runtime 0.9.2.** Their clients are
playback-oriented: they demux segments through `transmux`/`isobmff` into
samples, keep in-memory session state, and assume a consumer that plays the
output. Grab records to disk, must survive restarts mid-window, and needs
byte-exact staging names. Adopting either would replace the durable journal,
not just the polling loop, and would pull `transmux`, `isobmff`,
`media-plane` and `mpeg-ts` into Grab's graph for capture metadata Grab
already has.

**dvr-runtime 0.3.2.** The closest conceptual match: it owns an on-disk DVR
format (one period per media file indexed by an HLS EVENT playlist with
`EXT-X-BYTERANGE` records), plans storage operations and commits only when
the host reports them done. But its format is the crate's own, not Grab's
stamped VOD journal, and its period rolling is origin-centric (DVB EIT,
programme changes). Adopting it would break resume compatibility for
existing staged captures and require a journal migration.

**buffering-runtime 0.7.1.** Decides when a *player* should start, pause and
resume from delivery jitter and stall memory. Grab renders nothing; there
is no playout to control.

## Decision

Do not adopt any runtime now. Keep Grab's capture engine, journal format
and finalization Grab-owned.

Revisit `dvr-runtime` only as part of a deliberate journal v3 design with a
migration path for existing staged captures (its plan/execute storage model
and period-rolling rules are worth borrowing then). Reassess
`hls-runtime`/`dash-runtime` only if Grab ever gains playback of captured
media. `buffering-runtime` stays out of scope.

## Consequences

- No new dependencies or architecture change; the existing capture tests
  remain the contract.
- The evaluation is recorded, so a later proposal must argue against it
  explicitly rather than re-litigating from scratch.
