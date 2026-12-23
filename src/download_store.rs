//! Queue persistence: row status, versioned queue file and stored items.

use crate::download_pieces::{MAX_SEGMENTED_TOTAL, SegmentState};
use crate::file_names::piece_len;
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

/// Queue file schema version. v5 packs segment bitmaps; older builds reject
/// it by version instead of failing to parse the packed field.
pub(crate) const QUEUE_VERSION: u32 = 5;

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

/// Piece count a valid resume bitmap holds for `total`, or `None` when
/// `total` is outside the resumable range.
pub(crate) fn expected_segment_bits(total: u64) -> Option<usize> {
    if !(1..=MAX_SEGMENTED_TOTAL).contains(&total) {
        return None;
    }
    Some(total.div_ceil(piece_len(total)) as usize)
}

/// Whether a stored bitmap is shaped exactly like its download size requires.
/// Restore drops misshapen bitmaps but keeps their rows.
pub(crate) fn is_valid_segment_bitmap(segments: &SegmentState) -> bool {
    expected_segment_bits(segments.total).is_some_and(|bits| segments.done.len() == bits)
}

/// Serde codec for the stored segment bitmap.
///
/// New queues pack the done flags into bits and base64-encode them, so a
/// maximum 65,536-piece bitmap costs ~11 KB of text instead of ~400 KB of JSON
/// booleans. The shape is one-way: older builds quarantine a packed queue
/// instead of parsing it. Queues written by older builds stored a plain
/// boolean array and still deserialize.
mod segment_bitmap_serde {
    use super::{SegmentState, expected_segment_bits};
    use crate::download_pieces::MAX_SEGMENTED_TOTAL;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::de::{self, SeqAccess, Visitor};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct Encoded {
        total: u64,
        done: String,
    }

    #[derive(Deserialize)]
    struct Stored {
        total: u64,
        done: Done,
    }

    enum Done {
        Packed(String),
        Legacy(Vec<bool>),
    }

    impl<'de> Deserialize<'de> for Done {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct DoneVisitor;

            impl<'a> Visitor<'a> for DoneVisitor {
                type Value = Done;

                fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                    formatter.write_str("a packed segment bitmap or a boolean array")
                }

                fn visit_str<E>(self, value: &str) -> Result<Done, E>
                where
                    E: de::Error,
                {
                    Ok(Done::Packed(value.to_string()))
                }

                fn visit_seq<A>(self, mut sequence: A) -> Result<Done, A::Error>
                where
                    A: SeqAccess<'a>,
                {
                    // Stream the legacy array instead of buffering it as
                    // serde's untagged enum would, which multiplies memory
                    // near the queue read ceiling. A tampered array can be
                    // arbitrarily long, so keep only what a valid bitmap holds.
                    let max_bits = expected_segment_bits(MAX_SEGMENTED_TOTAL).unwrap_or(0);
                    let mut bits =
                        Vec::with_capacity(sequence.size_hint().unwrap_or(0).min(max_bits));
                    let mut oversized = false;
                    while let Some(done) = sequence.next_element::<bool>()? {
                        if bits.len() < max_bits {
                            bits.push(done);
                        } else {
                            oversized = true;
                        }
                    }
                    // An over-long array is misshapen, not a valid prefix:
                    // drop it like any other damaged bitmap.
                    Ok(Done::Legacy(if oversized { Vec::new() } else { bits }))
                }
            }

            deserializer.deserialize_any(DoneVisitor)
        }
    }

    pub(super) fn serialize<S>(
        segments: &Option<SegmentState>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        segments
            .as_ref()
            .map(|state| Encoded {
                total: state.total,
                done: STANDARD.encode(pack(&state.done)),
            })
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<SegmentState>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Option::<Stored>::deserialize(deserializer)?;
        Ok(raw.map(|stored| SegmentState {
            total: stored.total,
            done: match stored.done {
                Done::Packed(text) => unpack(&text, stored.total),
                Done::Legacy(bits) => bits,
            },
        }))
    }

    fn pack(bits: &[bool]) -> Vec<u8> {
        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for (index, done) in bits.iter().enumerate() {
            if *done {
                bytes[index / 8] |= 1 << (index % 8);
            }
        }
        bytes
    }

    /// Expand the packed bitmap for `total`. A damaged payload returns an
    /// empty bitmap that restore drops, so one bad row never costs the whole
    /// queue or an oversized allocation.
    fn unpack(text: &str, total: u64) -> Vec<bool> {
        let Some(bits) = expected_segment_bits(total) else {
            tracing::warn!(
                total,
                payload_len = text.len(),
                "dropping segment bitmap: download size is outside the resumable range"
            );
            return Vec::new();
        };
        let bytes = bits.div_ceil(8);
        let max_payload = bytes.div_ceil(3) * 4;
        // Bound before decoding: a corrupt file must not allocate a bitmap
        // larger than any valid one.
        if text.len() > max_payload {
            tracing::warn!(
                total,
                payload_len = text.len(),
                max_payload,
                "dropping segment bitmap: packed payload is longer than any valid bitmap"
            );
            return Vec::new();
        }
        let Ok(decoded) = STANDARD.decode(text) else {
            tracing::warn!(
                total,
                payload_len = text.len(),
                "dropping segment bitmap: packed payload is not valid base64"
            );
            return Vec::new();
        };
        if decoded.len() != bytes {
            tracing::warn!(
                total,
                payload_len = text.len(),
                decoded_len = decoded.len(),
                expected_len = bytes,
                "dropping segment bitmap: decoded bitmap does not match the download size"
            );
            return Vec::new();
        }
        (0..bits)
            .map(|index| decoded[index / 8] & (1 << (index % 8)) != 0)
            .collect()
    }
}

/// Bounded deserialization for queue collections that are trusted only after
/// truncation. Queue JSON is untrusted: a short array element can expand into a
/// much larger in-memory value, so these collections are capped while
/// streaming instead of being materialized in full and truncated afterwards.
mod bounded_seq {
    use crate::gallery_argv::{MAX_STORED_CAPTION_SIDECARS, MAX_STORED_SELECTED_FILES};
    use serde::Deserialize as _;
    use serde::de::{SeqAccess, Visitor};

    struct BoundedSeq<T, const MAX: usize>(Vec<T>);

    impl<'de, T, const MAX: usize> serde::Deserialize<'de> for BoundedSeq<T, MAX>
    where
        T: serde::Deserialize<'de>,
    {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct BoundedVisitor<T, const MAX: usize>(std::marker::PhantomData<T>);

            impl<'de, T, const MAX: usize> Visitor<'de> for BoundedVisitor<T, MAX>
            where
                T: serde::Deserialize<'de>,
            {
                type Value = BoundedSeq<T, MAX>;

                fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                    write!(formatter, "a sequence of at most {} elements", MAX)
                }

                fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
                where
                    A: SeqAccess<'de>,
                {
                    let capacity = sequence.size_hint().unwrap_or(0).min(MAX);
                    let mut kept = Vec::with_capacity(capacity);
                    // Keep consuming after the cap: the rest of the sequence
                    // must still be validated and skipped, never buffered.
                    while let Some(element) = sequence.next_element::<T>()? {
                        if kept.len() < MAX {
                            kept.push(element);
                        }
                    }
                    Ok(BoundedSeq(kept))
                }
            }

            deserializer.deserialize_seq(BoundedVisitor(std::marker::PhantomData))
        }
    }

    pub(super) fn selected_files<'de, D>(deserializer: D) -> Result<Option<Vec<usize>>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let selected =
            Option::<BoundedSeq<usize, MAX_STORED_SELECTED_FILES>>::deserialize(deserializer)?;
        Ok(selected.map(|bounded| bounded.0))
    }

    pub(super) fn caption_sidecars<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let captions =
            BoundedSeq::<String, MAX_STORED_CAPTION_SIDECARS>::deserialize(deserializer)?;
        Ok(captions.0)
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
    #[serde(default, with = "segment_bitmap_serde")]
    pub(crate) segments: Option<SegmentState>,
    /// Multi-file torrent selection (v2+); re-staged on restore or resume would download everything.
    #[serde(default, deserialize_with = "bounded_seq::selected_files")]
    pub(crate) selected_files: Option<Vec<usize>>,
    /// Recorded engine output folder for torrents (v2+).
    #[serde(default)]
    pub(crate) output_dir: Option<String>,
    /// Persisted video source (page or native manifest); older entries default to `None`.
    /// Supported older queue versions load; unsupported versions are quarantined.
    #[serde(default)]
    pub(crate) video_source: Option<crate::media_types::VideoSource>,
    /// Response MIME type for direct resources whose URL has no useful extension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) media_mime_type: Option<String>,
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
    #[serde(default, deserialize_with = "bounded_seq::caption_sidecars")]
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

#[cfg(test)]
mod segment_bitmap_tests {
    use super::StoredItem;
    use crate::file_names::PIECE_MIN;

    fn stored_item(segments: serde_json::Value) -> StoredItem {
        serde_json::from_value(serde_json::json!({
            "url": "https://example.com/file.mp4",
            "dest_dir": "/tmp/downloads",
            "filename": "file.mp4",
            "status": "paused",
            "segments": segments,
        }))
        .expect("queue item with segments should deserialize")
    }

    #[test]
    fn compact_bitmap_round_trips_and_shrinks_the_queue_text() {
        let done: Vec<bool> = (0..65_536).map(|index| index % 7 == 0).collect();
        let item = stored_item(serde_json::json!({
            "total": 1u64 << 40,
            "done": &done,
        }));

        let text = serde_json::to_string(&item).expect("queue item should serialize");
        let value: serde_json::Value =
            serde_json::from_str(&text).expect("serialized item is valid JSON");
        let encoded = value["segments"]["done"]
            .as_str()
            .expect("done bitmap must be written as compact text")
            .len();
        assert!(
            encoded < 12_000,
            "65,536 pieces must cost a few KB, got {encoded} bytes"
        );

        let restored: StoredItem =
            serde_json::from_str(&text).expect("compact queue item round-trips");
        let restored = restored.segments.expect("segments survive the round trip");
        assert_eq!(restored.total, 1u64 << 40);
        assert_eq!(restored.done, done);
    }

    #[test]
    fn legacy_boolean_bitmap_still_deserializes() {
        let total = 4 * PIECE_MIN;
        let done = vec![false, true, false, true];
        let item = stored_item(serde_json::json!({
            "total": total,
            "done": &done,
        }));

        let segments = item.segments.expect("legacy boolean bitmap survives");
        assert_eq!(segments.total, total);
        assert_eq!(segments.done, done);
    }

    #[test]
    fn non_byte_aligned_bitmap_round_trips() {
        // 9 pieces pack into two bytes: the padding bits must not come back
        // as extra pieces.
        let total = 9 * PIECE_MIN;
        let done = vec![true, false, false, true, true, false, true, false, true];
        let item = stored_item(serde_json::json!({
            "total": total,
            "done": &done,
        }));

        let text = serde_json::to_string(&item).expect("queue item should serialize");
        let restored: StoredItem =
            serde_json::from_str(&text).expect("non-byte-aligned bitmap round-trips");
        let segments = restored.segments.expect("segments survive the round trip");
        assert_eq!(segments.total, total);
        assert_eq!(segments.done, done);
    }
}
