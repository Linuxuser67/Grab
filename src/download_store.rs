//! Queue persistence: row status, versioned queue file and stored items.

use crate::download_pieces::SegmentState;
use gettextrs::gettext;
use gtk4::glib;

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, glib::Enum, serde::Serialize, serde::Deserialize,
)]
#[enum_type(name = "GrabDownloadStatus")]
#[serde(rename_all = "lowercase")]
pub enum DownloadStatus {
    #[default]
    Queued,
    Scheduled,
    Downloading,
    Paused,
    Done,
    Failed,
    Cancelled,
    // Append new GEnum variants so existing numeric values remain stable.
    Seeding,
}

impl DownloadStatus {
    /// Whether a running worker should occupy the global active-download limit.
    /// Seeding is active work, but does not block a queued download from starting.
    pub(crate) const fn consumes_download_slot(self) -> bool {
        !matches!(self, Self::Seeding)
    }

    /// Short human-readable label for the status, for list rows and toasts.
    pub fn label(self) -> String {
        // gettext() here (not call sites) so xgettext extracts every msgid.
        match self {
            DownloadStatus::Queued => gettext("Queued"),
            DownloadStatus::Scheduled => gettext("Scheduled"),
            DownloadStatus::Downloading => gettext("Downloading"),
            DownloadStatus::Seeding => gettext("Seeding"),
            DownloadStatus::Paused => gettext("Paused"),
            DownloadStatus::Done => gettext("Done"),
            DownloadStatus::Failed => gettext("Failed"),
            DownloadStatus::Cancelled => gettext("Cancelled"),
        }
    }
}

#[cfg(test)]
mod concurrency_slot_tests {
    use super::DownloadStatus;

    #[test]
    fn seeding_does_not_consume_a_download_slot() {
        assert!(!DownloadStatus::Seeding.consumes_download_slot());
        for status in [
            DownloadStatus::Queued,
            DownloadStatus::Scheduled,
            DownloadStatus::Downloading,
            DownloadStatus::Paused,
            DownloadStatus::Done,
            DownloadStatus::Failed,
            DownloadStatus::Cancelled,
        ] {
            assert!(status.consumes_download_slot());
        }
    }
}

pub(crate) const QUEUE_VERSION: u32 = 4;

/// One multi-item source collection shared by its child downloads.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct DownloadGroup {
    id: u64,
    title: String,
}

#[derive(serde::Deserialize)]
struct RawDownloadGroup {
    id: u64,
    title: String,
}

fn deserialize_optional_group<'de, D>(deserializer: D) -> Result<Option<DownloadGroup>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw
        .and_then(|value| serde_json::from_value::<RawDownloadGroup>(value).ok())
        .and_then(|group| DownloadGroup::try_new(group.id, &group.title)))
}

impl DownloadGroup {
    /// Construct a collection identity only when both required parts are valid.
    pub(crate) fn try_new(id: u64, title: &str) -> Option<Self> {
        if id == 0 || title.trim().is_empty() {
            return None;
        }
        Some(Self {
            id,
            title: title.to_string(),
        })
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn title(&self) -> &str {
        &self.title
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredItem {
    /// Manager id, also staging key; absent before v3 (fresh id on restore). Persisted so retained recordings stay reachable after restart.
    #[serde(default)]
    pub(crate) id: Option<u64>,
    pub(crate) url: String,
    /// Optional browser-provided source page; absent on legacy queue entries.
    #[serde(default)]
    pub(crate) referer: Option<String>,
    pub(crate) dest_dir: String,
    pub(crate) filename: String,
    pub(crate) status: DownloadStatus,
    #[serde(default)]
    pub(crate) progress: f64,
    /// Completed pieces for segmented resume (v2+); absent on v1 or when unneeded.
    #[serde(default)]
    pub(crate) segments: Option<SegmentState>,
    /// Multi-file torrent selection (v2+); re-staged on restore or resume would download everything.
    #[serde(default)]
    pub(crate) selected_files: Option<Vec<usize>>,
    /// Recorded engine output folder for torrents (v2+).
    #[serde(default)]
    pub(crate) output_dir: Option<String>,
    /// Persisted video source (page or native manifest); older entries default to `None`.
    /// Supported older queue versions load; unsupported versions are quarantined.
    #[serde(default)]
    pub(crate) video_source: Option<crate::media_types::VideoSource>,
    /// Whether the engine ever started this row (additive, no version bump):
    /// a restored row with bytes at dest resumes instead of refusing as foreign.
    /// `None` = queue file predates the field: keep the legacy resume behavior
    /// rather than refusing a partial the old version was downloading.
    #[serde(default)]
    pub(crate) started: Option<bool>,
    /// Unix timestamp for scheduled downloads (additive, no version bump).
    /// `None` or 0 = not scheduled.
    #[serde(default)]
    pub(crate) scheduled_at: Option<i64>,
    /// Resume validator: ETag (strong) or Last-Modified for If-Range.
    /// Additive, no version bump; `None` = predates the field or server
    /// sent no validator.
    #[serde(default)]
    pub(crate) etag: Option<String>,
    #[serde(default)]
    pub(crate) last_modified: Option<String>,
    /// Whether this row originated from an untrusted handoff and must retain public-only network checks.
    /// Additive for old queue files.
    #[serde(default)]
    pub(crate) public_only: Option<bool>,
    /// Gallery job payload (raw Value: a bad shape in one entry must not
    /// quarantine the whole queue). Additive, no version bump.
    /// `None` = not a gallery row or predates the field.
    #[serde(default)]
    pub(crate) gallery: Option<serde_json::Value>,
    /// Exact language-format suffixes of browser caption sidecars published for this media file.
    /// Additive metadata; older queue entries default to an empty list.
    #[serde(default)]
    pub(crate) caption_sidecars: Vec<String>,
    /// Cumulative active seeding time in seconds (additive; legacy queues default to zero).
    #[serde(default)]
    pub(crate) seed_elapsed_seconds: u64,
    /// Cumulative uploaded bytes used by the torrent seed-ratio limit.
    #[serde(default)]
    pub(crate) seed_uploaded_bytes: u64,
    /// Last raw librqbit upload counter, to detect counter resets after restart.
    #[serde(default)]
    pub(crate) seed_uploaded_raw: u64,
    /// Optional collection identity shared by multi-row child downloads.
    #[serde(default, deserialize_with = "deserialize_optional_group")]
    pub(crate) group: Option<DownloadGroup>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredQueue {
    pub(crate) version: u32,
    pub(crate) items: Vec<StoredItem>,
}

#[cfg(test)]
mod public_only_metadata_tests {
    use super::StoredItem;

    #[test]
    fn legacy_queue_item_without_public_only_field_is_compatible() {
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "url": "https://example.com/file.mp4",
            "dest_dir": "/tmp/downloads",
            "filename": "file.mp4",
            "status": "queued",
            "progress": 0.0
        }))
        .expect("legacy queue item should deserialize");
        assert_eq!(item.public_only, None);
        assert!(item.caption_sidecars.is_empty());
        assert_eq!(item.group, None);
    }

    #[test]
    fn public_only_metadata_round_trips() {
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "url": "https://example.com/file.mp4",
            "dest_dir": "/tmp/downloads",
            "filename": "file.mp4",
            "status": "queued",
            "public_only": true
        }))
        .expect("new queue item should deserialize");
        assert_eq!(item.public_only, Some(true));
        let serialized = serde_json::to_value(item).expect("queue item should serialize");
        assert_eq!(serialized["public_only"], true);
    }

    #[test]
    fn caption_sidecar_metadata_round_trips() {
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "url": "https://example.com/file.mp4",
            "dest_dir": "/tmp/downloads",
            "filename": "file.mp4",
            "status": "done",
            "caption_sidecars": ["en.vtt", "fr-CA.srt"]
        }))
        .expect("caption sidecar ownership should deserialize");
        assert_eq!(item.caption_sidecars, ["en.vtt", "fr-CA.srt"]);
        let serialized = serde_json::to_value(item).expect("queue item should serialize");
        assert_eq!(
            serialized["caption_sidecars"],
            serde_json::json!(["en.vtt", "fr-CA.srt"])
        );
    }
}

#[cfg(test)]
mod group_metadata_tests {
    use super::StoredItem;

    #[test]
    fn invalid_collection_group_metadata_is_ignored_without_rejecting_the_queue_item() {
        for group in [
            serde_json::json!({"id": 0, "title": "Invalid id"}),
            serde_json::json!({"id": 41, "title": "   "}),
        ] {
            let item: StoredItem = serde_json::from_value(serde_json::json!({
                "url": "https://example.com/video/one",
                "dest_dir": "/tmp/downloads",
                "filename": "one.mp4",
                "status": "queued",
                "group": group
            }))
            .expect("invalid optional group must not reject its queue item");
            assert_eq!(item.group, None);
        }
    }

    #[test]
    fn malformed_collection_group_metadata_is_ignored_without_rejecting_the_queue_item() {
        for group in [
            serde_json::json!("not an object"),
            serde_json::json!({"id": "not a number", "title": "Course playlist"}),
            serde_json::json!({"id": 41}),
        ] {
            let item: StoredItem = serde_json::from_value(serde_json::json!({
                "url": "https://example.com/video/one",
                "dest_dir": "/tmp/downloads",
                "filename": "one.mp4",
                "status": "queued",
                "group": group
            }))
            .expect("malformed optional group must not reject its queue item");
            assert_eq!(item.group, None);
        }
    }

    #[test]
    fn collection_group_metadata_round_trips() {
        let item: StoredItem = serde_json::from_value(serde_json::json!({
            "url": "https://example.com/video/one",
            "dest_dir": "/tmp/downloads",
            "filename": "one.mp4",
            "status": "queued",
            "group": {
                "id": 41,
                "title": "Course playlist"
            }
        }))
        .expect("grouped queue item should deserialize");

        assert_eq!(
            item.group,
            super::DownloadGroup::try_new(41, "Course playlist")
        );

        let serialized = serde_json::to_value(item).expect("grouped queue item should serialize");
        assert_eq!(serialized["group"]["id"], 41);
        assert_eq!(serialized["group"]["title"], "Course playlist");
    }
}
