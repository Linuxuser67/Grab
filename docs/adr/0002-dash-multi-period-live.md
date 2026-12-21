# ADR 0002: dynamic multi-Period DASH capture

Status: proposed (2026-12-21)

## Context

Grab rejects a dynamic MPD with more than one Period (`manifest_dash.rs`
requires exactly one) and its live state treats an initialization change
after media was captured as a continuity loss. Long-running live services
switch Periods (ad breaks, source changes, DRM-free resets), so a capture
currently ends or falls back when one appears.

The broadcast-dash model already exposes everything needed: per-Period
`start`/`duration`, `xlink`/`imported_mpd`, adaptation sets with their own
`SegmentLayer` and initialization, `EventStream`s, and the MPD-level
`availabilityStartTime`, `publishTime` and `Location`. Grab's live manager
already has staging, checkpoints, recovery, segment identities,
discontinuity epochs and init-map provenance.

## Decision drivers

- Never append incompatible media epochs blindly (timestamps, init, codec).
- Reuse the existing journal and recovery instead of a second manager.
- Bounded memory and disk: a live service may add many Periods.
- Keep the single-Period behavior byte-identical.

## Design

1. **Period identity.** Key a Period by its `@id` when present, else by its
   presentation start. A refresh matches periods across MPD reloads by that
   key; a period whose start moves is a new period (never a silent edit).
2. **Period epochs.** Each matched period keeps an epoch counter on the
   journal. A transition to a new period increments the accumulator's
   discontinuity sequence exactly like a source discontinuity, so the local
   playlist stays a single continuous timeline with explicit breaks.
3. **Initialization generations.** The init resource is part of the period
   identity. A period whose init changes under the same key is a reset and
   retires the destination part to the staged playlist (the existing
   provenance rules apply), never an in-place append.
4. **Representation identity.** Stable video/audio representation keys are
   tracked per period; a refresh may select a different representation only
   at a period boundary, and the selected key must still match the queued
   selection.
5. **Expiry.** Periods that leave the availability window are finalized from
   the journal, and their resources are released; a bounded number of
   periods is retained (oldest first out).
6. **Refresh source.** The refresh uses `Location` when advertised and
   ignores a `publishTime` that is not newer (landed in #1691).
7. **Finalization.** FFmpeg consumes the journal, which already carries the
   discontinuities, so no new finalizer path is needed; the cross-rendition
   timeline check must accept epoch matches across period boundaries.

## Consequences

- The journal format does not change: period boundaries are ordinary
  discontinuities with an epoch bump.
- Existing single-period tests must stay green; new fixtures cover a period
  switch mid-capture, an init change, a period expiring, and a resume across
  a boundary.
- Out of scope: xlink-resolved and imported periods, multi-period dynamic
  with different encryption per period, and period-continuity descriptors
  beyond the existing `urn:mpeg:dash:period-continuity:2015` handling.
