//! Engine-to-UI messages: the channel every engine reports progress, completion and failure on.

use std::time::SystemTime;

/// Resume validator info (boxed in EngineMsg to keep the enum small).
#[derive(Clone, Debug)]
pub(crate) struct ValidatorInfo {
    pub(crate) etag: Option<String>,
    pub(crate) last_modified: Option<String>,
}

/// Per-entry events from a parent-owned yt-dlp playlist process.
/// Boxed as one envelope so the hot engine channel retains its established
/// size budget even when event payloads carry filenames or error strings.
pub(crate) enum PlaylistFileEvent {
    Started {
        file_id: String,
        filename: String,
    },
    Progress {
        file_id: String,
        downloaded: u64,
        total: Option<u64>,
    },
    Finished {
        file_id: String,
        path: String,
        size: u64,
    },
    Failed {
        file_id: String,
        error: String,
    },
}

/// Progress payload for one manifest resource completion. Boxed to preserve the hot
/// EngineMsg enum footprint. A zero `planned` marks an unbounded live capture;
/// `completed` is then a delta for this event, not a cumulative track total.
pub(crate) struct ManifestResourceProgressEvent {
    pub(crate) downloaded: u64,
    pub(crate) track: crate::manifest_destination::TrackKind,
    pub(crate) completed: u64,
    pub(crate) planned: u64,
    pub(crate) counts_for_rate: bool,
}

pub(crate) enum EngineMsg {
    Progress {
        downloaded: u64,
        total: Option<u64>,
        /// A zero pair marks the accompanying byte total as an estimate.
        /// Finite-manifest resource progress uses `ManifestResourceProgress`.
        resources: Option<(u64, u64)>,
        /// Torrent upload counters (HTTP sends zeros).
        uploaded: u64,
        upload_bps: u64,
    },
    /// Planned denominator for one selected finite-manifest rendition.
    /// Sent before any selected track begins transferring resources.
    ManifestResourcePlan {
        track: crate::manifest_destination::TrackKind,
        planned: u64,
    },
    /// Finite manifests send cumulative per-track completion; live captures send
    /// one completed-resource delta with a zero planned count. Boxed so frequent
    /// events do not increase every engine message.
    ManifestResourceProgress(Box<ManifestResourceProgressEvent>),
    /// Restart-safe torrent accounting (sent on each poll tick; persistence is throttled by the pump).
    SeedProgress {
        elapsed_seconds: u64,
        uploaded_bytes: u64,
        raw_uploaded_bytes: u64,
    },
    /// The torrent completed its selected files and is now uploading to peers.
    Seeding,
    Finished {
        size: u64,
        /// Language-and-format suffixes of browser handoff sidecars published for this media file.
        caption_sidecars: Vec<String>,
    },
    /// Playlist-shaped video row with no pick: pump queues one row per item and retires the carrier.
    /// Boxed: this variant is rare but would otherwise inflate every message
    /// on this hot channel (progress ticks) to the largest variant's size.
    ExpandPlaylist(Box<crate::media_types::PlaylistInfo>),
    /// One per-file event from an owning yt-dlp playlist.
    PlaylistFile(Box<PlaylistFileEvent>),
    Failed(String),
    /// Destination ownership was lost or could not be established; discard resume metadata.
    FailedDestination(crate::download_fetch::DestinationProblem),
    /// Native manifest rejected the presentation or resource protocol; the pump switches to yt-dlp.
    ManifestFallback(String),
    /// A transient native transfer failed; owner-marked staging remains resumable.
    ManifestRetryable(String),
    /// A multi worker finished these pieces; the UI thread records them for
    /// resume. Batched per durable write instead of one message per piece.
    PieceDone(Vec<u64>),
    /// Retry the segmented attempt's completed prefix. The acknowledgment is true
    /// only when the bitmap was cleared and a shorter-than-prefix destination was
    /// reset to zero, allowing the caller to continue with single-stream.
    TruncatePrefix {
        expected: crate::download_fetch::FileIdentity,
        ack: tokio::sync::oneshot::Sender<Result<bool, crate::download_fetch::DestinationProblem>>,
    },
    /// Fresh multi probe succeeded; UI thread creates the resume bitmap and
    /// queues a persist, then acks. The engine waits (bounded) for the ack
    /// before preallocating the full-size file, so a crash can never leave a
    /// full-size file on disk with no bitmap in the queue file.
    SegmentsInit {
        total: u64,
        ack: tokio::sync::mpsc::Sender<()>,
    },
    /// Server throttling parallel connections: shrink to prefix, drop bitmap, ack to continue single-stream; handshake so pause/resume never sees bitmap without file.
    FallbackSingle {
        expected: crate::download_fetch::FileIdentity,
        ack: tokio::sync::mpsc::Sender<Result<(), crate::download_fetch::DestinationProblem>>,
    },
    /// Server-advertised filename; adopted at Finished when current name qualifies.
    SuggestName(String),
    /// Server Last-Modified; applied at Finished when keep-server-date is on (best-effort).
    LastModified(SystemTime),
    /// Resume validator from response headers (ETag preferred, Last-Modified
    /// fallback): stored on the item for If-Range on resume. Sent once per
    /// download generation (fresh 200, or 200 after If-Range mismatch); a 206
    /// in response to If-Range does not re-send, so a mid-download change
    /// cannot poison the stored validator.
    /// Boxed: this variant is rare but would otherwise inflate every message
    /// on this hot channel (progress ticks) to the largest variant's size.
    Validator(Box<ValidatorInfo>),
    /// Dialog-less live row: track so Finish finalizes capture instead of killing it as stalled VOD.
    LiveDetected,
    /// The capture has ended; subsequent pause/cancel controls now target finalization.
    LiveFinalizing,
    /// Server object changed mid-download; the transfer reports whether its
    /// captured destination inode was reset and remains reusable.
    FailedVersion {
        error: String,
        destination_reusable: bool,
    },
    /// Torrent per-piece haves (500ms tick); replaces bitfield, redraws off progress ticks.
    TorrentPieces(Vec<bool>),
    /// Free-form phase label (resolve/merge stages byte counters miss); next Progress tick renders over it.
    /// An empty string is phase-end: clears phase-owned rendering
    /// without touching the detail text (the next Progress tick owns it).
    Phase(String),
    /// Torrent add succeeded and the row owns the data at its destination;
    /// the pump durably marks the row started.
    Owned,
}

/// Fresh run found someone else's file at our path: the row fails instead of renaming (Parabolic-style).
pub(crate) const DEST_EXISTS: &str = "Destination already exists";
