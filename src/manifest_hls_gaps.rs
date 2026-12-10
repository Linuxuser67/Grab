//! Conservative handling for unavailable HLS media segments.

use m3u8_rs::MediaPlaylist;

use super::ManifestError;

pub(super) struct GapRemovalPlan {
    /// Source segment positions that must not be requested or written locally.
    pub(super) segments: Vec<bool>,
}

/// Omit explicitly unavailable segments from complete media playlists.
///
/// A live gap changes the sequence-to-resource history across snapshots, so
/// live and LL-HLS captures remain on the yt-dlp fallback path. The local
/// playlist contains only resources Grab actually fetched; it does not invent
/// a discontinuity because EXT-X-GAP alone does not assert a timestamp reset.
pub(super) fn plan_gap_removal(
    playlist: &MediaPlaylist,
    is_live: bool,
) -> Result<GapRemovalPlan, ManifestError> {
    let mut segments = vec![false; playlist.segments.len()];
    for (index, segment) in playlist.segments.iter().enumerate() {
        let mut gap_tags = segment.unknown_tags.iter().filter(|tag| tag.tag == "X-GAP");
        let Some(gap_tag) = gap_tags.next() else {
            continue;
        };
        if gap_tags.next().is_some()
            || gap_tag
                .rest
                .as_deref()
                .is_some_and(|attributes| !attributes.trim().is_empty())
        {
            return Err(unsupported_gap("duplicate or malformed EXT-X-GAP tag"));
        }
        segments[index] = true;
    }

    if segments.iter().any(|skip| *skip) && is_live {
        return Err(unsupported_gap(
            "live gaps cannot be reconciled safely across playlist snapshots",
        ));
    }

    Ok(GapRemovalPlan { segments })
}

fn unsupported_gap(reason: &str) -> ManifestError {
    ManifestError::UnsupportedPlaylistFeature(format!("#EXT-X-GAP: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{HlsResourceKind, plan_hls_media_playlist};

    const BASE_URL: &str = "https://cdn.example.test/path/media.m3u8";

    #[test]
    fn complete_playlist_skips_gap_resources_without_fabricating_discontinuities() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\nfirst.ts\n#EXT-X-GAP\n#EXTINF:4,\nunavailable.ts\n#EXTINF:4,\nlast.ts\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("complete playlist with a gap should be planned");

        let segment_urls = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .map(|resource| resource.url.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            segment_urls,
            [
                "https://cdn.example.test/path/first.ts",
                "https://cdn.example.test/path/last.ts",
            ]
        );

        let local_bytes = plan.local_playlist_bytes().expect("local playlist");
        let local_text = String::from_utf8(local_bytes).expect("local playlist is UTF-8");
        assert!(!local_text.contains("#EXT-X-GAP"));
        let local =
            m3u8_rs::parse_media_playlist_res(local_text.as_bytes()).expect("parse local playlist");
        assert_eq!(local.segments.len(), 2);
        assert!(
            local.segments.iter().all(|segment| !segment.discontinuity),
            "a missing segment alone does not signal a timestamp discontinuity"
        );
    }

    #[test]
    fn discontinuity_on_a_skipped_gap_is_carried_to_the_next_kept_segment() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\nfirst.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-GAP\n#EXTINF:4,\nunavailable.ts\n#EXTINF:4,\nlast.ts\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("discontinuity across a gap should be retained");

        let local_bytes = plan.local_playlist_bytes().expect("local playlist");
        let local = m3u8_rs::parse_media_playlist_res(&local_bytes).expect("parse local playlist");
        assert_eq!(local.segments.len(), 2);
        assert!(!local.segments[0].discontinuity);
        assert!(
            local.segments[1].discontinuity,
            "the discontinuity before the omitted segment still applies to the next retained segment"
        );
    }

    #[test]
    fn implicit_byte_ranges_continue_across_a_skipped_gap() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\n#EXT-X-BYTERANGE:4@0\nmedia.mp4\n#EXT-X-GAP\n#EXTINF:4,\n#EXT-X-BYTERANGE:4\nmedia.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:4\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("implicit range after a gap should retain its source offset");

        let segments = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .collect::<Vec<_>>();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].range.expect("first range").offset, 0);
        assert_eq!(segments[1].range.expect("third source range").offset, 8);
    }

    #[test]
    fn method_none_key_reset_inside_a_gap_is_preserved_for_the_next_kept_segment() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/encrypted.key\"\n#EXTINF:4,\nencrypted.ts\n#EXT-X-GAP\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4,\nunavailable.ts\n#EXTINF:4,\nclear.ts\n#EXT-X-ENDLIST\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("METHOD=NONE inside a gap should carry forward");

        let keys = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Key)
            .collect::<Vec<_>>();
        assert_eq!(
            keys.len(),
            1,
            "the earlier encrypted segment still needs its key"
        );
        let local_bytes = plan.local_playlist_bytes().expect("local playlist");
        let local_text = String::from_utf8(local_bytes).expect("local playlist is UTF-8");
        assert_eq!(local_text.matches("#EXT-X-KEY:").count(), 2);
        assert!(local_text.contains("#EXT-X-KEY:METHOD=NONE"));
        let local =
            m3u8_rs::parse_media_playlist_res(local_text.as_bytes()).expect("parse local playlist");
        assert_eq!(local.segments.len(), 2);
        assert_eq!(
            local.segments[0].key.as_ref().map(|key| key.method.clone()),
            Some(m3u8_rs::KeyMethod::AES128)
        );
        assert!(
            local.segments[1].key.is_none(),
            "METHOD=NONE is represented by an explicit key tag, then no active key"
        );
    }

    #[test]
    fn static_gap_after_implicit_aes128_key_falls_back() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MEDIA-SEQUENCE:700
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
first.ts
#EXT-X-GAP
#EXTINF:4,
unavailable.ts
#EXTINF:4,
last.ts
#EXT-X-ENDLIST
"#;

        assert!(
            matches!(
                plan_hls_media_playlist(BASE_URL, body),
                Err(ManifestError::UnsupportedEncryption)
            ),
            "removing a gap must not shift the implicit AES-128 IV sequence for later segments"
        );
    }

    #[test]
    fn static_gap_with_explicit_aes128_iv_remains_supported() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MEDIA-SEQUENCE:700
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x000000000000000000000000000002bc
#EXTINF:4,
first.ts
#EXT-X-GAP
#EXTINF:4,
unavailable.ts
#EXTINF:4,
last.ts
#EXT-X-ENDLIST
"#;

        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("explicit IV does not depend on the compacted local segment position");
        let local = m3u8_rs::parse_media_playlist_res(
            &plan
                .local_playlist_bytes()
                .expect("serialize local playlist"),
        )
        .expect("parse local playlist");
        assert_eq!(local.segments.len(), 2);
        assert!(
            local.segments.iter().all(|segment| {
                segment.key.as_ref().is_some_and(|key| {
                    key.iv.as_deref() == Some("0x000000000000000000000000000002bc")
                })
            }),
            "the explicit source IV must be retained on each kept segment"
        );
    }

    #[test]
    fn live_playlists_omit_gap_segments_with_stable_source_sequences() {
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXT-X-GAP\n#EXTINF:4,\nunavailable.ts\n#EXTINF:4,\n102.ts\n";
        let plan = plan_hls_media_playlist(BASE_URL, body)
            .expect("live playlist with a gap should plan, omitting the gap");
        assert!(plan.is_live);
        let segment_urls = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .map(|resource| resource.url.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            segment_urls,
            [
                "https://cdn.example.test/path/100.ts",
                "https://cdn.example.test/path/102.ts",
            ]
        );
        let sequences = plan
            .local_playlist
            .segments
            .iter()
            .map(|segment| {
                crate::manifest::standard_live_resource_sequence(&segment.uri)
                    .expect("staged segment keeps its source sequence")
            })
            .collect::<Vec<_>>();
        assert_eq!(sequences, [100, 102]);
    }

    #[test]
    fn live_accumulator_reconciles_windows_around_a_gap_segment() {
        let first = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXT-X-GAP\n#EXTINF:4,\nunavailable.ts\n#EXTINF:4,\n102.ts\n";
        let first_plan = plan_hls_media_playlist(BASE_URL, first)
            .expect("first live snapshot with a gap should plan");
        let mut accumulator = crate::manifest::HlsLiveAccumulator::new();
        let update = accumulator
            .prepare_update(&first_plan)
            .expect("prepare first snapshot");
        accumulator
            .commit_update_with_budget(update, 0, 0)
            .expect("commit first snapshot");

        let second = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:101\n#EXT-X-GAP\n#EXTINF:4,\nunavailable.ts\n#EXTINF:4,\n102.ts\n#EXTINF:4,\n103.ts\n";
        let second_plan = plan_hls_media_playlist(BASE_URL, second)
            .expect("slid live snapshot with a leading gap should plan");
        let update = accumulator
            .prepare_update(&second_plan)
            .expect("slid snapshot reconciles around the omitted gap");
        assert_eq!(update.resources.len(), 1, "only the new segment is fetched");
        assert!(
            update.resources[0].url.as_str().ends_with("/103.ts"),
            "the new resource is segment 103: {}",
            update.resources[0].url
        );
    }

    #[test]
    fn malformed_gap_markers_fall_back() {
        for marker in ["#EXT-X-GAP:VALUE=YES", "#EXT-X-GAP\n#EXT-X-GAP"] {
            let body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nfirst.ts\n{marker}\n#EXTINF:4,\nunavailable.ts\n#EXT-X-ENDLIST\n"
            );
            assert!(
                plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_err(),
                "malformed marker must fail closed: {marker}"
            );
        }
    }
}
