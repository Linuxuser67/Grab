use super::*;

const BASE_URL: &str = "https://cdn.example.test/path/master.m3u8";

fn parse_local_hls_media_playlist(bytes: &[u8]) -> Result<MediaPlaylist, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    MediaPlaylist::parse(text, &BROADCAST_HLS_PARSE_LIMITS).map_err(|error| error.to_string())
}

#[test]
fn encrypted_map_checks_endlist_once_per_playlist() {
    HLS_ENDLIST_SCAN_COUNT.with(|count| count.set(0));
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;

    assert!(
        validate_rfc8216_playlist_structure(body, HlsPlaylistKind::Media).is_ok(),
        "fixture is a complete encrypted media playlist"
    );
    let scans = HLS_ENDLIST_SCAN_COUNT.with(std::cell::Cell::get);
    assert_eq!(
        scans, 1,
        "ENDLIST should be detected once, not rescanned for every encrypted MAP"
    );
}

#[test]
fn oversized_key_uri_is_rejected_before_per_segment_cloning() {
    // One EXT-X-KEY URI is cloned+resolved per segment during
    // expansion (up to 100k segments): a huge URI must be rejected
    // at planning time, not multiplied.
    let huge_uri = format!("https://cdn.example.test/{}", "a".repeat(5000));
    let body = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"{huge_uri}\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n"
    );
    assert!(
        plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_err(),
        "oversized KEY URI must be rejected"
    );
}

#[test]
fn expanded_variant_budget_counts_stable_variant_id() {
    // One 60 KiB STABLE-VARIANT-ID cloned into 100 rendition choices
    // retains ~6 MB past the 4 MiB expanded-variant budget, which
    // today counts only uri/codecs/video/audio.
    let stable_id = "s".repeat(60_000);
    let renditions: String = (0..100)
        .map(|index| {
            format!(
                "#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"angles\",NAME=\"r{index}\",URI=\"r{index}.m3u8\"\n"
            )
        })
        .collect();
    let body = format!(
        "#EXTM3U\n{renditions}#EXT-X-STREAM-INF:BANDWIDTH=2000000,VIDEO=\"angles\",STABLE-VARIANT-ID=\"{stable_id}\"\nvideo.m3u8\n"
    );
    assert!(
        parse_hls_master_playlist(BASE_URL, body.as_bytes()).is_err(),
        "stable-variant-id bytes cloned per rendition must count toward the expanded budget"
    );
}

#[test]
fn long_playlist_url_cannot_amplify_into_segment_urls() {
    let long_url = format!(
        "https://cdn.example.test/{}/media.m3u8?sig=abc",
        "p".repeat(20_000)
    );
    let segments = "#EXTINF:1,\ns.m4s\n".repeat(2_000);
    let body = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD\n{segments}#EXT-X-ENDLIST\n"
    );
    assert!(
        plan_hls_media_playlist(&long_url, body.as_bytes()).is_err(),
        "a 20 KiB playlist URL must not repeat into every retained segment URL"
    );
}

#[test]
fn media_playlist_probe_preserves_expected_master_classification() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment.ts
"#;

    assert!(matches!(
        parse_hls_master_playlist(BASE_URL, body),
        Err(ManifestError::ExpectedMasterPlaylist)
    ));
}

#[test]
fn rejects_playlists_that_mix_master_and_media_tags() {
    let mixed_master = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
#EXTINF:4,
segment.ts
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, mixed_master).is_err(),
        "a master playlist must not contain media-segment tags"
    );

    let mixed_media = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment.ts
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    assert!(
        plan_hls_media_playlist(BASE_URL, mixed_media).is_err(),
        "a media playlist must not contain master-playlist tags"
    );
}

#[test]
fn rejects_ll_hls_media_only_tags_in_multivariant_playlists() {
    let media_only_tags = [
        r#"#EXT-X-PART-INF:PART-TARGET=0.5"#,
        r#"#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES"#,
        r#"#EXT-X-PART:DURATION=0.5,URI="part.m4s""#,
        r#"#EXT-X-BITRATE:1000"#,
        r#"#EXT-X-SKIP:SKIPPED-SEGMENTS=1"#,
        r#"#EXT-X-PRELOAD-HINT:TYPE=PART,URI="part.m4s""#,
        r#"#EXT-X-RENDITION-REPORT:URI="peer.m3u8",LAST-MSN=1"#,
    ];

    for tag in media_only_tags {
        let body = format!("#EXTM3U\n{tag}\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n");
        assert!(
            validate_rfc8216_playlist_structure(body.as_bytes(), HlsPlaylistKind::Master).is_err(),
            "media-only tag {tag:?} must not appear in a multivariant playlist"
        );
    }
}

#[test]
fn rejects_repeated_part_inf_server_control_and_skip_tags() {
    let duplicate_media_tags = [
        (
            "#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n",
            "EXT-X-PART-INF",
        ),
        (
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO\n",
            "EXT-X-SERVER-CONTROL",
        ),
        (
            "#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n",
            "EXT-X-SKIP",
        ),
    ];

    for (tags, name) in duplicate_media_tags {
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n{tags}#EXTINF:1,\nsegment.ts\n"
        );
        assert!(
            validate_rfc8216_playlist_structure(body.as_bytes(), HlsPlaylistKind::Media).is_err(),
            "{name} must not occur more than once in a media playlist"
        );
    }
}

#[test]
fn permits_multiple_partial_segments_and_rendition_reports() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="10.0.m4s"
#EXT-X-PART:DURATION=0.5,URI="10.1.m4s"
#EXT-X-RENDITION-REPORT:URI="audio.m3u8",LAST-MSN=10
#EXT-X-RENDITION-REPORT:URI="video.m3u8",LAST-MSN=10
"#;

    assert!(
        validate_rfc8216_playlist_structure(body, HlsPlaylistKind::Media).is_ok(),
        "repeatable segment and metadata tags must remain repeatable"
    );
}

#[test]
fn rejects_playlists_without_extm3u_first_line_or_with_bom() {
    // RFC 8216 Sections 4.1 and 4.3.1.1: EXTM3U MUST be the first line
    // and playlist files MUST NOT contain a BOM.
    for body in [
        b"#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        b" #EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        b"\n#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        b"\xef\xbb\xbf#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"
            .as_slice(),
    ] {
        assert!(
            plan_hls_media_playlist(BASE_URL, body).is_err(),
            "media playlist without a first-line EXTM3U must fail parsing"
        );
    }
    let master = b"#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n";
    assert!(
        parse_hls_master_playlist(BASE_URL, master).is_err(),
        "master playlist without a first-line EXTM3U must fail parsing"
    );
}

#[test]
fn accepts_extm3u_first_line_with_trailing_whitespace() {
    // Trailing ASCII whitespace after EXTM3U is tolerated (as on every
    // other playlist line); leading whitespace and BOM stay rejected
    // by rejects_playlists_without_extm3u_first_line_or_with_bom.
    for body in [
        b"#EXTM3U \n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        b"#EXTM3U\t\r\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
    ] {
        assert!(
            plan_hls_media_playlist(BASE_URL, body).is_ok(),
            "trailing whitespace after EXTM3U must be tolerated"
        );
    }
}

#[test]
fn rejects_duplicate_singleton_playlist_tags() {
    let cases = [
        (
            "duplicate version",
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        ),
        (
            "duplicate target duration",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        ),
        (
            "duplicate media sequence",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MEDIA-SEQUENCE:11\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        ),
        (
            "duplicate playlist type",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        ),
        (
            "duplicate discontinuity sequence",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:0\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        ),
        (
            "duplicate end list",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n#EXT-X-ENDLIST\n".as_slice(),
        ),
        (
            "duplicate start",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-START:TIME-OFFSET=0\n#EXT-X-START:TIME-OFFSET=1\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n".as_slice(),
        ),
    ];

    for (name, body) in cases {
        assert!(
            plan_hls_media_playlist(BASE_URL, body).is_err(),
            "{name} must fail parsing"
        );
    }
}

#[test]
fn accepts_supported_playlist_versions_through_version_thirteen() {
    // Draft Section 8 assigns REQ-* to version 12 and non-closed-caption
    // INSTREAM-ID to version 13. Higher versions remain outside this profile.
    for version in [14_usize, 99] {
        let body = format!(
            "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"
        );
        assert!(
            plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_err(),
            "VERSION:{version} must fall back"
        );
        let master = format!(
            "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n"
        );
        assert!(
            parse_hls_master_playlist(BASE_URL, master.as_bytes()).is_err(),
            "master VERSION:{version} must fall back"
        );
    }
    for version in [7_usize, 9, 11, 12, 13] {
        let body = format!(
            "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"
        );
        assert!(
            plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_ok(),
            "VERSION:{version} remains supported"
        );
        let master = format!(
            "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n"
        );
        assert!(
            parse_hls_master_playlist(BASE_URL, master.as_bytes()).is_ok(),
            "master VERSION:{version} remains supported"
        );
    }
}

#[test]
fn unknown_required_attributes_ignore_the_entire_tag() {
    let body = b"#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\",REQ-FUTURE-MAP=YES\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("unknown REQ-* attributes make their containing tag ignorable");
    assert!(
        !plan
            .resources
            .iter()
            .any(|resource| resource.kind == HlsResourceKind::InitMap),
        "the entire EXT-X-MAP tag must be ignored"
    );
    assert_eq!(plan.resources.len(), 1);
}

#[test]
fn required_attributes_enforce_their_draft_playlist_version() {
    let req_v11 = b"#EXTM3U\n#EXT-X-VERSION:11\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,REQ-VIDEO-LAYOUT=\"CH-STEREO\"\nspatial.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900000\nvideo.m3u8\n";
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, req_v11).err(),
        Some(ManifestError::UnsupportedPlaylist),
        "REQ-* attributes require EXT-X-VERSION:12 or higher"
    );

    let instream_v12 = b"#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",URI=\"audio.m3u8\",INSTREAM-ID=\"audio\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=\"audio\"\nvideo.m3u8\n";
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, instream_v12).err(),
        Some(ManifestError::UnsupportedPlaylist),
        "non-CLOSED-CAPTIONS INSTREAM-ID requires EXT-X-VERSION:13"
    );

    let instream_v13 = String::from_utf8(instream_v12.to_vec())
        .expect("fixture is UTF-8")
        .replace("VERSION:12", "VERSION:13");
    assert!(
        parse_hls_master_playlist(BASE_URL, instream_v13.as_bytes()).is_ok(),
        "version 13 should accept non-caption INSTREAM-ID"
    );

    let closed_caption_v7 = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"cc\",NAME=\"English\",INSTREAM-ID=\"CC1\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS=\"cc\"\nvideo.m3u8\n";
    assert!(
        parse_hls_master_playlist(BASE_URL, closed_caption_v7).is_ok(),
        "CLOSED-CAPTIONS INSTREAM-ID keeps the earlier version requirement"
    );
}

#[test]
fn extinf_title_text_does_not_trigger_required_attribute_version() {
    let body = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,REQ-FOO=VALUE\nsegment.ts\n#EXT-X-ENDLIST\n";
    assert!(
        plan_hls_media_playlist(BASE_URL, body).is_ok(),
        "REQ-like text inside an EXTINF title is not an attribute and must not require version 12"
    );
}

#[test]
fn rejects_duplicate_independent_segments_tags_in_master_playlists() {
    let body = br#"#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, body).is_err(),
        "EXT-X-INDEPENDENT-SEGMENTS must occur at most once in either playlist kind"
    );
}

#[test]
fn master_independent_segments_tag_is_retained_for_child_planning() {
    let with_tag = br#"#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, with_tag)
        .expect("master declaring independent segments should parse");
    assert!(
        master.independent_segments,
        "the master-level declaration must survive master planning"
    );

    let without_tag = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, without_tag)
        .expect("master without the declaration should parse");
    assert!(!master.independent_segments);
}

#[test]
fn rejects_media_sequence_tags_after_the_first_media_segment() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
#EXT-X-MEDIA-SEQUENCE:10
segment.ts
"#;
    assert!(
        plan_hls_media_playlist(BASE_URL, body).is_err(),
        "MEDIA-SEQUENCE must precede the first media segment"
    );
}

#[test]
fn rejects_discontinuity_sequence_tags_after_discontinuities() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-DISCONTINUITY
#EXT-X-DISCONTINUITY-SEQUENCE:7
#EXTINF:4,
segment.ts
"#;
    assert!(
        plan_hls_media_playlist(BASE_URL, body).is_err(),
        "DISCONTINUITY-SEQUENCE must precede every DISCONTINUITY"
    );
}

#[test]
fn rejects_duplicate_attribute_names_in_attribute_lists() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="first.key",URI="second.key"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
    assert!(
        plan_hls_media_playlist(BASE_URL, body).is_err(),
        "duplicate attribute names should be refused rather than silently overwritten"
    );
}

#[test]
fn byte_range_inclusive_end_rejects_empty_and_overflowing_ranges() {
    assert_eq!(
        ManifestByteRange {
            offset: 10,
            length: 5,
        }
        .inclusive_end(),
        Some(14)
    );
    assert_eq!(
        ManifestByteRange {
            offset: 10,
            length: 0,
        }
        .inclusive_end(),
        None
    );
    assert_eq!(
        ManifestByteRange {
            offset: u64::MAX,
            length: 1,
        }
        .inclusive_end(),
        None
    );
}

#[test]
fn inherits_all_same_origin_query_parameters_without_utf8_assumptions() {
    let parent = Url::parse(
        "https://cdn.example.test/master.m3u8?t=opaque&s=signature&e=129600&f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934&%FF=opaque",
    )
    .expect("signed parent URL");
    let mut child = Url::parse("https://cdn.example.test/video/index.m3u8?f=child-value&child=1")
        .expect("child URL");
    inherit_query_parameters_same_origin(&parent, &mut child);
    assert_eq!(
        child.query(),
        Some(
            "f=child-value&child=1&t=opaque&s=signature&e=129600&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934&%FF=opaque"
        ),
        "inherit every parent parameter, preserve its encoding, and let the child override f",
    );

    let mut other_origin =
        Url::parse("https://other.example.test/video/index.m3u8").expect("other origin");
    inherit_query_parameters_same_origin(&parent, &mut other_origin);
    assert_eq!(other_origin.query(), None);
}

#[test]
fn redirect_inherits_parent_query_only_when_the_redirect_drops_it() {
    let parent =
        Url::parse("https://cdn.example.test/master.m3u8?token=A&session=X&label=a%20b&tilde=~")
            .expect("parent URL");

    let mut explicit = Url::parse("https://cdn.example.test/redirected.m3u8?token=B")
        .expect("redirect URL with an explicit query");
    inherit_query_parameters_same_origin_on_redirect(&parent, &mut explicit);
    assert_eq!(explicit.query(), Some("token=B"));

    let mut dropped = Url::parse("https://cdn.example.test/redirected.m3u8").expect("redirect URL");
    inherit_query_parameters_same_origin_on_redirect(&parent, &mut dropped);
    assert_eq!(
        dropped.query(),
        Some("token=A&session=X&label=a%20b&tilde=~"),
        "a redirect with no query inherits the raw parent query unchanged",
    );
}

#[test]
fn plain_mpegts_presentation_excludes_non_concatenable_hls_features() {
    let plain = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment-1.ts
#EXTINF:4,
segment-2.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, plain)
        .expect("plain static HLS playlist should be accepted");
    assert!(plan.is_plain_mpegts_presentation());
    assert_eq!(
        plan.output_container(),
        Some(crate::media_types::ManifestContainer::Ts)
    );

    let fragmented_mp4 = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, fragmented_mp4)
        .expect("fMP4 HLS playlist should be accepted for FFmpeg");
    assert!(!plan.is_plain_mpegts_presentation());
    assert_eq!(
        plan.output_container(),
        Some(crate::media_types::ManifestContainer::Mp4)
    );

    let encrypted = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
segment-1.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, encrypted)
        .expect("AES-128 HLS playlist should be accepted for FFmpeg");
    assert!(!plan.is_plain_mpegts_presentation());
    assert_eq!(
        plan.output_container(),
        Some(crate::media_types::ManifestContainer::Ts)
    );

    let discontinuous = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment-1.ts
#EXT-X-DISCONTINUITY
#EXTINF:4,
segment-2.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, discontinuous)
        .expect("discontinuous HLS playlist should be accepted for FFmpeg");
    assert!(!plan.is_plain_mpegts_presentation());
    assert_eq!(
        plan.output_container(),
        Some(crate::media_types::ManifestContainer::Ts)
    );
}

#[test]
fn packed_audio_and_opaque_hls_segments_have_no_mpegts_container_hint() {
    for segment_uri in ["audio.aac", "audio.mp3", "segment"] {
        let body = [
            "#EXTM3U",
            "#EXT-X-TARGETDURATION:6",
            "#EXTINF:6,",
            segment_uri,
            "#EXT-X-ENDLIST",
            "",
        ]
        .join("\n");
        let plan = plan_hls_media_playlist(BASE_URL, body.as_bytes())
            .expect("valid packed-audio or opaque HLS media playlist");
        assert_eq!(
            plan.output_container(),
            None,
            "segment URI {segment_uri:?} is not sufficient evidence of MPEG-TS"
        );
    }
}

#[test]
fn ignores_start_offset_for_complete_and_ordinary_live_recordings() {
    // Complete presentations keep every segment: for them START is a
    // playback hint. A live window applies a negative offset as the join
    // point (asserted below), so only the complete cases stay here.
    for (playlist_type, end_list, start) in [
        (
            "#EXT-X-PLAYLIST-TYPE:VOD\n",
            "#EXT-X-ENDLIST\n",
            "#EXT-X-START:TIME-OFFSET=1.5\n",
        ),
        (
            "#EXT-X-PLAYLIST-TYPE:EVENT\n",
            "#EXT-X-ENDLIST\n",
            "#EXT-X-START:TIME-OFFSET=-1.5,PRECISE=YES\n",
        ),
    ] {
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n{playlist_type}{start}#EXTINF:4,\nfirst.ts\n#EXTINF:4,\nsecond.ts\n{end_list}"
        );
        let plan = plan_hls_media_playlist(BASE_URL, body.as_bytes())
            .expect("START is a playback hint, not a recording selection");
        assert_eq!(plan.resources.len(), 2);
        assert_eq!(plan.local_playlist.segments.len(), 2);
        assert!(
            plan.local_playlist.start.is_none(),
            "the local recording playlist must not inherit EXT-X-START"
        );
        let local = plan
            .local_playlist_bytes()
            .expect("serialized local playlist");
        let local =
            parse_local_hls_media_playlist(&local).expect("serialized playlist should parse");
        assert!(local.start.is_none());
        assert_eq!(local.segments.len(), 2);
    }
}

#[test]
fn rejects_negative_zero_extinf_segments() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:-0,
negative-zero.ts
#EXTINF:4,
regular.ts
#EXT-X-ENDLIST
"#;

    assert!(matches!(
        plan_hls_media_playlist(BASE_URL, body),
        Err(ManifestError::InvalidDuration)
    ));
}

#[test]
fn rejects_extinf_values_the_parser_would_discard() {
    for duration in ["", ".", "-1", "1e1", "+2", ".5"] {
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:{duration},\ninvalid.ts\n#EXT-X-ENDLIST\n"
        );
        assert!(
            matches!(
                plan_hls_media_playlist(BASE_URL, body.as_bytes()),
                Err(ManifestError::InvalidDuration)
            ),
            "invalid EXTINF duration {duration:?} must not fall back to zero"
        );
    }
}

#[test]
fn rejects_segments_without_extinf_when_zero_durations_are_allowed() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\nmissing-extinf.ts\n#EXT-X-ENDLIST\n";

    assert!(matches!(
        plan_hls_media_playlist(BASE_URL, body),
        Err(ManifestError::InvalidDuration)
    ));
}

#[test]
fn accepts_zero_duration_extinf_segments() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:0,
zero-duration.ts
#EXTINF:4,
regular.ts
#EXT-X-ENDLIST
"#;

    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("zero-duration EXTINF is a valid non-negative decimal duration");
    assert_eq!(plan.local_playlist.segments.len(), 2);
    assert_eq!(plan.local_playlist.segments[0].duration.get(), 0.0);
    assert_eq!(plan.local_playlist.segments[1].duration.get(), 4.0);
}

#[test]
fn expanded_master_rejects_non_finite_start_offsets_before_broadcast_hls_parsing() {
    let body = br#"#EXTM3U
#EXT-X-DEFINE:NAME="offset",VALUE="1e999"
#EXT-X-START:TIME-OFFSET={$offset}
#EXT-X-STREAM-INF:BANDWIDTH=1000
variant.m3u8
"#;
    let result = parse_hls_master_playlist(BASE_URL, body);
    assert!(
        matches!(&result, Err(ManifestError::InvalidDuration)),
        "variable expansion must not bypass the finite master TIME-OFFSET guard: {result:?}"
    );
}

#[test]
fn master_playlist_rejects_non_finite_start_offsets_before_parsing() {
    let body = b"#EXTM3U\n#EXT-X-START:TIME-OFFSET=1e999\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nvariant.m3u8\n";
    let result = parse_hls_master_playlist(BASE_URL, body);
    assert!(
        matches!(&result, Err(ManifestError::InvalidDuration)),
        "a non-finite master TIME-OFFSET must be rejected before broadcast-hls parsing: {result:?}"
    );
}

#[test]
fn invalid_start_offsets_and_unknown_required_attributes_fall_back() {
    let overflowing_offset = "9".repeat(400);
    let invalid_offset = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-START:TIME-OFFSET={overflowing_offset}\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n"
    );
    assert!(matches!(
        plan_hls_media_playlist(BASE_URL, invalid_offset.as_bytes()),
        Err(ManifestError::InvalidDuration)
    ));

    let required_attribute = b"#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-TARGETDURATION:4\n#EXT-X-START:TIME-OFFSET=1.5,REQ-FOO=YES\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";
    let plan = plan_hls_media_playlist(BASE_URL, required_attribute)
        .expect("unrecognized REQ-* makes EXT-X-START itself ignorable");
    assert!(plan.local_playlist.start.is_none());
    assert_eq!(plan.resources.len(), 1);
}

#[test]
fn mixed_case_playlist_types_and_benign_extension_tags_are_accepted() {
    for (value, end_list) in [
        ("vod", true),
        ("Vod", true),
        ("VOD", true),
        ("event", false),
        ("EVENT", false),
        ("live", false),
    ] {
        let end = if end_list { "#EXT-X-ENDLIST\n" } else { "" };
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:{value}\n#EXTINF:4,\nsegment.ts\n{end}"
        );
        plan_hls_media_playlist(BASE_URL, body.as_bytes())
            .unwrap_or_else(|error| panic!("{value}: {error}"));
    }

    let vod_without_end_list =
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:vod\n#EXTINF:4,\nsegment.ts\n";
    let vod_plan = plan_hls_media_playlist(BASE_URL, vod_without_end_list)
        .expect("declared VOD playlists are finite without ENDLIST");
    assert!(!vod_plan.is_live);
    assert!(vod_plan.end_list);

    let event_without_end_list =
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4,\nsegment.ts\n";
    let event_plan = plan_hls_media_playlist(BASE_URL, event_without_end_list)
        .expect("EVENT playlists without ENDLIST remain live");
    assert!(event_plan.is_live);
    assert!(!event_plan.end_list);

    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-ALLOW-CACHE:NO\n#EXT-X-BITRATE:1200\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";
    let plan =
        plan_hls_media_playlist(BASE_URL, body).expect("benign extension tags should be ignored");
    assert_eq!(plan.resources.len(), 1);
    let local = String::from_utf8(plan.local_playlist_bytes().expect("local playlist"))
        .expect("local playlist is UTF-8");
    assert!(!local.contains("EXT-X-BITRATE"));
    assert!(!local.contains("EXT-X-ALLOW-CACHE"));
}

#[test]
fn unsupported_playlist_type_names_the_rejected_tag() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:LINEAR\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedPlaylistFeature(
            "#EXT-X-PLAYLIST-TYPE:LINEAR".to_string(),
        ))
    );
}

#[test]
fn destination_assemblable_candidate_accepts_one_leading_init_section() {
    let fragmented_mp4 = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, fragmented_mp4)
        .expect("fMP4 HLS playlist should be accepted");
    assert!(plan.is_destination_assemblable_candidate());
    assert!(plan.is_single_init_fmp4_presentation());
    assert!(!plan.is_plain_mpegts_presentation());

    let repeated_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, repeated_map)
        .expect("repeated fMP4 init section should plan");
    assert!(plan.is_destination_assemblable_candidate());
    assert_eq!(plan.resources.len(), 3, "one init section and two segments");

    let late_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXTINF:4,
segment-1.m4s
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, late_map)
        .expect("late fMP4 init section should still plan");
    assert!(!plan.is_destination_assemblable_candidate());

    let ranged_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4",BYTERANGE="720@0"
#EXTINF:4,
segment-1.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, ranged_map)
        .expect("ranged fMP4 init section should still plan");
    assert!(!plan.is_destination_assemblable_candidate());

    let encrypted_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-1.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, encrypted_map)
        .expect("encrypted fMP4 playlist should still plan");
    assert!(!plan.is_destination_assemblable_candidate());

    let discontinuous_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-DISCONTINUITY
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, discontinuous_map)
        .expect("discontinuous fMP4 playlist should still plan");
    assert!(!plan.is_destination_assemblable_candidate());
}

#[test]
fn aes128_live_candidate_accepts_identity_encrypted_ts_window() {
    let live = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
200.ts
#EXTINF:4,
201.ts
"#;
    let plan =
        plan_hls_media_playlist(BASE_URL, live).expect("encrypted live playlist should plan");
    assert!(plan.is_live);
    assert!(plan.is_aes128_mpegts_live_candidate());
    // Neither existing incremental path may claim it: byte assembly
    // cannot append ciphertext, and the FFmpeg VOD path excludes live.
    assert!(!plan.is_destination_assemblable_candidate());
    assert!(!plan.is_incremental_aes128_mpegts_vod_candidate());

    // Implicit IVs (no IV attribute) and a later rotation to a clear
    // segment stay candidates: decryption derives the IV from the
    // media sequence and passes clear segments through.
    let rotating = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
201.ts
"#;
    let plan =
        plan_hls_media_playlist(BASE_URL, rotating).expect("mixed live playlist should plan");
    assert!(plan.is_aes128_mpegts_live_candidate());
}

#[test]
fn aes128_live_candidate_accepts_complete_encrypted_byte_ranges() {
    let live = br#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
#EXT-X-BYTERANGE:576@0
shared.ts
#EXTINF:4,
#EXT-X-BYTERANGE:576@576
shared.ts
"#;
    let plan = plan_hls_media_playlist(BASE_URL, live)
        .expect("ranged encrypted live playlist should plan");
    assert!(plan.is_live);

    let segment_resources = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == HlsResourceKind::Segment)
        .collect::<Vec<_>>();
    assert_eq!(
        segment_resources
            .iter()
            .map(|resource| resource.range)
            .collect::<Vec<_>>(),
        vec![
            Some(ManifestByteRange {
                offset: 0,
                length: 576
            }),
            Some(ManifestByteRange {
                offset: 576,
                length: 576
            })
        ]
    );
    assert!(
        plan.local_playlist
            .segments
            .iter()
            .all(|segment| segment.byte_range.is_none()),
        "localized segment files contain exactly the requested source range"
    );
    assert!(
        plan.is_aes128_mpegts_live_candidate(),
        "complete ordinary AES-128 media-segment ranges are decryptable independently"
    );
}

#[test]
fn aes128_live_candidate_rejects_unsupported_shapes() {
    let cases: &[(&str, &[u8])] = &[
        (
            "sample-aes",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="key.bin"
#EXTINF:4,
200.ts
"#,
        ),
        (
            "non-identity keyformat",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",KEYFORMAT="example"
#EXTINF:4,
200.ts
"#,
        ),
        (
            "opaque non-TS segment URI",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.bin
"#,
        ),
        (
            "init map",
            br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
200.m4s
"#,
        ),
        (
            "discontinuity",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.ts
#EXT-X-DISCONTINUITY
#EXTINF:4,
201.ts
"#,
        ),
        (
            "all clear",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXTINF:4,
200.ts
"#,
        ),
    ];
    for (label, fixture) in cases {
        if *label == "sample-aes" || *label == "non-identity keyformat" {
            // Intake rejects SAMPLE-AES and non-identity keyformats
            // outright; they never reach a plan.
            assert!(
                plan_hls_media_playlist(BASE_URL, fixture).is_err(),
                "sample-aes must be rejected at intake"
            );
            continue;
        }
        let plan = plan_hls_media_playlist(BASE_URL, fixture)
            .unwrap_or_else(|_| panic!("{label} fixture should plan"));
        assert!(
            !plan.is_aes128_mpegts_live_candidate(),
            "{label} must not be a live AES-128 candidate"
        );
    }
}

#[test]
fn incremental_clear_vod_candidate_accepts_discontinuities_and_changing_init_maps() {
    let discontinuous = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-DISCONTINUITY
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, discontinuous)
        .expect("discontinuous clear fMP4 playlist should plan");
    assert!(!plan.is_destination_assemblable_candidate());
    assert!(plan.is_incremental_clear_vod_candidate());

    let changing_maps = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init-1.mp4"
#EXTINF:4,
segment-1.m4s
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI="init-2.mp4"
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, changing_maps)
        .expect("VOD with changing init maps should plan");
    assert!(plan.is_incremental_clear_vod_candidate());
    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::InitMap)
            .count(),
        2
    );

    let ranged = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
#EXT-X-BYTERANGE:100@0
segment.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, ranged).expect("ranged fMP4 playlist should plan");
    assert!(!plan.is_incremental_clear_vod_candidate());

    let encrypted = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
    let plan =
        plan_hls_media_playlist(BASE_URL, encrypted).expect("encrypted fMP4 playlist should plan");
    assert!(!plan.is_incremental_clear_vod_candidate());

    let plain = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment-1.m4s
#EXTINF:4,
segment-2.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, plain).expect("simple fMP4 playlist should plan");
    assert!(!plan.is_incremental_clear_vod_candidate());
    assert!(plan.is_destination_assemblable_candidate());
}

/// An origin that gates its media playlists behind per-key URLs answers a
/// keyless variant request with a short advert playlist instead of the live
/// stream. The keys are advertised in the multivariant playlist, so the key
/// has to travel on the variant URL.
#[test]
fn master_playlist_attaches_the_advertised_mouflon_key_to_its_variants() {
    let body = br#"#EXTM3U
#EXT-X-MOUFLON:PSCH:v2:KEYONE0000000000000
#EXT-X-MOUFLON:PSCH:v2:KEYTWO0000000000000
#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=1280x720
video/720.m3u8?playlistType=lowLatency
"#;
    let plan = parse_hls_master_playlist(BASE_URL, body).expect("keyed master playlist");
    let url = plan.variants[0].url.as_str();
    assert!(url.contains("psch=v2"), "the key scheme must travel: {url}");
    assert!(
        url.contains("pkey=KEYONE0000000000000"),
        "the advertised key must travel: {url}"
    );
    assert!(
        url.contains("playlistType=lowLatency"),
        "the variant's own query must survive: {url}"
    );
}

#[test]
fn mouflon_v2_decrypts_llhls_part_uris_before_resource_planning() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-MOUFLON:PSCH:v2:NTK9aqcLmNFMWrpQ
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MOUFLON:URI:https://cdn.example.test/live/_=YNKBk3+1mFa_.m4s
#EXT-X-PART:DURATION=0.5,URI="https://cdn.example.test/decoy/media.mp4",INDEPENDENT=YES
#EXT-X-MOUFLON:URI:https://cdn.example.test/live/_cNKBk3+1mFa_.m4s
#EXT-X-PART:DURATION=0.5,URI="https://cdn.example.test/decoy/media.mp4"
"#;

    let plan = plan_hls_media_playlist(BASE_URL, body).expect("MOUFLON v2 LL-HLS plan");
    let urls: Vec<&str> = plan
        .resources
        .iter()
        .map(|resource| resource.url.as_str())
        .collect();

    assert!(
        urls.iter().any(|url| url.ends_with("/live/_part-7.0_.m4s")),
        "the first part must use its decoded URI: {urls:?}"
    );
    assert!(
        urls.iter().any(|url| url.ends_with("/live/_part-7.1_.m4s")),
        "the second part must use its decoded URI: {urls:?}"
    );
    assert!(
        !urls.iter().any(|url| url.contains("decoy")
            || url.contains("YNKBk3")
            || url.contains("cNKBk3")
            || url.contains("pvscYFj")),
        "neither decoys nor encrypted URI tokens may be planned: {urls:?}"
    );
}

#[test]
fn mouflon_v2_uses_the_playlist_url_pkey_when_the_psch_tag_is_absent() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXTINF:2.0,
#EXT-X-MOUFLON:URI:https://cdn.example.test/live/_pvscYFj4g21a_.mp4
https://cdn.example.test/decoy/media.mp4
"#;
    let manifest_url = format!("{BASE_URL}?pkey={}", concat!("NTK9aqcL", "mNFMWrpQ"));

    let plan = plan_hls_media_playlist(&manifest_url, body).expect("MOUFLON v2 media plan");
    assert!(
        plan.resources.iter().any(|resource| {
            resource.url.path().ends_with("/live/_segment-7_.mp4")
                && resource.url.query_pairs().any(|(name, _)| name == "pkey")
        }),
        "the pkey query parameter must select the URI-decryption key: {:?}",
        plan.resources
            .iter()
            .map(|resource| resource.url.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn mouflon_v2_rejects_encrypted_uris_with_an_unknown_pkey() {
    let body = br#"#EXTM3U
#EXT-X-MOUFLON:PSCH:v2:UNKNOWN_PKEY
#EXT-X-TARGETDURATION:2
#EXTINF:2.0,
#EXT-X-MOUFLON:URI:https://cdn.example.test/live/_pvscYFj4g21a_.mp4
https://cdn.example.test/decoy/media.mp4
"#;

    assert!(matches!(
        plan_hls_media_playlist(BASE_URL, body),
        Err(ManifestError::UnsupportedPlaylistFeature(_))
    ));
}

/// MOUFLON media playlists carry the real resource in a proprietary line and
/// a decoy in the standard tag; the decoy answers 404 for every media unit,
/// so a standard client downloads nothing.
#[test]
fn mouflon_media_uris_replace_the_decoy_part_and_segment_urls() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-MOUFLON:PSCH:v2:KEYONE0000000000000
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init.mp4"
#EXT-X-MOUFLON:URI:https://cdn.example.test/real/7.0.m4s
#EXT-X-PART:DURATION=0.5,URI="https://cdn.example.test/decoy/media.mp4",INDEPENDENT=YES
#EXT-X-MOUFLON:URI:https://cdn.example.test/real/7.1.m4s
#EXT-X-PART:DURATION=0.5,URI="https://cdn.example.test/decoy/media.mp4"
#EXT-X-PROGRAM-DATE-TIME:2026-12-29T16:42:00Z
#EXTINF:1.0,
#EXT-X-MOUFLON:URI:https://cdn.example.test/real/7.mp4
https://cdn.example.test/decoy/media.mp4
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body).expect("mouflon LL-HLS plan");
    let urls: Vec<String> = plan
        .resources
        .iter()
        .map(|resource| resource.url.as_str().to_string())
        .collect();
    assert!(
        urls.iter().any(|url| url.ends_with("/real/7.0.m4s")),
        "the part must plan the MOUFLON resource: {urls:?}"
    );
    assert!(
        !urls.iter().any(|url| url.contains("decoy")),
        "the decoy must never be fetched: {urls:?}"
    );

    // A playlist whose segments have no parts takes the standard planner, where
    // the MOUFLON line precedes the bare media URI instead.
    let plain = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXTINF:2.0,
#EXT-X-MOUFLON:URI:https://cdn.example.test/real/8.mp4
https://cdn.example.test/decoy/media.mp4
"#;
    let plan = plan_hls_media_playlist(BASE_URL, plain).expect("mouflon media plan");
    let urls: Vec<String> = plan
        .resources
        .iter()
        .map(|resource| resource.url.as_str().to_string())
        .collect();
    assert!(
        urls.iter().any(|url| url.ends_with("/real/8.mp4")),
        "the segment must plan the MOUFLON resource: {urls:?}"
    );
    assert!(
        !urls.iter().any(|url| url.contains("decoy")),
        "the decoy must never be fetched: {urls:?}"
    );
}

#[test]
fn master_playlist_keeps_variants_in_manifest_order_and_audio_renditions() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1200000,AVERAGE-BANDWIDTH=1000000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",AUDIO="audio"
video/720.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=200000,URI="video/thumbs.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1920x1080
video/1080.m3u8
"#;
    let plan = parse_hls_master_playlist(BASE_URL, body)
        .expect("valid master playlist should produce picker options");

    assert_eq!(plan.variants.len(), 2);
    assert_eq!(
        plan.variants[0].url.as_str(),
        "https://cdn.example.test/path/video/720.m3u8"
    );
    assert_eq!(plan.variants[0].bandwidth, 1_200_000);
    assert_eq!(plan.variants[0].width, Some(1280));
    assert_eq!(plan.variants[0].height, Some(720));
    assert_eq!(plan.variants[0].audio_group.as_deref(), Some("audio"));
    assert_eq!(plan.variants[1].height, Some(1080));
    assert_eq!(plan.audio_renditions.len(), 1);
    assert_eq!(plan.audio_renditions[0].name, "English");
    assert_eq!(
        plan.audio_renditions[0].url.as_ref().map(Url::as_str),
        Some("https://cdn.example.test/path/audio/en.m3u8")
    );
}

#[test]
fn parser_rejects_hls_masters_over_the_variant_limit() {
    let mut body = String::from("#EXTM3U\n");
    for index in 0..=MAX_HLS_MASTER_VARIANTS {
        body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH=1000000\nhttps://cdn.example.test/{index}.m3u8\n"
        ));
    }
    assert!(matches!(
        parse_hls_master_playlist(BASE_URL, body.as_bytes()),
        Err(ManifestError::Parse(_))
    ));
}

#[test]
fn parser_bounds_video_rendition_expansion_before_materializing_variants() {
    let mut body = String::from("#EXTM3U\n");
    for index in 0..=MAX_HLS_MASTER_VARIANTS {
        body.push_str(&format!(
            "#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"angles\",NAME=\"Camera {index}\",URI=\"video/{index}.m3u8\"\n"
        ));
    }
    // A second dimension makes the old implementation materialize the
    // rendition cross-product before it reaches the post-collect limit.
    for _ in 0..=MAX_HLS_MASTER_VARIANTS {
        body.push_str("#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO=\"angles\"\nvideo/main.m3u8\n");
    }

    assert!(matches!(
        parse_hls_master_playlist(BASE_URL, body.as_bytes()),
        Err(ManifestError::Parse(_))
    ));
}

#[test]
fn parser_rejects_hls_masters_over_the_combined_rendition_limit() {
    let mut body = String::from("#EXTM3U\n");
    for index in 0..=MAX_HLS_MASTER_RENDITIONS {
        body.push_str(&format!(
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio-{index}\",NAME=\"English {index}\",URI=\"audio/{index}.m3u8\"\n"
        ));
    }
    body.push_str("#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=\"audio-0\"\nvideo.m3u8\n");
    assert!(matches!(
        parse_hls_master_playlist(BASE_URL, body.as_bytes()),
        Err(ManifestError::Parse(_))
    ));
}

#[test]
fn required_variant_attributes_skip_only_the_affected_variant() {
    // Draft Section 4.4.6.2: an unrecognized REQ-VIDEO-LAYOUT makes the
    // client ignore that variant (and its URI line), not the playlist.
    // The same per-variant rule applies to any REQ-* attribute Grab
    // does not implement; sibling variants stay selectable.
    for attribute in [
        r#"REQ-VIDEO-LAYOUT="CH-STEREO""#,
        r#"REQ-UNSUPPORTED-FEATURE="value""#,
    ] {
        let body = format!(
            "#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,{attribute}\n{{$missing}}.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n"
        );
        let plan = parse_hls_master_playlist(BASE_URL, body.as_bytes())
            .unwrap_or_else(|_| panic!("sibling variant must survive {attribute}"));
        assert_eq!(plan.variants.len(), 1, "only the REQ variant is skipped");
        assert!(plan.variants[0].url.path().ends_with("video.m3u8"));

        let only_required =
            format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,{attribute}\nvideo.m3u8\n");
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, only_required.as_bytes()).err(),
            Some(ManifestError::UnsupportedPlaylist),
            "a master whose only variant carries {attribute} has no supported variant"
        );
    }
}

#[test]
fn required_rendition_attributes_skip_rendition_and_dependent_variants() {
    // Section 6.3.1 forward-compatibility: a tag carrying an
    // unrecognized REQ-* attribute must be ignored. For EXT-X-MEDIA
    // that drops the rendition, and variants referencing its group
    // can no longer be selected either.
    for attribute in [
        r#"REQ-VIDEO-LAYOUT="CH-STEREO""#,
        r#"REQ-UNSUPPORTED-FEATURE="value""#,
    ] {
        let body = format!(
            "#EXTM3U\n#EXT-X-VERSION:12\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio-req\",NAME=\"English req\",URI=\"{{$missing}}.m3u8\",{attribute}\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",URI=\"audio/en.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"audio-req\"\nvideo-req.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=\"audio\"\nvideo.m3u8\n"
        );
        let plan = parse_hls_master_playlist(BASE_URL, body.as_bytes())
            .unwrap_or_else(|_| panic!("sibling rendition and variant must survive {attribute}"));
        assert_eq!(
            plan.variants.len(),
            1,
            "only the dependent variant is skipped"
        );
        assert!(plan.variants[0].url.path().ends_with("video.m3u8"));
        assert_eq!(plan.audio_renditions.len(), 1);
        assert_eq!(plan.audio_renditions[0].group_id, "audio");

        let only_required = format!(
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",URI=\"audio/en.m3u8\",{attribute}\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=\"audio\"\nvideo.m3u8\n"
        );
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, only_required.as_bytes()).err(),
            Some(ManifestError::UnsupportedPlaylist),
            "filtering the only rendition leaves no supported variant for {attribute}"
        );
    }

    // An unreferenced REQ-* rendition is simply absent; the variant
    // does not depend on it.
    let unreferenced = br#"#EXTM3U
#EXT-X-VERSION:12
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs-req",NAME="Req subs",URI="subs/req.m3u8",REQ-UNSUPPORTED-FEATURE="value"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    let plan = parse_hls_master_playlist(BASE_URL, unreferenced)
        .expect("unreferenced REQ rendition must not fail the master");
    assert_eq!(plan.variants.len(), 1);
    assert!(plan.subtitle_renditions.is_empty());

    // A rejected rendition does not make its GROUP-ID unusable when a
    // sibling rendition of the same type and group remains supported.
    let shared_group = br#"#EXTM3U
#EXT-X-VERSION:12
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="Unsupported",URI="audio/unsupported.m3u8",REQ-FEATURE="future"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
    let plan = parse_hls_master_playlist(BASE_URL, shared_group)
        .expect("a supported sibling keeps the rendition group usable");
    assert_eq!(plan.variants.len(), 1);
    assert_eq!(plan.audio_renditions.len(), 1);
    assert_eq!(plan.audio_renditions[0].name, "English");
}

#[test]
fn default_rendition_without_autoselect_attribute_is_valid() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;

    let plan =
        parse_hls_master_playlist(BASE_URL, body).expect("AUTOSELECT is optional when DEFAULT=YES");
    assert!(plan.audio_renditions[0].is_default);
    assert!(!plan.audio_renditions[0].is_autoselect);
}

#[test]
fn rejects_invalid_autoselect_value_when_default_is_no() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",AUTOSELECT=MAYBE,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;

    assert!(matches!(
        parse_hls_master_playlist(BASE_URL, body),
        Err(ManifestError::UnsupportedPlaylist)
    ));
}

#[test]
fn default_rendition_with_explicit_autoselect_no_is_rejected() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=NO,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;

    assert!(matches!(
        parse_hls_master_playlist(BASE_URL, body),
        Err(ManifestError::InvalidAudioGroup)
    ));
}

#[test]
fn master_playlist_preserves_audio_and_subtitle_rendition_selection_metadata() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",ASSOC-LANGUAGE="fr",DEFAULT=YES,AUTOSELECT=YES,CHANNELS="6",CHARACTERISTICS="public.accessibility.describes-video",URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English Forced",LANGUAGE="en",ASSOC-LANGUAGE="fr",AUTOSELECT=YES,FORCED=YES,CHARACTERISTICS="public.accessibility.transcribes-spoken-dialog,public.accessibility.describes-music-and-sound",URI="subs/en-forced.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",AUDIO="audio",SUBTITLES="subs"
video.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, body).expect("valid rendition metadata");

    let audio = &master.audio_renditions[0];
    assert_eq!(audio.language.as_deref(), Some("en"));
    assert_eq!(audio.assoc_language.as_deref(), Some("fr"));
    assert!(audio.is_default);
    assert!(audio.is_autoselect);
    assert_eq!(audio.channels.as_deref(), Some("6"));
    assert_eq!(
        audio.characteristics.as_deref(),
        Some("public.accessibility.describes-video")
    );

    let subtitle = &master.subtitle_renditions[0];
    assert_eq!(subtitle.language.as_deref(), Some("en"));
    assert_eq!(subtitle.assoc_language.as_deref(), Some("fr"));
    assert!(subtitle.is_autoselect);
    assert!(subtitle.is_forced);
    assert_eq!(
        subtitle.characteristics.as_deref(),
        Some(
            "public.accessibility.transcribes-spoken-dialog,public.accessibility.describes-music-and-sound"
        )
    );
}

#[test]
fn master_playlist_preserves_mainstream_apple_codec_and_video_range_metadata() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="stereo",NAME="English stereo",CHANNELS="2",DEFAULT=YES,AUTOSELECT=YES,URI="audio/aac.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="surround",NAME="English surround",CHANNELS="6",DEFAULT=YES,AUTOSELECT=YES,URI="audio/eac3.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2",AUDIO="stereo",VIDEO-RANGE=SDR
avc-aac.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=12000000,RESOLUTION=3840x2160,CODECS="hvc1.2.4.L150.B0,ec-3",AUDIO="surround",VIDEO-RANGE=PQ
hevc-eac3-pq.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=10000000,RESOLUTION=3840x2160,CODECS="hvc1.2.4.L120.B0,ac-3",AUDIO="surround",VIDEO-RANGE=HLG
hevc-ac3-hlg.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, body)
        .expect("mainstream Apple HLS variants should remain selectable");

    assert_eq!(master.variants.len(), 3);
    assert_eq!(
        master.variants[0].codecs.as_deref(),
        Some("avc1.640028,mp4a.40.2")
    );
    assert_eq!(master.variants[0].video_range.as_deref(), Some("SDR"));
    assert_eq!(
        master.variants[1].codecs.as_deref(),
        Some("hvc1.2.4.L150.B0,ec-3")
    );
    assert_eq!(master.variants[1].video_range.as_deref(), Some("PQ"));
    assert_eq!(
        master.variants[2].codecs.as_deref(),
        Some("hvc1.2.4.L120.B0,ac-3")
    );
    assert_eq!(master.variants[2].video_range.as_deref(), Some("HLG"));
    assert_eq!(master.audio_renditions[0].channels.as_deref(), Some("2"));
    assert_eq!(master.audio_renditions[1].channels.as_deref(), Some("6"));
}

#[test]
fn skips_variants_with_hdcp_level_type_0() {
    // RFC 8216 Section 4.3.4.2: clients without output copy protection
    // SHOULD NOT load a variant whose HDCP-LEVEL is not NONE. That
    // excludes the variant, not the whole master playlist.
    let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,HDCP-LEVEL=TYPE-0
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, body).err(),
        Some(ManifestError::NoVideoVariants),
        "a master with only HDCP-restricted variants has nothing to play"
    );
    let mixed = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=4000000,HDCP-LEVEL=TYPE-1
video/uhd.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/hd.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, mixed)
        .expect("unrestricted variants must survive an HDCP sibling");
    assert_eq!(master.variants.len(), 1);
    assert_eq!(master.variants[0].bandwidth, 1_000_000);
    let grouped = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main",URI="video/main.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=4000000,HDCP-LEVEL=TYPE-0,VIDEO="angles"
video/uhd.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/hd.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, grouped)
        .expect("an HDCP group variant must not sink the plain sibling");
    assert_eq!(master.variants.len(), 1);
    assert_eq!(master.variants[0].bandwidth, 1_000_000);
    let allowed = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,HDCP-LEVEL=NONE
video.m3u8
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, allowed).is_ok(),
        "HDCP-LEVEL=NONE explicitly requires no copy protection"
    );
}

#[test]
fn unsupported_hls_video_range_falls_back() {
    let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS="avc1.640028,mp4a.40.2",VIDEO-RANGE=UNKNOWN
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedPlaylist)
    );
}

#[test]
fn accepts_default_video_rendition_without_autoselect() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Director's Cut",DEFAULT=YES,URI="video/director.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="angles"
video/main.m3u8
"#;
    let plan = parse_hls_master_playlist(BASE_URL, body)
        .expect("VIDEO defaults do not require AUTOSELECT");
    assert_eq!(plan.variants.len(), 1);
    assert_eq!(
        plan.variants[0].video_rendition_name.as_deref(),
        Some("Director's Cut")
    );
}

#[test]
fn rejects_blank_rendition_group_ids_and_names() {
    let blank_group = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=" ",NAME="English",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO=" "
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, blank_group).err(),
        Some(ManifestError::InvalidAudioGroup)
    );

    let blank_name = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME=" ",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, blank_name).err(),
        Some(ManifestError::InvalidAudioGroup)
    );
}

#[test]
fn rejects_default_renditions_with_explicit_autoselect_no() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=NO,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, body).err(),
        Some(ManifestError::InvalidAudioGroup)
    );
}

#[test]
fn rejects_multiple_default_renditions_in_one_group() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="French",LANGUAGE="fr",DEFAULT=YES,AUTOSELECT=YES,URI="audio/fr.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, body).err(),
        Some(ManifestError::InvalidAudioGroup)
    );
}

#[test]
fn accepts_duplicate_autoselect_preference_signatures_in_one_group() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English Main",LANGUAGE="en",AUTOSELECT=YES,URI="audio/main.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English Alternate",LANGUAGE="en",AUTOSELECT=YES,URI="audio/alternate.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"
video.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, body)
        .expect("RFC 8216 only recommends distinct AUTOSELECT preference signatures");

    assert_eq!(master.audio_renditions.len(), 2);
    assert_eq!(
        master
            .audio_renditions
            .iter()
            .map(|rendition| rendition.name.as_str())
            .collect::<Vec<_>>(),
        ["English Main", "English Alternate"]
    );
}

#[test]
fn closed_caption_groups_are_accepted_when_declared_by_a_variant() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,INSTREAM-ID="CC1"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English Service",LANGUAGE="en",AUTOSELECT=YES,INSTREAM-ID="SERVICE63"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="captions"
video.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, body)
        .expect("a valid in-band closed-caption group should be accepted");

    assert_eq!(master.variants.len(), 1);
    assert_eq!(
        master.variants[0].url.as_str(),
        "https://cdn.example.test/path/video.m3u8"
    );
}

#[test]
fn closed_captions_none_must_apply_to_every_variant() {
    // RFC 8216 Section 4.3.4.2: if any EXT-X-STREAM-INF declares
    // CLOSED-CAPTIONS=NONE, every variant must declare NONE.
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English",INSTREAM-ID="CC1"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="captions"
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,CLOSED-CAPTIONS=NONE
video/b.m3u8
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, body).is_err(),
        "mixed CLOSED-CAPTIONS=NONE and group references must fail parsing"
    );
}

#[test]
fn skips_variants_without_a_positive_bandwidth() {
    // BANDWIDTH is REQUIRED (peak segment bit rate, RFC 8216 Section
    // 4.3.4.2); a zero value makes that one variant unusable, not the
    // whole master.
    let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=0
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, body).err(),
        Some(ManifestError::NoVideoVariants)
    );
    let mixed = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=0
video/broken.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/ok.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, mixed)
        .expect("a usable variant must survive a BANDWIDTH=0 sibling");
    assert_eq!(master.variants.len(), 1);
    assert_eq!(master.variants[0].bandwidth, 1_000_000);
}

#[test]
fn closed_caption_none_does_not_require_a_rendition_group() {
    let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS=NONE
video.m3u8
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, body).is_ok(),
        "CLOSED-CAPTIONS=NONE explicitly declares no in-band captions"
    );
}

#[test]
fn variants_must_reference_a_declared_closed_caption_group() {
    let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="missing"
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedPlaylist)
    );
}

#[test]
fn closed_caption_groups_must_be_used_by_a_variant() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English",LANGUAGE="en",INSTREAM-ID="CC1"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedPlaylist)
    );
}

#[test]
fn closed_caption_renditions_cannot_reference_separate_playlists() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="captions",NAME="English",LANGUAGE="en",INSTREAM-ID="CC1",URI="captions/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="captions"
video.m3u8
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, body).is_err(),
        "closed-caption renditions must not reference a separate playlist"
    );
}

#[test]
fn instream_id_is_rejected_for_non_caption_renditions() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",URI="subs/en.m3u8",INSTREAM-ID="CC1"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,SUBTITLES="subs"
video.m3u8
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, body).is_err(),
        "INSTREAM-ID must not appear on a non-closed-caption rendition"
    );
}

#[test]
fn closed_caption_instream_ids_are_limited_to_supported_hls_values() {
    for instream_id in ["CC0", "CC5", "SERVICE0", "SERVICE64", "OTHER"] {
        let body = format!(
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"captions\",NAME=\"English\",LANGUAGE=\"en\",INSTREAM-ID=\"{instream_id}\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS=\"captions\"\nvideo.m3u8\n"
        );
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body.as_bytes()).err(),
            Some(ManifestError::UnsupportedPlaylist),
            "unexpectedly accepted INSTREAM-ID={instream_id}"
        );
    }
}

#[test]
fn identity_aes_128_session_keys_are_hints_and_media_keys_remain_authoritative() {
    for session_key_tag in [
        "#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"keys/media.key\",IV=0x00000000000000000000000000000001\n",
        "#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"keys/media.key\",IV=0x00000000000000000000000000000001,KEYFORMAT=\"identity\"\n",
    ] {
        let master =
            format!("#EXTM3U\n{session_key_tag}#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n");
        let plan = parse_hls_master_playlist(BASE_URL, master.as_bytes())
            .expect("identity AES-128 session-key hints should be accepted");
        assert_eq!(plan.variants.len(), 1);
        assert_eq!(
            plan.variants[0].url.as_str(),
            "https://cdn.example.test/path/video.m3u8"
        );
    }

    let media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=AES-128,URI="keys/media.key",IV=0x00000000000000000000000000000001,KEYFORMAT="identity"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    let media_plan = plan_hls_media_playlist("https://cdn.example.test/path/video.m3u8", media)
        .expect("media-playlist AES-128 key should be planned normally");
    assert_eq!(
        media_plan
            .resources
            .iter()
            .find(|resource| resource.kind == HlsResourceKind::Key)
            .map(|resource| resource.url.as_str()),
        Some("https://cdn.example.test/path/keys/media.key")
    );
}

#[test]
fn unsupported_hls_session_key_methods_and_formats_are_unused_hints() {
    // Session keys are preloading hints Grab never fetches; an
    // unsupported method/format in a hint cannot affect capture, only
    // the selected media playlist's EXT-X-KEY can.
    for session_key_tag in [
        "#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"keys/media.key\"\n",
        "#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"keys/media.key\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n",
    ] {
        let master =
            format!("#EXTM3U\n{session_key_tag}#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvideo.m3u8\n");
        let plan = parse_hls_master_playlist(BASE_URL, master.as_bytes())
            .expect("unused session-key hints must not reject the master");
        assert_eq!(plan.variants.len(), 1);
    }

    // The acceptance safety property, composed end to end: the hint's
    // method/format is irrelevant, the media EXT-X-KEY decides.
    let hinted_master = br#"#EXTM3U
#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI="keys/media.key"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    assert!(parse_hls_master_playlist(BASE_URL, hinted_master).is_ok());

    let sample_aes_media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="keys/media.key"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist("https://cdn.example.test/path/video.m3u8", sample_aes_media).err(),
        Some(ManifestError::UnsupportedEncryption),
        "SAMPLE-AES media encryption still falls back behind a SAMPLE-AES hint"
    );

    let aes128_media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=AES-128,URI="keys/media.key",KEYFORMAT="identity"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    let media_plan =
        plan_hls_media_playlist("https://cdn.example.test/path/video.m3u8", aes128_media)
            .expect("identity AES-128 media key plans behind a SAMPLE-AES hint");
    assert!(
        media_plan
            .resources
            .iter()
            .any(|resource| resource.kind == HlsResourceKind::Key),
        "the media key resource is still fetched and staged"
    );
}

#[test]
fn quoted_yes_no_enumerated_attributes_still_parse() {
    // Some CDNs quote enumerated YES/NO attributes (FORCED="NO"),
    // which m3u8-rs' strict bool parser rejects, silently dropping
    // the rendition and failing Grab's autoselect count check.
    let body = br#"#EXTM3U
#EXT-X-MEDIA:URI="subs/index.m3u8",TYPE=SUBTITLES,GROUP-ID="subs",LANGUAGE="en",NAME="English",DEFAULT="NO",AUTOSELECT="NO",FORCED="NO"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,SUBTITLES="subs"
video.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, body)
        .expect("quoted YES/NO enumerated attributes should still parse");
    assert_eq!(master.subtitle_renditions.len(), 1);
    assert!(!master.subtitle_renditions[0].is_forced);
    assert!(!master.subtitle_renditions[0].is_default);
    assert!(!master.subtitle_renditions[0].is_autoselect);
}

#[test]
fn alternate_video_renditions_become_independent_video_choices() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main",STABLE-RENDITION-ID="main"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B",URI="angles/camera-b.m3u8",STABLE-RENDITION-ID="camera-b"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1920x1080,VIDEO="angles",STABLE-VARIANT-ID="variant-1080"
video/combined.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, body)
        .expect("valid VIDEO rendition group should be selectable");
    assert_eq!(master.variants.len(), 2);
    assert_eq!(
        master.variants[0].video_rendition_name.as_deref(),
        Some("Main")
    );
    assert_eq!(
        master.variants[0].url.as_str(),
        "https://cdn.example.test/path/video/combined.m3u8"
    );
    assert_eq!(
        master.variants[1].video_rendition_name.as_deref(),
        Some("Camera B")
    );
    assert_eq!(
        master.variants[1].url.as_str(),
        "https://cdn.example.test/path/angles/camera-b.m3u8"
    );
    assert!(
        master.variants.iter().all(|variant| {
            variant.video_rendition_group.as_deref() == Some("angles")
                && variant.height == Some(1080)
        }),
        "all angles retain the source variant's quality metadata"
    );
}

#[test]
fn duplicate_stable_video_rendition_ids_fall_back() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main",URI="main.m3u8",STABLE-RENDITION-ID="same"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B",URI="camera-b.m3u8",STABLE-RENDITION-ID="same"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="angles"
video.m3u8
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, body).is_err(),
        "an empty rendition URI must not silently select a different video track"
    );
}

#[test]
fn empty_video_rendition_uri_falls_back() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B",URI="",STABLE-RENDITION-ID="camera-b"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="angles"
video.m3u8
"#;
    assert!(
        parse_hls_master_playlist(BASE_URL, body).is_err(),
        "an empty URI must fail closed to the yt-dlp fallback"
    );
}

#[test]
fn malformed_or_ambiguous_video_groups_fall_back() {
    let unmatched = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="missing"
video.m3u8
"#;
    let ambiguous_embedded = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,VIDEO="angles"
video.m3u8
"#;
    for body in [unmatched.as_slice(), ambiguous_embedded.as_slice()] {
        assert_eq!(
            parse_hls_master_playlist(BASE_URL, body).err(),
            Some(ManifestError::InvalidVideoGroup)
        );
    }
}

#[test]
fn rejects_variants_with_unmatched_audio_groups() {
    let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1200000,AUDIO="missing"
video/720.m3u8
"#;
    assert_eq!(
        parse_hls_master_playlist(BASE_URL, body).err(),
        Some(ManifestError::InvalidAudioGroup)
    );
}

#[test]
fn rejects_media_playlist_when_cumulative_duration_overflows() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:10000000000000000000
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:9500000000000000000,
first.ts
#EXTINF:9500000000000000000,
second.ts
#EXT-X-ENDLIST
"#;

    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::DurationOverflow)
    );
}

#[test]
fn local_playlist_round_trips_with_map_and_preserves_sequence_and_target() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:99
#EXT-X-MEDIA-SEQUENCE:338559
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init.mp4",BYTERANGE="16@0"
#EXTINF:3.2,
#EXT-X-BYTERANGE:4@16
media.mp4
#EXTINF:4,
#EXT-X-BYTERANGE:4
media.mp4
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("valid VOD playlist should produce a local fetch plan");

    assert_eq!(plan.resources.len(), 3);
    assert_eq!(plan.resources[0].kind, HlsResourceKind::InitMap);
    assert_eq!(
        plan.resources[0].range,
        Some(ManifestByteRange {
            offset: 0,
            length: 16
        })
    );
    assert_eq!(
        plan.resources[1].range,
        Some(ManifestByteRange {
            offset: 16,
            length: 4
        })
    );
    assert_eq!(
        plan.resources[2].range,
        Some(ManifestByteRange {
            offset: 20,
            length: 4
        })
    );

    let bytes = plan
        .local_playlist_bytes()
        .expect("local playlist should serialize");
    let parsed =
        parse_local_hls_media_playlist(&bytes).expect("serialized local playlist should parse");
    assert_eq!(parsed.msn.value(), 338_559);
    assert_eq!(parsed.target_duration, 4);
    assert_eq!(parsed.version, 6);
    assert_eq!(parsed.playlist_type, Some(PlaylistType::Vod));
    assert!(parsed.endlist);
    assert_eq!(parsed.segments.len(), 2);
    assert!(
        (parsed.segments[0].duration.get() - 3.2).abs() < 0.000_001,
        "the serialized first segment retains its source duration"
    );
    assert_eq!(parsed.segments[1].duration.get(), 4.0);
    assert!(
        parsed.segments[0].uri.starts_with("segment-000000-"),
        "local segment names include their remote resource identity"
    );
    assert!(
        parsed.segments[0]
            .map
            .as_ref()
            .is_some_and(|map| map.uri.starts_with("init-"))
    );
    assert!(
        parsed
            .segments
            .iter()
            .all(|segment| segment.byte_range.is_none())
    );
    assert!(
        parsed.segments[0]
            .map
            .as_ref()
            .is_some_and(|map| map.byte_range.is_none())
    );
}

#[test]
fn completed_local_live_capture_rebuilds_without_remote_resources() {
    let source = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n900.ts\n",
    )
    .expect("plan initial live playlist");
    let mut accumulator = HlsLiveAccumulator::new();
    let update = accumulator
        .prepare_update(&source)
        .expect("prepare first live window");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit first live window");

    let local_bytes = accumulator
        .local_playlist_bytes()
        .expect("serialize committed local capture");
    let restored = HlsPlan::from_local_capture(BASE_URL, &local_bytes).expect("rebuild local plan");

    assert!(!restored.is_live);
    assert!(restored.end_list);
    assert!(restored.resources.is_empty());
    let local = parse_local_hls_media_playlist(
        &restored
            .local_playlist_bytes()
            .expect("serialize rebuilt local plan"),
    )
    .expect("parse rebuilt local plan");
    assert_eq!(local.segments.len(), 1);
    assert_eq!(local.segments[0].uri, source.resources[0].filename);
    assert_eq!(local.playlist_type, Some(PlaylistType::Vod));
    assert!(local.endlist);
}

#[test]
fn llhls_control_tags_are_planned_and_preload_hints_are_not_fetched() {
    let blocking = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXTINF:2,
1.ts
"#;
    let plan = plan_hls_media_playlist(BASE_URL, blocking)
        .expect("blocking reload playlist should be accepted");
    assert_eq!(
        plan.low_latency
            .as_ref()
            .and_then(|state| state.blocking_reload),
        Some((1, None))
    );
    assert_eq!(plan.resources.len(), 1);

    let partial = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-MAP:URI="init.mp4"
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-PART:DURATION=0.5,URI="100.0.m4s",INDEPENDENT=YES
#EXTINF:0.5,
100.m4s
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="100.1.m4s"
#EXT-X-RENDITION-REPORT:URI="audio.m3u8",LAST-MSN=100,LAST-PART=0
"#;
    let plan =
        plan_hls_media_playlist(BASE_URL, partial).expect("part playlist should be accepted");
    assert_eq!(
        plan.resources.len(),
        2,
        "one init map and one confirmed part"
    );
    assert!(
        plan.resources
            .iter()
            .any(|resource| resource.url.path().ends_with("100.0.m4s"))
    );
    assert!(
        !plan
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("100.m4s"))
    );
    assert!(
        !plan
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("100.1.m4s"))
    );
    assert!(
        plan.resources
            .iter()
            .any(|resource| resource.kind == HlsResourceKind::InitMap)
    );
}

#[test]
fn llhls_blocking_reload_query_parameters_are_stripped() {
    let media_body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n1.ts\n";
    let master_body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    // A handed-over URL keeps the caller's own query (playlist hint, token);
    // only the player session's delivery directive is dropped.
    let retained_query = "playlistType=lowLatency&token=opaque-token-7f3a-9c21";
    for parameter in ["_HLS_msn=12", "_HLS_part=1", "_HLS_skip=YES"] {
        let media_url = format!("https://cdn.example.test/live.m3u8?{retained_query}&{parameter}");
        let plan = plan_hls_media_playlist(&media_url, media_body)
            .expect("a handed-over LL-HLS media URL must still plan");
        assert_eq!(
            plan.requested_playlist_url.query(),
            Some(retained_query),
            "only the {parameter} delivery directive leaves the requested URL"
        );
        assert_eq!(
            plan.playlist_url.query(),
            Some(retained_query),
            "only the {parameter} delivery directive leaves the planned URL"
        );
        let master_url =
            format!("https://cdn.example.test/master.m3u8?{retained_query}&{parameter}");
        let master = parse_hls_master_playlist(&master_url, master_body)
            .expect("a handed-over LL-HLS master URL must still parse");
        assert_eq!(master.variants.len(), 1, "the variant survives the strip");
    }
}

#[test]
fn encrypted_complete_segments_with_ll_control_tags_use_standard_hls_planner() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4.0,
segment.ts
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("encrypted complete-segment LL-HLS playlist");
    assert!(plan.is_live);
    assert!(plan.low_latency.is_none());
    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Key)
            .count(),
        1
    );
    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .count(),
        1
    );
    let local = parse_local_hls_media_playlist(
        &plan
            .local_playlist_bytes()
            .expect("serialize local playlist"),
    )
    .expect("parse local playlist");
    let keys = resolved_hls_segment_keys(&local).expect("resolve local identity keys");
    assert_eq!(
        keys[0].as_ref().map(|key| key.method),
        Some(EncryptionMethod::Aes128)
    );
}

#[test]
fn llhls_delta_skip_advances_the_first_visible_media_sequence() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:1000
#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24.0
#EXT-X-SKIP:SKIPPED-SEGMENTS=6
#EXTINF:2.0,
1006.ts
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("supported delta playlist should be accepted");
    assert_eq!(
        plan.low_latency
            .as_ref()
            .map(|state| state.unit_ids[0].clone()),
        Some(hls_ll::HlsLiveUnitId::Segment(1006))
    );
    assert_eq!(plan.resources.len(), 1);
    assert!(
        plan.resources[0]
            .filename
            .starts_with("segment-ll-00000000000000001006-full-")
    );
    assert_eq!(
        plan.low_latency
            .as_ref()
            .and_then(|state| state.can_skip_until),
        Some(Duration::from_secs(24))
    );
}

#[test]
fn ordinary_live_playlist_is_planned_with_absolute_media_sequence_names() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:100
#EXTINF:3.7,
100.ts
#EXTINF:4,
101.ts
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("ordinary live media playlist should be accepted");

    assert!(plan.is_live);
    assert!(!plan.end_list);
    assert_eq!(plan.source_target_duration, 4);
    assert_eq!(plan.resources.len(), 2);
    assert!(plan.resources[0].filename.starts_with("segment-000100-"));
    assert!(plan.resources[1].filename.starts_with("segment-000101-"));

    let local = parse_local_hls_media_playlist(
        &plan
            .local_playlist_bytes()
            .expect("serialize local VOD snapshot"),
    )
    .expect("local snapshot parses");
    assert_eq!(local.msn.value(), 100);
    assert_eq!(local.target_duration, 4);
    assert_eq!(local.playlist_type, Some(PlaylistType::Vod));
    assert!(
        local.endlist,
        "the local snapshot is always finalized VOD syntax"
    );
}

#[test]
fn live_accumulator_appends_only_new_sequences_and_restores_from_staging() {
    let mut accumulator = HlsLiveAccumulator::new();
    let first = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&first)
        .expect("initial live snapshot can be committed");
    assert_eq!(update.resources.len(), 2);
    assert!(update.changed);
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial media resources");
    assert_eq!(accumulator.segment_count(), 2);

    let staged = accumulator
        .local_playlist_bytes()
        .expect("serialize resumable local playlist");
    let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(&staged)
        .expect("restore staged live recording");

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:101\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n",
    )
    .expect("overlapping live snapshot");
    let update = restored
        .prepare_update(&next)
        .expect("overlapping segments remain stable");
    assert!(update.changed);
    assert_eq!(update.resources.len(), 1);
    assert!(
        update.resources[0].filename.starts_with("segment-000102-"),
        "only the unseen sequence should be fetched"
    );
    restored
        .commit_update_with_budget(update, 0, 0)
        .expect("append unseen media sequence");
    assert_eq!(restored.segment_count(), 3);

    let repeated = restored
        .prepare_update(&next)
        .expect("repeated playlist remains valid");
    assert!(!repeated.changed);
    assert!(repeated.resources.is_empty());
    restored
        .commit_update_with_budget(repeated, 0, 0)
        .expect("commit no-op playlist reload");
    assert_eq!(restored.segment_count(), 3);
}

#[test]
fn segment_only_ll_prefix_truncation_keeps_unit_index_aligned() {
    let mut accumulator = HlsLiveAccumulator::new();
    let first = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:2,\n100.ts\n#EXTINF:2,\n101.ts\n",
    )
    .expect("segment-only LL metadata is accepted");

    let mut update = accumulator
        .prepare_update(&first)
        .expect("prepare segment-only LL snapshot");
    assert!(
        matches!(
            &update.kind,
            HlsLiveUpdateKind::LowLatency {
                standard_segments: true,
                ..
            }
        ),
        "complete-segment LL metadata must use standard segment reconciliation"
    );
    assert!(update.retain_new_segment_prefix(1));
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit the complete first-segment prefix");

    assert_eq!(accumulator.segment_count(), 1);
    assert_eq!(
        accumulator.last_ll_unit(),
        Some(&hls_ll::HlsLiveUnitId::Segment(100)),
        "the LL unit index must be truncated with the committed segment prefix"
    );

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12.0\n#EXT-X-MEDIA-SEQUENCE:101\n#EXTINF:2,\n101.ts\n",
    )
    .expect("next segment-only LL snapshot with no overlap");
    let update = accumulator
        .prepare_update(&next)
        .expect("an exact next MSN must be accepted after the staged prefix");
    assert_eq!(update.resources.len(), 1);
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit the next complete segment");

    assert_eq!(accumulator.segment_count(), 2);
    assert_eq!(
        accumulator.last_ll_unit(),
        Some(&hls_ll::HlsLiveUnitId::Segment(101))
    );
}

#[test]
fn live_accumulator_restores_inert_ad_markers_after_restart() {
    let mut accumulator = HlsLiveAccumulator::new();
    let snapshot = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXT-X-CUE-OUT:30\n#EXTINF:4,\n101.ts\n#EXT-X-CUE-IN\n#EXTINF:4,\n102.ts\n",
    )
    .expect("live playlist carrying inert ad markers");
    let update = accumulator
        .prepare_update(&snapshot)
        .expect("prepare ad-marked live snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit ad-marked live snapshot");

    let staged = accumulator
        .local_playlist_bytes()
        .expect("serialize ad-marked capture");
    let restored = HlsLiveAccumulator::from_local_playlist_bytes(&staged)
        .expect("inert ad markers must survive capture restoration");
    assert_eq!(restored.segment_count(), 3);
}

#[test]
fn live_accumulator_rejects_non_ad_unknown_tags_when_restoring() {
    let mut accumulator = HlsLiveAccumulator::new();
    let snapshot = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n",
    )
    .expect("live snapshot");
    let update = accumulator
        .prepare_update(&snapshot)
        .expect("prepare live snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit live snapshot");
    let staged = accumulator
        .local_playlist_bytes()
        .expect("serialize staged capture");
    let staged = String::from_utf8(staged).expect("staged playlist is UTF-8");
    let staged = staged.replacen("#EXTINF:", "#EXT-X-FOO:bar\n#EXTINF:", 1);

    assert_eq!(
        HlsLiveAccumulator::from_local_playlist_bytes(staged.as_bytes()).err(),
        Some(ManifestError::UnsupportedPlaylist)
    );
}

#[test]
fn live_accumulator_rejects_an_oversized_snapshot_before_expanding_it() {
    let mut snapshot = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n0.ts\n",
    )
    .expect("small live snapshot");
    // Drop the resource too: without the early limit check, expansion fails
    // with UnsupportedPlaylist instead of the expected capture limit.
    snapshot.resources = Box::default();
    let segment = snapshot.local_playlist.segments[0].clone();
    snapshot.local_playlist.segments = vec![segment; MAX_HLS_LIVE_SEGMENTS + 1];

    assert_eq!(
        HlsLiveAccumulator::new().prepare_update(&snapshot).err(),
        Some(ManifestError::LiveCaptureLimit)
    );
}

#[test]
fn live_accumulator_preserves_last_commit_when_byte_limit_is_reached() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:650\n#EXTINF:4,\n650.ts\n",
    )
    .expect("initial live playlist");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial live playlist");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial live playlist");
    accumulator
        .restore_resource_bytes(MAX_HLS_LIVE_CAPTURE_BYTES - 1)
        .expect("restore a capture just below the byte limit");

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:651\n#EXTINF:4,\n651.ts\n",
    )
    .expect("next live playlist");
    let update = accumulator
        .prepare_update(&next)
        .expect("prepare the next live window");
    assert_eq!(
        accumulator.commit_update_with_budget(update, 0, 2),
        Err(ManifestError::LiveCaptureLimit)
    );
    assert_eq!(accumulator.segment_count(), 1);
    assert_eq!(
        accumulator.resource_bytes(),
        MAX_HLS_LIVE_CAPTURE_BYTES - 1,
        "the failed aggregate commit must not mutate the video track byte total"
    );
    let bytes = accumulator
        .local_playlist_bytes()
        .expect("serialize the last committed playlist");
    let playlist = parse_local_hls_media_playlist(&bytes).expect("parse last committed playlist");
    assert_eq!(playlist.segments.len(), 1);
    assert!(playlist.segments[0].uri.starts_with("segment-000650-"));
}

#[test]
fn live_accumulator_upgrades_playlist_version_for_later_init_maps() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:600\n#EXTINF:4,\n600.ts\n",
    )
    .expect("initial MPEG-TS live playlist");
    let initial_update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial live playlist");
    accumulator
        .commit_update_with_budget(initial_update, 0, 0)
        .expect("commit initial live playlist");
    let first = parse_local_hls_media_playlist(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize initial local playlist"),
    )
    .expect("parse initial local playlist");
    assert_eq!(first.version, 3);

    let later = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:601\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n601.m4s\n",
    )
    .expect("later fMP4 live playlist with init map");
    let later_update = accumulator
        .prepare_update(&later)
        .expect("prepare later init-map window");
    accumulator
        .commit_update_with_budget(later_update, 0, 0)
        .expect("commit later init-map window");
    let accumulated = parse_local_hls_media_playlist(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize upgraded local playlist"),
    )
    .expect("parse upgraded local playlist");
    assert_eq!(accumulated.version, 6);
    assert!(
        accumulated.segments[1]
            .map
            .as_ref()
            .is_some_and(|map| map.uri.starts_with("init-"))
    );
}

#[test]
fn every_discontinuity_tag_contributes_to_the_following_segment_epoch() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXTINF:4,\nfirst.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nsecond.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nthird.ts\n";
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("consecutive discontinuity tags precede the segment they apply to");
    assert_eq!(
        plan.discontinuity_epochs.as_ref(),
        [7, 9, 12],
        "DSEQ is the declared base plus every discontinuity tag before each URI"
    );

    let serialized = plan
        .local_playlist_bytes()
        .expect("serialize the lossless discontinuity timeline");
    let (serialized_counts, trailing_count) =
        hls_discontinuity_tag_counts(&serialized).expect("count serialized discontinuity tags");
    assert_eq!(serialized_counts, [0, 2, 3]);
    assert_eq!(trailing_count, 0);

    let restored = HlsLiveAccumulator::from_local_playlist_bytes(&serialized)
        .expect("restore the serialized local capture");
    let restored_bytes = restored
        .local_playlist_bytes()
        .expect("serialize the restored local capture");
    let (restored_counts, trailing_count) =
        hls_discontinuity_tag_counts(&restored_bytes).expect("count restored discontinuity tags");
    assert_eq!(restored_counts, [0, 2, 3]);
    assert_eq!(trailing_count, 0);
}

#[test]
fn repeated_discontinuity_tags_check_sequence_overflow_per_tag() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551614\n#EXTINF:4,\nfirst.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nsecond.ts\n";
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::DiscontinuitySequenceOverflow),
        "the second tag overflows DSEQ even though the parser represents only one bool"
    );
}

#[test]
fn discontinuity_sequence_overflow_is_not_a_duration_overflow() {
    let result = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551615\n#EXTINF:4,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n",
    );
    assert_eq!(
        result.err(),
        Some(ManifestError::DiscontinuitySequenceOverflow),
        "DSN overflow must be detected while planning, not reported as a duration overflow"
    );
}

#[test]
fn live_accumulator_resyncs_after_media_sequence_renumbering() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let renumbered = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n#EXTINF:4,\n203.ts\n",
    )
    .expect("renumbered live snapshot");
    assert_eq!(
        hls_standard_live_segment_identity(&initial.local_playlist.segments[1], None),
        hls_standard_live_segment_identity(&renumbered.local_playlist.segments[0], None),
        "standard live resource identity must ignore the staged filename's MSN prefix"
    );
    let update = accumulator
        .prepare_update(&renumbered)
        .expect("a forward media-sequence renumber with identity overlap is continuous");

    assert_eq!(update.new_segments.len(), 1);
    assert!(
        update
            .resources
            .iter()
            .all(|resource| resource.url.path().ends_with("/203.ts")),
        "only the newly appended segment should be fetched: {:?}",
        update.resources
    );
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit renumbered snapshot");
    assert_eq!(
        accumulator
            .local_playlist
            .as_ref()
            .map(|playlist| playlist.msn.value()),
        Some(200),
        "the local VOD sequence remains anchored to the first committed segment"
    );

    let following = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:901\n#EXTINF:4,\n202.ts\n#EXTINF:4,\n203.ts\n#EXTINF:4,\n204.ts\n",
    )
    .expect("following renumbered live snapshot");
    let update = accumulator
        .prepare_update(&following)
        .expect("identity tracking continues after the renumber");
    assert_eq!(update.new_segments.len(), 1);
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("/204.ts"))
    );
}

#[test]
fn live_accumulator_falls_back_to_identity_overlap_after_msn_mismatch() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    // The playlist MSN says that the first segment is 201, but its
    // resource identity says that the retained 202.ts segment overlaps.
    // A strict MSN mismatch must not prevent the identity fallback.
    let shifted = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:201\n#EXTINF:4,\n202.ts\n#EXTINF:4,\n203.ts\n",
    )
    .expect("shifted live snapshot");
    let update = accumulator
        .prepare_update(&shifted)
        .expect("recover the overlap by stable resource identity");

    assert_eq!(update.new_segments.len(), 1);
    assert_eq!(update.resources.len(), 1);
    assert!(
        update.resources[0].url.path().ends_with("/203.ts"),
        "only the genuinely new segment should be fetched: {:?}",
        update.resources
    );
}

#[test]
fn aes128_resource_names_follow_the_retained_encrypted_window() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial encrypted live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial encrypted snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial encrypted snapshot");
    let names = accumulator
        .aes128_mpegts_resource_names()
        .expect("encrypted window yields staged segment names");
    assert_eq!(
        names.len(),
        2,
        "both window segments, key resource excluded"
    );
    assert!(
        names
            .iter()
            .all(|name| name.starts_with("segment-") && name.ends_with(".bin")),
        "localized staged names: {names:?}"
    );
    assert_ne!(names[0], names[1]);
    assert_eq!(
        accumulator.plain_mpegts_resource_names(),
        None,
        "encrypted windows are not plain-appendable"
    );

    let mut clear = HlsLiveAccumulator::new();
    let plain = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n",
    )
    .expect("clear live snapshot");
    let update = clear
        .prepare_update(&plain)
        .expect("prepare clear snapshot");
    clear
        .commit_update_with_budget(update, 0, 0)
        .expect("commit clear snapshot");
    assert_eq!(
        clear.aes128_mpegts_resource_names(),
        None,
        "all-clear windows stay on the plain path"
    );
}

#[test]
fn live_implicit_aes128_iv_does_not_resync_after_media_sequence_renumbering() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("initial encrypted live snapshot");
    let initial_keys = resolved_hls_segment_keys(&initial.local_playlist)
        .expect("resolve initial live identity keys");
    assert!(
        initial_keys.iter().all(|key| {
            key.as_ref()
                .is_some_and(|key| key.method == EncryptionMethod::Aes128 && key.iv.is_none())
        }),
        "the fixture must use source-derived implicit IVs"
    );
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial encrypted snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial encrypted snapshot");

    let renumbered = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n#EXTINF:4,\n203.ts\n",
    )
    .expect("renumbered encrypted live snapshot");

    assert!(
        matches!(
            accumulator.prepare_update(&renumbered),
            Err(ManifestError::LiveSequenceGap)
        ),
        "renumbered encrypted captures with implicit IVs must end rather than reuse old local sequence numbers"
    );
}

#[test]
fn live_accumulator_accepts_a_consecutive_window_after_sequence_renumbering() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let renumbered = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("renumbered snapshot with one overlapping segment");
    let update = accumulator
        .prepare_update(&renumbered)
        .expect("recognize overlap after media-sequence renumbering");
    assert_eq!(update.new_segments.len(), 1);
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit renumbered snapshot");

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:902\n#EXTINF:4,\n203.ts\n",
    )
    .expect("next one-segment window with no overlap");
    let update = accumulator
        .prepare_update(&next)
        .expect("accept only the exact successor of the last staged MSN");
    assert_eq!(update.new_segments.len(), 1);
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("/203.ts"))
    );
}

#[test]
fn live_accumulator_matches_the_latest_valid_repeated_uri_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n",
    )
    .expect("initial live snapshot with repeated segment URIs");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let renumbered = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n",
    )
    .expect("renumbered snapshot");
    let update = accumulator
        .prepare_update(&renumbered)
        .expect("choose the overlap that reaches the retained tail");

    assert_eq!(update.new_segments.len(), 1);
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("/c.ts"))
    );
}

#[test]
fn live_accumulator_uses_msn_alignment_for_repeated_identity_stale_windows() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n#EXTINF:4,\na.ts\n",
    )
    .expect("initial snapshot with a repeated segment URI");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial repeated-identity history");

    let stale = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n",
    )
    .expect("stale snapshot at the retained MSN alignment");
    let update = accumulator
        .prepare_update(&stale)
        .expect("the sequence-aligned snapshot is stale, not new media");

    assert!(update.new_segments.is_empty());
    assert!(update.new_resource_names().next().is_none());
    assert!(!update.changed);
    assert_eq!(accumulator.segment_count(), 4);
}

#[test]
fn live_accumulator_rejects_a_renumbered_window_without_identity_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let unrelated = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n900.ts\n#EXTINF:4,\n901.ts\n",
    )
    .expect("unrelated but structurally valid snapshot");
    assert_eq!(
        accumulator.prepare_update(&unrelated).err(),
        Some(ManifestError::LiveSequenceGap),
        "a sequence reset without any captured segment overlap must fail closed"
    );
}

#[test]
fn live_accumulator_rejects_a_snapshot_before_the_captured_start() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let stale = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:199\n#EXTINF:4,\n199.ts\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("stale snapshot");
    assert_eq!(
        accumulator.prepare_update(&stale).err(),
        Some(ManifestError::LiveSequenceGap),
        "a snapshot that reaches behind the retained start must not prepend media"
    );
}

#[test]
fn live_accumulator_rejects_map_uri_changes_but_ignores_program_date_time_changes() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:2026-12-05T08:00:00Z\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n",
    )
    .expect("initial fMP4 live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    // RFC 8216 Section 6.3.4: after a reload the client SHOULD verify
    // each segment still has the same URI (and byte range) as before
    // and halt if it does not. A renamed MAP URI under the same segment
    // URI is exactly that server inconsistency.
    let renamed_map = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"renamed-init-a.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:2026-12-05T08:25:00Z\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n#EXTINF:4,\nnew.m4s\n",
    )
    .expect("renamed-map fMP4 live snapshot");
    assert_eq!(
        accumulator.prepare_update(&renamed_map).err(),
        Some(ManifestError::LiveSequenceGap),
        "a MAP URI change under a retained segment must halt reconciliation"
    );

    // PDT is presentation metadata, not resource identity: a changed
    // PDT spelling for the same resources must not break overlap.
    let pdt_only = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:2026-12-05T08:25:00Z\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n#EXTINF:4,\nnew.m4s\n",
    )
    .expect("PDT-changed fMP4 live snapshot");
    let update = accumulator
        .prepare_update(&pdt_only)
        .expect("PDT spelling must not break media overlap");
    assert_eq!(update.new_segments.len(), 1);
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("/new.m4s"))
    );

    // Signature rotation on the MAP URI strips to the same staged
    // filename (rotating parameters are not identity), so it reconciles.
    let rotated = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init-a.mp4?sig=new&expires=999999\"\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n#EXTINF:4,\nnew.m4s\n",
    )
    .expect("signing-rotated fMP4 live snapshot");
    let update = accumulator
        .prepare_update(&rotated)
        .expect("MAP signature rotation must reconcile");
    assert_eq!(update.new_segments.len(), 1);

    // The restore path reconstructs the same MAP identities.
    let restored = HlsLiveAccumulator::from_local_playlist_bytes(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize committed capture"),
    )
    .expect("restore committed capture");
    assert_eq!(
        restored.prepare_update(&renamed_map).err(),
        Some(ManifestError::LiveSequenceGap),
        "restored accumulator must reject MAP URI changes"
    );
}

#[test]
fn live_accumulator_rejects_map_byte_range_changes() {
    // The staged MAP filename hashes URI+range, so a byte-range change
    // under the same MAP URI must halt reconciliation like a rename.
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"100@0\"\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n",
    )
    .expect("initial ranged-map live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let reranged = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"200@0\"\n#EXTINF:4,\nsame.m4s\n#EXTINF:4,\nnext.m4s\n#EXTINF:4,\nnew.m4s\n",
    )
    .expect("reranged-map live snapshot");
    assert_eq!(
        accumulator.prepare_update(&reranged).err(),
        Some(ManifestError::LiveSequenceGap),
        "a MAP byte-range change under a retained segment must halt"
    );
}

#[test]
fn live_accumulator_reconciles_a_discontinuity_tag_sliding_out_of_the_window() {
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:4,\n10.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n11.ts\n",
    )
    .expect("initial live snapshot with a discontinuity");

    let mut accumulator = HlsLiveAccumulator::new();
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare the initial discontinuous window");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit the initial discontinuous window");

    let restored = HlsLiveAccumulator::from_local_playlist_bytes(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize the initial local playlist"),
    )
    .expect("restore the discontinuous capture");

    // The origin removes the discontinuity tag when segment 10 leaves
    // the live window and raises the sequence value. Segment 11 still
    // belongs to epoch 5 and must match the retained segment 11.
    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:11\n#EXTINF:4,\n11.ts\n#EXTINF:4,\n12.ts\n",
    )
    .expect("sliding live snapshot after the discontinuity tag was removed");
    let update = restored
        .prepare_update(&next)
        .expect("the retained segment must match by discontinuity epoch");
    assert_eq!(update.new_segments.len(), 1);
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("/12.ts")),
        "only the new segment should be scheduled"
    );
}

#[test]
fn live_accumulator_preserves_a_discontinuity_when_a_short_window_has_no_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:4,\n10.ts\n#EXTINF:4,\n11.ts\n",
    )
    .expect("initial short-window snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial short-window snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial short-window snapshot");

    // The next playlist contains only MSN 12. Its discontinuity tag was
    // removed with the old window, and DSEQ carries the epoch increment.
    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:5\n#EXT-X-MEDIA-SEQUENCE:12\n#EXTINF:4,\n12.ts\n",
    )
    .expect("short window immediately following the retained tail");
    let update = accumulator
        .prepare_update(&next)
        .expect("exact-next MSN permits a no-overlap update");
    assert_eq!(update.new_segments.len(), 1);
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit the no-overlap update");

    let captured = accumulator
        .local_playlist
        .as_ref()
        .expect("committed local playlist");
    assert!(
        captured.segments[2].discontinuous,
        "the removed source transition must be materialized on the first appended segment"
    );
    assert_eq!(
        hls_discontinuity_epochs(captured).expect("captured segment epochs"),
        [4, 4, 5]
    );
    let serialized = accumulator
        .local_playlist_bytes()
        .expect("serialize captured discontinuity timeline");
    let serialized = std::str::from_utf8(&serialized).expect("local playlist is UTF-8");
    assert!(serialized.contains("#EXT-X-DISCONTINUITY-SEQUENCE:4"));
    assert_eq!(
        serialized
            .lines()
            .filter(|line| *line == "#EXT-X-DISCONTINUITY")
            .count(),
        1,
        "staged FFmpeg input must preserve the discontinuity boundary"
    );
}

#[test]
fn restored_accumulator_rebases_after_window_slides_past_journal() {
    // Pausing a live capture long enough for the origin window to
    // slide past the journal must not finalize the recording on
    // resume: capture continues from the live edge, with a
    // discontinuity where the missed segments would have been.
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize committed capture"),
    )
    .expect("restore committed capture before resume");

    // A successful poll without new media must not consume the
    // one-time recovery allowance while the stream is paused.
    let unchanged = restored
        .prepare_update(&initial)
        .expect("unchanged restored snapshot");
    assert!(unchanged.new_segments.is_empty());
    assert_eq!(unchanged.missed_source_segments(), None);
    restored
        .commit_update_with_budget(unchanged, 0, 0)
        .expect("commit unchanged restored snapshot");

    let resumed = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:4,\n210.ts\n#EXTINF:4,\n211.ts\n#EXTINF:4,\n212.ts\n",
    )
    .expect("live snapshot after the window slid past the journal");
    let mut update = restored
        .prepare_update(&resumed)
        .expect("resumed capture must continue from the live edge after a forward gap");
    assert_eq!(update.new_segments.len(), 3);
    assert!(update.resume_epoch_mapping.is_some());

    let first_prefix = update
        .take_unit_prefix(1)
        .expect("split the first resumed segment into a commit prefix");
    assert_eq!(first_prefix.new_segments.len(), 1);
    assert!(first_prefix.resume_epoch_mapping.is_some());
    assert!(
        update.resume_epoch_mapping.is_some(),
        "splitting a prefix must retain the source-to-local epoch mapping for later prefixes"
    );
    restored
        .commit_update_with_budget(first_prefix, 0, 0)
        .expect("commit the first rebased resume prefix");

    for prefix_index in 1..3 {
        let prefix = update
            .take_unit_prefix(1)
            .expect("split a later resumed segment into a commit prefix");
        assert_eq!(prefix.new_segments.len(), 1);
        assert!(prefix.resume_epoch_mapping.is_some());
        restored
            .commit_update_with_budget(prefix, 0, 0)
            .expect("commit a later rebased resume prefix");
        assert_eq!(update.new_segments.len(), 2 - prefix_index);
    }

    let continued = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:213\n#EXTINF:4,\n213.ts\n",
    )
    .expect("the exact next source window after resumed prefixes");
    let continued_update = restored
        .prepare_update(&continued)
        .expect("the resumed epoch mapping must survive all prefix commits");
    assert_eq!(continued_update.new_segments.len(), 1);
    restored
        .commit_update_with_budget(continued_update, 0, 0)
        .expect("commit the exact-next no-overlap reload");

    let later_gap = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:220\n#EXTINF:4,\n220.ts\n",
    )
    .expect("later forward gap after resumed media was committed");
    assert_eq!(
        restored.prepare_update(&later_gap).err(),
        Some(ManifestError::LiveSequenceGap),
        "a committed resumed segment consumes the one-time journal recovery"
    );

    let second_resume = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:3\n#EXT-X-MEDIA-SEQUENCE:230\n#EXTINF:4,\n230.ts\n",
    )
    .expect("second resumed standard-HLS snapshot");
    let continued_journal = restored
        .local_playlist_bytes()
        .expect("serialize the first resumed continuation");
    let restored_again = HlsLiveAccumulator::from_local_playlist_bytes(&continued_journal)
        .expect("restore journal with an existing rebase boundary");
    assert_eq!(
        restored_again.prepare_update(&second_resume).err(),
        Some(ManifestError::LiveSequenceGap),
        "a second forward gap must not create a journal with an unrepresentable second boundary"
    );

    let captured = restored
        .local_playlist
        .as_ref()
        .expect("committed local playlist");
    assert_eq!(captured.segments.len(), 6);
    assert!(
        captured.segments[2].discontinuous,
        "the missed-segment gap must be materialized as a discontinuity"
    );
    assert_eq!(
        hls_discontinuity_epochs(captured).expect("captured segment epochs"),
        [0, 0, 1, 1, 1, 1]
    );
}

#[test]
fn restored_accumulator_reports_discontinuity_epoch_overflow_when_rebasing() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551614\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    let restored = HlsLiveAccumulator::from_local_playlist_bytes(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize committed capture"),
    )
    .expect("restore committed capture");

    let resumed = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551614\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:4,\n210.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n211.ts\n",
    )
    .expect("snapshot with a discontinuity after a journal gap");
    assert_eq!(
        restored.prepare_update(&resumed).err(),
        Some(ManifestError::DiscontinuitySequenceOverflow),
        "adding a resumed discontinuity to the maximum local DSEQ must report DSEQ overflow"
    );
}

#[test]
fn restored_accumulator_rebases_across_missed_discontinuities() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize committed capture"),
    )
    .expect("restore committed capture before resume");

    // Several discontinuities happened while paused: the resumed
    // window starts at epoch 7 while the journal tail is epoch 4.
    let resumed = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:4,\n210.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n211.ts\n",
    )
    .expect("live snapshot after missed discontinuities");
    let update = restored
        .prepare_update(&resumed)
        .expect("resumed capture must rebase across missed discontinuities");
    assert_eq!(
        update.missed_source_segments(),
        Some(8),
        "the resumed update records source MSN values 202 through 209 as skipped"
    );
    assert_eq!(update.new_segments.len(), 2);
    restored
        .commit_update_with_budget(update, 0, 0)
        .expect("commit rebased resume snapshot");

    let captured = restored
        .local_playlist
        .as_ref()
        .expect("committed local playlist");
    assert!(captured.segments[2].discontinuous);
    assert_eq!(
        hls_discontinuity_epochs(captured).expect("captured segment epochs"),
        [4, 4, 5, 6],
        "the junction and in-window discontinuity are both retained"
    );

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:4,\n210.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n211.ts\n#EXTINF:4,\n212.ts\n",
    )
    .expect("next snapshot overlaps the resumed window");
    let update = restored
        .prepare_update(&next)
        .expect("overlapping reload must translate source DSEQ to the local epoch");
    assert_eq!(update.new_segments.len(), 1);
    restored
        .commit_update_with_budget(update, 0, 0)
        .expect("commit the segment after the resumed window");

    let captured = restored
        .local_playlist
        .as_ref()
        .expect("extended local playlist");
    assert_eq!(
        hls_discontinuity_epochs(captured).expect("extended segment epochs"),
        [4, 4, 5, 6, 6]
    );

    let short_window = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY-SEQUENCE:8\n#EXT-X-MEDIA-SEQUENCE:213\n#EXTINF:4,\n213.ts\n",
    )
    .expect("one-segment exact-successor reload after resume");
    let update = restored
        .prepare_update(&short_window)
        .expect("exact-successor short window must retain the resumed local epoch");
    assert_eq!(update.new_segments.len(), 1);
    restored
        .commit_update_with_budget(update, 0, 0)
        .expect("commit exact-successor short window");
    let captured = restored
        .local_playlist
        .as_ref()
        .expect("local playlist after exact successor");
    assert_eq!(
        hls_discontinuity_epochs(captured).expect("epochs after exact successor"),
        [4, 4, 5, 6, 6, 6]
    );
}

#[test]
fn restored_accumulator_rebases_implicit_aes_iv_and_tracks_following_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial encrypted live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial encrypted snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial encrypted snapshot");
    let mut restored = HlsLiveAccumulator::from_local_playlist_bytes(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize encrypted capture"),
    )
    .expect("restore encrypted capture before resume");

    let resumed = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:210\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n210.ts\n#EXTINF:4,\n211.ts\n",
    )
    .expect("resumed encrypted live snapshot");
    let update = restored
        .prepare_update(&resumed)
        .expect("restored encrypted capture must rebase");
    assert_eq!(update.new_segments.len(), 2);
    let mut key_state_playlist = restored
        .local_playlist
        .as_ref()
        .expect("retained encrypted playlist")
        .clone();
    let first_new_index = key_state_playlist.segments.len();
    key_state_playlist
        .segments
        .extend(update.new_segments.iter().cloned());
    let key_states = resolved_hls_segment_keys(&key_state_playlist)
        .expect("resolve rebased new-segment key state");
    let expected_iv = {
        let mut iv = [0_u8; 16];
        iv[15] = 0xd2;
        iv
    };
    assert_eq!(
        key_states[first_new_index].as_ref().and_then(|key| key.iv),
        Some(expected_iv),
        "a resumed implicit IV must be pinned to the source media sequence"
    );
    restored
        .commit_update_with_budget(update, 0, 0)
        .expect("commit rebased encrypted snapshot");

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:210\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n210.ts\n#EXTINF:4,\n211.ts\n#EXTINF:4,\n212.ts\n",
    )
    .expect("next encrypted snapshot with an overlapping window");
    let update = restored
        .prepare_update(&next)
        .expect("explicit local IVs must reconcile with the source implicit IVs");
    assert_eq!(update.new_segments.len(), 1);
    let mut key_state_playlist = restored
        .local_playlist
        .as_ref()
        .expect("retained rebased encrypted playlist")
        .clone();
    let next_new_index = key_state_playlist.segments.len();
    key_state_playlist
        .segments
        .extend(update.new_segments.iter().cloned());
    let key_states =
        resolved_hls_segment_keys(&key_state_playlist).expect("resolve following key state");
    let expected_iv = {
        let mut iv = [0_u8; 16];
        iv[15] = 0xd4;
        iv
    };
    assert_eq!(
        key_states[next_new_index].as_ref().and_then(|key| key.iv),
        Some(expected_iv)
    );
}

#[test]
fn restored_accumulator_rejects_unverifiable_resource_overlap_and_backward_windows() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    let restored = HlsLiveAccumulator::from_local_playlist_bytes(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize committed capture"),
    )
    .expect("restore committed capture");

    let changed_overlap = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:210\n#EXTINF:3,\n201.ts\n#EXTINF:4,\n212.ts\n",
    )
    .expect("forward window with a shared resource but changed segment metadata");
    assert_eq!(
        restored.prepare_update(&changed_overlap).err(),
        Some(ManifestError::LiveSequenceGap),
        "a shared resource with changed metadata is not a fully slid window"
    );

    let backward = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:190\n#EXTINF:4,\n190.ts\n#EXTINF:4,\n191.ts\n",
    )
    .expect("backward, unrelated live window");
    assert_eq!(
        restored.prepare_update(&backward).err(),
        Some(ManifestError::LiveSequenceGap),
        "a backward source sequence must remain fail-closed"
    );
}

#[test]
fn live_start_offset_skips_leading_window_segments() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-DISCONTINUITY-SEQUENCE:3\n#EXT-X-START:TIME-OFFSET=-4.0\n#EXTINF:4,\n10.ts\n#EXTINF:4,\n11.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n12.ts\n#EXTINF:4,\n13.ts\n";
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("live playlist with a negative start offset plans");
    let local = plan.local_playlist();
    assert_eq!(local.segments.len(), 3, "one leading segment is skipped");
    assert_eq!(
        hls_discontinuity_epochs(local).expect("kept segment epochs"),
        [3, 4, 4],
        "the epoch path survives the trim"
    );

    // VOD keeps every segment: the offset is a playback hint there.
    let vod = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-START:TIME-OFFSET=-4.0\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n";
    let plan = plan_hls_media_playlist(BASE_URL, vod).expect("VOD with a start offset plans");
    assert_eq!(plan.local_playlist().segments.len(), 2);
}

#[test]
fn live_accumulator_restores_identity_tracking_before_a_sequence_renumber() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    let restored = HlsLiveAccumulator::from_local_playlist_bytes(
        &accumulator
            .local_playlist_bytes()
            .expect("serialize committed capture"),
    )
    .expect("restore committed capture");

    let renumbered = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("renumbered snapshot");
    let update = restored
        .prepare_update(&renumbered)
        .expect("restored standard-HLS identities must ignore the old MSN prefix");
    assert_eq!(update.new_segments.len(), 1);
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("/202.ts"))
    );
}

#[test]
fn live_accumulator_repairs_missing_overlap_resources_after_sequence_renumbering() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let missing = initial
        .resources
        .iter()
        .find(|resource| resource.url.path().ends_with("/201.ts"))
        .expect("second segment resource")
        .filename
        .clone();
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    accumulator.forget_resource(&missing);

    let renumbered = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("renumbered overlapping snapshot");
    let update = accumulator
        .prepare_update(&renumbered)
        .expect("prepare renumbered snapshot");

    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.filename == missing),
        "the old local filename must be repaired from the matching new MSN resource"
    );
}

#[test]
fn live_accumulator_restores_map_playlist_version() {
    // A staged playlist declaring VERSION:3 but carrying EXT-X-MAP
    // must be normalized on restore so later incremental commits
    // (which only max over new segments) cannot keep the under-version.
    let mut accumulator = HlsLiveAccumulator::new();
    let snapshot = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n100.ts\n",
    )
    .expect("live snapshot with init map");
    let update = accumulator
        .prepare_update(&snapshot)
        .expect("prepare MAP snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit MAP snapshot");
    let staged = accumulator
        .local_playlist_bytes()
        .expect("serialize MAP capture");
    let staged = String::from_utf8(staged)
        .expect("staged playlist is UTF-8")
        .replacen("#EXT-X-VERSION:6", "#EXT-X-VERSION:3", 1);
    assert!(staged.contains("#EXT-X-VERSION:3"));
    let restored = HlsLiveAccumulator::from_local_playlist_bytes(staged.as_bytes())
        .expect("staged MAP playlist restores");
    assert_eq!(
        restored
            .local_playlist
            .as_ref()
            .expect("local playlist")
            .version,
        6
    );
}

#[test]
fn live_accumulator_repair_commit_restores_forgotten_key() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial encrypted live snapshot");
    let key_filename = initial
        .resources
        .iter()
        .find(|resource| resource.kind == HlsResourceKind::Key)
        .expect("key resource")
        .filename
        .clone();
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    assert!(accumulator.is_key_resource(&key_filename));

    accumulator.forget_resource(&key_filename);
    assert!(!accumulator.is_key_resource(&key_filename));

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("overlapping encrypted snapshot");
    let update = accumulator
        .prepare_update(&next)
        .expect("prepare repair snapshot");
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.filename == key_filename),
        "the forgotten key must be scheduled for repair"
    );
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit repair snapshot");
    assert!(
        accumulator.is_key_resource(&key_filename),
        "repair commit must re-register the key resource"
    );
}

#[test]
fn live_accumulator_repairs_missing_resources_from_overlapping_segments() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let missing = initial
        .resources
        .iter()
        .find(|resource| resource.url.path().ends_with("/201.ts"))
        .expect("second segment resource")
        .filename
        .clone();
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    accumulator.forget_resource(&missing);

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("overlapping live snapshot");
    let update = accumulator
        .prepare_update(&next)
        .expect("prepare overlapping snapshot");

    assert!(
        update.changed,
        "repairing a missing resource changes the update"
    );
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.filename == missing),
        "a missing overlap resource must be re-fetched under its committed local name"
    );
}

#[test]
fn low_latency_overlap_still_rejects_a_changed_initialization_map() {
    let initial = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init-a.mp4"
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
"#;
    let initial_plan = plan_hls_media_playlist(BASE_URL, initial).expect("initial LL-HLS plan");
    let mut accumulator = HlsLiveAccumulator::new();
    let update = accumulator
        .prepare_update(&initial_plan)
        .expect("prepare initial LL-HLS window");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial LL-HLS window");

    let changed_map = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO,PART-HOLD-BACK=1.5
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init-b.mp4"
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
"#;
    let next_plan =
        plan_hls_media_playlist(BASE_URL, changed_map).expect("changed LL-HLS map plan");
    assert_eq!(
        accumulator.prepare_update(&next_plan).err(),
        Some(ManifestError::LiveUnitIdentityChanged),
        "the standard-HLS identity relaxation must not weaken LL-HLS"
    );
}

/// An LL-HLS origin lists a segment's parts before the parent's
/// `#EXT-X-PROGRAM-DATE-TIME` and `#EXTINF`. The same part units therefore
/// come back on the next poll carrying a date-time they could not have when
/// they were first seen. That refinement must not read as a changed resource
/// identity: the capture died at the first segment that closed after it
/// started.
#[test]
fn low_latency_overlap_tolerates_a_parent_program_date_time_after_the_parts() {
    let open = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init.mp4"
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="7.1.m4s"
"#;
    let open_plan = plan_hls_media_playlist(BASE_URL, open).expect("open LL-HLS plan");
    let mut accumulator = HlsLiveAccumulator::new();
    let update = accumulator
        .prepare_update(&open_plan)
        .expect("prepare the open LL-HLS window");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit the open LL-HLS window");

    let closed = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.0
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-MAP:URI="init.mp4"
#EXT-X-PART:DURATION=0.5,URI="7.0.m4s",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.5,URI="7.1.m4s"
#EXT-X-PROGRAM-DATE-TIME:2026-12-29T16:42:00Z
#EXTINF:1.0,
7.mp4
"#;
    let closed_plan = plan_hls_media_playlist(BASE_URL, closed).expect("closed LL-HLS plan");
    if let Err(error) = accumulator.prepare_update(&closed_plan) {
        panic!("a parent date-time after the parts ended the capture: {error:?}");
    }
}

#[test]
fn live_accumulator_ignores_a_renumbered_stale_snapshot() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let stale = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n201.ts\n#EXTINF:4,\n202.ts\n",
    )
    .expect("renumbered stale sub-window");
    let update = accumulator
        .prepare_update(&stale)
        .expect("a fully retained stale window adds no media");

    assert!(update.new_resource_names().next().is_none());
    assert!(!update.changed);
}

#[test]
fn live_accumulator_repairs_missing_resources_without_new_segments() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let missing = initial
        .resources
        .iter()
        .find(|resource| resource.url.path().ends_with("/201.ts"))
        .expect("second segment resource")
        .filename
        .clone();
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");
    accumulator.forget_resource(&missing);

    let stale = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("renumbered stale snapshot");
    let update = accumulator
        .prepare_update(&stale)
        .expect("prepare resource-only repair");

    assert!(update.new_segments.is_empty());
    assert!(update.changed, "resource repair is a state change");
    assert_eq!(update.resources.len(), 1);
    assert_eq!(update.resources[0].filename, missing);
}

#[test]
fn live_accumulator_does_not_reappend_a_repeated_stale_subwindow() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\na.ts\n#EXTINF:4,\nc.ts\n",
    )
    .expect("initial playlist with a repeated segment URI");
    let update = accumulator
        .prepare_update(&initial)
        .expect("initial update");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let stale = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n",
    )
    .expect("stale repeated subwindow");
    let update = accumulator
        .prepare_update(&stale)
        .expect("recognize the complete stale subwindow");

    assert!(update.new_resource_names().next().is_none());
    assert!(!update.changed);
}

#[test]
fn live_accumulator_rejects_ambiguous_tail_and_contained_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n",
    )
    .expect("initial playlist with a repeated segment window");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial playlist");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial playlist");

    let next = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n",
    )
    .expect("renumbered snapshot whose prefix also occurred earlier");
    assert_eq!(
        accumulator.prepare_update(&next).err(),
        Some(ManifestError::LiveSequenceGap),
        "a retained tail prefix and a fully contained window are equally plausible"
    );
}

#[test]
fn live_accumulator_rejects_an_ambiguous_looping_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n",
    )
    .expect("initial looping live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let looping = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n#EXTINF:4,\nslate.ts\n",
    )
    .expect("renumbered looping snapshot");
    assert_eq!(
        accumulator.prepare_update(&looping).err(),
        Some(ManifestError::LiveSequenceGap),
        "identical looping identities at several offsets must not be guessed"
    );
}

#[test]
fn live_accumulator_aligns_a_unique_identity_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\nalpha.ts\n#EXTINF:4,\nbeta.ts\n#EXTINF:4,\ngamma.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let shifted = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\nbeta.ts\n#EXTINF:4,\ngamma.ts\n#EXTINF:4,\ndelta.ts\n",
    )
    .expect("renumbered snapshot with one unambiguous overlap");
    let update = accumulator
        .prepare_update(&shifted)
        .expect("a unique identity overlap must still align");
    assert_eq!(update.new_segments.len(), 1);
    assert!(
        update
            .resources
            .iter()
            .any(|resource| resource.url.path().ends_with("/delta.ts"))
    );
}

#[test]
fn live_accumulator_rejects_a_too_short_contained_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\nalpha.ts\n#EXTINF:4,\nbeta.ts\n#EXTINF:4,\ngamma.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let stale = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:900\n#EXTINF:4,\nbeta.ts\n",
    )
    .expect("single-segment stale snapshot");
    assert_eq!(
        accumulator.prepare_update(&stale).err(),
        Some(ManifestError::LiveSequenceGap),
        "one repeated identity is not enough evidence to align a contained window"
    );
}

#[test]
fn standard_live_resource_identity_excludes_ll_names_and_keeps_range_digest() {
    assert_eq!(
        standard_live_resource_identity(
            "segment-ll-00000000000000000007-part-000001-0123456789abcdef0123456789abcdef.bin"
        ),
        None
    );
    assert_eq!(
        standard_live_resource_identity("segment-3722478-0123456789abcdef0123456789abcdef.bin"),
        Some("0123456789abcdef0123456789abcdef")
    );
    assert_eq!(
        standard_live_resource_identity("segment-3722478-not-a-fingerprint.bin"),
        None
    );
    assert_eq!(
        standard_live_resource_sequence("segment-3722478-0123456789abcdef0123456789abcdef.bin"),
        Some(3_722_478)
    );
    assert_eq!(
        standard_live_resource_sequence(
            "segment-ll-00000000000000000007-part-000001-0123456789abcdef0123456789abcdef.bin"
        ),
        None
    );

    let plan = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-BYTERANGE:4@0\n#EXTINF:4,\nshared.ts\n#EXT-X-BYTERANGE:4@4\n#EXTINF:4,\nshared.ts\n",
    )
    .expect("same resource URL with distinct byte ranges");
    assert_ne!(
        hls_standard_live_segment_identity(&plan.local_playlist.segments[0], None),
        hls_standard_live_segment_identity(&plan.local_playlist.segments[1], None),
        "range offset and length remain part of the resource digest"
    );
}

#[test]
fn live_accumulator_rejects_sequence_gaps_and_changed_overlap() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\n200.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let gap = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:203\n#EXTINF:4,\n203.ts\n",
    )
    .expect("playlist with later media sequence is structurally valid");
    assert_eq!(
        accumulator.prepare_update(&gap).err(),
        Some(ManifestError::LiveSequenceGap),
        "missing media sequences must never be silently skipped"
    );

    let changed_overlap = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXTINF:4,\nreplacement.ts\n#EXTINF:4,\n201.ts\n",
    )
    .expect("playlist with changed overlapping URI is structurally valid");
    assert_eq!(
        accumulator.prepare_update(&changed_overlap).err(),
        Some(ManifestError::LiveSequenceGap),
        "the same media sequence cannot silently change resource identity"
    );
}

#[test]
fn live_accumulator_rejects_target_duration_changes() {
    let mut accumulator = HlsLiveAccumulator::new();
    let initial = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:300\n#EXTINF:4,\n300.ts\n",
    )
    .expect("initial live snapshot");
    let update = accumulator
        .prepare_update(&initial)
        .expect("prepare initial snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit initial snapshot");

    let changed_target = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:300\n#EXTINF:4,\n300.ts\n",
    )
    .expect("new target duration is syntactically valid");
    assert_eq!(
        accumulator.prepare_update(&changed_target).err(),
        Some(ManifestError::LiveSequenceGap)
    );
}

#[test]
fn end_list_snapshot_marks_live_capture_complete() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:400\n#EXTINF:4,\n400.ts\n#EXT-X-ENDLIST\n";
    let plan = plan_hls_media_playlist(BASE_URL, body).expect("ended live event playlist");
    assert!(!plan.is_live);
    assert!(plan.end_list);

    let mut accumulator = HlsLiveAccumulator::new();
    let update = accumulator
        .prepare_update(&plan)
        .expect("final snapshot can be committed");
    assert!(update.end_list);
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit final media sequence");
    assert_eq!(accumulator.segment_count(), 1);
}

#[test]
fn resource_filenames_change_when_a_segment_url_changes() {
    let first = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\none.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("first media playlist");
    let second = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\ntwo.ts\n#EXT-X-ENDLIST\n",
    )
    .expect("second media playlist");
    assert_ne!(
        first.resources[0].filename, second.resources[0].filename,
        "a changed resource URL must not reuse bytes cached under the old segment ordinal"
    );
}

#[test]
fn deduplicates_repeated_initialization_maps() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
one.m4s
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
two.m4s
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
three.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("identical init maps should be shared by local segments");

    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::InitMap)
            .count(),
        1
    );

    let bytes = plan
        .local_playlist_bytes()
        .expect("local playlist should serialize");
    let parsed = parse_local_hls_media_playlist(&bytes).expect("serialized playlist should parse");
    let map_names = parsed
        .segments
        .iter()
        .filter_map(|segment| segment.map.as_ref().map(|map| map.uri.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(map_names[0], map_names[1]);
    assert_eq!(map_names[1], map_names[2]);
    assert!(map_names[0].starts_with("init-"));
}

#[test]
fn implicit_byte_range_requires_the_immediately_previous_segment_on_same_resource() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nmedia.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4@0\nmedia.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4\nmedia.mp4\n#EXT-X-ENDLIST\n";
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("consecutive byte ranges of one resource should continue");
    assert_eq!(
        plan.resources[2].range,
        Some(ManifestByteRange {
            offset: 4,
            length: 4
        })
    );

    let interrupted = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:1,\nmedia.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4@0\nmedia.mp4\n#EXTINF:1,\nother.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4\nmedia.mp4\n#EXT-X-ENDLIST\n";
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, interrupted).err(),
        Some(ManifestError::MissingByteRangeOffset)
    );
}

#[test]
fn init_map_byte_range_requires_an_explicit_offset() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"16\"\n#EXTINF:2,\nmedia.mp4\n#EXT-X-ENDLIST\n";
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::MissingByteRangeOffset)
    );
}

#[test]
fn local_playlist_without_map_uses_version_three() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:3
#EXTINF:2.1,
one.ts
#EXTINF:1.1,
two.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("simple VOD playlist should produce a local plan");
    let bytes = plan
        .local_playlist_bytes()
        .expect("playlist should serialize");
    let parsed = parse_local_hls_media_playlist(&bytes).expect("serialized playlist should parse");
    assert_eq!(parsed.version, 3);
    assert_eq!(parsed.target_duration, 3);
}

#[test]
fn incremental_aes128_vod_candidate_accepts_complete_encrypted_byte_ranges() {
    let vod = br#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
#EXT-X-BYTERANGE:576@0
shared.ts
#EXTINF:4,
#EXT-X-BYTERANGE:576@576
shared.ts
#EXT-X-ENDLIST
"#;
    let plan =
        plan_hls_media_playlist(BASE_URL, vod).expect("ranged encrypted VOD playlist should plan");
    assert!(!plan.is_live);
    assert!(
        plan.is_incremental_aes128_mpegts_vod_candidate(),
        "FFmpeg receives each staged range as one complete encrypted media segment"
    );
    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .count(),
        2
    );
    assert!(
        plan.local_playlist
            .segments
            .iter()
            .all(|segment| segment.byte_range.is_none())
    );
}

#[test]
fn aes_128_key_url_is_absolutized_for_ffmpeg() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="../keys/media.key",IV=0x00000000000000000000000000000001,KEYFORMAT="identity"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("AES-128 VOD playlist should remain available to FFmpeg");
    assert!(plan.is_incremental_aes128_mpegts_vod_candidate());
    let bytes = plan
        .local_playlist_bytes()
        .expect("playlist should serialize");
    let parsed = parse_local_hls_media_playlist(&bytes).expect("serialized playlist should parse");
    let parsed_keys = resolved_hls_segment_keys(&parsed).expect("resolve staged keys");
    assert!(
        parsed_keys[0]
            .as_ref()
            .and_then(|key| key.uri.as_deref())
            .is_some_and(|uri| uri.starts_with("key-"))
    );
    assert_eq!(
        plan.resources
            .iter()
            .find(|resource| resource.kind == HlsResourceKind::Key)
            .map(|resource| resource.url.as_str()),
        Some("https://cdn.example.test/keys/media.key")
    );
    assert_eq!(parsed.version, 5);
}

#[test]
fn incremental_aes_128_playlist_snapshots_publish_only_the_committed_prefix() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:17
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:2,
one.ts
#EXTINF:2,
two.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("AES-128 VOD playlist should produce an incremental plan");

    let growing = plan
        .local_playlist_prefix_bytes(1, HlsPlaylistFinality::Growing)
        .expect("first committed segment should serialize as a growing playlist");
    let parsed =
        parse_local_hls_media_playlist(&growing).expect("growing local playlist should parse");
    assert_eq!(parsed.msn.value(), 17);
    assert_eq!(parsed.segments.len(), 1);
    assert!(parsed.segments[0].uri.starts_with("segment-"));
    assert!(resolved_hls_segment_keys(&parsed).expect("resolve staged identity keys")[0].is_some());
    assert!(parsed.playlist_type.is_none());
    assert!(!parsed.endlist);

    let complete = plan
        .local_playlist_prefix_bytes(2, HlsPlaylistFinality::Complete)
        .expect("complete source playlist should serialize with ENDLIST");
    let parsed =
        parse_local_hls_media_playlist(&complete).expect("complete local playlist should parse");
    assert_eq!(parsed.segments.len(), 2);
    assert!(parsed.endlist);

    assert_eq!(
        plan.local_playlist_prefix_bytes(0, HlsPlaylistFinality::Growing),
        Err(ManifestError::InvalidPlaylistPrefix)
    );
    assert_eq!(
        plan.local_playlist_prefix_bytes(3, HlsPlaylistFinality::Growing),
        Err(ManifestError::InvalidPlaylistPrefix)
    );
    assert_eq!(
        plan.local_playlist_prefix_bytes(1, HlsPlaylistFinality::Complete),
        Err(ManifestError::InvalidPlaylistPrefix)
    );
}

#[test]
fn complete_local_snapshot_can_finalize_a_bounded_live_playlist() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:2,
one.ts
"#;
    let plan =
        plan_hls_media_playlist(BASE_URL, body).expect("live snapshot should produce a local plan");
    assert!(!plan.end_list, "the source snapshot is still live");

    let bytes = plan
        .local_playlist_prefix_bytes(1, HlsPlaylistFinality::Complete)
        .expect("the complete local snapshot can be finalized independently of source live state");
    let parsed =
        parse_local_hls_media_playlist(&bytes).expect("finalized local playlist should parse");
    assert_eq!(parsed.segments.len(), 1);
    assert!(parsed.endlist);
}

#[test]
fn chapter_metadata_bounds_each_ad_break() {
    let breaks = [
        HlsChapter {
            start: 4.0,
            duration: Some(8.0),
            title: "Ad".to_string(),
        },
        HlsChapter {
            start: 30.5,
            duration: None,
            title: "Open".to_string(),
        },
        HlsChapter {
            start: 40.0,
            duration: Some(0.0),
            title: "Empty".to_string(),
        },
    ];
    let metadata = chapter_metadata(&breaks);
    assert!(metadata.starts_with(";FFMETADATA1\n"));
    assert!(metadata.contains("[CHAPTER]\nTIMEBASE=1/1000\nSTART=4000\nEND=12000\n"));
    assert_eq!(
        metadata.matches("[CHAPTER]").count(),
        1,
        "unbounded and empty breaks are dropped: {metadata}"
    );
}

fn hls_chapters_for_test(body: &[u8]) -> Vec<HlsChapter> {
    let playlist = parse_hls_media_playlist(body).expect("parse chapter fixture playlist");
    hls_chapters(body, &playlist)
}

#[test]
fn chapters_pair_scte35_out_and_in() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n#EXTINF:4,\nsegment.ts\n#EXT-X-DATERANGE:ID=\"ad1\",START-DATE=\"2026-01-01T00:00:04Z\",DURATION=8.0,SCTE35-OUT=0xFC\n#EXT-X-DATERANGE:ID=\"ad1\",START-DATE=\"2026-01-01T00:00:04Z\",END-DATE=\"2026-01-01T00:00:12Z\",SCTE35-IN=0xFC\n";
    let breaks = hls_chapters_for_test(body);
    assert_eq!(breaks.len(), 1);
    assert!((breaks[0].start - 4.0).abs() < 1e-6, "{:?}", breaks[0]);
    assert_eq!(breaks[0].duration, Some(8.0));

    // An unpaired OUT keeps its declared duration.
    let open = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n#EXTINF:4,\nsegment.ts\n#EXT-X-DATERANGE:ID=\"ad2\",START-DATE=\"2026-01-01T00:00:04Z\",PLANNED-DURATION=30,SCTE35-OUT=0xFC\n";
    let breaks = hls_chapters_for_test(open);
    assert_eq!(breaks.len(), 1);
    assert_eq!(breaks[0].duration, None);
}

#[test]
fn hls_chapters_use_the_first_segment_program_date_time_as_origin() {
    let anchored = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z
#EXTINF:4,
first.ts
#EXT-X-DATERANGE:ID="chapter",CLASS="Scene",START-DATE="2026-01-01T00:02:00Z",DURATION=8
"#;
    let chapters = hls_chapters_for_test(anchored);
    assert_eq!(chapters.len(), 1);
    assert!((chapters[0].start - 120.0).abs() < 1e-6);

    let unanchored = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
first.ts
#EXT-X-DATERANGE:ID="chapter",CLASS="Scene",START-DATE="2026-01-01T00:02:00Z",DURATION=8
"#;
    assert!(
        hls_chapters_for_test(unanchored).is_empty(),
        "date ranges without a first-segment PROGRAM-DATE-TIME have no media-time origin"
    );
}

#[test]
fn clear_map_before_implicit_iv_aes_key_is_preserved_across_segments() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:2,
first.m4s
#EXTINF:2,
second.m4s
#EXTINF:2,
third.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("a clear MAP declared before the AES key needs no explicit IV");

    let bytes = plan
        .local_playlist_bytes()
        .expect("local playlist should serialize");
    let parsed = parse_local_hls_media_playlist(&bytes).expect("serialized playlist should parse");
    assert_eq!(parsed.segments.len(), 3);
    let parsed_keys = resolved_hls_segment_keys(&parsed).expect("resolve local identity keys");
    assert!(parsed_keys.iter().all(|key| {
        key.as_ref()
            .is_some_and(|key| key.method == EncryptionMethod::Aes128 && key.iv.is_none())
    }));
    let first_map = parsed.segments[0].map.as_ref().map(|map| map.uri.as_str());
    let second_map = parsed.segments[1].map.as_ref().map(|map| map.uri.as_str());
    let third_map = parsed.segments[2].map.as_ref().map(|map| map.uri.as_str());
    assert_eq!(first_map, second_map);
    assert_eq!(second_map, third_map);
    assert!(first_map.is_some_and(|uri| uri.starts_with("init-")));
}

#[test]
fn carried_clear_map_is_not_recorded_as_encrypted_after_explicit_iv_key() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI="init-clear.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
first.m4s
#EXTINF:4,
second.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("a clear init map remains clear after a media key is enabled");

    assert!(
        plan.encrypted_init_maps.is_empty(),
        "a carried clear MAP must not be scheduled for AES decryption"
    );
}

#[test]
fn explicit_key_ivs_follow_the_draft_grammar() {
    // RFC 8216bis §4.4.4.4: the IV attribute is 0x-prefixed hexadecimal.
    // This pins the typed parser's behavior now that Grab no longer has
    // its own permissive IV reader.
    let body = |iv: &str| {
        format!(
            "#EXTM3U\n#EXT-X-VERSION:2\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV={iv}\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n"
        )
    };
    let plan = plan_hls_media_playlist(
        BASE_URL,
        body("0x00000000000000000000000000000001").as_bytes(),
    )
    .expect("the prefixed IV is the wire form");
    let mut expected = [0_u8; 16];
    expected[15] = 1;
    let keys = plan
        .local_playlist()
        .segment_keys()
        .expect("resolve the localized key");
    assert_eq!(
        keys[0].as_ref().and_then(|key| key.iv),
        Some(expected),
        "the IV is carried as its sixteen decoded bytes"
    );

    for invalid in [
        // Bare hex: accepted by Grab's former reader, not by the draft.
        "00000000000000000000000000000001",
        // Odd digit count and non-hex digits.
        "0x123",
        "0xZZ000000000000000000000000000001",
    ] {
        assert!(
            plan_hls_media_playlist(BASE_URL, body(invalid).as_bytes()).is_err(),
            "IV={invalid} must be rejected by the typed parser"
        );
    }
}

#[test]
fn encrypted_map_key_order_must_survive_local_playlist_serialization() {
    let encrypted_map_key_before_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, encrypted_map_key_before_map)
        .expect("an encrypted MAP with an explicit IV is supported");
    let local = String::from_utf8(
        plan.local_playlist_bytes()
            .expect("serialize the localized playlist"),
    )
    .expect("localized playlist is UTF-8");
    let map_line = local
        .lines()
        .position(|line| line.starts_with("#EXT-X-MAP:"))
        .expect("the MAP is kept");
    let key_line = local
        .lines()
        .position(|line| line.starts_with("#EXT-X-KEY:"))
        .expect("the media key is kept");
    assert!(
        map_line < key_line,
        "the decrypted init must be declared before the media key:\n{local}"
    );

    let rotated_key_before_map = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-a.m4s
#EXT-X-KEY:METHOD=AES-128,URI="key-b.bin",IV=0x00000000000000000000000000000002
#EXT-X-MAP:URI="init-b.mp4"
#EXTINF:4,
segment-b.m4s
#EXT-X-ENDLIST
"#;
    let rotated = plan_hls_media_playlist(BASE_URL, rotated_key_before_map)
        .expect("the MAP follows the rotated key");
    let rotated_local = String::from_utf8(
        rotated
            .local_playlist_bytes()
            .expect("serialize the rotated-key playlist"),
    )
    .expect("localized playlist is UTF-8");
    let key_b_filename = rotated
        .resources
        .iter()
        .find(|resource| {
            resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("key-b.bin")
        })
        .expect("the rotated key is staged")
        .filename
        .clone();
    assert_eq!(rotated.encrypted_init_maps.len(), 1);
    assert_eq!(
        rotated.encrypted_init_maps[0].key_filename, key_b_filename,
        "the init is decrypted with the key active at its MAP (key-b), not key-a"
    );
    let map_line = rotated_local
        .lines()
        .position(|line| line.starts_with("#EXT-X-MAP:"))
        .expect("the MAP is localized");
    assert!(
        rotated_local
            .lines()
            .skip(map_line)
            .any(|line| line.starts_with("#EXT-X-KEY:") && line.contains(&key_b_filename)),
        "the media key follows the MAP it protects"
    );

    let map_before_key_rotation = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-a.m4s
#EXT-X-MAP:URI="init-b.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key-b.bin",IV=0x00000000000000000000000000000002
#EXTINF:4,
segment-b.m4s
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, map_before_key_rotation).err(),
        Some(ManifestError::UnsupportedEncryption),
        "the typed playlist cannot retain the MAP's original key across a later key rotation"
    );
    let repeated_map_after_key_rotation = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-a.m4s
#EXT-X-MAP:URI="init-b.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key-b.bin",IV=0x00000000000000000000000000000002
#EXTINF:4,
segment-b.m4s
#EXTINF:4,
segment-c.m4s
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, repeated_map_after_key_rotation).err(),
        Some(ManifestError::UnsupportedEncryption),
        "the serializer re-emits MAP for each segment, so a later segment would see key-b instead of the map's original key-a"
    );
}

#[test]
fn clear_map_after_key_reset_stays_clear_when_aes_is_reenabled() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-a.m4s
#EXT-X-KEY:METHOD=NONE
#EXT-X-MAP:URI="init-clear.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment-b.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("a clear initialization map followed by encrypted media is supported");
    let local_bytes = plan
        .local_playlist_bytes()
        .expect("serialize the localized playlist");
    let local_text = String::from_utf8(local_bytes).expect("localized playlist is UTF-8");

    let maps = broadcast_hls::MediaPlaylist::keys_at_maps(&local_text);
    assert_eq!(maps.len(), 1);
    assert!(
        maps[0].1.is_none(),
        "the MAP must remain clear after METHOD=NONE even when the previous AES key is re-enabled for media:\n{local_text}"
    );

    let local = broadcast_hls::MediaPlaylist::parse(&local_text, &BROADCAST_HLS_PARSE_LIMITS)
        .expect("parse the localized playlist");
    let media_keys = local.segment_keys().expect("resolve localized media keys");
    assert!(
        media_keys[1]
            .as_ref()
            .is_some_and(|key| key.method == EncryptionMethod::Aes128),
        "the AES-128 key must apply to the media segment after the clear MAP"
    );
}

#[test]
fn encrypted_map_with_explicit_iv_is_supported() {
    // RFC 8216bis §4.4.4.5 permits an encrypted Media Initialization
    // Section: the MAP inherits the AES-128 key active where it appears,
    // and the IV attribute is required. The staged init is decrypted with
    // that key, so the local journal must declare it before the media key.
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("an encrypted init section with an explicit IV is supported");
    assert_eq!(
        plan.encrypted_init_maps.len(),
        1,
        "the first segment's MAP is recorded for decryption"
    );
    let local = plan
        .local_playlist_bytes()
        .expect("serialize the localized playlist");
    let local = String::from_utf8(local).expect("localized playlist is UTF-8");
    let map_line = local
        .lines()
        .position(|line| line.starts_with("#EXT-X-MAP:"))
        .expect("the local playlist keeps the MAP");
    let key_line = local
        .lines()
        .position(|line| line.starts_with("#EXT-X-KEY:"))
        .expect("the local playlist keeps the media key");
    assert!(
        map_line < key_line,
        "the decrypted init must be declared before the media key:\n{local}"
    );
}

#[test]
fn encrypted_map_remains_unsupported_when_key_is_reset_before_media() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key-a.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init-a.mp4"
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
segment-a.m4s
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedEncryption),
        "METHOD=NONE after MAP must not hide that the initialization section was encrypted"
    );
}

#[test]
fn non_aes_encrypted_map_is_rejected_when_key_is_reset_before_media() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="sample-key.bin"
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
segment.m4s
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedEncryption),
        "METHOD=NONE must not hide an unsupported key method that protected the MAP"
    );
}

#[test]
fn local_live_journal_restore_rejects_encrypted_initialization_maps() {
    let init_url =
        Url::parse("https://cdn.example.test/init.mp4").expect("valid init resource URL");
    let key_url = Url::parse("https://cdn.example.test/key.bin").expect("valid key resource URL");
    let segment_url =
        Url::parse("https://cdn.example.test/200.m4s").expect("valid segment resource URL");
    let init_name = resource_filename("init", None, &init_url, None);
    let key_name = resource_filename_exact_url("key", None, &key_url, None);
    let segment_name = resource_filename("segment", Some(200), &segment_url, None);
    let body = format!(
        r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-MAP:URI="{init_name}"
#EXT-X-KEY:METHOD=AES-128,URI="{key_name}",IV=0x00000000000000000000000000000001
#EXTINF:4,
{segment_name}
#EXT-X-ENDLIST
"#
    );
    assert_eq!(
        HlsLiveAccumulator::from_local_playlist_bytes(body.as_bytes()).err(),
        Some(ManifestError::UnsupportedEncryption)
    );
}

#[test]
fn local_live_journal_restore_rejects_map_with_reset_key_state() {
    let init_url =
        Url::parse("https://cdn.example.test/init.mp4").expect("valid init resource URL");
    let segment_url =
        Url::parse("https://cdn.example.test/200.m4s").expect("valid segment resource URL");
    let init_name = resource_filename("init", None, &init_url, None);
    let segment_name = resource_filename("segment", Some(200), &segment_url, None);
    let body = format!(
        r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-MAP:URI="{init_name}"
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
{segment_name}
#EXT-X-ENDLIST
"#
    );
    assert_eq!(
        HlsLiveAccumulator::from_local_playlist_bytes(body.as_bytes()).err(),
        Some(ManifestError::UnsupportedEncryption),
        "a reset key tag cannot prove the carried initialization map was clear in the source"
    );
}

#[test]
fn stamped_clear_map_none_journal_restores_but_unstamped_rejects() {
    let mut accumulator = HlsLiveAccumulator::new();
    let snapshot = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=NONE\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n200.m4s\n",
    )
    .expect("clear fMP4 live snapshot with an explicit NONE key");
    let update = accumulator
        .prepare_update(&snapshot)
        .expect("prepare clear MAP snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit clear MAP snapshot");
    let staged = accumulator
        .local_playlist_bytes()
        .expect("serialize clear MAP capture");
    let staged_text = std::str::from_utf8(&staged).expect("staged playlist is UTF-8");
    let reset_position = staged_text
        .find("#EXT-X-KEY:METHOD=NONE")
        .expect("explicit METHOD=NONE must survive local staging");
    let map_position = staged_text.find("#EXT-X-MAP:").expect("staged MAP");
    assert!(
        reset_position < map_position,
        "the source KEY/MAP order must survive local staging"
    );

    assert_eq!(
        HlsLiveAccumulator::from_local_playlist_bytes(&staged).err(),
        Some(ManifestError::UnsupportedEncryption),
        "unstamped journals keep the strict #1625 guard"
    );
    let restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
        &staged,
        JournalProvenance::StampedClearMap,
    )
    .expect("stamped clear MAP journal must restore");
    assert_eq!(restored.segment_count(), 1);
}

#[test]
fn stamped_mixed_clear_map_then_aes_journal_restores() {
    let mut accumulator = HlsLiveAccumulator::new();
    let snapshot = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.m4s\n#EXTINF:4,\n201.m4s\n",
    )
    .expect("mixed clear-MAP then AES live snapshot");
    let update = accumulator
        .prepare_update(&snapshot)
        .expect("prepare mixed snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit mixed snapshot");
    let staged = accumulator
        .local_playlist_bytes()
        .expect("serialize mixed capture");

    assert_eq!(
        HlsLiveAccumulator::from_local_playlist_bytes(&staged).err(),
        Some(ManifestError::UnsupportedEncryption),
        "unstamped mixed journals keep the strict guard"
    );
    let restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(
        &staged,
        JournalProvenance::StampedClearMap,
    )
    .expect("stamped mixed journal must restore: the MAP itself is clear");
    assert_eq!(restored.segment_count(), 2);
}

#[test]
fn clear_map_before_key_stamp_round_trips_through_writer_provenance() {
    // The MAP precedes the AES-128 key in the source, so the init
    // section is clear. Deriving provenance from the accumulator the
    // way `write_live_playlist` does must yield a restorable journal
    // even with two segments (per-segment serialization writes MAP
    // before KEY on every segment, which must not flip the verdict).
    let mut accumulator = HlsLiveAccumulator::new();
    let snapshot = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n200.m4s\n#EXTINF:4,\n201.m4s\n",
    )
    .expect("mixed clear-MAP then AES live snapshot");
    let update = accumulator
        .prepare_update(&snapshot)
        .expect("prepare mixed snapshot");
    assert!(
        !update.init_map_encrypted,
        "a MAP declared before the key is clear and must not stamp as encrypted"
    );
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit mixed snapshot");
    assert!(!accumulator.init_map_encrypted());
    let staged = accumulator
        .local_playlist_bytes()
        .expect("serialize mixed capture");
    let provenance = if accumulator.init_map_encrypted() {
        JournalProvenance::StampedEncryptedMap
    } else {
        JournalProvenance::StampedClearMap
    };
    let restored = HlsLiveAccumulator::from_local_playlist_bytes_provenance(&staged, provenance)
        .expect("journal stamped by the writer must restore");
    assert_eq!(restored.segment_count(), 2);
}

#[test]
fn stamped_encrypted_map_journal_is_rejected_precisely() {
    let mut accumulator = HlsLiveAccumulator::new();
    let snapshot = plan_hls_media_playlist(
        BASE_URL,
        b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:200\n#EXT-X-KEY:METHOD=NONE\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n200.m4s\n",
    )
    .expect("clear fMP4 live snapshot");
    let update = accumulator
        .prepare_update(&snapshot)
        .expect("prepare clear snapshot");
    accumulator
        .commit_update_with_budget(update, 0, 0)
        .expect("commit clear snapshot");
    let staged = accumulator
        .local_playlist_bytes()
        .expect("serialize clear capture");
    // Simulate a pre-#1625 journal whose MAP was declared under an
    // active AES-128 key: inject that key line ahead of the MAP.
    let staged = String::from_utf8(staged).expect("staged playlist is UTF-8");
    let staged = staged.replacen(
        "#EXT-X-MAP:",
        "#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXT-X-MAP:",
        1,
    );
    assert_eq!(
        HlsLiveAccumulator::from_local_playlist_bytes_provenance(
            staged.as_bytes(),
            JournalProvenance::StampedEncryptedMap
        )
        .err(),
        Some(ManifestError::UnsupportedEncryption),
        "a stamped journal whose MAP segment carries an AES-128 key must not resume"
    );
}

#[test]
fn live_clear_map_with_aes_segments_stays_on_the_staged_path() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4,
200.m4s
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("a clear live MAP before the key should remain supported");
    assert!(plan.is_live);
    assert!(
        !plan.is_aes128_mpegts_live_candidate(),
        "fMP4 maps must not use the destination-part MPEG-TS append path"
    );
    let update = HlsLiveAccumulator::new()
        .prepare_update(&plan)
        .expect("the staged live-playlist fallback should retain a clear MAP");
    assert!(update.initial_playlist.is_some());
}

#[test]
fn live_encrypted_initialization_map_is_rejected_before_capture() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:200
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4,
200.m4s
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedEncryption),
        "the MAP is declared while AES-128 is active"
    );
}

#[test]
fn rejects_encrypted_map_when_the_active_key_was_declared_on_an_earlier_segment() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
two.m4s
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedEncryption)
    );
}

#[test]
fn method_none_resets_aes_128_encryption_for_following_segments() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:2,
encrypted.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:2,
clear-1.ts
#EXTINF:2,
clear-2.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("METHOD=NONE should reset the active AES-128 key");

    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Key)
            .count(),
        1
    );
    let local = parse_hls_media_playlist(
        &plan
            .local_playlist_bytes()
            .expect("serialize local playlist"),
    )
    .expect("parse local playlist");
    assert_eq!(local.segments.len(), 3);
    let local_keys = resolved_hls_segment_keys(&local).expect("resolve local identity keys");
    assert_eq!(
        local_keys[0].as_ref().map(|key| key.method),
        Some(EncryptionMethod::Aes128)
    );
    assert!(
        local_keys[1].is_none() && local_keys[2].is_none(),
        "METHOD=NONE clears the active key format and remains effective"
    );

    let staged = plan
        .local_playlist_bytes()
        .expect("serialize resumable local playlist");
    HlsPlan::from_local_capture(BASE_URL, &staged)
        .expect("METHOD=NONE state should survive capture restoration");
}

#[test]
fn media_parser_selects_identity_key_when_multiple_keyformats_apply() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:5
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="keys/identity.key"
#EXT-X-KEY:METHOD=AES-128,URI="keys/vendor.key",KEYFORMAT="com.example.test"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
    let playlist = parse_hls_media_playlist(body)
        .expect("the media parser should resolve the identity key independently");

    assert_eq!(playlist.segments.len(), 1);
    let keys = resolved_hls_segment_keys(&playlist).expect("resolve identity key");
    let key = keys[0]
        .as_ref()
        .expect("identity key applies to the media segment");
    assert_eq!(key.method, EncryptionMethod::Aes128);
    assert_eq!(key.uri.as_deref(), Some("keys/identity.key"));
    assert!(key.keyformat.is_none());
}

#[test]
fn media_planner_accepts_parallel_identity_and_non_identity_keyformats() {
    // RFC 8216 permits multiple KEYFORMATs for one key and one encryption
    // METHOD; clients ignore formats they do not support.
    let body = br#"#EXTM3U
#EXT-X-VERSION:5
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="keys/identity.key"
#EXT-X-KEY:METHOD=AES-128,URI="keys/vendor.key",KEYFORMAT="com.example.test"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("the supported identity format should remain usable");

    let key_urls = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == HlsResourceKind::Key)
        .map(|resource| resource.url.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        key_urls,
        ["https://cdn.example.test/path/keys/identity.key"]
    );

    let local = String::from_utf8(
        plan.local_playlist_bytes()
            .expect("serialize local playlist"),
    )
    .expect("local playlist is UTF-8");
    assert!(local.contains("#EXT-X-KEY:METHOD=AES-128"));
    assert!(!local.contains("vendor.key"));
    assert!(!local.contains("com.example.test"));
}

#[test]
fn media_planner_rejects_daterange_without_start_date() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-DATERANGE:ID="ad-1",CLASS="com.example.ad"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
    assert!(
        matches!(
            plan_hls_media_playlist(BASE_URL, body),
            Err(ManifestError::Parse(_))
        ),
        "standalone DATERANGE without START-DATE must fail closed"
    );
}

#[test]
fn method_none_clears_keyformat_method_state_before_rekey() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=NONE
#EXT-X-KEY:METHOD=AES-128,URI="identity.key"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("METHOD=NONE clears every active key format before re-keying");
    assert!(plan.resources.iter().any(|resource| {
        resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("identity.key")
    }));
}

#[test]
fn conflicting_methods_on_overlapping_keyformats_are_rejected_across_segments() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="identity.key"
#EXTINF:4,
first.ts
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="vendor.key",KEYFORMAT="com.example.vendor"
#EXTINF:4,
second.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedEncryption),
        "the identity AES-128 key remains active when the vendor format is added"
    );
}

#[test]
fn parallel_keyformats_with_different_methods_fall_back() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:5
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="keys/identity.key"
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="keys/vendor.key",KEYFORMAT="com.example.test"
#EXTINF:4,
segment.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedEncryption),
        "parallel formats with conflicting encryption methods cannot describe one key"
    );
}

#[test]
fn method_none_rejects_unexpected_key_attributes() {
    let with_iv = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=NONE,IV=0x00000000000000000000000000000001
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    let with_uri = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=NONE,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    for body in [with_iv.as_slice(), with_uri.as_slice()] {
        assert_eq!(
            plan_hls_media_playlist(BASE_URL, body).err(),
            Some(ManifestError::UnsupportedEncryption)
        );
    }
}

#[test]
fn static_hls_requires_valid_target_duration() {
    let missing = br#"#EXTM3U
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, missing).err(),
        Some(ManifestError::UnsupportedPlaylist)
    );

    let understated = br#"#EXTM3U
#EXT-X-TARGETDURATION:1
#EXTINF:2.1,
one.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, understated).err(),
        Some(ManifestError::InvalidDuration)
    );
}

#[test]
fn ignores_unknown_hls_tags_per_rfc8216() {
    let media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-EXPERIMENTAL:URI="other.m3u8"
#EXTINF:2,
#EXT-X-EXPERIMENTAL-SEGMENT:VALUE="ignored"
one.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, media)
        .expect("unknown playlist and segment tags must be ignored");
    assert_eq!(plan.resources.len(), 1);
    let local = String::from_utf8(
        plan.local_playlist_bytes()
            .expect("serialize local HLS playlist"),
    )
    .expect("local playlist is UTF-8");
    assert!(!local.contains("EXPERIMENTAL"));

    let master = br#"#EXTM3U
#EXT-X-EXPERIMENTAL:URI="other.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video.m3u8
"#;
    let plan = parse_hls_master_playlist(BASE_URL, master)
        .expect("unknown master-playlist tags must be ignored");
    assert_eq!(plan.variants.len(), 1);
}

#[test]
fn rejects_playlist_with_only_gapped_segments() {
    let gap_body =
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n#EXT-X-GAP\none.ts\n#EXT-X-ENDLIST\n";
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, gap_body).err(),
        Some(ManifestError::EmptyPlaylist)
    );
}

#[test]
fn rejects_encrypted_initialization_maps_without_an_explicit_iv() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedEncryption)
    );
}

#[test]
fn accepts_keyformatversions_lists_containing_version_1() {
    // RFC 8216 Section 4.3.2.4: KEYFORMATVERSIONS lists every version
    // the key instance complies with, so a list containing "1" is
    // usable by an identity version-1 client.
    for versions in ["1/2", "2/1"] {
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",KEYFORMAT=\"identity\",KEYFORMATVERSIONS=\"{versions}\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n"
        );
        assert!(
            plan_hls_media_playlist(BASE_URL, body.as_bytes()).is_ok(),
            "KEYFORMATVERSIONS={versions} includes supported version 1"
        );
    }
    let unsupported = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",KEYFORMAT=\"identity\",KEYFORMATVERSIONS=\"2\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n";
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, unsupported.as_bytes()).err(),
        Some(ManifestError::UnsupportedEncryption)
    );
}

#[test]
fn rejects_oversized_keyformatversions_and_iv() {
    // A long KEYFORMATVERSIONS list containing "1" fits the body cap
    // but the retained key is cloned into every segment: bound it.
    let versions = format!("1/{}", "9/".repeat(200));
    let body = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",KEYFORMAT=\"identity\",KEYFORMATVERSIONS=\"{versions}\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n"
    );
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body.as_bytes()).err(),
        Some(ManifestError::UnsupportedEncryption)
    );

    let iv = format!("0x{}", "ab".repeat(200));
    let body = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV={iv}\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n"
    );
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body.as_bytes()).err(),
        Some(ManifestError::UnsupportedEncryption)
    );
}

#[test]
fn rejects_non_identity_only_keys_but_accepts_identity_alternatives_in_either_order() {
    // A segment whose active key formats are all non-identity remains
    // unsupported by Grab's native fetch/decrypt path.
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="other.key",KEYFORMAT="com.example.identity-like"
#EXT-X-KEY:METHOD=AES-128,URI="vendor.key",KEYFORMAT="com.example.vendor"
#EXTINF:2,
a.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, body).err(),
        Some(ManifestError::UnsupportedEncryption)
    );

    // Same-format repeats before one segment are harmless last-wins:
    // a redundant METHOD=NONE reset followed by the real identity key.
    let sequential = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=NONE
#EXT-X-KEY:METHOD=AES-128,URI="identity.key",KEYFORMAT="identity"
#EXTINF:2,
a.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, sequential)
        .expect("NONE followed by an identity key must plan");
    assert!(
        plan.resources.iter().any(|resource| {
            resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("identity.key")
        }),
        "the identity key (last wins) must be the planned key resource"
    );
    let same_format = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="first.key",KEYFORMAT="identity"
#EXT-X-KEY:METHOD=AES-128,URI="second.key",KEYFORMAT="identity"
#EXTINF:2,
a.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, same_format)
        .expect("repeated identity keys before one segment must plan");
    assert!(
        plan.resources.iter().any(|resource| {
            resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("second.key")
        }),
        "the second identity key (last wins) must be planned"
    );

    // KEYFORMAT alternatives may appear in either order. The identity
    // alternative remains independently usable when an unsupported
    // vendor format is declared first (draft-22 Section 4.4.4.4).
    let reversed = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="vendor.key",KEYFORMAT="com.example.vendor"
#EXT-X-KEY:METHOD=AES-128,URI="identity.key",KEYFORMAT="identity"
#EXTINF:2,
a.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, reversed)
        .expect("identity key remains usable when the vendor alternative comes first");
    assert!(
        plan.resources.iter().any(|resource| {
            resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("identity.key")
        }),
        "the identity key must be fetched regardless of alternative declaration order"
    );
    assert!(
        !plan.resources.iter().any(|resource| {
            resource.kind == HlsResourceKind::Key && resource.url.path().ends_with("vendor.key")
        }),
        "Grab must not fetch an unsupported vendor key"
    );
}

#[test]
fn redundant_variant_pairs_without_steering_are_kept_for_failover() {
    // Same presentation attributes, different URIs, no steering tag:
    // RFC 8216 redundant-stream pairs must not collapse to one URI.
    let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/b.m3u8
"#;
    let master =
        parse_hls_master_playlist(BASE_URL, body).expect("redundant-pair master should parse");
    assert_eq!(master.variants.len(), 2);
}

#[test]
fn variants_differing_only_by_closed_caption_group_are_kept() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="cc-en",NAME="English",INSTREAM-ID="CC1"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="cc-es",NAME="Spanish",INSTREAM-ID="CC3"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="cc-en"
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CLOSED-CAPTIONS="cc-es"
video/b.m3u8
"#;
    let master =
        parse_hls_master_playlist(BASE_URL, body).expect("CC-differing variants should parse");
    assert_eq!(master.variants.len(), 2);
}

#[test]
fn steering_without_pathway_id_still_collapses_pathway_duplicates() {
    // PATHWAY-ID is OPTIONAL (default "."); a steering master that
    // only carries SERVER-URI is still a steering master.
    let body = br#"#EXTM3U
#EXT-X-CONTENT-STEERING:SERVER-URI="steering.json"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/b.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, body)
        .expect("SERVER-URI-only steering master should parse");
    assert_eq!(
        master.variants.len(),
        1,
        "pathway duplicates collapse under a SERVER-URI-only steering tag"
    );
}

#[test]
fn content_steering_is_ignored_and_advertised_variants_still_plan() {
    let body = br#"#EXTM3U
#EXT-X-CONTENT-STEERING:SERVER-URI="steering.json",PATHWAY-ID="cdn-a"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,PATHWAY-ID="cdn-a"
video/a.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000,PATHWAY-ID="cdn-b"
video/a-alt.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000
video/default.m3u8
"#;
    let master = parse_hls_master_playlist(BASE_URL, body)
        .expect("steering only reprioritizes pathways; advertised variants download directly");
    assert_eq!(
        master.variants.len(),
        2,
        "pathway-only duplicates collapse to the first advertised variant"
    );
    assert_eq!(
        master.variants[0].url.as_str(),
        "https://cdn.example.test/path/video/a.m3u8"
    );
}

#[test]
fn duplicate_content_steering_tags_are_rejected() {
    let body = br#"#EXTM3U
#EXT-X-CONTENT-STEERING:SERVER-URI="one.json",PATHWAY-ID="cdn-a"
#EXT-X-CONTENT-STEERING:SERVER-URI="two.json",PATHWAY-ID="cdn-b"
#EXT-X-STREAM-INF:BANDWIDTH=1000000
video/a.m3u8
"#;
    assert!(parse_hls_master_playlist(BASE_URL, body).is_err());
}

#[test]
fn media_variables_still_expand_before_native_planning() {
    let media = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-DEFINE:NAME="path",VALUE="video"
#EXTINF:2,
{$path}/one.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, media)
        .expect("declared media-playlist variables should be expanded");
    assert_eq!(
        plan.resources[0].url.as_str(),
        "https://cdn.example.test/path/video/one.ts"
    );
}

#[test]
fn daterange_metadata_is_ignored_without_affecting_media_planning() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-DATERANGE:ID="splice-1",CLASS="com.example.splice",START-DATE="2026-12-03T12:00:00Z"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("DATERANGE is inert metadata: the segment must still plan");
    assert_eq!(plan.resources.len(), 1);
    assert_eq!(
        plan.resources[0].url.as_str(),
        "https://cdn.example.test/path/one.ts"
    );
}

#[test]
fn standard_planner_rejects_ll_tags_if_dispatch_does_not_consume_them() {
    for tag in [
        "#EXT-X-PART:DURATION=0.5,URI=\"part.m4s\"",
        "#EXT-X-SKIP:SKIPPED-SEGMENTS=1",
    ] {
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n{tag}\n#EXTINF:2,\none.ts\n#EXT-X-ENDLIST\n"
        );
        let parsed = parse_hls_media_playlist(body.as_bytes())
            .expect("the standard parser should retain an unhandled extension tag");
        assert!(
            matches!(
                build_hls_plan(
                    parse_manifest_url(BASE_URL).expect("base URL parses"),
                    parsed,
                    hls_discontinuity_tag_counts(body.as_bytes())
                        .expect("count source discontinuity tags")
                        .0,
                ),
                Err(ManifestError::UnsupportedPlaylistFeature(_))
            ),
            "standard planner must not silently discard {tag}"
        );
    }
}

#[test]
fn declared_vod_playlist_without_end_list_is_finite() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:120\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\nsegment.ts\n";
    let plan = plan_hls_media_playlist(BASE_URL, body)
        .expect("an immutable VOD playlist is finite without ENDLIST");

    assert!(!plan.is_live);
    assert!(plan.end_list);
    assert_eq!(plan.resources.len(), 1);
    assert!(plan.is_plain_mpegts_presentation());

    let local = parse_local_hls_media_playlist(
        &plan
            .local_playlist_bytes()
            .expect("serialize local VOD playlist"),
    )
    .expect("local VOD playlist should parse");
    assert!(local.endlist);
    assert_eq!(local.playlist_type, Some(PlaylistType::Vod));
}

#[test]
fn accepts_ordinary_live_playlists_without_end_list() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\none.ts\n";
    let plan =
        plan_hls_media_playlist(BASE_URL, body).expect("ordinary live playlists remain supported");
    assert!(plan.is_live);
    assert!(!plan.end_list);
}

#[test]
fn rejects_sample_aes_key_methods() {
    let sample_aes = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    let sample_aes_ctr = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, sample_aes).err(),
        Some(ManifestError::UnsupportedEncryption)
    );
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, sample_aes_ctr).err(),
        Some(ManifestError::UnsupportedEncryption)
    );
}

#[test]
fn rejects_sample_aes_in_live_and_staged_playlists() {
    let live = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXTINF:2,\none.ts\n";
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, live).err(),
        Some(ManifestError::UnsupportedEncryption)
    );

    let staged = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MEDIA-SEQUENCE:42
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="key.bin"
#EXTINF:2,
one.ts
#EXT-X-ENDLIST
"#;
    assert_eq!(
        HlsLiveAccumulator::from_local_playlist_bytes(staged).err(),
        Some(ManifestError::UnsupportedEncryption)
    );
}

#[test]
fn same_origin_query_inheritance_preserves_encoding_and_child_overrides() {
    let parent =
        Url::parse("https://cdn.example.test/master.m3u8?t=opaque&s=parent%2Fsignature&e=86400")
            .expect("signed parent URL");
    let mut child =
        Url::parse("https://cdn.example.test/video/index.m3u8?quality=1080&s=child-signature")
            .expect("child URL");
    inherit_query_parameters_same_origin(&parent, &mut child);
    assert_eq!(
        child.query(),
        Some("quality=1080&s=child-signature&t=opaque&e=86400"),
        "parent query octets are preserved and explicit child values win"
    );

    let mut other_origin =
        Url::parse("https://media.example.test/video/index.m3u8").expect("off-origin child");
    inherit_query_parameters_same_origin(&parent, &mut other_origin);
    assert_eq!(other_origin.query(), None);
}

#[test]
fn hls_media_resources_inherit_signed_query_for_segments_maps_and_keys() {
    let parent =
        "https://cdn.example.test/video/index.m3u8?t=parent-token&s=parent%2Fsignature&e=86400";
    let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI="init.mp4"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x00000000000000000000000000000001
#EXTINF:4,
segment.ts?quality=1080&t=child-token
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(parent, body).expect("signed media playlist");
    let segment = plan
        .resources
        .iter()
        .find(|resource| resource.kind == HlsResourceKind::Segment)
        .expect("segment resource");
    assert_eq!(
        segment
            .url
            .query_pairs()
            .find(|(name, _)| name == "t")
            .map(|(_, value)| value.into_owned())
            .as_deref(),
        Some("child-token")
    );
    assert_eq!(
        segment
            .url
            .query_pairs()
            .find(|(name, _)| name == "s")
            .map(|(_, value)| value.into_owned())
            .as_deref(),
        Some("parent/signature")
    );
    assert_eq!(
        segment
            .url
            .query_pairs()
            .find(|(name, _)| name == "e")
            .map(|(_, value)| value.into_owned())
            .as_deref(),
        Some("86400")
    );

    for kind in [HlsResourceKind::InitMap, HlsResourceKind::Key] {
        let resource = plan
            .resources
            .iter()
            .find(|resource| resource.kind == kind)
            .expect("init-map or key resource");
        assert!(resource.url.query().is_some_and(|query| {
            query.contains("t=parent-token")
                && query.contains("s=parent%2Fsignature")
                && query.contains("e=86400")
        }));
    }
}

#[test]
fn media_resource_cache_reuses_bytes_after_signature_rotation() {
    let first = Url::parse("https://cdn.example.test/seg/1.m4s?quality=1080&sig=old&expires=100")
        .expect("first signed resource URL");
    let refreshed =
        Url::parse("https://cdn.example.test/seg/1.m4s?quality=1080&expires=200&sig=new")
            .expect("refreshed signed resource URL");
    let different_variant =
        Url::parse("https://cdn.example.test/seg/1.m4s?quality=720&sig=new&expires=200")
            .expect("different representation URL");
    let compact_first =
        Url::parse("https://cdn.example.test/seg/1.m4s?quality=1080&t=old&s=old-signature&e=100")
            .expect("first compact-token resource URL");
    let compact_refreshed =
        Url::parse("https://cdn.example.test/seg/1.m4s?quality=1080&t=new&s=new-signature&e=200")
            .expect("refreshed compact-token resource URL");

    assert_ne!(
        resource_filename("segment", Some(1), &compact_first, None),
        resource_filename("segment", Some(1), &compact_refreshed, None),
        "undocumented t/s/e values remain part of resource identity",
    );
    assert_ne!(
        resource_cache_key(&compact_first),
        resource_cache_key(&compact_refreshed),
        "undocumented t/s/e values remain part of resource cache identity",
    );
    assert_eq!(
        resource_filename("segment", Some(1), &first, None),
        resource_filename("segment", Some(1), &refreshed, None),
        "rotating signatures must not invalidate completed media resources",
    );
    assert_ne!(
        resource_filename("segment", Some(1), &first, None),
        resource_filename("segment", Some(1), &different_variant, None),
        "content-selecting query parameters must remain part of resource identity",
    );

    let provider_parameters = Url::parse(
        "https://cdn.example.test/seg/1.m4s?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934",
    )
    .expect("provider-specific query parameters");
    let changed_provider_parameters = Url::parse(
        "https://cdn.example.test/seg/1.m4s?f=418900&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934",
    )
    .expect("changed provider-specific query parameters");
    assert_ne!(
        resource_filename("segment", Some(1), &provider_parameters, None),
        resource_filename("segment", Some(1), &changed_provider_parameters, None),
        "unknown provider parameters must remain part of resource identity",
    );
}

#[test]
fn encryption_key_cache_preserves_all_query_parameters() {
    let first =
        Url::parse("https://cdn.example.test/key.bin?sig=old").expect("first encryption key URL");
    let refreshed = Url::parse("https://cdn.example.test/key.bin?sig=new")
        .expect("refreshed encryption key URL");

    assert_ne!(
        resource_filename_exact_url("key", None, &first, None),
        resource_filename_exact_url("key", None, &refreshed, None),
        "a changed key URL must not reuse stale key bytes",
    );
}

#[test]
fn enforces_shared_closed_segment_limit_before_hls_planning() {
    let mut body = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n");
    for _ in 0..=crate::manifest_types::MAX_MANIFEST_SEGMENTS {
        body.push_str("#EXTINF:1,\nsegment.ts\n");
    }

    assert_eq!(
        body.matches("#EXTINF:").count(),
        crate::manifest_types::MAX_MANIFEST_SEGMENTS + 1
    );
    assert!(
        body.len() <= MAX_MANIFEST_BYTES,
        "fixture must exercise the segment-count limit, not the byte limit"
    );
    assert!(matches!(
        plan_hls_media_playlist("https://cdn.example.test/live/index.m3u8", body.as_bytes()),
        Err(ManifestError::Parse(_))
    ));
}

#[test]
fn rejects_non_https_manifest_and_resource_urls() {
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\none.ts\n#EXT-X-ENDLIST\n";
    assert_eq!(
        plan_hls_media_playlist("http://cdn.example.test/video.m3u8", body).err(),
        Some(ManifestError::InvalidManifestUrl)
    );

    let insecure_body =
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2,\nhttp://cdn.example.test/one.ts\n#EXT-X-ENDLIST\n";
    assert_eq!(
        plan_hls_media_playlist(BASE_URL, insecure_body).err(),
        Some(ManifestError::UnsupportedResourceUrl)
    );
}

#[test]
fn parser_errors_report_kind_and_offset_without_echoing_playlist_contents() {
    let body = b"not a playlist";
    let error = parse_hls_master_playlist(BASE_URL, body).err();
    assert!(
        matches!(
            &error,
            Some(ManifestError::Parse(details))
                if details.contains("line 1")
                    && !details.contains("not a playlist")
        ),
        "unexpected parser error: {error:?}"
    );
}

#[test]
fn rejects_oversized_hls_manifest_bodies_before_parsing() {
    let body = vec![b' '; MAX_MANIFEST_BYTES + 1];
    assert!(matches!(
        parse_hls_master_playlist(BASE_URL, &body),
        Err(ManifestError::Parse(_))
    ));
    assert!(matches!(
        plan_hls_media_playlist(BASE_URL, &body),
        Err(ManifestError::Parse(_))
    ));
}
#[test]
fn parses_apple_stable_variant_and_rendition_ids() {
    let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",STABLE-RENDITION-ID="rendition-en",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,AUDIO="audio",STABLE-VARIANT-ID="variant-720"
video/720.m3u8
"#;
    let plan = parse_hls_master_playlist(BASE_URL, body)
        .expect("stable HLS identifiers should be preserved");

    assert_eq!(
        plan.variants[0].stable_variant_id.as_deref(),
        Some("variant-720")
    );
    assert_eq!(
        plan.audio_renditions[0].stable_rendition_id.as_deref(),
        Some("rendition-en")
    );
}

#[cfg(test)]
mod broadcast_hls_canonical_media_model_tests {
    use super::*;

    #[test]
    fn standard_hls_plan_preserves_decimal_seconds_precision() {
        const EXPECTED: f64 = 1.123_456_789;
        let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:1.123456789,\nsegment.ts\n#EXT-X-ENDLIST\n";
        let playlist = parse_hls_media_playlist(body).expect("valid high-precision media playlist");
        let actual = playlist.segments[0].duration.get();

        assert!(
            (actual - EXPECTED).abs() < 1e-9,
            "the canonical HLS model must not round segment durations through f32: {actual}"
        );
    }
    #[test]
    fn media_playlist_parse_errors_do_not_echo_signed_resource_urls() {
        let body = br#"#EXTM3U
    #EXT-X-TARGETDURATION:4
    #EXT-X-PART:DURATION=not-a-duration,URI="https://cdn.example/part?token=secret"
    #EXTINF:4,
    segment.ts
    #EXT-X-ENDLIST
    "#;
        let text = std::str::from_utf8(body).expect("synthetic playlist is UTF-8");
        let raw_error = broadcast_hls::MediaPlaylist::parse(text, &BROADCAST_HLS_PARSE_LIMITS)
            .expect_err("an invalid PART duration must fail the typed parser");
        assert!(
            raw_error.to_string().contains("secret"),
            "fixture must exercise the upstream diagnostic that echoes its input line"
        );

        let error = parse_hls_media_playlist(body)
            .expect_err("an invalid PART duration must be rejected by the media parser");
        let message = error.to_string();
        assert!(
            !message.contains("secret") && !message.contains("token="),
            "parser diagnostics must not echo signed playlist lines: {message}"
        );
    }
}

#[test]
fn rotated_ext_x_key_attributes_each_segment_resource_to_its_key() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="first.key",IV=0x00000000000000000000000000000001,KEYFORMAT="identity"
#EXTINF:4,
first.ts
#EXT-X-KEY:METHOD=AES-128,URI="second.key",IV=0x00000000000000000000000000000002
#EXTINF:4,
second.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:4,
clear.ts
#EXT-X-ENDLIST
"#;
    let plan =
        plan_hls_media_playlist(BASE_URL, body).expect("a rotating-key playlist should plan");

    let keys = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == HlsResourceKind::Segment)
        .map(|resource| resource.key.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        vec![
            Some(HlsSegmentKey {
                method: HlsKeyMethod::Aes128,
                uri: Some("first.key".to_string()),
                iv: Some(1u128.to_be_bytes()),
                keyformat: Some("identity".to_string()),
                keyid: None,
            }),
            Some(HlsSegmentKey {
                method: HlsKeyMethod::Aes128,
                uri: Some("second.key".to_string()),
                iv: Some(2u128.to_be_bytes()),
                keyformat: None,
                keyid: None,
            }),
            None,
        ],
        "a later EXT-X-KEY applies to the following segments, and METHOD=NONE clears it"
    );
}

#[test]
fn unencrypted_playlist_segment_resources_carry_no_key_model() {
    let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
first.ts
#EXTINF:4,
second.ts
#EXT-X-ENDLIST
"#;
    let plan = plan_hls_media_playlist(BASE_URL, body).expect("a clear playlist should plan");

    assert_eq!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == HlsResourceKind::Segment)
            .count(),
        2,
        "the clear playlist keeps both of its segments"
    );
    assert!(
        plan.resources.iter().all(|resource| resource.key.is_none()),
        "a playlist with no EXT-X-KEY must leave every resource unencrypted"
    );
}

#[test]
fn ext_x_key_model_parses_sample_aes_keyformat_and_keyid() {
    let body = br#"#EXTM3U
#EXT-X-VERSION:5
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="key.bin",KEYFORMAT="example",KEYID=0x0000000000000000000000000000000A
#EXTINF:4,
first.ts
#EXTINF:4,
second.ts
#EXT-X-ENDLIST
"#;
    let playlist = parse_local_hls_media_playlist(body).expect("a SAMPLE-AES playlist parses");

    let expected = Some(HlsSegmentKey {
        method: HlsKeyMethod::SampleAes,
        uri: Some("key.bin".to_string()),
        iv: None,
        keyformat: Some("example".to_string()),
        keyid: Some("0x0000000000000000000000000000000A".to_string()),
    });
    assert_eq!(
        hls_segment_key_models(&playlist),
        vec![expected.clone(), expected],
        "the modelled key carries METHOD, URI, KEYFORMAT and KEYID"
    );
}
