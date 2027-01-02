//! Structured MPEG-TS damage reported by the transmux demuxer.
//!
//! A damaged transport stream otherwise reaches the user as the generic
//! "FFmpeg could not mux the stream". `transmux` publishes what its demuxer
//! skipped — per-PID continuity faults, dropped byte spans, lost media units,
//! the damaged audio frames the AC-3/E-AC-3 salvage path rebuilds frame by
//! frame, the track and clock changes it observed — so the staged input can be
//! classified before the muxer reads it: the classification goes to the log,
//! and a mux failure the damage explains gets its own error class instead of
//! FFmpeg's last line.
//!
//! Scope is deliberately narrow and diagnostic: one bounded scan of the staged
//! input per mux. Nothing about selection, transcoding or the healthy path
//! changes, and a scan that cannot run — an unreadable file, a container that
//! is not MPEG-TS — is skipped rather than turned into a failure.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;

use broadcast_core::damage::{Damage, DamageKind, Severity};
use transmux::ir::{DemuxEvent, EventProvenance, InputDegradation};
use transmux::ts_demux::{StreamingTsDemux, TsDemuxLimits};

/// Bytes read from a staged input for the damage scan.
///
/// The scan is a diagnostic, so it is bounded: one window of transport packets
/// answers "is this capture damaged, and where" without walking a whole
/// download through a demuxer the muxer is about to read anyway.
const DAMAGE_SCAN_BYTES: usize = 4 * 1024 * 1024;

/// Bytes per read: a whole number of transport packets.
const TS_READ_CHUNK_BYTES: usize = 64 * 1024;

/// One transport packet's length (ISO/IEC 13818-1 §2.4.3.2).
const TS_PACKET_BYTES: usize = 188;

/// The sync byte every transport packet starts with (ISO/IEC 13818-1 §2.4.3.2).
const TS_SYNC_BYTE: u8 = 0x47;

/// The structure the AC-3/E-AC-3 salvage path reports a damaged frame as.
const AUDIO_FRAME: &str = "audio frame";

/// One span of input bytes the demuxer threw away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DroppedSpan {
    /// Byte offset of the first discarded byte, from the start of the input.
    offset: u64,
    /// Bytes discarded before the stream was re-locked.
    dropped_bytes: u64,
}

impl DroppedSpan {
    const fn new(offset: u64, dropped_bytes: u64) -> Self {
        Self {
            offset,
            dropped_bytes,
        }
    }
}

/// The packet-level faults the demuxer counted on one PID.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PidFaults {
    /// Continuity-counter faults (ISO/IEC 13818-1 §2.4.3.3).
    continuity_errors: u64,
    /// Packets whose `transport_error_indicator` was set (§2.4.3.2).
    transport_errors: u64,
}

/// Everything one damage scan collected from a staged MPEG-TS input.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct TsDamageSummary {
    /// Packet-level faults per PID. `None` keys a report the demuxer could not
    /// attribute to a PID; a PID is never fabricated.
    faults: BTreeMap<Option<u16>, PidFaults>,
    /// Byte spans skipped while resynchronising, in input order.
    dropped_spans: Vec<DroppedSpan>,
    /// Media units dropped whole: never delivered to the muxer.
    dropped_units: u64,
    /// Damaged AC-3/E-AC-3 audio frames, which the salvage path rebuilds out of
    /// a PES unit that lost packets.
    damaged_audio_frames: u64,
    /// Tracks the demuxer announced and, later, dropped.
    tracks_added: u64,
    tracks_removed: u64,
    /// Clock and discontinuity changes: a signalled or repaired timeline.
    clock_changes: u64,
}

/// Collect the damage the demuxer reports while reading the first window of a
/// staged MPEG-TS input.
///
/// `None` when the path is not a readable MPEG-TS input: the scan is diagnostic
/// only, so an input it cannot read or a container it is not about never turns
/// into an error of its own.
pub(crate) async fn staged_ts_damage(path: &Path) -> Option<TsDamageSummary> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || scan(&path))
        .await
        .ok()
        .flatten()
}

fn scan(path: &Path) -> Option<TsDamageSummary> {
    let mut file =
        crate::manifest_transmux::open_regular_input(path, "MPEG-TS damage scan").ok()?;
    let mut demux =
        StreamingTsDemux::new(TsDemuxLimits::for_profile(broadcast_core::Profile::Server));
    let mut summary = TsDamageSummary::default();
    let mut buffer = vec![0_u8; TS_READ_CHUNK_BYTES];
    let mut consumed = 0_usize;
    let mut exhausted = false;
    while consumed < DAMAGE_SCAN_BYTES {
        let want = TS_READ_CHUNK_BYTES.min(DAMAGE_SCAN_BYTES - consumed);
        let read = file.read(&mut buffer[..want]).ok()?;
        if read == 0 {
            exhausted = true;
            break;
        }
        if consumed == 0 && !starts_with_transport_packets(&buffer[..read]) {
            return None;
        }
        consumed += read;
        // A stream too damaged to feed ends the scan: what it reported before
        // the demuxer gave up is still the diagnostic.
        if demux.feed(&buffer[..read]).is_err() {
            break;
        }
        summary.collect(&mut demux);
    }
    if exhausted {
        // The last unit of an input is only released once the demuxer knows no
        // more packets follow it.
        let _ = demux.finish();
        summary.collect(&mut demux);
    }
    Some(summary)
}

/// Whether `bytes` open with two transport packets' sync bytes.
fn starts_with_transport_packets(bytes: &[u8]) -> bool {
    bytes.len() > TS_PACKET_BYTES
        && bytes[0] == TS_SYNC_BYTE
        && bytes[TS_PACKET_BYTES] == TS_SYNC_BYTE
}

impl TsDamageSummary {
    /// Record every event the demuxer has queued so far.
    fn collect(&mut self, demux: &mut StreamingTsDemux) {
        while let Some(event) = demux.poll_event() {
            self.record(&event);
        }
    }

    fn record(&mut self, event: &DemuxEvent) {
        match event {
            DemuxEvent::TrackAdded(_) => self.tracks_added += 1,
            DemuxEvent::TrackRemoved { .. } => self.tracks_removed += 1,
            DemuxEvent::ClockReference {
                discontinuous: true,
                ..
            }
            | DemuxEvent::Discontinuity { .. } => self.clock_changes += 1,
            DemuxEvent::InputDegraded {
                kind, provenance, ..
            } => self.record_degradation(*kind, *provenance),
            DemuxEvent::DamagedSpan {
                offset,
                dropped_bytes,
                ..
            } => self
                .dropped_spans
                .push(DroppedSpan::new(*offset, *dropped_bytes)),
            DemuxEvent::Damage(damage) => self.record_damage(damage),
            _ => {}
        }
    }

    fn record_degradation(&mut self, kind: InputDegradation, provenance: EventProvenance) {
        let pid = provenance.pid.map(|pid| pid.value());
        match kind {
            InputDegradation::ContinuityGap { .. } => {
                self.faults.entry(pid).or_default().continuity_errors += 1;
            }
            InputDegradation::TransportError => {
                self.faults.entry(pid).or_default().transport_errors += 1;
            }
            InputDegradation::SyncLoss {
                offset,
                dropped_bytes,
            }
            | InputDegradation::TruncatedPacket {
                offset,
                dropped_bytes,
            } => self
                .dropped_spans
                .push(DroppedSpan::new(offset, dropped_bytes)),
            InputDegradation::StreamNeverIntact { units_dropped, .. } => {
                self.dropped_units += units_dropped;
            }
            InputDegradation::Scrambled | InputDegradation::MalformedUnit { .. } => {
                self.dropped_units += 1;
            }
            // A PES unit that ended short of its declared length lost no bytes
            // (the normal mid-stream join), and a rejected parameter set costs
            // no content: neither is damage that could explain a failed mux.
            _ => {}
        }
    }

    fn record_damage(&mut self, damage: &Damage) {
        if damage.what() == AUDIO_FRAME {
            // The AC-3/E-AC-3 salvage path rebuilds a PES unit that lost
            // packets frame by frame and reports every frame it could not keep.
            self.damaged_audio_frames += 1;
            return;
        }
        if damage.kind() == DamageKind::MediaUnitDropped && damage.severity() == Severity::Degraded
        {
            self.dropped_units += 1;
        }
    }

    /// Whether the demuxer reported any damage at all.
    pub(crate) fn is_damaged(&self) -> bool {
        self.explains_mux_failure() || self.damaged_audio_frames > 0
    }

    /// Whether the collected damage is enough to explain a mux failure: the
    /// demuxer skipped content the muxer needs.
    pub(crate) fn explains_mux_failure(&self) -> bool {
        self.faults
            .values()
            .any(|faults| faults.continuity_errors > 0)
            || !self.dropped_spans.is_empty()
            || self.dropped_units > 0
    }

    /// The one-line classification the log and the failure message carry:
    /// fault counts per PID, the dropped byte spans, the damaged audio frames
    /// and the track and clock changes the demuxer saw.
    pub(crate) fn classification(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (pid, faults) in &self.faults {
            let name = match pid {
                Some(pid) => format!("PID {pid}"),
                None => "an unattributed PID".to_string(),
            };
            if faults.continuity_errors > 0 {
                parts.push(format!(
                    "{} continuity error(s) on {name}",
                    faults.continuity_errors
                ));
            }
            if faults.transport_errors > 0 {
                parts.push(format!(
                    "{} transport error packet(s) on {name}",
                    faults.transport_errors
                ));
            }
        }
        if let Some(first) = self.dropped_spans.first() {
            let bytes: u64 = self
                .dropped_spans
                .iter()
                .map(|span| span.dropped_bytes)
                .sum();
            parts.push(format!(
                "{} dropped span(s) totalling {bytes} byte(s) starting at offset {}",
                self.dropped_spans.len(),
                first.offset
            ));
        }
        if self.dropped_units > 0 {
            parts.push(format!("{} dropped unit(s)", self.dropped_units));
        }
        if self.damaged_audio_frames > 0 {
            parts.push(format!(
                "{} damaged audio frame(s)",
                self.damaged_audio_frames
            ));
        }
        if parts.is_empty() {
            return "no damage reported".to_string();
        }
        // Track and clock changes are context for the damage, not damage on
        // their own: a healthy remux announces its tracks and its clock too.
        if self.tracks_added > 0 || self.tracks_removed > 0 {
            parts.push(format!(
                "{} track(s) added, {} removed",
                self.tracks_added, self.tracks_removed
            ));
        }
        if self.clock_changes > 0 {
            parts.push(format!(
                "{} clock/discontinuity change(s)",
                self.clock_changes
            ));
        }
        parts.join("; ")
    }

    /// The failure text for an input this damage explains: it names what the
    /// demuxer lost instead of FFmpeg's last line.
    pub(crate) fn message(&self) -> String {
        gettextrs::gettext("The MPEG-TS input is damaged: {detail}")
            .replace("{detail}", &self.classification())
    }
}

/// Synthetic damaged MPEG-TS fixtures shared by the module and runner tests.
#[cfg(test)]
pub(crate) mod synthetic_damage {
    use super::*;

    /// An intact clear MPEG-TS fixture carrying one track.
    pub(crate) fn intact_ts() -> Vec<u8> {
        crate::manifest_transmux::synthetic_mpeg_h::non_mpeg_h_ts(8)
    }

    /// The PID a transport packet at `index` belongs to.
    fn packet_pid(ts: &[u8], index: usize) -> u16 {
        let at = index * TS_PACKET_BYTES;
        (u16::from(ts[at + 1] & 0x1F) << 8) | u16::from(ts[at + 2])
    }

    /// Packet indexes carrying a payload, in stream order. A packet without
    /// payload (adaptation field only) is not where a continuity counter is
    /// observed.
    fn payload_packets(ts: &[u8], pid: u16) -> Vec<usize> {
        let mut found = Vec::new();
        for index in 0..ts.len() / TS_PACKET_BYTES {
            if packet_pid(ts, index) != pid {
                continue;
            }
            let adaptation_field_control = (ts[index * TS_PACKET_BYTES + 3] >> 4) & 0x03;
            if adaptation_field_control == 1 || adaptation_field_control == 3 {
                found.push(index);
            }
        }
        found
    }

    /// The PID the fixture's one elementary stream rides on, read from the
    /// demuxer's own track announcement.
    fn elementary_pid(ts: &[u8]) -> u16 {
        let mut demux =
            StreamingTsDemux::new(TsDemuxLimits::for_profile(broadcast_core::Profile::Server));
        demux.feed(ts).expect("feed the intact fixture");
        demux.finish().expect("finish the intact fixture");
        while let Some(event) = demux.poll_event() {
            if let DemuxEvent::TrackAdded(spec) = event
                && let Some(pid) = spec.source_pid
            {
                return pid.value();
            }
        }
        panic!("the intact fixture must announce a track with a source PID");
    }

    /// The payload packet a fixture loses: the second-to-last one, so a later
    /// payload packet on the same PID still shows the counter jump.
    fn lost_packet(ts: &[u8]) -> (usize, u16) {
        let pid = elementary_pid(ts);
        let packets = payload_packets(ts, pid);
        assert!(
            packets.len() >= 2,
            "the fixture must carry at least two payload packets on PID {pid}"
        );
        (packets[packets.len() - 2], pid)
    }

    /// The fixture with one payload packet removed, which is what a lost
    /// transport packet looks like on the wire: every remaining packet still
    /// starts on its sync byte, so only the continuity counter shows the loss.
    pub(crate) fn ts_with_lost_packet() -> (Vec<u8>, u16) {
        let intact = intact_ts();
        let (index, pid) = lost_packet(&intact);
        let mut damaged = Vec::with_capacity(intact.len() - TS_PACKET_BYTES);
        damaged.extend_from_slice(&intact[..index * TS_PACKET_BYTES]);
        damaged.extend_from_slice(&intact[(index + 1) * TS_PACKET_BYTES..]);
        (damaged, pid)
    }

    /// The fixture with one whole packet overwritten with garbage, the way a
    /// burst error does: the demuxer loses sync there and has to re-lock.
    pub(crate) fn ts_with_garbage_span() -> Vec<u8> {
        let mut damaged = intact_ts();
        let (index, _) = lost_packet(&damaged);
        let at = index * TS_PACKET_BYTES;
        for byte in &mut damaged[at..at + TS_PACKET_BYTES] {
            *byte = 0xFF;
        }
        damaged
    }
}

#[cfg(test)]
mod tests {
    use super::synthetic_damage::{intact_ts, ts_with_garbage_span, ts_with_lost_packet};
    use super::*;

    async fn scan_bytes(bytes: Vec<u8>, name: &str) -> Option<TsDamageSummary> {
        let directory = tempfile::tempdir().expect("create damage fixture directory");
        let path = directory.path().join(name);
        tokio::fs::write(&path, bytes)
            .await
            .expect("write damage fixture");
        staged_ts_damage(&path).await
    }

    #[tokio::test]
    async fn an_intact_ts_input_reports_no_damage() {
        let damage = scan_bytes(intact_ts(), "intact.ts")
            .await
            .expect("an MPEG-TS input must be scanned");
        assert!(
            !damage.is_damaged(),
            "an intact capture must report no damage: {}",
            damage.classification()
        );
        assert!(!damage.explains_mux_failure());
        assert_eq!(damage.classification(), "no damage reported");
    }

    #[tokio::test]
    async fn a_lost_transport_packet_is_counted_against_its_pid() {
        let (bytes, pid) = ts_with_lost_packet();
        let damage = scan_bytes(bytes, "lost-packet.ts")
            .await
            .expect("a damaged MPEG-TS input must be scanned");
        let faults = damage
            .faults
            .get(&Some(pid))
            .expect("the lost packet must be counted against the PID that carried it");
        assert!(
            faults.continuity_errors >= 1,
            "a lost transport packet must be a continuity error on PID {pid}"
        );
        assert!(
            damage.explains_mux_failure(),
            "a continuity fault must explain a mux failure"
        );
        let classification = damage.classification();
        assert!(
            classification.contains(&format!("PID {pid}")),
            "the classification must name the damaged PID: {classification}"
        );
    }

    #[tokio::test]
    async fn a_corrupted_span_is_reported_as_dropped_bytes() {
        let damage = scan_bytes(ts_with_garbage_span(), "garbage-span.ts")
            .await
            .expect("a damaged MPEG-TS input must be scanned");
        let span = damage
            .dropped_spans
            .first()
            .expect("a burst error must be reported as a dropped byte span");
        assert!(
            span.dropped_bytes >= TS_PACKET_BYTES as u64,
            "the whole corrupted packet must be reported as dropped, got {}",
            span.dropped_bytes
        );
        assert!(
            damage.explains_mux_failure(),
            "a dropped span must explain a mux failure"
        );
        let classification = damage.classification();
        assert!(
            classification.contains("dropped span"),
            "the classification must report the dropped span: {classification}"
        );
        assert!(
            classification.contains(&span.offset.to_string()),
            "the classification must name where the span started: {classification}"
        );
    }

    #[tokio::test]
    async fn a_non_transport_stream_input_is_not_scanned() {
        let scanned = scan_bytes(b"not a transport stream".to_vec(), "plain.ts").await;
        assert!(
            scanned.is_none(),
            "an input that is not MPEG-TS must be skipped, not classified"
        );
    }

    #[tokio::test]
    async fn the_failure_message_carries_the_classification() {
        let (bytes, _) = ts_with_lost_packet();
        let damage = scan_bytes(bytes, "message.ts")
            .await
            .expect("a damaged MPEG-TS input must be scanned");
        let message = damage.message();
        assert!(
            message.contains(&damage.classification()),
            "the failure text must carry the classification: {message}"
        );
    }
}
