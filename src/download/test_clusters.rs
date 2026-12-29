use super::*;

#[cfg(test)]
mod sizing_guard_tests {
    use super::*;
    
    #[test]
    fn sizing_guard_balances_the_counter_when_dropped() {
        let inflight = Rc::new(Cell::new(0));
        let guard = SizingGuard::new(Rc::clone(&inflight));
        assert_eq!(inflight.get(), 1);
    
        let second = SizingGuard::new(Rc::clone(&inflight));
        assert_eq!(inflight.get(), 2);
    
        drop(guard);
        assert_eq!(inflight.get(), 1);
        drop(second);
        assert_eq!(inflight.get(), 0);
    }
}

#[cfg(test)]
mod gettext_template_tests {
    use super::*;
    
    #[test]
    fn inserted_values_are_not_rescanned_as_placeholders() {
        assert_eq!(
            format_gettext_template(
                "Restored {restored}/{total}; first failure: {filename}: {error}",
                &[
                    ("restored", "2"),
                    ("total", "5"),
                    ("filename", "video-{total}.mkv"),
                    ("error", "file contains {restored}"),
                ],
            ),
            "Restored 2/5; first failure: video-{total}.mkv: file contains {restored}"
        );
    }
    
    #[test]
    fn unknown_placeholders_are_preserved() {
        assert_eq!(
            format_gettext_template("Unknown {other}; value {value}", &[("value", "ok")]),
            "Unknown {other}; value ok"
        );
    }
}

#[cfg(test)]
mod collection_projection_tests {
    use super::*;
    
    #[test]
    fn restore_status_policy_preserves_gallery_and_playlist_semantics() {
        use DownloadStatus::{Cancelled, Done, Downloading, Failed, Paused, Queued};
    
        assert_eq!(
            restored_collection_child_status(CollectionProjectionKind::Gallery, Failed, Queued),
            Failed
        );
        assert_eq!(
            restored_collection_child_status(CollectionProjectionKind::Gallery, Paused, Queued),
            Paused
        );
        assert_eq!(
            restored_collection_child_status(CollectionProjectionKind::Playlist, Failed, Queued),
            Queued
        );
        assert_eq!(
            restored_collection_child_status(CollectionProjectionKind::Playlist, Failed, Downloading),
            Failed
        );
        assert_eq!(
            restored_collection_child_status(CollectionProjectionKind::Gallery, Done, Cancelled),
            Done
        );
    }
    
    #[test]
    fn playlist_projection_summary_updates_done_and_progress_incrementally() {
        let mut summary = CollectionProjectionSummary {
            total: 3,
            done: 1,
            progress_sum: 1.75,
        };
    
        summary.update(DownloadStatus::Downloading, 0.25, DownloadStatus::Done, 1.0);
    
        assert_eq!(summary.done, 2);
        assert!((summary.progress_sum - 2.5).abs() < f64::EPSILON);
        assert!((summary.fraction() - (2.5 / 3.0)).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod saturating_count_tests {
    use super::saturating_u32;
    
    #[test]
    fn count_conversion_saturates_without_truncating() {
        assert_eq!(saturating_u32(0), 0);
        assert_eq!(saturating_u32(42), 42);
        assert_eq!(saturating_u32(usize::MAX), u32::MAX);
    }
}

#[cfg(test)]
mod probe_json_key_tests {
    use super::{probe_cookie_identity, probe_json_key};
    use crate::referrer::SourceIdentity;
    
    #[test]
    fn cookie_probe_identity_uses_a_128_bit_digest_suffix() {
        let suffix = super::cookie_identity_suffix(b"stable test cookie export");
        let digest = suffix.strip_prefix("#cookies:").expect("cookie digest");
        assert_eq!(
            digest.len(),
            32,
            "cache identity should retain 128 digest bits"
        );
    }
    
    #[tokio::test]
    async fn probe_cookie_identity_refuses_bare_browser_profile() {
        assert_eq!(
            probe_cookie_identity("brave", "https://example.com/watch").await,
            None,
            "a bare browser profile cannot be content-bound"
        );
        assert_eq!(
            probe_cookie_identity("none", "https://example.com/watch").await,
            Some(String::new())
        );
    }
    
    #[test]
    fn probe_json_key_uses_the_same_origin_identity_as_downloads() {
        let page = "https://media.example.test/watch?id=42".to_string();
        let first = probe_json_key(
            page.clone(),
            "none".to_string(),
            None,
            Some("https://source.example.test/watch/private?token=one#player"),
        );
        let same_origin = probe_json_key(
            page.clone(),
            "none".to_string(),
            None,
            Some("https://source.example.test/other/path?token=two#other"),
        );
        let different_origin = probe_json_key(
            page.clone(),
            "none".to_string(),
            None,
            Some("https://other.example.test/watch?token=one"),
        );
        let no_source = probe_json_key(page.clone(), "none".to_string(), None, None);
        let invalid_source = probe_json_key(page, "none".to_string(), None, Some("file:///etc/passwd"));
    
        assert_eq!(
            first, same_origin,
            "source page paths and queries do not change the forwarded origin"
        );
        assert_ne!(
            first, different_origin,
            "different source origins must not share JSON"
        );
        assert_ne!(
            first, no_source,
            "a source-bound probe must not match an unbound download"
        );
        assert_eq!(no_source.3, SourceIdentity::Absent);
        assert_eq!(invalid_source.3, SourceIdentity::Invalid);
        assert_ne!(
            invalid_source, no_source,
            "an invalid source must not be treated as an absent source"
        );
    }
}

