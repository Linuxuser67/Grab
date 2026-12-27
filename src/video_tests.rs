use super::*;
use crate::file_names::{is_url_derived_name, strip_dedupe_suffix};
use crate::media_types::{
    PlaylistInfo, PlaylistItem, PlaylistKind, VIDEO_QUALITY_VALUES, VideoSource, quality_index,
    quality_value,
};
use crate::video::AttemptGate;
use crate::video_argv::{
    LiveCaptureStart, YTDLP_PROGRESS_TEMPLATE, apply_proxy_env, container_truth_name,
    dash_merge_argv, fallback_to_live_edge, hls_download_argv, hls_format_spec, live_capture_argv,
    live_from_start_unsupported, live_hls_format_spec, live_remux_argv, merge_output_ext,
    part_fallback_spec, playlist_scope_args, proxy_cli_args, unified_download_argv,
    unified_format_spec, unified_output_template,
};
use crate::video_plan::{
    StreamSel, find_hls_format, find_usable_format, plan_streams, select_audio_original_first,
    select_hls_format,
};
use crate::video_prefs::{
    CODEC_PRIORITY_NEWEST, SUBTITLE_LANGUAGE_VALUES, codec_priority_index, codec_priority_value,
    cookies_browser_index, cookies_browser_labels, cookies_browser_value, remux_video_active,
    remux_video_labels, subtitle_lang_active, subtitle_language_index, subtitle_language_labels,
    subtitle_language_value,
};
use crate::video_probe::{
    DIRECT_FILE_EXTS, MAX_PLAYLIST_ITEMS, drive_direct_url, drive_file_id, expand_child_target,
    insta_shortcode_to_pk, is_direct_file_url, is_http_url, is_stream_manifest_url,
    parse_playlist_json, parse_single_video, pick_playlist_entry, playlist_resolve_error,
    retarget_story_items, sanitize_video_json, story_segment_url, story_tray_url,
};
use crate::video_progress::{
    HlsProgress, estimate_collapsed, grid_needs_rebuild, is_format_selection_line,
    is_ytdlp_merge_line, parse_ytdlp_after_move, parse_ytdlp_template, trace_format_lines,
};
use crate::video_quality::selector_for_quality;
use crate::video_quality::{default_quality_index, default_video_filename, quality_for_height};
use crate::video_runner::{
    RecordingWatcherGuard, YtdlpAttemptContext, await_child, live_capture_argv_with_ffmpeg,
    pick_subtitle_lang, remux_live_capture, resolve_subtitle_lang, run_hls_ytdlp, run_live_ytdlp,
    run_unified_ytdlp, spawn_recording_watcher,
};
use crate::video_spawn::{
    ProcessGroupGuard, RawDumpOptions, discover_ytdlp_output, fetch_raw_dump_json,
    fetch_video_page, reap_child, ytdlp_command,
};
use crate::video_staging::{
    ResumePlan, ResumeQuery, VideoManifest, clean_staging, collect_sidecar, dest_part_path,
    dir_file_names, discover_unified_output, ensure_staging_dir_in, hls_manifest_has_legacy_prefix,
    hls_part_dest, hls_staging_prefix, is_grab_part, is_sparse_shell, is_ytdlp_fragment,
    manifest_path, read_manifest, release_remux_lease, reserve_remux_temp, resume_plan,
    sidecar_path_for, staging_root, stem_reserved_in, sweep_partial_remuxes,
    sweep_staging_preserving_recordings, unified_candidate, unified_temp_limit,
    ytdlp_output_template,
};
use crate::video_tools::VideoError;
use crate::video_tools::{
    COOKIES_BROWSERS, MIN_YTDLP_VERSION, browser_needs_secret_service,
    browser_override_command_for, browser_override_dirs, browser_profile_dir_in, chromium_subdirs,
    cookies_browser_spec, deno_arch_supported, deno_download_url_for_arch, distro_packages,
    ensure_tool_versions, ffmpeg_version_token, find_in_dirs, is_youtube_url, parse_dotted_version,
    resolve_libraries, tool_update_available, toolchain_dir_in, user_lib_dir, ytdlp_identity_args,
    ytdlp_supports_impersonation,
};
use crate::video_types::FetchedVideo;
use crate::video_types::codec_preference;
use crate::video_types::video_domain;
use crate::video_types::{
    VideoFormatOption, classify, codec_rank, has_fetchable_media, video_format_options,
};
use gio::prelude::SettingsExt;
use pretty_assertions::assert_eq;
use yt_dlp::model::Video;

// ── classify ───────────────────────────────────────────────────────────

#[test]
fn classify_youtube_watch() {
    let url = "https://www.youtube.com/watch?v=gXtp6C-3JKo";
    assert!(matches!(classify(url), VideoSource::Page { page_url, .. } if page_url == url));
}

#[test]
fn classify_youtu_be_short() {
    assert!(is_video_page("https://youtu.be/dQw4w9WgXcQ"));
}

#[test]
fn classify_music_youtube_subdomain() {
    assert!(is_video_page("https://music.youtube.com/watch?v=abc"));
}

#[test]
fn classify_vimeo() {
    assert!(is_video_page("https://vimeo.com/123456"));
}

#[test]
fn classify_tiktok() {
    assert!(is_video_page("https://www.tiktok.com/@user/video/123"));
}

#[test]
fn classify_dailymotion() {
    assert!(is_video_page("https://www.dailymotion.com/video/x5tmt"));
}

#[test]
fn classify_twitch() {
    assert!(is_video_page("https://www.twitch.tv/clip/abc123"));
}

#[test]
fn classify_bilibili() {
    assert!(is_video_page("https://bilibili.com/video/BV1xx411c7mD"));
}

#[test]
fn classify_top_up_domains() {
    for url in [
        "https://www.instagram.com/reel/abc123/",
        "https://www.facebook.com/watch/?v=123",
        "https://fb.watch/abc123/",
        "https://www.threads.com/@user/post/abc",
        "https://bsky.app/profile/user/post/abc",
        "https://www.pinterest.com/pin/123/",
        "https://pin.it/abc123",
        "https://user.tumblr.com/post/123",
        "https://vk.com/video-123_456",
        "https://ok.ru/video/123",
        "https://www.coub.com/view/abc",
        "https://www.bitchute.com/video/abc/",
        "https://odysee.com/@channel:abc/video:def",
        "https://rutube.ru/video/abc/",
        "https://www.nicovideo.jp/watch/sm123",
        "https://www.ted.com/talks/speaker_title",
        "https://archive.org/details/some-item",
        "https://drive.google.com/file/d/abc/view",
        "https://www.dropbox.com/s/abc/file.mp4",
        "https://www.mediafire.com/file/abc/file.mp4",
        "https://www.loom.com/share/abc",
        "https://example.wistia.com/medias/abc",
        "https://fast.wistia.net/embed/abc",
        "https://soundcloud.com/artist/track",
        "https://bandcamp.com/track/name",
        "https://artist.bandcamp.com/track/name",
    ] {
        assert!(is_video_page(url), "should route to video: {url}");
    }
}

#[test]
fn classify_drm_walled_stays_direct() {
    // DRM services stay unlisted: the pipeline refuses to fetch them.
    for url in [
        "https://www.netflix.com/watch/123",
        "https://www.disneyplus.com/video/abc",
        "https://www.primevideo.com/detail/abc",
        "https://open.spotify.com/track/abc",
    ] {
        assert_eq!(
            classify(url),
            VideoSource::Direct,
            "must stay direct: {url}"
        );
    }
}

// ── drive direct fallback ────────────────────────────────────────────

#[test]
fn drive_file_id_matrix() {
    // Share, edit, uc/open and usercontent forms all yield the id.
    for url in [
        "https://drive.google.com/file/d/1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn/view?usp=drive_link",
        "https://drive.google.com/file/d/1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn/edit",
        "https://drive.google.com/uc?id=1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn&export=download",
        "https://drive.google.com/open?id=1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn",
        "https://drive.usercontent.google.com/download?id=1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn&export=download&confirm=t",
    ] {
        assert_eq!(
            drive_file_id(url).as_deref(),
            Some("1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn"),
            "should extract id: {url}"
        );
    }
    // Non-Drive hosts, short ids and id-less Takeout links yield nothing.
    for url in [
        "https://example.com/file/d/1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn/view",
        "https://drive.google.com/file/d/short/view",
        "https://takeout-download-drive-eu.usercontent.google.com/download/drive-download-20260922T071209Z-1-001.zip?j=abc&user=1",
        "not a url",
    ] {
        assert_eq!(drive_file_id(url), None, "must yield nothing: {url}");
    }
}

#[test]
fn drive_direct_url_builds_export_endpoint() {
    assert_eq!(
        drive_direct_url(
            "https://drive.google.com/file/d/1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn/view?usp=drive_link"
        )
        .as_deref(),
        Some(
            "https://drive.usercontent.google.com/download?id=1B2kVNoAT800TK2DyjRX0_mL7LWyL_XCn&export=download&confirm=t"
        )
    );
    assert_eq!(drive_direct_url("https://example.com/file"), None);
}

// ── format guards ────────────────────────────────────────────────────

fn test_format(overrides: serde_json::Value) -> yt_dlp::model::format::Format {
    let mut base = serde_json::json!({
        "format": "137 - 1920x1080",
        "format_id": "137",
        "protocol": "https",
        "ext": "mp4",
        "url": "https://cdn.example/v.mp4",
        "vcodec": "avc1.640028",
        "acodec": "none",
        "http_headers": {},
        "filesize": 100,
    });
    for (k, v) in overrides.as_object().unwrap() {
        base[k] = v.clone();
    }
    serde_json::from_value(base).expect("test format must parse")
}

#[test]
fn from_format_accepts_plain_https() {
    let sel = StreamSel::from_format(&test_format(serde_json::json!({}))).unwrap();
    assert_eq!(sel.format_id, "137");
    assert_eq!(sel.size, Some(100));
}

#[test]
fn from_format_rejects_hls_manifest() {
    let f = test_format(serde_json::json!({"protocol": "m3u8_native"}));
    assert!(StreamSel::from_format(&f).is_err());
}

#[test]
fn from_format_rejects_unknown_protocol() {
    let f = test_format(serde_json::json!({"protocol": "weirdcast"}));
    assert!(StreamSel::from_format(&f).is_err());
}

#[test]
fn from_format_rejects_drm() {
    let f = test_format(serde_json::json!({"has_drm": true}));
    assert!(StreamSel::from_format(&f).is_err());
}

#[test]
fn from_format_rejects_missing_url() {
    let f = test_format(serde_json::json!({"url": null}));
    assert!(StreamSel::from_format(&f).is_err());
}

fn test_audio(overrides: serde_json::Value) -> yt_dlp::model::format::Format {
    let mut base = serde_json::json!({
        "vcodec": "none",
        "acodec": "opus",
    });
    for (k, v) in overrides.as_object().unwrap() {
        base[k] = v.clone();
    }
    test_format(base)
}

/// A [`test_video`] carrying caller-built formats, for the audio-leg tests.
fn test_video_with(formats: Vec<yt_dlp::model::format::Format>) -> yt_dlp::model::Video {
    let mut video = test_video(serde_json::json!([]));
    video.formats = formats;
    video
}

#[test]
fn audio_prefers_original_over_higher_bitrate_dub() {
    // Auto-dub shape: higher-bitrate dub loses to the original's preference.
    let dub = test_audio(serde_json::json!({
        "format_id": "251-20", "abr": 137.475,
        "language": "it", "language_preference": -1,
    }));
    let original = test_audio(serde_json::json!({
        "format_id": "251-21", "abr": 127.412,
        "language": "en", "language_preference": 10,
    }));
    let video = test_video_with(vec![dub, original]);
    assert_eq!(
        select_audio_original_first(&video).map(|f| f.format_id.as_str()),
        Some("251-21")
    );
}

#[test]
fn audio_untagged_falls_back_to_bitrate() {
    // Extractors without language scores tie at 0: today's ranking.
    let low = test_audio(serde_json::json!({"format_id": "140", "abr": 129.0}));
    let high = test_audio(serde_json::json!({"format_id": "251", "abr": 135.0}));
    let video = test_video_with(vec![low, high]);
    assert_eq!(
        select_audio_original_first(&video).map(|f| f.format_id.as_str()),
        Some("251")
    );
}

#[test]
fn audio_untagged_beats_explicit_dub() {
    // Neutral (no score) outranks an explicitly dubbed track.
    let dub = test_audio(serde_json::json!({
        "format_id": "d", "abr": 200.0, "language_preference": -1,
    }));
    let plain = test_audio(serde_json::json!({"format_id": "p", "abr": 48.0}));
    let video = test_video_with(vec![dub, plain]);
    assert_eq!(
        select_audio_original_first(&video).map(|f| f.format_id.as_str()),
        Some("p")
    );
}

#[test]
fn audio_skips_hls_and_drm_tracks() {
    // Unfetchable tracks never win; the HLS preset depends on degrading to absent here.
    let hls = test_audio(serde_json::json!({
        "format_id": "h", "protocol": "m3u8_native",
        "language_preference": 10,
    }));
    let drm = test_audio(serde_json::json!({
        "format_id": "x", "has_drm": true, "language_preference": 10,
    }));
    let direct = test_audio(serde_json::json!({
        "format_id": "d", "language_preference": -1,
    }));
    let video = test_video_with(vec![hls, drm, direct]);
    assert_eq!(
        select_audio_original_first(&video).map(|f| f.format_id.as_str()),
        Some("d")
    );
    // All unfetchable degrades to None for the HLS preset path.
    let video = test_video_with(vec![
        test_audio(serde_json::json!({"format_id": "h", "protocol": "m3u8_native"})),
        test_audio(serde_json::json!({"format_id": "x", "has_drm": true})),
    ]);
    assert_eq!(select_audio_original_first(&video), None);
}

#[test]
fn audio_skips_video_sized_unknown_codec_formats() {
    // Extractor shape seen in the wild: direct MP4s report no video codec
    // (the crate classifies acodec-set/vcodec-unknown as audio) while
    // carrying a height. A height means a video stream, so they must never
    // win the audio leg — otherwise the bogus track suppresses the HLS
    // preset and the download falls back to the lowest-quality direct file.
    let bogus = test_audio(serde_json::json!({
        "format_id": "240p",
        "acodec": "mp4a.40.2",
        "vcodec": null,
        "height": 240,
        "ext": "mp4",
    }));
    let real = test_audio(serde_json::json!({"format_id": "140"}));
    // Bogus last: max_by keeps the last maximal element on ties, so without
    // the height filter this selects "240p".
    let video = test_video_with(vec![real, bogus.clone()]);
    assert_eq!(
        select_audio_original_first(&video).map(|f| f.format_id.as_str()),
        Some("140")
    );
    // Alone, the bogus format degrades to None for the HLS preset.
    assert_eq!(
        select_audio_original_first(&test_video_with(vec![bogus])),
        None
    );
}

#[test]
fn classify_reddit_video() {
    assert!(is_video_page(
        "https://www.reddit.com/r/pics/comments/abc/test/"
    ));
}

#[test]
fn classify_direct_file() {
    assert_eq!(
        classify("https://example.com/archive.tar.gz"),
        VideoSource::Direct
    );
}

#[test]
fn classify_ftp_is_direct() {
    assert_eq!(classify("ftp://server/file.bin"), VideoSource::Direct);
}

#[test]
fn classify_empty_is_direct() {
    assert_eq!(classify(""), VideoSource::Direct);
}

#[test]
fn url_derived_names_detect_dialog_less_rows() {
    let page = "https://www.youtube.com/watch?v=abc123";
    // Intake-derives straight and with dedupe suffixes.
    assert!(is_url_derived_name("watch", page));
    assert!(is_url_derived_name("watch (1)", page));
    assert!(is_url_derived_name("watch (12)", page));
    // Dialog-seeded and typed names never match.
    assert!(!is_url_derived_name("Clip [abc123].mp4", page));
    assert!(!is_url_derived_name("myvideo", page));
}

#[test]
fn strip_dedupe_suffix_leaves_titles_alone() {
    assert_eq!(strip_dedupe_suffix("watch (12)"), "watch");
    assert_eq!(strip_dedupe_suffix("Clip (3).mp4"), "Clip.mp4");
    assert_eq!(
        strip_dedupe_suffix("My (old) title.mp4"),
        "My (old) title.mp4"
    );
    assert_eq!(strip_dedupe_suffix("a (1) (2).mp4"), "a (1).mp4");
    // Non-ASCII titles are never split mid-codepoint.
    assert_eq!(strip_dedupe_suffix("Café (2).mp4"), "Café.mp4");
    assert_eq!(strip_dedupe_suffix("watch"), "watch");
    assert_eq!(strip_dedupe_suffix("(1)"), "(1)");
    assert_eq!(strip_dedupe_suffix("Clip."), "Clip.");
    assert_eq!(strip_dedupe_suffix(" (1)"), " (1)");
    assert_eq!(strip_dedupe_suffix("watch (1).mp4"), "watch.mp4");
}

#[test]
fn classify_bare_host_no_scheme() {
    // Missing scheme → Url::parse fails → Direct (caller must normalize first).
    assert_eq!(classify("youtube.com/watch?v=x"), VideoSource::Direct);
}

#[test]
fn classify_garbage_string() {
    assert_eq!(classify("not a url at all"), VideoSource::Direct);
}

// ── video_domain suffix matching ───────────────────────────────────────

#[test]
fn domain_exact_match() {
    assert!(video_domain("youtube.com"));
}

#[test]
fn domain_subdomain_match() {
    assert!(video_domain("www.youtube.com"));
}

#[test]
fn domain_deep_subdomain() {
    assert!(video_domain("sub.sub.youtube.com"));
}

#[test]
fn domain_trailing_dot_stripped() {
    assert!(video_domain("youtube.com."));
}

#[test]
fn domain_case_insensitive() {
    assert!(video_domain("YouTube.COM"));
}

#[test]
fn domain_unknown_not_match() {
    assert!(!video_domain("google.com"));
}

// ── staging ────────────────────────────────────────────────────────────

#[test]
fn clean_staging_refuses_outside_root() {
    // /tmp is outside the staging root, so clean_staging must delete nothing.
    let fake = std::env::temp_dir().join("grab-video-PROMISE-I-WILL-NOT-DELETE");
    std::fs::create_dir_all(&fake).unwrap();
    clean_staging(&fake);
    assert!(fake.exists());
    let _ = std::fs::remove_dir_all(&fake);
}

#[test]
fn clean_staging_removes_our_dir() {
    let dir = staging_root().join("999_999");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(dir.exists());
    clean_staging(&dir);
    assert!(!dir.exists());
}

#[test]
fn ensure_staging_dir_roundtrip_and_clean() {
    let dir = staging_root().join((u64::MAX - 8).to_string());
    let canon = ensure_staging_dir_in(&staging_root(), &dir).expect("fresh dir verifies");
    assert!(
        canon.starts_with(std::fs::canonicalize(staging_root()).unwrap()),
        "{canon:?}"
    );
    clean_staging(&dir);
    assert!(!dir.exists());
    assert!(!canon.exists());
}

#[cfg(unix)]
#[test]
fn ensure_staging_dir_rejects_symlink_escape() {
    // Pre-planted symlink at the item path: refused before anything is
    // created through it (leaf-first check, not the old create-then-verify).
    std::fs::create_dir_all(staging_root()).unwrap();
    let outside = std::env::temp_dir().join("grab-video-escape-target");
    let _ = std::fs::remove_dir_all(&outside);
    let _ = std::fs::remove_file(&outside);
    std::fs::create_dir_all(&outside).unwrap();
    let link = staging_root().join((u64::MAX - 7).to_string());
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let err = ensure_staging_dir_in(&staging_root(), &link).expect_err("symlink escape must fail");
    assert!(err.to_string().contains("not a real directory"), "{err}");
    assert!(outside.read_dir().unwrap().next().is_none());
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[test]
fn ensure_staging_dir_refuses_dangling_link() {
    // A dangling leaf link is refused up front with a clear message (the old
    // create-then-verify refused too, but only via a confusing "File exists"
    // OS error from create_dir_all hitting EEXIST on the link).
    std::fs::create_dir_all(staging_root()).unwrap();
    let base = std::env::temp_dir().join(format!("grab-video-dangle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let target = base.join("never-created");
    let link = staging_root().join((u64::MAX - 6).to_string());
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let err = ensure_staging_dir_in(&staging_root(), &link).expect_err("dangling link must fail");
    assert!(err.to_string().contains("not a real directory"), "{err}");
    assert!(
        !target.exists(),
        "the link target must not be created through the link"
    );
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&base);
}

// ── dest-side staging ────────────────────────────────────────────────

// ── VideoSource serde round-trip ───────────────────────────────────────

#[test]
fn serde_direct() {
    let s = serde_json::to_string(&VideoSource::Direct).unwrap();
    assert_eq!(s, "\"Direct\"");
    let back: VideoSource = serde_json::from_str(&s).unwrap();
    assert_eq!(back, VideoSource::Direct);
}

#[test]
fn serde_page_round_trip() {
    let src = VideoSource::Page {
        page_url: "https://vimeo.com/99".into(),
        media_url: None,
        expires_at: Some(1_700_000_000),
        quality: "720p".into(),
        audio_only: false,
        is_live: false,
        video_format_id: Some("137".into()),
        playlist_item_id: None,
        backend: None,
    };
    let json = serde_json::to_string(&src).unwrap();
    let back: VideoSource = serde_json::from_str(&json).unwrap();
    assert_eq!(back, src);
}

#[test]
fn serde_page_old_json_gets_defaults() {
    // Pre-quality/format queue files must still parse (fall back to 1080p, audio off, no pin).
    let json = r#"{"Page":{"page_url":"https://vimeo.com/99","media_url":null,"expires_at":null}}"#;
    let back: VideoSource = serde_json::from_str(json).unwrap();
    assert_eq!(
        back,
        VideoSource::Page {
            page_url: "https://vimeo.com/99".into(),
            media_url: None,
            expires_at: None,
            quality: "1080p".into(),
            audio_only: false,
            is_live: false,
            video_format_id: None,
            playlist_item_id: None,
            backend: None,
        }
    );
    // Files that still carry audio_only:true restore as audio rows.
    let back: VideoSource = serde_json::from_str(
        r#"{"Page":{"page_url":"https://vimeo.com/99","media_url":null,"expires_at":null,"audio_only":true}}"#,
    )
    .unwrap();
    assert!(matches!(
        back,
        VideoSource::Page {
            audio_only: true,
            ..
        }
    ));
}

// ── quality mapping ──────────────────────────────────────────────────

#[test]
fn quality_round_trip() {
    for (i, v) in VIDEO_QUALITY_VALUES.iter().enumerate() {
        assert_eq!(quality_index(v), i);
        assert_eq!(quality_value(i), *v);
    }
}

#[test]
fn quality_unknown_falls_back_to_1080p() {
    assert_eq!(quality_index("8k"), 3);
    assert_eq!(quality_index(""), 3);
    assert_eq!(VIDEO_QUALITY_VALUES[quality_index("audio")], "1080p");
}

#[test]
fn quality_oob_index_falls_back() {
    assert_eq!(quality_value(99), "1080p");
}

#[test]
fn classify_page_carries_defaults() {
    let VideoSource::Page { quality, .. } = classify("https://www.youtube.com/watch?v=x") else {
        panic!("expected Page");
    };
    assert_eq!(quality, "1080p");
}

// ── find_in_dirs (pure, no env races) ─────────────────────────────────

#[test]
fn find_in_dirs_picks_first_match() {
    let tmp = std::env::temp_dir().join("grab-test-find-in-dirs");
    let sub = tmp.join("a");
    std::fs::create_dir_all(&sub).unwrap();
    let bin = sub.join("tool");
    std::fs::write(&bin, b"").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let sub_b = tmp.join("b");
    std::fs::create_dir_all(&sub_b).unwrap();
    let bin_b = sub_b.join("tool");
    std::fs::write(&bin_b, b"").unwrap();
    std::fs::set_permissions(&bin_b, std::fs::Permissions::from_mode(0o755)).unwrap();

    let found = find_in_dirs("tool", &[sub_b, sub]);
    assert_eq!(found.as_deref(), Some(bin_b.as_path()));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn find_in_dirs_none_when_non_executable() {
    let tmp = std::env::temp_dir().join("grab-test-find-noexec");
    std::fs::create_dir_all(&tmp).unwrap();
    let bin = tmp.join("noexec");
    std::fs::write(&bin, b"").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(find_in_dirs("noexec", std::slice::from_ref(&tmp)).is_none());
    let _ = std::fs::remove_dir_all(&tmp);
}

// ── user_lib_dir (env-driven, no assertions on real system) ────────────

#[test]
fn user_lib_dir_ends_with_grab_libs() {
    let d = user_lib_dir();
    assert!(
        d.ends_with("grab/libs"),
        "expected …/grab/libs, got {}",
        d.display()
    );
}

// ── quality selector ─────────────────────────────────────────────────

#[test]
fn selector_for_quality_maps_all() {
    use yt_dlp::model::selector::VideoQuality;
    assert_eq!(selector_for_quality("best"), VideoQuality::Best);
    assert_eq!(
        selector_for_quality("2160p"),
        VideoQuality::CustomHeight(2160)
    );
    assert_eq!(
        selector_for_quality("1440p"),
        VideoQuality::CustomHeight(1440)
    );
    assert_eq!(
        selector_for_quality("1080p"),
        VideoQuality::CustomHeight(1080)
    );
    assert_eq!(
        selector_for_quality("720p"),
        VideoQuality::CustomHeight(720)
    );
    assert_eq!(
        selector_for_quality("480p"),
        VideoQuality::CustomHeight(480)
    );
    assert_eq!(selector_for_quality("8k"), VideoQuality::CustomHeight(1080));
    assert_eq!(selector_for_quality(""), VideoQuality::CustomHeight(1080));
}

// ── manifest + resume plan ───────────────────────────────────────────

fn test_manifest() -> VideoManifest {
    VideoManifest {
        page_url: "https://vimeo.com/99".into(),
        quality: "720p".into(),
        video_format_id: Some("137".into()),
        video_ext: "mp4".into(),
        audio_format_id: "251".into(),
        audio_ext: "webm".into(),
        final_bytes: None,
        staging_name: None,
        staging_prefix: None,
        dest_dir: None,
    }
}

fn test_manifest_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("grab-manifest-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_staging(dir: &std::path::Path) -> std::path::PathBuf {
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    staging
}

fn test_query<'a>(
    manifest: Option<&'a VideoManifest>,
    dest: &'a std::path::Path,
    staging: &'a std::path::Path,
) -> ResumeQuery<'a> {
    ResumeQuery {
        manifest,
        dest,
        staging,
        staging_prefix: "media.",
        page_url: "https://vimeo.com/99",
        quality: "720p",
        video: Some(("137", "mp4")),
        audio: ("251", "webm"),
        total: Some(150),
    }
}

#[test]
fn resume_plan_fresh_without_manifest() {
    let dir = test_manifest_dir("fresh");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    let q = test_query(None, &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Fresh);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_resumes_partial_temp() {
    // Partial unified temp resumes in place via yt-dlp's own `.part` continuation.
    let dir = test_manifest_dir("partial-temp");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(staging.join("media.mp4"), vec![0u8; 60]).unwrap();
    let m = test_manifest();
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_resumes_without_temp() {
    // Matching manifest but no temp: same spawn downloads fresh, nothing to wipe.
    let dir = test_manifest_dir("no-temp");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    let m = test_manifest();
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unified_temp_limit_math() {
    // 10% + 8 MiB headroom over total; zero only pins the floor (unknown totals are `None`).
    assert_eq!(unified_temp_limit(0), 8 * 1024 * 1024);
    assert_eq!(unified_temp_limit(150), 150 + 15 + 8 * 1024 * 1024);
    // Saturates instead of overflowing on absurd totals.
    assert_eq!(unified_temp_limit(u64::MAX), u64::MAX);
}

#[test]
fn resume_plan_resumes_temp_within_merge_margin() {
    // Slightly over total is estimate wobble: resume, don't wipe. Dense zeros so `is_sparse_shell` doesn't trigger.
    let dir = test_manifest_dir("merge-margin-temp");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(staging.join("media.mp4"), vec![0u8; 200]).unwrap();
    let m = test_manifest();
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_resumes_temp_at_limit_boundary() {
    // Exactly at the bound (`>`, not `>=`) still resumes (150-byte fixture total).
    const AT_LIMIT: usize = 150 + 15 + 8 * 1024 * 1024;
    assert_eq!(AT_LIMIT as u64, unified_temp_limit(150));
    let dir = test_manifest_dir("limit-boundary-temp");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(staging.join("media.mp4"), vec![0u8; AT_LIMIT]).unwrap();
    let m = test_manifest();
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_fresh_on_overlong_temp() {
    // Far past total + margin is garbage: wipe and restart. Hardcoded (8388774) so constant changes force an update here.
    const OVERLONG: usize = 150 + 15 + 8 * 1024 * 1024 + 1;
    assert_eq!(OVERLONG, 8_388_774);
    let dir = test_manifest_dir("overlong-temp");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(staging.join("media.mp4"), vec![0u8; OVERLONG]).unwrap();
    let m = test_manifest();
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Fresh);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_fresh_on_sparse_temp() {
    // Full apparent size, nothing on disk: resuming would adopt zeros.
    let dir = test_manifest_dir("sparse-temp");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    let temp = staging.join("media.mp4");
    std::fs::File::create(&temp).unwrap().set_len(150).unwrap();
    assert!(is_sparse_shell(&temp));
    let m = test_manifest();
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Fresh);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_ignores_foreign_media_in_staging() {
    // Staging is the user's destination dir: only this attempt's prefix may
    // drive the oversize restart decision.
    const OVERLONG: usize = 8_388_800;
    let dir = test_manifest_dir("foreign-media");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(staging.join("user-video.mp4"), vec![0u8; OVERLONG]).unwrap();
    std::fs::write(staging.join("media.42.mp4"), vec![0u8; 60]).unwrap();
    let mut m = test_manifest();
    m.staging_prefix = Some("media.42.".to_string());
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    // The same oversize temp under our prefix still restarts.
    std::fs::write(staging.join("media.42.mp4"), vec![0u8; OVERLONG]).unwrap();
    assert_eq!(resume_plan(&q), ResumePlan::Fresh);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_ignores_dest_dir_parts() {
    // Legacy dest-dir parts are invisible to the unified engine.
    let dir = test_manifest_dir("legacy-parts");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(dest_part_path(&dest, "video", "mp4"), vec![0u8; 100]).unwrap();
    std::fs::write(dest_part_path(&dest, "audio", "webm"), vec![0u8; 50]).unwrap();
    let m = test_manifest();
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_fresh_without_manifest_despite_temp() {
    // Bytes without a matching sidecar are unverifiable: wipe and start clean.
    let dir = test_manifest_dir("unverified");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(staging.join("media.mp4"), vec![0u8; 60]).unwrap();
    let q = test_query(None, &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Fresh);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_fresh_on_selection_change() {
    let dir = test_manifest_dir("reselect");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    let m = test_manifest();
    let q = ResumeQuery {
        quality: "1080p",
        ..test_query(Some(&m), &dest, &staging)
    };
    assert_eq!(resume_plan(&q), ResumePlan::Fresh);
    let q = ResumeQuery {
        audio: ("250", "webm"),
        ..test_query(Some(&m), &dest, &staging)
    };
    assert_eq!(resume_plan(&q), ResumePlan::Fresh);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_finished_when_dest_complete() {
    let dir = test_manifest_dir("finished");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(&dest, vec![0u8; 1000]).unwrap();
    let mut m = test_manifest();
    m.final_bytes = Some(1000);
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Finished);
    // Same manifest but foreign bytes at dest: fall through to the temp check instead.
    std::fs::write(&dest, vec![0u8; 999]).unwrap();
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_plan_single_file_identity() {
    // Adopted videoless single file resumes; a stale video expectation restarts.
    let dir = test_manifest_dir("adopted-single");
    let dest = dir.join("Clip.m4a");
    let staging = test_staging(&dir);
    let mut m = test_manifest();
    m.video_format_id = None;
    m.video_ext = String::new();
    let q = ResumeQuery {
        video: None,
        ..test_query(Some(&m), &dest, &staging)
    };
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    let q = test_query(Some(&m), &dest, &staging);
    assert_eq!(resume_plan(&q), ResumePlan::Fresh);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn manifest_serde_round_trip() {
    let dir = test_manifest_dir("serde");
    let m = test_manifest();
    let item_id = 12345u64;
    let path = manifest_path(&dir, item_id);
    std::fs::write(&path, serde_json::to_string_pretty(&m).unwrap()).unwrap();
    assert_eq!(read_manifest(&dir, item_id).as_ref(), Some(&m));
    // Corrupt sidecars read as absent, never fatal.
    std::fs::write(&path, b"{nope").unwrap();
    assert_eq!(read_manifest(&dir, item_id), None);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── resume re-resolve label ──────────────────────────────────────────

#[test]
fn resume_attempt_labels_reresolve_as_resuming() {
    // Parked row keeps its staging manifest, so re-resolve reads "Resuming download…". Probe fails on dumb fakes; harmless.
    let dir = std::env::temp_dir().join(format!("grab-resume-label-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let libs = dir.join("xdg").join("grab").join("libs");
    let system = dir.join("system");
    std::fs::create_dir_all(&libs).unwrap();
    std::fs::create_dir_all(&system).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    for (name, body) in [
        ("yt-dlp", "#!/bin/sh\necho 2026.09.25\n"),
        // Legacy private copies should be ignored by the FFmpeg resolver.
        ("ffmpeg", "#!/bin/sh\necho ffmpeg version 7.1.2\n"),
        ("ffprobe", "#!/bin/sh\nexit 0\n"),
    ] {
        let bin = libs.join(name);
        std::fs::write(&bin, body).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (name, body) in [
        ("ffmpeg", "#!/bin/sh\necho ffmpeg version 7.1.2\n"),
        ("ffprobe", "#!/bin/sh\nexit 0\n"),
    ] {
        let bin = system.join(name);
        std::fs::write(&bin, body).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _env = ScopedEnv::apply(system.to_str().expect("UTF-8 temp path"), &dir.join("xdg"));

    let item_id = 900_000 + std::process::id() as u64;
    let staging = dir.clone();
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(
        manifest_path(&staging, item_id),
        serde_json::to_string(&test_manifest()).unwrap(),
    )
    .unwrap();

    let job = VideoJob {
        referer: None,
        item_id,
        page_url: "https://vimeo.com/123456".into(),
        playlist_item_id: None,
        quality: "1080p".into(),
        audio_only: false,
        dest: dir.join("v.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: true,
        cookies_browser: "none".into(),
        login_config: None,
        login_password: None,
        subtitles: None,
        embed_subs: false,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: None,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let _ = crate::runtime::tokio_rt().block_on(run_video_download(
        job,
        &AttemptGate::new(),
        abort_rx,
        tx,
    ));
    let mut first_phase = None;
    while let Ok(msg) = rx.try_recv() {
        if let crate::engine_msg::EngineMsg::Phase(p) = msg
            && first_phase.is_none()
        {
            first_phase = Some(p);
        }
    }
    assert_eq!(first_phase.as_deref(), Some("Resuming download…"));
    drop(_env);
    clean_staging(&staging);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── pipeline failure without tools (no network) ──────────────────────

#[test]
fn pipeline_reports_missing_tools() {
    use crate::video::test_support::NoVideoTools;

    let _guard = NoVideoTools::apply();
    let item_id = 800_000 + std::process::id() as u64;
    let job = VideoJob {
        referer: None,
        item_id,
        page_url: "https://vimeo.com/123456".into(),
        playlist_item_id: None,
        quality: "1080p".into(),
        audio_only: false,
        dest: std::env::temp_dir().join("grab-pipeline-probe.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: true,
        cookies_browser: "none".into(),
        login_config: None,
        login_password: None,
        subtitles: None,
        embed_subs: false,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: None,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_video_download(
        job,
        &AttemptGate::new(),
        abort_rx,
        tx,
    ));
    assert!(matches!(res, Err(VideoError::MissingLibraries(_))));
    // Resolving never started; no staging files were created (visible
    // `grab-<id>-*` files only appear once the download starts).
    assert!(rx.try_recv().is_err());
    drop(rx);
    let dest_dir = std::env::temp_dir();
    let staging = dest_dir.clone();
    assert!(staging.exists(), "the runner stages before resolving tools");
    clean_staging_files(&dest_dir, item_id);
}

// ── preview freshness (dialog kick/submit gate) ──────────────────────

fn test_video_info(page_url: &str) -> ProbeResult {
    ProbeResult::Single(VideoInfo {
        title: "T".into(),
        page_url: page_url.into(),
        formats: Box::default(),
        is_live: false,
        fetchable: false,
    })
}

#[test]
fn preview_fresh_matches_round_trip() {
    let info = Some(test_video_info("https://www.youtube.com/watch?v=x"));
    assert!(preview_fresh(
        &info,
        "https://www.youtube.com/watch?v=x",
        "https://www.youtube.com/watch?v=x",
    ));
}

#[test]
fn preview_fresh_accepts_canonical_drift() {
    // Canonicalized youtu.be → youtube.com still matches, so Add proceeds instead of re-resolving.
    let info = Some(test_video_info("https://www.youtube.com/watch?v=x"));
    assert!(preview_fresh(
        &info,
        "https://youtu.be/x",
        "https://youtu.be/x"
    ));
}

#[test]
fn preview_fresh_rejects_stale_and_empty() {
    let info = Some(test_video_info("https://vimeo.com/1"));
    assert!(!preview_fresh(
        &info,
        "https://vimeo.com/1",
        "https://vimeo.com/2"
    ));
    assert!(!preview_fresh(
        &None,
        "https://vimeo.com/1",
        "https://vimeo.com/1"
    ));
    // Empty text never matches, even with a coincidental empty key.
    assert!(!preview_fresh(&info, "", ""));
}

// ── playlist probe ───────────────────────────────────────────────────

fn playlist_json(entries: serde_json::Value, url: &str) -> serde_json::Value {
    serde_json::json!({
        "_type": "playlist",
        "id": "PL1",
        "title": "My List",
        "webpage_url": url,
        "extractor": "youtube",
        "extractor_key": "YoutubePlaylist",
        "entries": entries,
    })
}

#[test]
fn parse_playlist_reads_flat_entries() {
    let value = playlist_json(
        serde_json::json!([
            {"_type": "url", "id": "a1", "title": "First", "webpage_url": "https://www.youtube.com/watch?v=a1", "playlist_index": 1, "duration": 61.9},
            null,
            {"id": "b2", "title": "", "url": "https://example.com/v/b2"},
            {"id": "c3", "title": "No usable url", "url": "not-a-url"},
        ]),
        "https://www.youtube.com/playlist?list=PL1",
    );
    let pl =
        parse_playlist_json(&value, "https://www.youtube.com/playlist?list=PL1").expect("playlist");
    assert_eq!(pl.kind, PlaylistKind::Playlist);
    assert_eq!(&*pl.title, "My List");
    assert_eq!(pl.total, 4);
    // Null, empty and unusable-URL entries are dropped.
    assert_eq!(pl.items.len(), 2);
    assert_eq!(&*pl.items[0].title, "First");
    assert_eq!(
        pl.items[0].page_url.as_ref(),
        "https://www.youtube.com/watch?v=a1"
    );
    assert_eq!(pl.items[0].playlist_index, 1);
    // Empty title falls back to id. Its original index survives the invalid
    // and null entries omitted from the visible list.
    assert_eq!(&*pl.items[1].title, "b2");
    assert_eq!(pl.items[1].page_url.as_ref(), "https://example.com/v/b2");
    assert_eq!(pl.items[1].playlist_index, 3);
}

#[test]
fn parse_playlist_classifies_stories_and_highlights() {
    let entries = serde_json::json!([]);
    let pl = parse_playlist_json(
        &playlist_json(
            entries.clone(),
            "https://www.instagram.com/stories/someuser/",
        ),
        "https://www.instagram.com/stories/someuser/",
    )
    .expect("playlist");
    assert_eq!(pl.kind, PlaylistKind::Stories);
    // Highlights URLs contain "/stories/" too: the highlight check wins.
    let pl = parse_playlist_json(
        &playlist_json(entries, "https://www.instagram.com/stories/highlights/123/"),
        "https://www.instagram.com/stories/highlights/123/",
    )
    .expect("playlist");
    assert_eq!(pl.kind, PlaylistKind::Highlights);
}

#[test]
fn parse_playlist_rejects_single_video_json() {
    let video = serde_json::json!({"id": "v", "title": "T", "_type": "video"});
    assert!(parse_playlist_json(&video, "https://www.youtube.com/watch?v=v").is_none());
    let bare = serde_json::json!({"id": "v"});
    assert!(parse_playlist_json(&bare, "https://example.com/v").is_none());
}

// ── story tray retarget ──────────────────────────────────────────────

#[test]
fn story_tray_url_extracts_owner_tray() {
    assert_eq!(
        story_tray_url("https://www.instagram.com/stories/someuser/12345678901234567/"),
        Some("https://www.instagram.com/stories/someuser/".to_string())
    );
    assert_eq!(
        story_tray_url("https://www.instagram.com/stories/someuser/12345678901234567"),
        Some("https://www.instagram.com/stories/someuser/".to_string())
    );
    // Tray URLs, highlights, non-story pages, other hosts and junk have nothing to retarget.
    assert_eq!(
        story_tray_url("https://www.instagram.com/stories/someuser/"),
        None
    );
    assert_eq!(
        story_tray_url("https://www.instagram.com/stories/highlights/123/"),
        None
    );
    assert_eq!(story_tray_url("https://www.instagram.com/p/ABCdef/"), None);
    assert_eq!(
        story_tray_url("https://example.com/stories/someuser/123/"),
        None
    );
    assert_eq!(story_tray_url("not a url"), None);
}

#[test]
fn insta_shortcode_to_pk_matches_ytdlp_vector() {
    // Known yt-dlp vector: `aye83DjauH` ↔ 482584233761418119.
    assert_eq!(
        insta_shortcode_to_pk("aye83DjauH"),
        Some(482584233761418119)
    );
    // Private-post suffix (shortcode + 28 chars) decodes to the same pk.
    let long = format!("aye83DjauH{}", "x".repeat(28));
    assert_eq!(insta_shortcode_to_pk(&long), Some(482584233761418119));
    // Outside the alphabet, empty, and overflow-adjacent junk fail.
    assert_eq!(insta_shortcode_to_pk("abc def!"), None);
    assert_eq!(insta_shortcode_to_pk(""), None);
}

#[test]
fn story_segment_url_points_at_the_segment() {
    assert_eq!(
        story_segment_url(
            "https://www.instagram.com/stories/fruits_zipper/",
            "aye83DjauH"
        ),
        Some("https://www.instagram.com/stories/fruits_zipper/482584233761418119/".to_string())
    );
    // Works off a single-story link too (username still parses).
    assert_eq!(
        story_segment_url(
            "https://www.instagram.com/stories/fruits_zipper/3570766765028588805/",
            "aye83DjauH"
        ),
        Some("https://www.instagram.com/stories/fruits_zipper/482584233761418119/".to_string())
    );
    // Highlights, non-story links and undecodable ids fall back to tray + entry-id selection.
    assert_eq!(
        story_segment_url(
            "https://www.instagram.com/stories/highlights/18090946048123978/",
            "aye83DjauH"
        ),
        None
    );
    assert_eq!(
        story_segment_url("https://www.instagram.com/p/ABCdef/", "aye83DjauH"),
        None
    );
    assert_eq!(
        story_segment_url(
            "https://www.instagram.com/stories/fruits_zipper/",
            "not a shortcode!"
        ),
        None
    );
}

#[test]
fn insta_shortcode_rejects_overflow_and_unicode() {
    // Overflow, non-ASCII, overlong and all-zero codes return None, never wrap/panic/split mid-codepoint.
    assert_eq!(insta_shortcode_to_pk(&"_".repeat(14)), None);
    assert_eq!(insta_shortcode_to_pk("é"), None);
    assert_eq!(insta_shortcode_to_pk(&"€".repeat(10)), None);
    assert_eq!(insta_shortcode_to_pk(&"A".repeat(64)), None);
    assert_eq!(insta_shortcode_to_pk("A"), None);
}

#[test]
fn insta_shortcode_pins_dash_underscore_order() {
    // Known vector lacks `-`/`_`; pin positions explicitly (table ends `...89-_`).
    assert_eq!(insta_shortcode_to_pk("-"), Some(62));
    assert_eq!(insta_shortcode_to_pk("_"), Some(63));
    assert_eq!(insta_shortcode_to_pk("A-"), Some(62));
}

#[test]
fn retarget_story_items_points_entries_at_tray() {
    let story_url = "https://www.instagram.com/stories/someuser/12345678901234567/";
    let mut pl = parse_playlist_json(
        &playlist_json(
            serde_json::json!([
                {"_type": "url_transparent", "id": "s1", "title": "Story 1", "webpage_url": story_url},
                {"_type": "url_transparent", "id": "s2", "title": "Story 2", "webpage_url": story_url},
            ]),
            story_url,
        ),
        story_url,
    )
    .expect("playlist");
    assert_eq!(pl.kind, PlaylistKind::Stories);
    retarget_story_items(story_url, &mut pl);
    assert_eq!(pl.items.len(), 2);
    for item in &pl.items {
        assert_eq!(
            item.page_url.as_ref(),
            "https://www.instagram.com/stories/someuser/"
        );
    }
}

#[test]
fn retarget_story_items_leaves_highlights_alone() {
    // A highlight *is* the collection, so the collection URL stands.
    let hl_url = "https://www.instagram.com/stories/highlights/18090946048123978/";
    let mut pl = parse_playlist_json(
        &playlist_json(
            serde_json::json!([
                {"_type": "url_transparent", "id": "h1", "title": "HL 1", "webpage_url": hl_url},
            ]),
            hl_url,
        ),
        hl_url,
    )
    .expect("playlist");
    assert_eq!(pl.kind, PlaylistKind::Highlights);
    retarget_story_items(hl_url, &mut pl);
    assert_eq!(pl.items[0].page_url.as_ref(), hl_url);
}

#[test]
fn retarget_story_items_leaves_plain_playlists_alone() {
    let url = "https://www.youtube.com/playlist?list=PL1";
    let mut pl = parse_playlist_json(
        &playlist_json(
            serde_json::json!([
                {"id": "a1", "title": "A", "url": "a1", "webpage_url": "https://www.youtube.com/watch?v=a1"},
            ]),
            url,
        ),
        url,
    )
    .expect("playlist");
    retarget_story_items(url, &mut pl);
    assert_eq!(
        pl.items[0].page_url.as_ref(),
        "https://www.youtube.com/watch?v=a1"
    );
}

// ── picked playlist entry ──────────────────────────────────────────

fn story_tray_json() -> serde_json::Value {
    serde_json::json!({
        "_type": "playlist",
        "id": "stories-tray",
        "webpage_url": "https://www.instagram.com/stories/someuser/",
        "entries": [
            {"_type": "url_transparent", "id": "s1", "title": "Story 1", "webpage_url": "https://www.instagram.com/stories/someuser/"},
            {"_type": "url_transparent", "id": "s2", "title": "Story 2", "webpage_url": "https://www.instagram.com/stories/someuser/"},
        ],
    })
}

#[test]
fn pick_playlist_entry_finds_picked_story() {
    let value = story_tray_json();
    let (entry, index) = pick_playlist_entry(&value, Some("s2")).expect("picked entry");
    assert_eq!(entry.get("id").and_then(|id| id.as_str()), Some("s2"));
    // The download scopes itself with `--playlist-items` (1-based), so the
    // reported position must be the entry's real spot in the tray.
    assert_eq!(index, 1);
    assert!(pick_playlist_entry(&value, None).is_none());
    assert!(pick_playlist_entry(&value, Some("gone")).is_none());
}

#[test]
fn picked_story_entry_parses_as_single_video() {
    // The worker-selected entry must survive the single-video parse into the Video model.
    let value = story_tray_json();
    let (entry, index) = pick_playlist_entry(&value, Some("s1")).expect("picked entry");
    assert_eq!(index, 0);
    let video = parse_single_video(entry).expect("video");
    assert_eq!(video.title, "Story 1");
}

#[test]
fn playlist_resolve_error_distinguishes_expired_from_routing_bug() {
    // A row picked from a playlist whose entry is gone: the story expired.
    let expired = format!("{}", playlist_resolve_error(Some("s1")));
    assert!(expired.contains("no longer available"), "{expired}");
    // Playlist-shaped output with no persisted pick: a routing bug.
    let routing = format!("{}", playlist_resolve_error(None));
    assert!(
        routing.contains("collection, not a single video"),
        "{routing}"
    );
}

#[test]
fn parse_playlist_ignores_null_entries() {
    // Null entries (private/deleted) fall through to the single-video path instead of erroring.
    let value = serde_json::json!({
        "_type": "playlist",
        "id": "PL9",
        "title": "Gone",
        "webpage_url": "https://www.youtube.com/playlist?list=PL9",
        "entries": null,
    });
    assert!(parse_playlist_json(&value, "https://www.youtube.com/playlist?list=PL9").is_none());
}

#[test]
fn parse_playlist_prefers_webpage_url() {
    // Flat entries carry the bare id in `url`: only http(s) values serve as page URL.
    let value = playlist_json(
        serde_json::json!([
            {"id": "a1", "title": "A", "url": "a1", "webpage_url": "https://www.youtube.com/watch?v=a1"},
            {"id": "b2", "title": "B", "url": "b2"},
        ]),
        "https://www.youtube.com/playlist?list=PL1",
    );
    let pl =
        parse_playlist_json(&value, "https://www.youtube.com/playlist?list=PL1").expect("playlist");
    assert_eq!(pl.items.len(), 1);
    assert_eq!(
        pl.items[0].page_url.as_ref(),
        "https://www.youtube.com/watch?v=a1"
    );
}

#[test]
fn parse_playlist_caps_items_but_reports_total() {
    let entries: Vec<serde_json::Value> = (0..600)
        .map(|i| {
            serde_json::json!({
                "id": format!("v{i}"),
                "title": format!("T{i}"),
                "webpage_url": format!("https://www.youtube.com/watch?v=v{i}"),
            })
        })
        .collect();
    let value = playlist_json(
        serde_json::Value::Array(entries),
        "https://www.youtube.com/playlist?list=PL1",
    );
    let pl =
        parse_playlist_json(&value, "https://www.youtube.com/playlist?list=PL1").expect("playlist");
    assert_eq!(pl.items.len(), MAX_PLAYLIST_ITEMS);
    assert_eq!(pl.total, 600);
}

#[test]
fn probe_result_helpers_cover_both_variants() {
    let single = test_video_info("https://www.youtube.com/watch?v=x");
    assert_eq!(single.page_url(), "https://www.youtube.com/watch?v=x");
    assert_eq!(single.title(), "T");
    assert!(!single.fetchable());

    let items = vec![PlaylistItem {
        id: "a1".into(),
        title: "First".into(),
        page_url: "https://www.youtube.com/watch?v=a1".into(),
        playlist_index: 1,
    }]
    .into_boxed_slice();
    let list = ProbeResult::Playlist(PlaylistInfo {
        title: "My List".into(),
        page_url: "https://www.youtube.com/playlist?list=PL1".into(),
        kind: PlaylistKind::Playlist,
        total: 1,
        items,
    });
    assert_eq!(list.page_url(), "https://www.youtube.com/playlist?list=PL1");
    assert_eq!(list.title(), "My List");
    assert!(list.fetchable());

    let empty = ProbeResult::Playlist(PlaylistInfo {
        title: "My List".into(),
        page_url: "https://www.youtube.com/playlist?list=PL1".into(),
        kind: PlaylistKind::Playlist,
        total: 0,
        items: Box::default(),
    });
    assert!(!empty.fetchable());
}

// ── per-row footprint budget ─────────────────────────────────────────

// Cache-lesson guard: the probe structs are built once and live as long as
// their rows, so every wasted byte is paid per row. These budgets pin the
// Box<str>/Box<[T]>/boxed-variant layout; adding a field must update the
// budget consciously, not silently.
#[test]
fn probe_struct_footprint_budget() {
    use std::mem::size_of;
    assert_eq!(size_of::<VideoFormatOption>(), 40, "VideoFormatOption");
    assert_eq!(size_of::<VideoInfo>(), 56, "VideoInfo");
    assert_eq!(size_of::<PlaylistItem>(), 56, "PlaylistItem");
    assert_eq!(size_of::<PlaylistInfo>(), 64, "PlaylistInfo");
    assert_eq!(size_of::<ProbeResult>(), 64, "ProbeResult");
    // Rare large variants stay boxed so the common values stay small.
    assert_eq!(size_of::<VideoOutcome>(), 16, "VideoOutcome");
    // 64 since Progress carries the optional (completed, planned) resource
    // pair for finite manifest downloads.
    assert_eq!(size_of::<crate::engine_msg::EngineMsg>(), 64, "EngineMsg");
}

// ── tool versions ────────────────────────────────────────────────────

#[test]
fn version_floor_accepts_new_rejects_old() {
    assert!([2026, 8, 19] >= MIN_YTDLP_VERSION);
    assert!([2027, 1, 1] >= MIN_YTDLP_VERSION);
    assert!([2026, 1, 1] >= MIN_YTDLP_VERSION);
    assert!([2025, 12, 31] < MIN_YTDLP_VERSION);
}

fn fake_tool(dir: &std::path::Path, name: &str, first_line: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\necho '{first_line}'\n")).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Fake ffmpeg like the real one: only `-version` works. Guards the flag plumbing that once broke every attempt while fakes stayed green.
fn fake_ffmpeg_strict(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("ffmpeg");
    std::fs::write(
        &path,
        "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then echo 'ffmpeg version n9.0.1'; else echo \"Unrecognized option '$1'.\" >&2; exit 8; fi\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn ensure_tool_versions_accepts_fresh_pair() {
    let dir = std::env::temp_dir().join(format!("grab-versions-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let yt = fake_tool(&dir, "yt-dlp", "2026.08.19");
    let ff = fake_ffmpeg_strict(&dir);
    let libs = yt_dlp::client::deps::Libraries::new(yt, ff);
    let (yt_v, ff_v) = crate::runtime::tokio_rt()
        .block_on(ensure_tool_versions(&libs))
        .expect("fresh pair passes");
    assert_eq!(yt_v, "2026.08.19");
    assert!(ff_v.starts_with("ffmpeg version"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ensure_tool_versions_refuses_stale_yt_dlp() {
    let dir = std::env::temp_dir().join(format!("grab-versions-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let yt = fake_tool(&dir, "yt-dlp", "2024.10.07");
    let ff = fake_ffmpeg_strict(&dir);
    let libs = yt_dlp::client::deps::Libraries::new(yt, ff);
    let res = crate::runtime::tokio_rt().block_on(ensure_tool_versions(&libs));
    assert!(
        matches!(res, Err(VideoError::Message(_))),
        "stale binary must fail with the actionable message, got {res:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ensure_tool_versions_refuses_missing_binary() {
    let libs = yt_dlp::client::deps::Libraries::new(
        "/nonexistent-grab-test/yt-dlp".into(),
        "/nonexistent-grab-test/ffmpeg".into(),
    );
    let res = crate::runtime::tokio_rt().block_on(ensure_tool_versions(&libs));
    assert!(matches!(res, Err(VideoError::MissingLibraries(_))));
}

// ── default video filename ───────────────────────────────────────────

#[test]
fn default_video_filename_carries_no_video_id() {
    // No id in the name: the source URL in the `comment` tag keeps it recoverable.
    assert_eq!(default_video_filename("Clip", false, None), "Clip.mp4");
    assert_eq!(default_video_filename("Clip", true, None), "Clip.m4a");
    // Sanitizing is the intake's job: `a/b` survives here, so this is still not a safe path.
    assert_eq!(default_video_filename("a/b", false, None), "a/b.mp4");
    assert_eq!(default_video_filename("", true, None), ".m4a");
}

#[test]
fn default_video_filename_remux_ext() {
    // Remux target decides the video extension; audio-only ignores it.
    assert_eq!(
        default_video_filename("Clip", false, Some("mkv")),
        "Clip.mkv"
    );
    assert_eq!(
        default_video_filename("Clip", true, Some("mkv")),
        "Clip.m4a"
    );
}

#[test]
fn container_truth_name_corrects_stale_ext() {
    use std::path::Path;
    // Native webm merge under an mp4 intake name: same stem, truer ext.
    assert_eq!(
        container_truth_name(Path::new("/dl/Clip [x].mp4"), Path::new("/st/media.webm"),)
            .as_deref(),
        Some("Clip [x].webm")
    );
    // Agreement (even case-insensitively) and exotic intake names stay.
    assert_eq!(
        container_truth_name(Path::new("/dl/Clip.mp4"), Path::new("/st/media.MP4")),
        None
    );
    assert_eq!(
        container_truth_name(Path::new("/dl/talk.mkv"), Path::new("/st/media.webm")),
        None
    );
    // Unknown containers and extensionless sides never rename.
    assert_eq!(
        container_truth_name(Path::new("/dl/Clip.mp4"), Path::new("/st/media.bin")),
        None
    );
    assert_eq!(
        container_truth_name(Path::new("/dl/Clip"), Path::new("/st/media.webm")),
        None
    );
    assert_eq!(
        container_truth_name(Path::new("/dl/.mp4"), Path::new("/st/media.webm")),
        None
    );
    // Multi-dot stems keep everything but the last extension.
    assert_eq!(
        container_truth_name(Path::new("/dl/my.clip.v2.mp4"), Path::new("/st/media.mkv"),)
            .as_deref(),
        Some("my.clip.v2.mkv")
    );
    assert_eq!(
        container_truth_name(Path::new("/dl/Clip.m4a"), Path::new("/st/media.webm")).as_deref(),
        Some("Clip.webm")
    );
}

// ── video format options ─────────────────────────────────────────────

fn test_video(formats: serde_json::Value) -> yt_dlp::model::Video {
    serde_json::from_value(serde_json::json!({
        "id": "x",
        "title": "T",
        "age_limit": 0,
        "live_status": "not_live",
        "playable_in_embed": true,
        "extractor": "generic",
        "extractor_key": "Generic",
        "_version": {"version": "2026.08.19", "repository": "yt-dlp"},
        "formats": formats,
    }))
    .expect("test video must parse")
}

fn test_format_full(
    id: &str,
    vcodec: &str,
    acodec: &str,
    height: Option<u32>,
    filesize: Option<i64>,
    protocol: &str,
    drm: bool,
) -> serde_json::Value {
    let mut v = serde_json::json!({
        "format": id,
        "format_id": id,
        "protocol": protocol,
        "ext": "mp4",
        "url": format!("https://cdn.example/{id}"),
        "vcodec": vcodec,
        "acodec": acodec,
        "http_headers": {},
    });
    if drm {
        v["has_drm"] = serde_json::json!(true);
    }
    match (height, filesize) {
        (Some(h), Some(n)) => {
            v["height"] = h.into();
            v["filesize"] = n.into();
        }
        (Some(h), None) => {
            v["height"] = h.into();
        }
        _ => {}
    }
    v
}

#[test]
fn video_format_options_lists_best_per_height() {
    let video = test_video(serde_json::json!([
        test_format_full(
            "v360-vp9",
            "vp9",
            "none",
            Some(360),
            Some(10_000_000),
            "https",
            false
        ),
        test_format_full(
            "v1080-vp9",
            "vp9",
            "none",
            Some(1080),
            Some(200_000_000),
            "https",
            false
        ),
        test_format_full(
            "v1080-avc",
            "avc1.640028",
            "none",
            Some(1080),
            Some(180_000_000),
            "https",
            false
        ),
        test_format_full(
            "v720",
            "avc1.64001f",
            "none",
            Some(720),
            Some(90_000_000),
            "https",
            false
        ),
        test_format_full(
            "v720-av01",
            "av01.0.08M.08",
            "none",
            Some(720),
            Some(60_000_000),
            "https",
            false
        ),
        test_format_full(
            "a-only",
            "none",
            "opus",
            None,
            Some(8_000_000),
            "https",
            false
        ),
        test_format_full(
            "hls",
            "avc1.640028",
            "none",
            Some(1080),
            Some(180_000_000),
            "m3u8_native",
            false
        ),
        test_format_full(
            "drm",
            "avc1.640028",
            "none",
            Some(480),
            Some(40_000_000),
            "https",
            true
        ),
        test_format_full(
            "muxed",
            "avc1.640028",
            "mp4a.40.2",
            Some(720),
            Some(95_000_000),
            "https",
            false
        ),
    ]));
    let opts = video_format_options(&video, true);
    // Newest codec wins each height; audio-only, HLS, DRM and muxed never list; tallest first.
    assert_eq!(
        opts.iter().map(|o| &*o.id).collect::<Vec<_>>(),
        ["v1080-vp9", "v720-av01", "v360-vp9"]
    );
    assert_eq!(&*opts[0].label, "1080p · vp9 · 200.0\u{a0}MB");
    assert_eq!(opts[0].height, 1080);
    assert_eq!(&*opts[1].label, "720p · av01 · 60.0\u{a0}MB");
}

#[test]
fn unavailable_detail_counts_rejections() {
    let mut no_link = test_format_full("n", "avc1", "none", Some(720), None, "https", false);
    no_link.as_object_mut().unwrap().remove("url");
    let formats: Vec<yt_dlp::model::format::Format> = serde_json::from_value(serde_json::json!([
        test_format_full("v", "avc1", "none", Some(720), None, "https", false),
        test_format_full("h", "avc1", "none", Some(720), None, "m3u8_native", false),
        test_format_full("d", "avc1", "none", Some(720), None, "https", true),
        no_link,
    ]))
    .unwrap();
    let message = match VideoError::unavailable_detail(&formats) {
        VideoError::Message(m) => m,
        other => panic!("expected message, got {other:?}"),
    };
    assert!(message.contains("4 listed"), "{message}");
    assert!(message.contains("manifest: 1"), "{message}");
    assert!(message.contains("DRM: 1"), "{message}");
    assert!(message.contains("no link: 1"), "{message}");
    assert!(message.contains("video-only: 1"), "{message}");
    let empty = match VideoError::unavailable_detail(&[]) {
        VideoError::Message(m) => m,
        other => panic!("expected message, got {other:?}"),
    };
    assert!(empty.contains("listed none"), "{empty}");
}

#[test]
fn hls_selection_prefers_capped_height() {
    let formats: Vec<yt_dlp::model::format::Format> = serde_json::from_value(serde_json::json!([
        test_format_full(
            "h480",
            "avc1",
            "mp4a.40.2",
            Some(480),
            None,
            "m3u8_native",
            false
        ),
        test_format_full(
            "h1080",
            "avc1",
            "mp4a.40.2",
            Some(1080),
            None,
            "m3u8_native",
            false
        ),
        test_format_full("https", "avc1", "none", Some(720), None, "https", false),
    ]))
    .unwrap();
    // Closest at or above the cap; tallest when capped above all. Selections carry the id so runners pin the variant.
    let sel = select_hls_format(&formats, Some(720)).expect("hls");
    assert_eq!(sel.format_id, "h1080");
    assert_eq!(
        select_hls_format(&formats, Some(2160))
            .expect("hls")
            .format_id,
        "h1080"
    );
    // Best takes the tallest; https entries never select as HLS.
    assert_eq!(
        select_hls_format(&formats, None).expect("hls").format_id,
        "h1080"
    );
    assert!(select_hls_format(&[], Some(720)).is_none());
    assert_eq!(
        find_hls_format(&formats, "h480").expect("pin").format_id,
        "h480"
    );
    assert!(find_hls_format(&formats, "https").is_none());
    assert!(find_hls_format(&formats, "gone").is_none());
}

#[test]
fn explicit_nulls_parse_to_defaults() {
    // TikTok shape: explicit nulls where the model wants maps/arrays.
    let mut nulls = serde_json::json!({
        "id": "tk",
        "title": "T",
        "thumbnails": serde_json::Value::Null,
        "subtitles": serde_json::Value::Null,
        "formats": serde_json::Value::Null,
    });
    sanitize_video_json(&mut nulls);
    let nulls_video: Video = serde_json::from_value(nulls).expect("nulls parse");
    assert!(nulls_video.formats.is_empty());
    assert!(nulls_video.thumbnails.is_empty());
}

#[test]
fn hls_format_spec_names_height_and_pin() {
    // bv* leads so direct muxed files win; trailing /b catches audio-only pages.
    // Pins are ignored: HLS IDs go stale between probe and download.
    assert_eq!(hls_format_spec("best", None), "bv*+ba/b");
    assert_eq!(hls_format_spec("1080p", None), "bv*[height<=1080]+ba/b");
    assert_eq!(hls_format_spec("mystery", None), "bv*[height<=1080]+ba/b");
    assert_eq!(
        hls_format_spec("1080p", Some("hls-99")),
        "bv*[height<=1080]+ba/b"
    );
    assert_eq!(
        hls_format_spec("1080p", Some("   ")),
        "bv*[height<=1080]+ba/b"
    );
}

#[test]
fn live_hls_format_spec_accepts_native_and_generic_https_manifests() {
    // Native HLS is preferred. Generic HTTPS fallback matches only .m3u or
    // .m3u8 manifest paths, before any query string or fragment.
    assert_eq!(
        live_hls_format_spec("720p", None),
        "(bv*[height<=720][protocol=m3u8_native]+ba[protocol=m3u8_native]/b[protocol=m3u8_native])/(bv*[height<=720][url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']+ba[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']/b[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)'])"
    );
    assert_eq!(
        live_hls_format_spec("best", None),
        "(bv*[protocol=m3u8_native]+ba[protocol=m3u8_native]/b[protocol=m3u8_native])/(bv*[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']+ba[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)']/b[url~='(?i)^https://[^?#]+\\.m3u8?(?:[?#]|$)'])"
    );
}

#[test]
fn ytdlp_template_parses_absolute_counts() {
    let p = parse_ytdlp_template("[Grab];downloading;47448064;52428800;52428800;1293945;4")
        .expect("progress");
    assert_eq!(p.downloaded, Some(47448064));
    assert_eq!(p.total, Some(52428800));
    assert!((p.speed.expect("speed") - 1293945.0).abs() < 1e-6);
    assert_eq!(p.eta, Some(4));
    // Estimate folds in when the total is unknown; NA means unknown.
    let p = parse_ytdlp_template("[Grab];downloading;100;NA;200;NA;Unknown").expect("progress");
    assert_eq!(p.downloaded, Some(100));
    assert_eq!(p.total, Some(200));
    assert_eq!(p.speed, None);
    assert_eq!(p.eta, None);
    // Finished lines still carry final counts; error lines carry none.
    let p = parse_ytdlp_template("[Grab];finished;52428800;52428800;52428800;NA;0").expect("done");
    assert_eq!(p.downloaded, Some(52428800));
    assert_eq!(parse_ytdlp_template("[Grab];error;NA;NA;NA;NA;NA"), None);
    // Foreign lines never parse, including bare paths, so the after_move sniffer keeps working.
    assert_eq!(parse_ytdlp_template("[download] 45.2% of 50MiB"), None);
    assert_eq!(parse_ytdlp_template("[Merger] Merging"), None);
    assert_eq!(parse_ytdlp_template("[info] x"), None);
    assert_eq!(parse_ytdlp_template("garbage"), None);
    assert_eq!(parse_ytdlp_template("/tmp/grab/abc.mp4"), None);
    assert!(is_ytdlp_merge_line("[Merger] Merging formats"));
    assert!(is_ytdlp_merge_line("[ExtractAudio] Destination"));
    assert!(!is_ytdlp_merge_line("[download] 10% of 1MiB"));
    assert_eq!(
        parse_ytdlp_after_move("/tmp/grab/abc.mp4"),
        Some("/tmp/grab/abc.mp4")
    );
    assert_eq!(parse_ytdlp_after_move("[download] 10%"), None);
    assert_eq!(parse_ytdlp_after_move(""), None);
    let p = parse_ytdlp_template("[Grab];downloading;805306368;1610612736;1610612736;1048576;768")
        .expect("progress");
    assert_eq!(p.downloaded, Some(805306368));
    assert_eq!(p.total, Some(1610612736));
    assert_eq!(p.eta, Some(768));
}

#[test]
fn grid_needs_rebuild_on_any_growth() {
    // Any refined-up total rebuilds: a stale smaller grid would read full
    // while the bar still shows partial. Zero/unknown never rebuilds, and
    // flat or downward wobble keeps the grid (the bar's total is a sticky
    // max, so marks and bar stay consistent there).
    assert!(grid_needs_rebuild(None, 640_000_000));
    assert!(grid_needs_rebuild(Some(640_000_000), 1_100_000_000));
    assert!(grid_needs_rebuild(Some(640_000_000), 640_000_001));
    assert!(!grid_needs_rebuild(Some(640_000_000), 640_000_000));
    assert!(!grid_needs_rebuild(Some(1_100_000_000), 640_000_000));
    assert!(!grid_needs_rebuild(Some(640_000_000), 0));
    assert!(!grid_needs_rebuild(None, 0));
}

#[test]
fn estimate_collapsed_detects_spike_correction() {
    // Real HLS capture: the estimate spiked to 1013792256 then revised to
    // 533418666 (a 47% drop) — the sticky max was phantom.
    assert!(estimate_collapsed(Some(1_013_792_256), 533_418_666));
    assert!(estimate_collapsed(Some(1_000), 700));
    // Wobble within the 25% band keeps the sticky max; growth, flat, zero
    // and unknown never collapse.
    assert!(!estimate_collapsed(Some(1_000), 800));
    assert!(!estimate_collapsed(Some(1_000), 1_000));
    assert!(!estimate_collapsed(Some(1_000), 1_200));
    assert!(!estimate_collapsed(Some(1_000), 0));
    assert!(!estimate_collapsed(None, 500));
    assert!(!estimate_collapsed(Some(0), 500));
}

#[test]
fn hls_progress_banks_each_leg_exactly_once() {
    // Twitter HLS: 11MB video leg + 400KB audio leg. The bar must not freeze
    // at 100% when leg 2 starts (M1): 11/11.4 = 96.5%, then climbs.
    // Repeated boundary lines must NOT re-bank: completed stays 11M and
    // totals stay 11.4M no matter how many leg-2 lines arrive.
    let mut p = HlsProgress::default();
    // Leg 1 climbs to 100%.
    let d = p.update(Some(0), Some(11_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (0, Some(11_000_000)));
    let d = p.update(Some(11_000_000), Some(11_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_000_000, Some(11_000_000)));
    // Leg 1 finished: banks 11MB internally, emits nothing.
    assert!(p.update(Some(11_000_000), Some(11_000_000), true).is_none());
    // Leg 2 starts: 11/11.4 = 96.5%.
    let d = p.update(Some(0), Some(400_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_000_000, Some(11_400_000)));
    // Leg 2 progresses.
    let d = p.update(Some(100_000), Some(400_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_100_000, Some(11_400_000)));
    let d = p.update(Some(200_000), Some(400_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_200_000, Some(11_400_000)));
    // Leg 2 finished: banks internally, emits nothing. The last emitted
    // line was already 11.4/11.4 = 100%.
    assert!(p.update(Some(400_000), Some(400_000), true).is_none());
}

#[test]
fn hls_progress_wobble_never_banks() {
    // Same-leg estimate wobble (up and down, continuous bytes) must not bank:
    // completed stays 0 while the denominator tracks the refined total.
    let mut p = HlsProgress::default();
    let d = p.update(Some(1_000_000), Some(2_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (1_000_000, Some(2_000_000)));
    let d = p.update(Some(2_000_000), Some(2_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (2_000_000, Some(2_000_000)));
    // Refined up 50x with continuous bytes: same file, bigger denominator.
    let d = p.update(Some(2_000_000), Some(100_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (2_000_000, Some(100_000_000)));
    let d = p
        .update(Some(44_000_000), Some(100_000_000), false)
        .unwrap();
    assert_eq!((d.downloaded, d.total), (44_000_000, Some(100_000_000)));
    // Sharp collapse BELOW downloaded bytes: refuse (would flood to 100%).
    let d = p.update(Some(46_000_000), Some(40_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (46_000_000, Some(100_000_000)));
}

#[test]
fn hls_progress_collapse_adopts_containing_total() {
    // Spike 1.01G -> 533M with 18.5M downloaded: adopt (contains us).
    let mut p = HlsProgress::default();
    p.update(Some(1_000_000), Some(640_000_000), false).unwrap();
    p.update(Some(18_000_000), Some(1_013_792_256), false)
        .unwrap();
    let d = p
        .update(Some(18_500_000), Some(533_418_666), false)
        .unwrap();
    assert_eq!((d.downloaded, d.total), (18_500_000, Some(533_418_666)));
    let d = p
        .update(Some(400_000_000), Some(533_418_666), false)
        .unwrap();
    assert_eq!((d.downloaded, d.total), (400_000_000, Some(533_418_666)));
    let frac = d.downloaded as f64 / d.total.unwrap() as f64;
    assert!((0.7..0.8).contains(&frac), "expected ~0.75, got {frac}");
}

#[test]
fn hls_progress_banks_actual_bytes_not_estimate() {
    // Estimate overshoots reality: bank what downloaded, capped at the leg total.
    let mut p = HlsProgress::default();
    p.update(Some(9_000_000), Some(11_000_000), false).unwrap();
    // Leg finished: bank min(9M, 11M) = 9M, not the 11M estimate.
    assert!(p.update(Some(9_000_000), Some(11_000_000), true).is_none());
    // Next leg starts with banked 9M.
    let d = p.update(Some(0), Some(400_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (9_000_000, Some(9_400_000)));
}

#[test]
fn hls_progress_unknown_total_stays_indeterminate() {
    // M3: legs without totals never produce a denominator (indeterminate in
    // both; bytes are now reported where the old code sent zeros).
    let mut p = HlsProgress::default();
    let d = p.update(Some(1_000_000), None, false).unwrap();
    assert_eq!((d.downloaded, d.total), (1_000_000, None));
    let d = p.update(None, None, false).unwrap();
    assert_eq!((d.downloaded, d.total), (1_000_000, None));
}

#[test]
fn hls_progress_similar_sized_legs_use_finished() {
    // 11MB video + 9MB audio: similar-sized legs; only the `finished`
    // event marks the boundary.
    let mut p = HlsProgress::default();
    // Leg 1: 11MB video.
    let d = p.update(Some(11_000_000), Some(11_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_000_000, Some(11_000_000)));
    // Leg 1 finished: banks internally, emits nothing.
    assert!(p.update(Some(11_000_000), Some(11_000_000), true).is_none());
    // Leg 2: 9MB audio. Must start at 11/20 = 55%, not 100%.
    let d = p.update(Some(0), Some(9_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_000_000, Some(20_000_000)));
    let frac = d.downloaded as f64 / d.total.unwrap() as f64;
    assert!(
        (frac - 0.55).abs() < 0.01,
        "leg 2 should start at 55%, got {frac}"
    );
    // Leg 2 progresses.
    let d = p.update(Some(4_500_000), Some(9_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (15_500_000, Some(20_000_000)));
    // Leg 2 finished: banks internally, emits nothing.
    assert!(p.update(Some(9_000_000), Some(9_000_000), true).is_none());
}

#[test]
fn hls_progress_double_finished_is_idempotent() {
    // Two `finished` lines in a row (yt-dlp re-emitting, or a retried read)
    // must not double-bank the same leg.
    let mut p = HlsProgress::default();
    let d = p.update(Some(11_000_000), Some(11_000_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_000_000, Some(11_000_000)));
    // First finished: banks 11MB, emits nothing.
    assert!(p.update(Some(11_000_000), Some(11_000_000), true).is_none());
    // Second finished: no active leg (leg_seen=false), no-op.
    assert!(p.update(Some(11_000_000), Some(11_000_000), true).is_none());
    // Next leg still starts clean at banked 11M.
    let d = p.update(Some(0), Some(400_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_000_000, Some(11_400_000)));
}

#[test]
fn hls_progress_finished_folds_final_bytes() {
    // The `finished` line may carry final bytes never seen on a downloading
    // line: fold them into the bank rather than under-counting by one
    // update interval.
    let mut p = HlsProgress::default();
    p.update(Some(0), Some(11_000_000), false).unwrap();
    p.update(Some(10_000_000), Some(11_000_000), false).unwrap();
    // Finished line reports the true final 11M.
    assert!(p.update(Some(11_000_000), Some(11_000_000), true).is_none());
    let d = p.update(Some(0), Some(400_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (11_000_000, Some(11_400_000)));
}

#[test]
fn hls_progress_finished_without_total_stays_indeterminate() {
    // A leg that never reported a total: `finished` banks its bytes but the
    // next leg starts fresh. (Finished lines emit nothing; indeterminate is
    // observed on the downloading lines.)
    let mut p = HlsProgress::default();
    let d = p.update(Some(1_000_000), None, false).unwrap();
    assert_eq!((d.downloaded, d.total), (1_000_000, None));
    assert!(p.update(Some(1_000_000), None, true).is_none());
    // Next leg with a total starts fresh and sized.
    let d = p.update(Some(0), Some(400_000), false).unwrap();
    assert_eq!((d.downloaded, d.total), (1_000_000, Some(1_400_000)));
}

#[test]
fn picker_lists_hls_gap_heights() {
    let video = test_video(serde_json::json!([
        test_format_full("v720", "avc1", "none", Some(720), None, "https", false),
        test_format_full(
            "h1080",
            "avc1",
            "mp4a.40.2",
            Some(1080),
            None,
            "m3u8_native",
            false
        ),
    ]));
    let opts = video_format_options(&video, true);
    assert_eq!(
        opts.iter().map(|o| &*o.id).collect::<Vec<_>>(),
        ["h1080", "v720"]
    );
    assert_eq!(&*opts[0].label, "1080p · HLS");
}

#[test]
fn video_info_carries_live_flag() {
    let mut video = test_video(serde_json::json!([]));
    assert!(!VideoInfo::from(&video, "https://x.com/u/status/1", true).is_live);
    video.is_live = Some(true);
    assert!(VideoInfo::from(&video, "https://x.com/u/status/1", true).is_live);
}

#[cfg(unix)]
#[test]
fn codec_rank_orders_newest_first() {
    assert!(codec_rank("av01.0.08M.08", true) < codec_rank("vp9", true));
    assert!(codec_rank("VP9", true) < codec_rank("hev1.1.6.L93", true));
    assert!(codec_rank("hvc1", true) < codec_rank("avc1.640028", true));
    assert!(codec_rank("avc1.640028", true) < codec_rank("theora", true));
    assert_eq!(codec_rank("av1", true), codec_rank("av01.0.05M.08", true));
}

#[test]
fn codec_rank_compatible_prefers_h264() {
    use yt_dlp::model::selector::VideoCodecPreference;
    assert!(codec_rank("avc1.640028", false) < codec_rank("vp9", false));
    assert!(codec_rank("VP9", false) < codec_rank("hev1.1.6.L93", false));
    assert!(codec_rank("hvc1", false) < codec_rank("av01.0.08M.08", false));
    assert!(codec_rank("av01.0.08M.08", false) < codec_rank("theora", false));
    assert_eq!(
        codec_priority_index("compatible"),
        1,
        "unknown values fall back to newest, not compatible"
    );
    assert_eq!(codec_priority_index("mystery"), 0);
    assert_eq!(codec_priority_value(9), CODEC_PRIORITY_NEWEST);
    assert!(matches!(
        codec_preference(false),
        VideoCodecPreference::AVC1
    ));
    assert!(matches!(codec_preference(true), VideoCodecPreference::AV1));
}

#[test]
fn video_format_options_empty_without_fetchable_video() {
    let video = test_video(serde_json::json!([test_format_full(
        "a-only",
        "none",
        "opus",
        None,
        Some(8_000_000),
        "https",
        false
    ),]));
    assert!(video_format_options(&video, true).is_empty());
}

#[test]
fn find_usable_format_matches() {
    let formats: Vec<yt_dlp::model::format::Format> = serde_json::from_value(serde_json::json!([
        test_format_full(
            "137",
            "avc1.640028",
            "none",
            Some(1080),
            Some(100),
            "https",
            false
        ),
        test_format_full(
            "hls",
            "avc1.640028",
            "none",
            Some(1080),
            Some(100),
            "m3u8_native",
            false
        ),
    ]))
    .unwrap();
    assert_eq!(
        find_usable_format(&formats, "137").map(|s| s.format_id),
        Some("137".to_string())
    );
    assert!(find_usable_format(&formats, "nope").is_none());
    assert!(find_usable_format(&formats, "hls").is_none());
}

#[test]
fn video_source_page_carries_format_pin() {
    let src = VideoSource::Page {
        page_url: "https://vimeo.com/99".into(),
        media_url: None,
        expires_at: None,
        quality: "1080p".into(),
        audio_only: false,
        is_live: false,
        video_format_id: Some("137".into()),
        playlist_item_id: None,
        backend: None,
    };
    let json = serde_json::to_string(&src).unwrap();
    assert!(json.contains("\"video_format_id\":\"137\""));
    let back: VideoSource = serde_json::from_str(&json).unwrap();
    assert_eq!(back, src);
}

// ── distro package managers ──────────────────────────────────────────

#[test]
fn distro_packages_known_ids() {
    let fedora = "ID=fedora\nNAME=Fedora\n";
    assert_eq!(
        distro_packages(fedora).map(|d| (d.distro, d.install_all)),
        Some((
            "Fedora".to_string(),
            "sudo dnf install yt-dlp ffmpeg deno".to_string(),
        ))
    );
    let ubuntu = "ID=ubuntu\nID_LIKE=debian\nNAME=Ubuntu\n";
    assert_eq!(
        distro_packages(ubuntu).map(|d| d.install_all),
        Some("sudo apt install yt-dlp ffmpeg deno".to_string())
    );
    let arch = "ID=arch\nNAME=Arch\n";
    assert_eq!(
        distro_packages(arch).map(|d| d.install_all),
        Some("sudo pacman -S yt-dlp ffmpeg deno".to_string())
    );
}

#[test]
fn distro_packages_include_deno_for_supported_distros() {
    // Supported distro commands include Deno alongside yt-dlp and ffmpeg.
    let neon = "ID=neon\nID_LIKE=\"ubuntu debian\"\nNAME=KDE neon\n";
    assert_eq!(
        distro_packages(neon).map(|d| d.install_all),
        Some("sudo apt install yt-dlp ffmpeg deno".to_string())
    );
    // Supported package managers include Deno in their install command.
    let void = "ID=void\nNAME=Void\n";
    assert_eq!(
        distro_packages(void).map(|d| d.install_all),
        Some("sudo xbps-install -S yt-dlp ffmpeg deno".to_string())
    );
    let tumbleweed = "ID=opensuse-tumbleweed\nNAME=openSUSE Tumbleweed\n";
    assert_eq!(
        distro_packages(tumbleweed).map(|d| d.install_all),
        Some("sudo zypper install yt-dlp ffmpeg deno".to_string())
    );
}

#[test]
fn distro_packages_id_like_fallback() {
    // Unknown derivative riding a known family (e.g. a Ubuntu respin
    // with its own ID) still resolves through ID_LIKE.
    let neon = "ID=neon\nID_LIKE=\"ubuntu debian\"\nNAME=KDE neon\n";
    let found = distro_packages(neon).expect("ID_LIKE fallback");
    assert_eq!(found.distro, "KDE neon");
    assert_eq!(found.install_all, "sudo apt install yt-dlp ffmpeg deno");
}

#[test]
fn distro_packages_unknown_is_none() {
    assert_eq!(distro_packages(""), None);
    assert_eq!(distro_packages("NAME=No ID here\n"), None);
    assert_eq!(distro_packages("ID=mysteryos\nNAME=Mystery\n"), None);
}

// ── browser cookies ──────────────────────────────────────────────────

#[test]
fn cookies_browser_index_round_trip() {
    assert_eq!(cookies_browser_index("none"), 0);
    assert_eq!(cookies_browser_index("firefox"), 5);
    assert_eq!(cookies_browser_value(5), "firefox");
    assert_eq!(cookies_browser_value(99), "none");
    // Unknown values fall back to off, never to a browser.
    assert_eq!(cookies_browser_index("chromium-beta"), 0);
    assert_eq!(cookies_browser_index(""), 0);
    assert_eq!(cookies_browser_labels().len(), COOKIES_BROWSERS.len());
}

#[test]
fn yt_dlp_update_compares_releases() {
    // Real yt-dlp date-versioned tags. Parseable sides never nag backwards;
    // unparseable tags never nag at all (pinned by tool_update_available too).
    assert!(tool_update_available("2026.08.19", "2026.09.01"));
    assert!(!tool_update_available("2026.09.01", "2026.09.01"));
    assert!(!tool_update_available("2026.09.02", "2026.09.01"));
    assert!(!tool_update_available("2026.09.01", "nightly"));
    assert!(!tool_update_available("nightly", "2026.09.01"));
    assert!(!tool_update_available("", ""));
}

#[test]
fn sparse_x_com_json_parses_to_video() {
    // x.com omits top-level scalars and ships sparse nested objects; every
    // one used to abort the preview with a missing-field JSON error.
    let mut v = serde_json::json!({
        "id": "abc",
        "title": "T",
        "webpage_url": "https://x.com/u/status/abc",
        "duration": 7.66599888973779,
        "view_count": 1200.0,
        "thumbnails": [{"url": "http://e/1.jpg"}],
        "chapters": [{"title": "c"}],
        "tags": ["t"],
        "subtitles": {"en": [{"url": "http://e/s"}]},
        "heatmap": [{"start_time": 0.0}],
        "formats": [
            {
                "url": "https://e/v.mp4",
                "http_headers": {},
                "fragments": [{"url": "http://e/f"}],
                "filesize": 180000000.0,
            },
            {"format_id": "hls-1", "protocol": "m3u8_native", "url": "https://e/m.m3u8"},
        ],
    });
    sanitize_video_json(&mut v);
    let video: Video = serde_json::from_value(v).expect("sparse page parses");
    assert_eq!(video.live_status.as_deref(), Some(""));
    assert_eq!(video.age_limit, 0);
    assert_eq!(video.duration, Some(7));
    assert_eq!(video.playable_in_embed, Some(false));
    assert!(video.thumbnails.is_empty());
    assert!(video.chapters.is_empty());
    assert_eq!(video.formats.len(), 2);
    assert_eq!(video.formats[0].format_id, "");
    assert_eq!(video.formats[1].format_id, "hls-1");
    // Missing top-level scalars get defaults too.
    let mut bare = serde_json::json!({"formats": []});
    sanitize_video_json(&mut bare);
    let bare: Video = serde_json::from_value(bare).expect("bare page parses");
    assert_eq!(bare.id, "");
    assert_eq!(bare.extractor_info.extractor, "");
}

#[test]
fn sanitize_video_json_table() {
    // Each case: input JSON, then assertions on the sanitized output.
    // A no-op sanitizer fails these.

    // Null view_count: left as null (serde defaults handle it at parse time).
    let mut v = serde_json::json!({"id": "x", "view_count": null, "formats": []});
    sanitize_video_json(&mut v);
    assert!(v["view_count"].is_null());

    // Missing key: filled with default via entry().or_insert().
    // Note: view_count is not in the default-filled list; only id/title/etc. are.
    let mut v = serde_json::json!({"id": "x", "formats": []});
    sanitize_video_json(&mut v);
    assert_eq!(v["live_status"], serde_json::json!(""));

    // Numeric field as string: left alone (only JSON numbers are coerced).
    let mut v = serde_json::json!({"id": "x", "duration": "3600", "formats": []});
    sanitize_video_json(&mut v);
    assert_eq!(v["duration"], serde_json::json!("3600"));

    // Formats absent → empty array.
    let mut v = serde_json::json!({"id": "x"});
    sanitize_video_json(&mut v);
    assert_eq!(v["formats"], serde_json::json!([]));

    // Thumbnails null → empty array (TikTok shape).
    let mut v = serde_json::json!({"id": "x", "thumbnails": null, "formats": []});
    sanitize_video_json(&mut v);
    assert_eq!(v["thumbnails"], serde_json::json!([]));

    // Float-valued ints coerced.
    let mut v = serde_json::json!({"id": "x", "view_count": 1000000.0, "formats": []});
    sanitize_video_json(&mut v);
    assert_eq!(v["view_count"], serde_json::json!(1000000));

    // Live stream: duration null stays null (live has no duration).
    let mut v = serde_json::json!({"id": "x", "is_live": true, "duration": null, "formats": []});
    sanitize_video_json(&mut v);
    assert!(v["duration"].is_null());

    // Playlist payload: _type preserved.
    let mut v = serde_json::json!({"id": "x", "_type": "playlist", "entries": [], "formats": []});
    sanitize_video_json(&mut v);
    assert_eq!(v["_type"], serde_json::json!("playlist"));

    // Unicode title preserved.
    let mut v = serde_json::json!({"id": "x", "title": "日本語タイトル 🎬", "formats": []});
    sanitize_video_json(&mut v);
    assert_eq!(v["title"], serde_json::json!("日本語タイトル 🎬"));
}

#[test]
fn cookies_browser_spec_falls_back_to_bare_name() {
    // Hermetic: an empty config dir, so no real dev-machine profile leaks into
    // the assertion and the spec stays the bare name yt-dlp resolves itself.
    let dir = std::env::temp_dir().join(format!("grab-nocookies-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".config")).unwrap();
    let _env = ScopedHostConfig::apply(&dir.join(".config"));
    assert_eq!(cookies_browser_spec("chrome"), Some("chrome".to_string()));
    assert_eq!(cookies_browser_spec("firefox"), Some("firefox".to_string()));
    assert_eq!(cookies_browser_spec("brave"), Some("brave".to_string()));
    assert_eq!(cookies_browser_spec("none"), None);
    assert_eq!(cookies_browser_spec(""), None);
    assert_eq!(cookies_browser_spec("mystery"), None);
    drop(_env);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Scoped HOST_XDG_CONFIG_HOME override (its derived home dir is pinned
/// too), restored on drop. Serial suite only: env is process-global, same
/// precedent as ScopedEnv.
struct ScopedHostConfig {
    saved: Option<std::ffi::OsString>,
}

impl ScopedHostConfig {
    fn apply(config_home: &std::path::Path) -> Self {
        let saved = std::env::var_os("HOST_XDG_CONFIG_HOME");
        // SAFETY: serial suite; restored on drop below.
        unsafe {
            std::env::set_var("HOST_XDG_CONFIG_HOME", config_home);
        }
        Self { saved }
    }
}

impl Drop for ScopedHostConfig {
    fn drop(&mut self) {
        // SAFETY: same serial-suite context as apply().
        unsafe {
            match &self.saved {
                Some(v) => std::env::set_var("HOST_XDG_CONFIG_HOME", v),
                None => std::env::remove_var("HOST_XDG_CONFIG_HOME"),
            }
        }
    }
}

#[test]
fn browser_profile_prefers_default_over_numbered() {
    let dir = std::env::temp_dir().join(format!("grab-chromium-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for profile in ["Default", "Profile 1"] {
        let p = dir.join("BraveSoftware/Brave-Browser").join(profile);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("Cookies"), b"sqlite").unwrap();
    }
    let found = browser_profile_dir_in(&dir, &dir, "brave").expect("brave resolves");
    assert_eq!(found, dir.join("BraveSoftware/Brave-Browser/Default"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn chromium_subdirs_cover_browser_channels() {
    // One entry per family: stable, beta, nightly/canary, dev and known
    // rebranded variants resolve under it, most common first.
    assert_eq!(
        chromium_subdirs("brave"),
        &[
            "BraveSoftware/Brave-Browser",
            "BraveSoftware/Brave-Browser-Beta",
            "BraveSoftware/Brave-Browser-Nightly",
            "BraveSoftware/Brave-Origin-Beta",
            "BraveSoftware/Brave-Origin-Nightly",
            "BraveSoftware/Brave-Browser-Origin-Nightly",
        ]
    );
    assert!(chromium_subdirs("edge").contains(&"microsoft-edge-canary"));
    assert!(chromium_subdirs("opera").contains(&"opera-developer"));
    assert!(chromium_subdirs("vivaldi").contains(&"vivaldi-snapshot"));
    assert!(chromium_subdirs("mystery").is_empty());
}

#[test]
fn browser_override_dirs_match_lookup_roots() {
    // Every dir the override grants must be a root the cookie lookup probes:
    // chromium families mirror chromium_subdirs under ~/.config, firefox and
    // zen mirror browser_profile_dir_in's candidates.
    assert_eq!(
        browser_override_dirs("brave"),
        [
            "~/.config/BraveSoftware/Brave-Browser",
            "~/.config/BraveSoftware/Brave-Browser-Beta",
            "~/.config/BraveSoftware/Brave-Browser-Nightly",
            "~/.config/BraveSoftware/Brave-Origin-Beta",
            "~/.config/BraveSoftware/Brave-Origin-Nightly",
            "~/.config/BraveSoftware/Brave-Browser-Origin-Nightly",
        ]
    );
    assert_eq!(browser_override_dirs("whale"), ["~/.config/naver-whale"]);
    assert_eq!(
        browser_override_dirs("firefox"),
        [
            "~/.mozilla/firefox",
            "~/.config/mozilla/firefox",
            "~/snap/firefox/common/.mozilla/firefox",
        ]
    );
    assert_eq!(browser_override_dirs("zen"), ["~/.zen", "~/.config/zen"]);
    assert!(browser_override_dirs("none").is_empty());
    assert!(browser_override_dirs("mystery").is_empty());
}

#[test]
fn browser_override_command_covers_all_channels() {
    assert_eq!(
        browser_override_command_for("chrome", "io.github.linuxuser67.Grab").as_deref(),
        Some(
            "flatpak override --user --filesystem=~/.config/google-chrome:ro \
             --filesystem=~/.config/google-chrome-beta:ro \
             --filesystem=~/.config/google-chrome-unstable:ro \
             --talk-name=org.freedesktop.secrets io.github.linuxuser67.Grab"
        )
    );
    assert_eq!(
        browser_override_command_for("zen", "io.github.linuxuser67.Grab").as_deref(),
        Some(
            // Firefox-engine browsers store cookies in plaintext SQLite:
            // no Secret Service grant needed (least privilege).
            "flatpak override --user --filesystem=~/.zen:ro \
             --filesystem=~/.config/zen:ro io.github.linuxuser67.Grab"
        )
    );
    assert_eq!(
        browser_override_command_for("firefox", "io.github.linuxuser67.Grab").as_deref(),
        Some(
            "flatpak override --user --filesystem=~/.mozilla/firefox:ro \
             --filesystem=~/.config/mozilla/firefox:ro \
             --filesystem=~/snap/firefox/common/.mozilla/firefox:ro \
             io.github.linuxuser67.Grab"
        )
    );
    // Other Chromium-family browsers keep the grant.
    let brave = browser_override_command_for("brave", "io.github.linuxuser67.Grab").unwrap();
    assert!(
        brave.contains("--talk-name=org.freedesktop.secrets"),
        "{brave}"
    );
    assert_eq!(
        browser_override_command_for("none", "io.github.linuxuser67.Grab"),
        None
    );
    assert_eq!(
        browser_override_command_for("mystery", "io.github.linuxuser67.Grab"),
        None
    );
}

#[test]
fn browser_needs_secret_service_only_for_chromium_family() {
    assert!(browser_needs_secret_service("chrome"));
    assert!(browser_needs_secret_service("brave"));
    assert!(browser_needs_secret_service("whale"));
    assert!(!browser_needs_secret_service("firefox"));
    assert!(!browser_needs_secret_service("zen"));
    assert!(!browser_needs_secret_service("none"));
    assert!(!browser_needs_secret_service("mystery"));
}

#[test]
fn browser_profile_falls_through_to_beta_channel() {
    // No stable install: a beta-only tree still resolves under the
    // same entry.
    let dir = std::env::temp_dir().join(format!("grab-bravebeta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let p = dir.join("BraveSoftware/Brave-Browser-Beta/Default");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("Cookies"), b"sqlite").unwrap();
    let found = browser_profile_dir_in(&dir, &dir, "brave").expect("brave beta resolves");
    assert_eq!(found, dir.join("BraveSoftware/Brave-Browser-Beta/Default"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn browser_profile_prefers_freshest_channel() {
    // Both channels present: the freshest `Cookies` database wins, so an
    // actively-used beta is no longer shadowed by a stale stable install.
    let dir = std::env::temp_dir().join(format!("grab-bravefresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let stable = dir.join("BraveSoftware/Brave-Browser/Default");
    let beta = dir.join("BraveSoftware/Brave-Browser-Beta/Default");
    for p in [&stable, &beta] {
        std::fs::create_dir_all(p).unwrap();
        std::fs::write(p.join("Cookies"), b"sqlite").unwrap();
    }
    let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(stable.join("Cookies"))
        .unwrap()
        .set_modified(stale)
        .unwrap();
    let found = browser_profile_dir_in(&dir, &dir, "brave").expect("brave resolves");
    assert_eq!(found, beta);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn browser_profile_fresh_stable_beats_stale_beta() {
    // Freshness decides, not channel order: a fresh stable still wins over
    // a stale beta.
    let dir = std::env::temp_dir().join(format!("grab-bravestale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let stable = dir.join("BraveSoftware/Brave-Browser/Default");
    let beta = dir.join("BraveSoftware/Brave-Browser-Beta/Default");
    for p in [&stable, &beta] {
        std::fs::create_dir_all(p).unwrap();
        std::fs::write(p.join("Cookies"), b"sqlite").unwrap();
    }
    let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(beta.join("Cookies"))
        .unwrap()
        .set_modified(stale)
        .unwrap();
    let found = browser_profile_dir_in(&dir, &dir, "brave").expect("brave resolves");
    assert_eq!(found, stable);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn browser_profile_tied_mtimes_keep_channel_order() {
    // Equal mtimes: the stable sort keeps channel order, so the outcome
    // stays deterministic (stable first).
    let dir = std::env::temp_dir().join(format!("grab-bravetie-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let pinned = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    for sub in [
        "BraveSoftware/Brave-Browser/Default",
        "BraveSoftware/Brave-Browser-Beta/Default",
    ] {
        let p = dir.join(sub);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("Cookies"), b"sqlite").unwrap();
        std::fs::File::options()
            .write(true)
            .open(p.join("Cookies"))
            .unwrap()
            .set_modified(pinned)
            .unwrap();
    }
    let found = browser_profile_dir_in(&dir, &dir, "brave").expect("brave resolves");
    assert_eq!(found, dir.join("BraveSoftware/Brave-Browser/Default"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn browser_profile_unknown_browser_resolves_nothing() {
    let dir = std::env::temp_dir().join(format!("grab-nobrowser-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(browser_profile_dir_in(&dir, &dir, "mystery"), None);
    assert_eq!(browser_profile_dir_in(&dir, &dir, "none"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn firefox_profile_prefers_default_section() {
    let dir = std::env::temp_dir().join(format!("grab-firefox-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let base = dir.join(".mozilla/firefox");
    for profile in ["aaaa1111.other", "bbbb2222.main"] {
        let p = base.join(profile);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("cookies.sqlite"), b"sqlite").unwrap();
    }
    std::fs::write(
        base.join("profiles.ini"),
        "[Profile0]\nName=other\nIsRelative=1\nPath=aaaa1111.other\n\n\
         [Profile1]\nName=main\nIsRelative=1\nPath=bbbb2222.main\nDefault=1\n",
    )
    .unwrap();
    let found = browser_profile_dir_in(&dir.join(".config"), &dir, "firefox").expect("ff resolves");
    assert_eq!(found, base.join("bbbb2222.main"));
    let spec = {
        let _env = ScopedHostConfig::apply(&dir.join(".config"));
        std::fs::create_dir_all(dir.join(".config")).unwrap();
        cookies_browser_spec("firefox")
    };
    assert_eq!(spec, Some(format!("firefox:{}", found.display())));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn zen_profile_resolves_under_dot_zen_and_uses_firefox_spec() {
    let dir = std::env::temp_dir().join(format!("grab-zen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let base = dir.join(".zen");
    let profile = base.join("abc123.default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("cookies.sqlite"), b"sqlite").unwrap();
    std::fs::write(
        base.join("profiles.ini"),
        "[Profile0]\nName=default\nIsRelative=1\nPath=abc123.default\nDefault=1\n",
    )
    .unwrap();
    let found = browser_profile_dir_in(&dir.join(".config"), &dir, "zen").expect("zen resolves");
    assert_eq!(found, profile);
    let spec = {
        let _env = ScopedHostConfig::apply(&dir.join(".config"));
        std::fs::create_dir_all(dir.join(".config")).unwrap();
        cookies_browser_spec("zen")
    };
    // yt-dlp has no "zen" browser: the Firefox extractor reads the profile.
    assert_eq!(spec, Some(format!("firefox:{}", found.display())));
    assert_eq!(cookies_browser_index("zen"), 9);
    assert_eq!(cookies_browser_value(9), "zen");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cookies_browser_spec_pins_chromium_profile_path() {
    let dir = std::env::temp_dir().join(format!("grab-pin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let profile = dir.join(".config/BraveSoftware/Brave-Browser/Default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("Cookies"), b"sqlite").unwrap();
    let _env = ScopedHostConfig::apply(&dir.join(".config"));
    assert_eq!(
        cookies_browser_spec("brave"),
        Some(format!("brave:{}", profile.display()))
    );
    // A browser with no profile on disk keeps the bare-name fallback.
    assert_eq!(cookies_browser_spec("chrome"), Some("chrome".to_string()));
    drop(_env);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── tool search order ────────────────────────────────────────────────

/// Scoped PATH + XDG_DATA_HOME override, restored on drop. Serial suite
/// only: the environment is process-global (see the queue-file helper).
struct ScopedEnv {
    path: Option<std::ffi::OsString>,
    xdg: Option<std::ffi::OsString>,
}

impl ScopedEnv {
    fn apply(path: &str, xdg: &std::path::Path) -> Self {
        let saved = Self {
            path: std::env::var_os("PATH"),
            xdg: std::env::var_os("XDG_DATA_HOME"),
        };
        // SAFETY: serial suite; restored on drop below.
        unsafe {
            std::env::set_var("PATH", path);
            std::env::set_var("XDG_DATA_HOME", xdg);
        }
        saved
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        // SAFETY: same serial-suite context as apply().
        unsafe {
            match &self.path {
                Some(v) => std::env::set_var("PATH", v),
                None => std::env::remove_var("PATH"),
            }
            match &self.xdg {
                Some(v) => std::env::set_var("XDG_DATA_HOME", v),
                None => std::env::remove_var("XDG_DATA_HOME"),
            }
        }
    }
}

fn fake_executable(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, b"").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn user_ytdlp_wins_and_legacy_user_ffmpeg_is_ignored() {
    // yt-dlp remains managed in Grab's private directory. Old private FFmpeg
    // and ffprobe copies must not override a complete system toolchain.
    let dir = std::env::temp_dir().join(format!("grab-userlibs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let libs = dir.join("xdg").join("grab").join("libs");
    let system = dir.join("system");
    std::fs::create_dir_all(&libs).unwrap();
    std::fs::create_dir_all(&system).unwrap();
    fake_executable(&libs, "yt-dlp");
    fake_executable(&libs, "ffmpeg");
    fake_executable(&libs, "ffprobe");
    let system_ffmpeg = fake_executable(&system, "ffmpeg");
    fake_executable(&system, "ffprobe");
    let _env = ScopedEnv::apply(system.to_str().expect("UTF-8 temp path"), &dir.join("xdg"));
    let found = resolve_libraries().expect("user yt-dlp and system FFmpeg resolve");
    assert_eq!(found.youtube, libs.join("yt-dlp"));
    assert_eq!(found.ffmpeg, system_ffmpeg);
    drop(_env);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prepend_path_skips_symlinked_user_lib_dir() {
    let dir = std::env::temp_dir().join(format!("grab-prepend-path-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let xdg = dir.join("xdg");
    let grab = xdg.join("grab");
    let real_libs = dir.join("real-libs");
    let system = dir.join("system");
    std::fs::create_dir_all(&grab).unwrap();
    std::fs::create_dir_all(&real_libs).unwrap();
    std::fs::create_dir_all(&system).unwrap();
    std::os::unix::fs::symlink(&real_libs, grab.join("libs")).unwrap();
    let _env = ScopedEnv::apply(system.to_str().expect("UTF-8 temp path"), &xdg);

    let path = crate::video_spawn::child_path_with_user_lib();
    assert_eq!(
        path.as_deref(),
        Some(system.as_os_str()),
        "a symlinked user lib dir must not lead the child PATH"
    );

    // A real, owned, non-writable-by-others dir still prepends.
    std::fs::remove_file(grab.join("libs")).unwrap();
    std::fs::create_dir_all(grab.join("libs")).unwrap();
    let path = crate::video_spawn::child_path_with_user_lib();
    assert_eq!(
        path,
        std::env::join_paths([grab.join("libs"), system.clone()]).ok(),
        "a secure user lib dir still leads the child PATH"
    );

    drop(_env);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lookup_resolves_yt_dlp_without_requiring_ffmpeg() {
    // Previewing metadata must work on yt-dlp-only installations even though
    // queueing a video download still needs a complete FFmpeg/ffprobe pair.
    let dir = std::env::temp_dir().join(format!("grab-lookup-tools-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let xdg = dir.join("xdg");
    let libs = xdg.join("grab").join("libs");
    let path_only = dir.join("path");
    std::fs::create_dir_all(&libs).unwrap();
    std::fs::create_dir_all(&path_only).unwrap();
    let youtube = fake_executable(&libs, "yt-dlp");
    let _env = ScopedEnv::apply(path_only.to_str().expect("UTF-8 temp path"), &xdg);

    assert_eq!(crate::video_tools::resolve_ytdlp().unwrap(), youtube);
    assert!(
        crate::video_tools::resolve_libraries().is_err(),
        "full download setup should still require FFmpeg and ffprobe"
    );

    drop(_env);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fetch_video_infos_succeeds_with_yt_dlp_only_and_no_staging_root() {
    // The metadata worker receives only yt-dlp. A fake executable supplies a
    // version and dump JSON while PATH contains no FFmpeg/ffprobe tools.
    let dir = std::env::temp_dir().join(format!(
        "grab-lookup-only-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let xdg = dir.join("xdg");
    let libs = xdg.join("grab").join("libs");
    let path_only = dir.join("path");
    std::fs::create_dir_all(&libs).unwrap();
    std::fs::create_dir_all(&path_only).unwrap();

    let youtube = libs.join("yt-dlp");
    std::fs::write(
        libs.join("info.json"),
        serde_json::json!({
            "id": "abc",
            "title": "T",
            "age_limit": 0,
            "live_status": "not_live",
            "playable_in_embed": true,
            "extractor": "generic",
            "extractor_key": "Generic",
            "_version": {"version": "2026.08.19", "repository": "yt-dlp"},
            "formats": [],
        })
        .to_string(),
    )
    .unwrap();
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then printf '2026.08.19\\n'; exit 0; fi\nexec /bin/cat \"{}\"\n",
        libs.join("info.json").display()
    );
    std::fs::write(&youtube, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&youtube, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let _env = ScopedEnv::apply(path_only.to_str().expect("UTF-8 temp path"), &xdg);
    assert!(crate::video_tools::resolve_libraries().is_err());
    let result = crate::runtime::tokio_rt().block_on(crate::video::fetch_video_infos(
        crate::video::VideoProbeRequest {
            youtube_bin: youtube,
            url: "https://example.com/v".to_string(),
            cookies_browser: "none".to_string(),
            login_config: None,
            newest_first: false,
            fetch_proxy: None,
            referer: None,
            cancel: None,
        },
    ));
    let (probe, raw) = result.expect("yt-dlp metadata should not require FFmpeg or staging");
    assert!(matches!(probe, crate::video::ProbeResult::Single(_)));
    assert_eq!(
        raw.as_ref()
            .and_then(|value| value.get("title"))
            .and_then(|v| v.as_str()),
        Some("T")
    );

    drop(_env);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn toolchain_dir_prefers_complete_toolchain() {
    // A dir with only ffmpeg (an older user-lib install) must not shadow a
    // later dir shipping both: yt-dlp resolves ffprobe from --ffmpeg-location.
    let base = std::env::temp_dir().join(format!("grab-toolchain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let lone = base.join("lone");
    let full = base.join("full");
    let empty = base.join("empty");
    for d in [&lone, &full, &empty] {
        std::fs::create_dir_all(d).unwrap();
    }
    fake_executable(&lone, "ffmpeg");
    fake_executable(&full, "ffmpeg");
    fake_executable(&full, "ffprobe");
    assert_eq!(
        toolchain_dir_in(&[lone.clone(), full.clone(), empty]),
        Some(full.clone())
    );
    // Without a complete pair, callers must report missing tools.
    assert_eq!(toolchain_dir_in(&[lone]), None);
    let _ = std::fs::remove_dir_all(&base);
}

// ── Deno provisioning (YouTube JavaScript runtime) ─────────────────────

#[test]
fn deno_download_url_follows_release_tag_and_arch() {
    let arch = std::env::consts::ARCH;
    assert_eq!(
        deno_arch_supported(),
        deno_download_url_for_arch("v2.9.8", arch).is_some()
    );
    let Some(url) = deno_download_url_for_arch("v2.9.8", arch) else {
        return;
    };
    assert_eq!(
        url,
        format!(
            "https://github.com/denoland/deno/releases/download/v2.9.8/{}",
            match arch {
                "x86_64" => "deno-x86_64-unknown-linux-gnu.zip",
                "aarch64" => "deno-aarch64-unknown-linux-gnu.zip",
                _ => unreachable!("unsupported arch should not have a Deno asset"),
            }
        )
    );
    assert!(url.ends_with(".zip"), "Deno release is an archive: {url}");
    let newer = deno_download_url_for_arch("v9.9.9", arch).unwrap();
    assert!(
        newer.contains("/releases/download/v9.9.9/"),
        "tag not honored: {newer}"
    );
}

// ── dotted version parsing (ffmpeg / Deno update check) ─────────────

#[test]
fn parse_dotted_version_handles_upstream_shapes() {
    assert_eq!(parse_dotted_version("2026.08.19"), Some([2026, 8, 19]));
    assert_eq!(parse_dotted_version("  2025.01.01\n"), Some([2025, 1, 1]));
    assert_eq!(parse_dotted_version("v9.0.2"), Some([9, 0, 2]));
    assert_eq!(parse_dotted_version("0.17.0"), Some([0, 17, 0]));
    // boul2gom binaries report an `n`-prefixed, `-static`-suffixed token.
    assert_eq!(parse_dotted_version("n9.0.2-static"), Some([9, 0, 2]));
    assert_eq!(parse_dotted_version("n8.0"), Some([8, 0, 0]));
    // Distro builds carry their own suffixes.
    assert_eq!(parse_dotted_version("9.0.2-1"), Some([9, 0, 2]));
    // Two-part versions pad with zero (the old strict parser rejected these).
    assert_eq!(parse_dotted_version("2026.08"), Some([2026, 8, 0]));
}

#[test]
fn parse_dotted_version_rejects_non_versions() {
    assert_eq!(parse_dotted_version(""), None);
    assert_eq!(parse_dotted_version("nightly"), None);
    // `N-…` git builds carry no dotted version.
    assert_eq!(parse_dotted_version("N-12345-gabcdef"), None);
    assert_eq!(parse_dotted_version("abc"), None);
    // `not.a.version`: `n` prefix stripped, no numeric part remains.
    assert_eq!(parse_dotted_version("not.a.version"), None);
}

#[test]
fn tool_update_available_compares_dotted_versions() {
    assert!(tool_update_available("n8.0", "v9.0.2"));
    assert!(tool_update_available("0.16.2", "v0.17.0"));
    assert!(!tool_update_available("n9.0.2", "v9.0.2"));
    assert!(!tool_update_available("9.0.2", "v9.0.2"));
    assert!(!tool_update_available("n9.0.2", "v8.0"));
    // Unparseable sides never prompt.
    assert!(!tool_update_available("N-12345", "v9.0.2"));
    assert!(!tool_update_available("n9.0.2", "oops"));
}

#[test]
fn ffmpeg_version_token_extracts_third_token() {
    assert_eq!(
        ffmpeg_version_token("ffmpeg version n9.0.2-static Copyright (c)"),
        Some("n9.0.2-static")
    );
    assert_eq!(
        ffmpeg_version_token("ffmpeg version 9.0.2 Copyright (c)"),
        Some("9.0.2")
    );
    assert_eq!(ffmpeg_version_token("ffmpeg version"), None);
    assert_eq!(ffmpeg_version_token(""), None);
}

#[test]
fn ffmpeg_version_token_takes_word_after_version() {
    // Distro builds: version token has suffix, must not match later tokens.
    assert_eq!(
        ffmpeg_version_token("ffmpeg version 6.1.1-3ubuntu5 Copyright (c) 2000-2023"),
        Some("6.1.1-3ubuntu5")
    );
    // Git builds: "N-..." doesn't parse, must not fall through to "2000-2025".
    assert_eq!(
        ffmpeg_version_token("ffmpeg version N-118345-gabc123 Copyright (c) 2000-2025"),
        Some("N-118345-gabc123")
    );
    assert_eq!(
        ffmpeg_version_token("ffmpeg version 7.1.2 Copyright (c) 2000-2024"),
        Some("7.1.2")
    );
    // No "version" word at all.
    assert_eq!(ffmpeg_version_token("ffmpeg 7.1.2"), None);
}

#[test]
fn ytdlp_identity_args_pins_deno_for_youtube_with_cookies() {
    let args = ytdlp_identity_args("firefox", None, None, "https://www.youtube.com/watch?v=abc");
    assert!(
        args.iter()
            .any(|arg| arg == "youtube:player_client=default,-web_embedded")
    );
    let pos = args
        .iter()
        .position(|a| a == "--no-js-runtimes")
        .expect("pins js runtimes");
    assert_eq!(args[pos + 1], "--js-runtimes");
    assert!(
        args[pos + 2] == "deno" || args[pos + 2].starts_with("deno:"),
        "YouTube must pin Deno, not another JS runtime: {:?}",
        &args[pos..pos + 3]
    );
    // The pin must precede `--`: the page URL stays behind the separator.
    let sep = args
        .iter()
        .position(|a| a == "--")
        .expect("has -- separator");
    assert!(pos < sep, "runtime pin must precede `--`");
}

#[test]
fn ytdlp_identity_args_skips_deno_pin_off_youtube() {
    // The runtime pin is YouTube-only: other sites keep yt-dlp's own runtime
    // discovery, so a system runtime is never disabled there.
    for (browser, url) in [
        ("none", "https://vimeo.com/123"),
        ("firefox", "https://x.com/u/status/1"),
        ("none", "https://www.fakeyoutube.com/watch?v=abc"),
    ] {
        let args = ytdlp_identity_args(browser, None, None, url);
        assert!(
            !args.iter().any(|a| a == "--no-js-runtimes"),
            "no js pin for browser={browser} url={url}"
        );
    }
}

#[test]
fn is_youtube_url_matches_youtube_hosts() {
    for url in [
        "https://www.youtube.com/watch?v=abc",
        "https://m.youtube.com/watch?v=abc",
        "https://youtu.be/abc",
        "https://www.youtube-nocookie.com/embed/abc",
        "HTTPS://YOUTUBE.COM/watch?v=abc",
    ] {
        assert!(is_youtube_url(url), "youtube: {url}");
    }
    for url in [
        "https://vimeo.com/123",
        "https://www.fakeyoutube.com/watch?v=abc",
        "https://youtube.com.evil.example/x",
        "not a url",
        "",
    ] {
        assert!(!is_youtube_url(url), "not youtube: {url}");
    }
}

// ── stream planning (selection gating) ───────────────────────────────

/// TikTok shape: sparse mp4 with neither codec field (typed Unknown,
/// invisible to every crate selector) beside a separate music track.
fn tiktok_like_video() -> yt_dlp::model::Video {
    let sparse_mp4 = serde_json::json!({
        "format": "dl",
        "format_id": "dl",
        "protocol": "https",
        "ext": "mp4",
        "url": "https://cdn.example/dl.mp4",
        "http_headers": {},
    });
    test_video(serde_json::json!([
        sparse_mp4,
        test_format_full("music", "none", "mp4a.40.2", None, None, "https", false),
    ]))
}

/// x.com shape: muxed direct mp4s (AudioVideo type, invisible to the
/// video-only selector) beside HLS variants.
fn x_like_video() -> yt_dlp::model::Video {
    test_video(serde_json::json!([
        test_format_full(
            "http-320",
            "avc1.64001f",
            "mp4a.40.2",
            Some(320),
            None,
            "https",
            false
        ),
        test_format_full(
            "http-720",
            "avc1.64001f",
            "mp4a.40.2",
            Some(720),
            None,
            "https",
            false
        ),
        test_format_full(
            "hls-720",
            "avc1.64001f",
            "mp4a.40.2",
            Some(720),
            None,
            "m3u8_native",
            false
        ),
    ]))
}

#[test]
fn plan_adopts_unknown_video_despite_separate_audio() {
    // The TikTok gating bug: both fallbacks keyed off audio absence, so
    // the music track suppressed them and only the music survived.
    let video = tiktok_like_video();
    let plan = plan_streams(&video, "1080p", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "dl");
    assert!(plan.hls_sel.is_none());
}

/// Instagram story shape: direct mp4s carry `vcodec` but no `acodec`
/// (the extractor only writes `acodec: none` when the media is truly
/// audio-less); some entries lack even `vcodec`. All are muxed single
/// files, so the plan must adopt the tallest in-cap one instead of
/// failing on the missing audio split.
fn instagram_story_like_video() -> yt_dlp::model::Video {
    let sparse = |id: &str, height: u32, vcodec: Option<&str>| {
        let mut v = serde_json::json!({
            "format": id,
            "format_id": id,
            "protocol": "https",
            "ext": "mp4",
            "url": format!("https://cdn.example/{id}.mp4"),
            "height": height,
            "http_headers": {},
        });
        if let Some(c) = vcodec {
            v["vcodec"] = serde_json::json!(c);
        }
        v
    };
    test_video(serde_json::json!([
        sparse("s1080", 1080, Some("h264")),
        sparse("s720", 720, Some("h264")),
        sparse("s480a", 480, None),
        sparse("s480b", 480, None),
        sparse("s360", 360, None),
    ]))
}

#[test]
fn plan_adopts_story_mp4_with_absent_acodec() {
    // The highlight bug: the story's direct mp4s were classified
    // video-only for the missing acodec, so the muxed adoption skipped
    // them and the row failed with "No suitable formats found".
    let video = instagram_story_like_video();
    let plan = plan_streams(&video, "1080p", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "s1080");
    assert!(plan.hls_sel.is_none());
}

#[test]
fn plan_pinned_hls_wins_over_muxed_adoption() {
    // The x.com shadowing bug: the pin was dropped by the HTTPS-only
    // lookup and the muxed adoption then vetoed the HLS path.
    let video = x_like_video();
    let plan = plan_streams(&video, "720p", false, Some("hls-720"), true, 1);
    assert!(plan.video_sel.is_none());
    assert!(plan.audio_sel.is_none());
    let hls = plan.hls_sel.expect("pinned hls");
    assert_eq!(hls.height, Some(720));
}

#[test]
fn plan_muxed_only_still_adopts_without_pin() {
    // No pin, no splits: the muxed file adopts as before (HLS precedence
    // unchanged) — but at the requested height, not first-in-extractor-order.
    let video = x_like_video();
    let plan = plan_streams(&video, "1080p", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "http-720");
    assert!(plan.hls_sel.is_none());
}

#[test]
fn plan_muxed_adoption_honors_height_cap() {
    // First-in-order used to win regardless of quality (x.com lists
    // ascending); the cap now picks smallest-at-or-above, tallest if none.
    let video = test_video(serde_json::json!([
        test_format_full(
            "m320",
            "avc1.64001f",
            "mp4a.40.2",
            Some(320),
            None,
            "https",
            false
        ),
        test_format_full(
            "m720",
            "avc1.64001f",
            "mp4a.40.2",
            Some(720),
            None,
            "https",
            false
        ),
        test_format_full(
            "m1080",
            "avc1.64001f",
            "mp4a.40.2",
            Some(1080),
            None,
            "https",
            false
        ),
    ]));
    for (quality, want) in [
        ("best", "m1080"),
        ("1080p", "m1080"),
        ("720p", "m720"),
        ("480p", "m720"),
    ] {
        let plan = plan_streams(&video, quality, false, None, true, 1);
        assert_eq!(
            plan.audio_sel.expect("adopted").format_id,
            want,
            "quality {quality}"
        );
    }
}

#[test]
fn plan_stale_hls_pin_degrades_to_muxed_adoption() {
    // A vanished HLS pin behaves like no pin: preset, then adoption
    // (at the dialog-picked height, not the lowest listing).
    let video = x_like_video();
    let plan = plan_streams(&video, "1080p", false, Some("gone"), true, 1);
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "http-720");
    assert!(plan.hls_sel.is_none());
}

#[test]
fn plan_splits_stay_split() {
    let video = test_video(serde_json::json!([
        test_format_full("v", "avc1.640028", "none", Some(1080), None, "https", false),
        test_format_full("a", "none", "mp4a.40.2", None, None, "https", false),
    ]));
    let plan = plan_streams(&video, "1080p", false, None, true, 1);
    assert_eq!(plan.video_sel.expect("video").format_id, "v");
    assert_eq!(plan.audio_sel.expect("audio").format_id, "a");
    assert!(plan.hls_sel.is_none());
}

#[test]
fn plan_audio_only_request_skips_video() {
    // Dialog audio-only choice: video selection skipped, best audio
    // kept even when a muxed file is also listed, HLS path never runs.
    let video = test_video(serde_json::json!([
        test_format_full("a", "none", "mp4a.40.2", None, None, "https", false),
        test_format_full(
            "m",
            "avc1.64001f",
            "mp4a.40.2",
            Some(720),
            None,
            "https",
            false
        ),
    ]));
    let plan = plan_streams(&video, "1080p", true, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert_eq!(plan.audio_sel.expect("audio").format_id, "a");
    assert!(plan.hls_sel.is_none());
}

#[test]
fn plan_hls_preset_still_serves_hls_only_pages() {
    let video = test_video(serde_json::json!([
        test_format_full(
            "h480",
            "avc1",
            "mp4a.40.2",
            Some(480),
            None,
            "m3u8_native",
            false
        ),
        test_format_full(
            "h1080",
            "avc1",
            "mp4a.40.2",
            Some(1080),
            None,
            "m3u8_native",
            false
        ),
    ]));
    let plan = plan_streams(&video, "720p", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert!(plan.audio_sel.is_none());
    assert_eq!(plan.hls_sel.expect("preset hls").height, Some(1080));
}

#[test]
fn plan_audio_only_request_reaches_hls() {
    // Audio-only on an HLS-only page must yield the HLS variant for the
    // extract path — never fail the row as unavailable.
    let video = test_video(serde_json::json!([
        test_format_full(
            "h480",
            "avc1",
            "mp4a.40.2",
            Some(480),
            None,
            "m3u8_native",
            false
        ),
        test_format_full(
            "h1080",
            "avc1",
            "mp4a.40.2",
            Some(1080),
            None,
            "m3u8_native",
            false
        ),
    ]));
    let plan = plan_streams(&video, "720p", true, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert!(plan.audio_sel.is_none());
    assert_eq!(plan.hls_sel.expect("hls for extract").height, Some(1080));
}

// ── quality for height ───────────────────────────────────────────────

#[test]
fn quality_for_height_buckets() {
    assert_eq!(quality_for_height(2160), "2160p");
    assert_eq!(quality_for_height(1440), "1440p");
    assert_eq!(quality_for_height(1080), "1080p");
    assert_eq!(quality_for_height(720), "720p");
    assert_eq!(quality_for_height(480), "480p");
    // Odd heights round to the closest bucket (ties up); out-of-range clamps, so the result is always recognized.
    assert_eq!(quality_for_height(632), "720p");
    assert_eq!(quality_for_height(900), "1080p");
    assert_eq!(quality_for_height(100), "480p");
    assert_eq!(quality_for_height(5000), "2160p");
    for h in [240, 360, 480, 720, 1080, 1440, 2160] {
        assert!(
            VIDEO_QUALITY_VALUES.contains(&quality_for_height(h)),
            "bucket for {h}"
        );
    }
}

// ── HLS candidate ordering ───────────────────────────────────────────

#[test]
fn hls_selection_ignores_extractor_order() {
    // Tallest-first extractor order must still resolve to the smallest height at or above the cap.
    let formats: Vec<yt_dlp::model::format::Format> = serde_json::from_value(serde_json::json!([
        test_format_full(
            "h1080",
            "avc1",
            "mp4a.40.2",
            Some(1080),
            None,
            "m3u8_native",
            false
        ),
        test_format_full(
            "h720",
            "avc1",
            "mp4a.40.2",
            Some(720),
            None,
            "m3u8_native",
            false
        ),
        test_format_full(
            "h480",
            "avc1",
            "mp4a.40.2",
            Some(480),
            None,
            "m3u8_native",
            false
        ),
    ]))
    .unwrap();
    assert_eq!(
        select_hls_format(&formats, Some(720))
            .expect("hls")
            .format_id,
        "h720"
    );
    assert_eq!(
        select_hls_format(&formats, Some(480))
            .expect("hls")
            .format_id,
        "h480"
    );
    // Above every variant still takes the tallest.
    assert_eq!(
        select_hls_format(&formats, Some(2160))
            .expect("hls")
            .format_id,
        "h1080"
    );
}

// ── binary part downloads ────────────────────────────────────────────

#[test]
fn playlist_download_argv_uses_original_selected_indices_and_tagged_events() {
    let job = direct_test_job();
    let argv = crate::video_argv::playlist_download_argv(
        &job,
        "bv*[height<=720]+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        std::path::Path::new("/tmp/grab-playlist"),
        crate::video_argv::PlaylistRunSelection {
            indices: &[0, 2, 6],
            event_nonce: "testnonce",
            info_json_path: std::path::Path::new("/tmp/grab-playlist-info.json"),
        },
    )
    .expect("valid playlist selection");

    fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1))
            .map(String::as_str)
    }
    assert!(
        argv.iter().any(|arg| arg == "--restrict-filenames"),
        "playlist downloads must restrict server-controlled title/id fields: {argv:?}"
    );
    assert!(argv.iter().any(|arg| arg == "--yes-playlist"));
    assert!(argv.iter().any(|arg| arg == "--ignore-errors"));
    assert_eq!(value_after(&argv, "--playlist-items"), Some("1,3,7"));
    assert!(!argv.iter().any(|arg| arg == "--no-playlist"));
    assert_eq!(
        value_after(&argv, "--progress-template"),
        Some(
            "download:@GRAB:testnonce:PROGRESS\t%(info.id)j\t%(info.playlist_index)j\t%(progress.status)j\t%(progress.downloaded_bytes)j\t%(progress.total_bytes)j\t%(progress.total_bytes_estimate)j"
        )
    );
    assert!(argv.iter().any(|arg| {
        arg == "before_dl:@GRAB:testnonce:START\t%(id)j\t%(playlist_index)j\t%(filename)j"
    }));
    assert!(argv.iter().any(|arg| {
        arg == "after_move:@GRAB:testnonce:DONE\t%(id)j\t%(playlist_index)j\t%(filepath)j"
    }));
}

fn direct_test_job() -> VideoJob {
    VideoJob {
        referer: None,
        item_id: 1,
        page_url: "https://x.com/u/status/1".into(),
        playlist_item_id: None,
        quality: "720p".into(),
        audio_only: false,
        dest: std::path::PathBuf::from("/tmp/dl/v.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: true,
        cookies_browser: "none".into(),
        login_config: None,
        login_password: None,
        subtitles: None,
        embed_subs: false,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: None,
    }
}
#[test]
fn part_fallback_specs() {
    assert_eq!(part_fallback_spec("720p", true, false), "bv*[height<=720]");
    assert_eq!(part_fallback_spec("best", true, false), "bv*");
    assert_eq!(part_fallback_spec("720p", false, true), "ba/b");
    // Adopted singles degrade to best-single, never bare audio; genuine audio legs prefer audio.
    assert_eq!(part_fallback_spec("720p", false, false), "b");
}

// ── extraction spawn (no crate executor) ─────────────────────────────

#[test]
fn fetch_video_page_parses_dump_json() {
    // Fake yt-dlp emitting dump JSON: proves spawn, drain and parse without network.
    let dir = std::env::temp_dir().join(format!("grab-fakeextract-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("info.json"),
        serde_json::json!({
            "id": "abc",
            "title": "T",
            "age_limit": 0,
            "live_status": "not_live",
            "playable_in_embed": true,
            "extractor": "generic",
            "extractor_key": "Generic",
            "_version": {"version": "2026.08.19", "repository": "yt-dlp"},
            "formats": [],
        })
        .to_string(),
    )
    .unwrap();
    let bin = dir.join("fake-ytdlp");
    std::fs::write(&bin, "#!/bin/sh\ncat \"$(dirname \"$0\")/info.json\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let FetchedVideo::Single {
        video,
        playlist_index,
    } = crate::runtime::tokio_rt()
        .block_on(fetch_video_page(
            &bin,
            "https://example.com/v",
            crate::video_spawn::VideoPageFetchOptions {
                referer: None,
                cookies_browser: "none",
                login_config: None,
                timeout: std::time::Duration::from_secs(30),
                fetch_proxy: None,
                playlist_item_id: None,
            },
        ))
        .expect("fake extract parses")
    else {
        panic!("single-video dump must parse as Single");
    };
    assert!(video.formats.is_empty());
    // A plain single-video dump carries no playlist position.
    assert_eq!(playlist_index, None);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── shared yt-dlp identity argv ──────────────────────────────────────

#[test]
fn identity_args_order_and_trim() {
    // No forced extractor override; trim user-agent and keep `--` + page last.
    let argv = ytdlp_identity_args("none", None, Some("  Grab/1  "), "https://x.com/u/status/1");
    assert_eq!(
        argv,
        vec![
            "--user-agent".to_string(),
            "Grab/1".to_string(),
            "--".to_string(),
            "https://x.com/u/status/1".to_string(),
        ]
    );
    let argv = ytdlp_identity_args("none", None, None, "https://x.com/u/status/1");
    assert_eq!(
        argv,
        vec!["--".to_string(), "https://x.com/u/status/1".to_string()]
    );
}

#[test]
fn identity_args_do_not_force_a_youtube_player_client() {
    // Keep yt-dlp's evolving defaults unless the user configures an override.
    let argv = ytdlp_identity_args("none", None, None, "https://youtu.be/abc");
    assert!(
        !argv
            .iter()
            .any(|arg| arg == "youtube:player_client=default,-web")
    );
    let sep = argv
        .iter()
        .position(|arg| arg == "--")
        .expect("URL separator");
    assert_eq!(argv[sep + 1], "https://youtu.be/abc");
    let runtime = argv
        .iter()
        .position(|arg| arg == "--js-runtimes")
        .expect("Deno runtime");
    assert!(argv[runtime + 1].starts_with("deno"));
}

// ── best-overall muxed vs HLS ────────────────────────────────────────

/// Direct muxed files top out below the tallest HLS variant (the x.com shape Best undershot before the override).
fn muxed_below_hls_video() -> yt_dlp::model::Video {
    test_video(serde_json::json!([
        test_format_full(
            "m320",
            "avc1.64001f",
            "mp4a.40.2",
            Some(320),
            None,
            "https",
            false
        ),
        test_format_full(
            "m720",
            "avc1.64001f",
            "mp4a.40.2",
            Some(720),
            None,
            "https",
            false
        ),
        test_format_full(
            "h480",
            "avc1",
            "mp4a.40.2",
            Some(480),
            None,
            "m3u8_native",
            false
        ),
        test_format_full(
            "h1080",
            "avc1",
            "mp4a.40.2",
            Some(1080),
            None,
            "m3u8_native",
            false
        ),
    ]))
}

#[test]
fn plan_best_prefers_taller_hls_over_muxed() {
    let video = muxed_below_hls_video();
    let plan = plan_streams(&video, "best", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert!(plan.audio_sel.is_none(), "adoption yields to the variant");
    assert_eq!(plan.hls_sel.expect("hls wins").height, Some(1080));
}

#[test]
fn plan_cap_blocks_taller_hls() {
    // Capped 720p leaves the direct 720p file standing; capped 1080p lets the taller variant win.
    let video = muxed_below_hls_video();
    let plan = plan_streams(&video, "720p", false, None, true, 1);
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "m720");
    assert!(plan.hls_sel.is_none());
    let plan = plan_streams(&video, "1080p", false, None, true, 1);
    assert!(plan.audio_sel.is_none());
    assert_eq!(plan.hls_sel.expect("hls wins").height, Some(1080));
}

#[test]
fn plan_tie_keeps_direct_muxed() {
    // Equal heights: direct-file precedence is unchanged.
    let video = x_like_video();
    let plan = plan_streams(&video, "best", false, None, true, 1);
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "http-720");
    assert!(plan.hls_sel.is_none());
}

// ── default combo selection ──────────────────────────────────────────

fn test_options() -> Box<[VideoFormatOption]> {
    [1080u32, 720, 480]
        .iter()
        .map(|h| VideoFormatOption {
            id: format!("v{h}").into_boxed_str(),
            label: format!("{h}p").into_boxed_str(),
            height: *h,
        })
        .collect()
}

#[test]
fn default_quality_index_preselects() {
    let opts = test_options();
    // Best and empty listings stay on the first (tallest-first) row.
    assert_eq!(default_quality_index(&opts, "best"), 0);
    assert_eq!(default_quality_index(&[], "720p"), 0);
    // Otherwise the closest listed height wins, 0-based.
    assert_eq!(default_quality_index(&opts, "1080p"), 0);
    assert_eq!(default_quality_index(&opts, "720p"), 1);
    assert_eq!(default_quality_index(&opts, "480p"), 2);
    // Between buckets the nearer height wins, ties go taller.
    assert_eq!(default_quality_index(&opts, "2160p"), 0);
    // Unknown stored values degrade like the extractor selector (1080p).
    assert_eq!(default_quality_index(&opts, "mystery"), 0);
    // Exact ties (odd extractor heights equidistant from the cap) go taller.
    let odd = [840u32, 600]
        .iter()
        .map(|h| VideoFormatOption {
            id: format!("v{h}").into_boxed_str(),
            label: format!("{h}p").into_boxed_str(),
            height: *h,
        })
        .collect::<Vec<_>>();
    assert_eq!(default_quality_index(&odd, "720p"), 0);
}

// ── yt-dlp live capture ──────────────────────────────────────────────

fn live_test_job() -> VideoJob {
    VideoJob {
        referer: None,
        item_id: 1,
        page_url: "https://x.com/u/status/1".into(),
        playlist_item_id: None,
        quality: "720p".into(),
        audio_only: false,
        dest: std::path::PathBuf::from("/tmp/dl/v.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: true,
        live_from_start: false,
        newest_codecs: true,
        cookies_browser: "none".into(),
        login_config: None,
        login_password: None,
        subtitles: None,
        embed_subs: false,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: None,
    }
}

/// Stage a handoff jar for `url`; callers must discard the entry afterwards.
fn stage_test_handoff(url: &str) -> std::path::PathBuf {
    use crate::extension_server::{Cookie, store_handoff_cookies, write_handoff_cookies};
    let cookie = Cookie {
        name: "c".into(),
        value: "v".into(),
        domain: None,
        host_only: None,
        path: None,
        secure: None,
        expiration_date: None,
    };
    let path = write_handoff_cookies(url, &[cookie]).expect("handoff jar");
    store_handoff_cookies(url, path.clone(), Some("HandoffUA/1".into()));
    path
}

#[test]
fn live_and_vod_argv_prefer_a_fresh_handoff_jar() {
    use crate::extension_server::discard_handoff_cookies;
    let url = "https://handoff-argv.invalid/v/1";
    let path = stage_test_handoff(url);
    let mut live = live_test_job();
    live.page_url = url.into();
    live.cookies_browser = "brave".into();
    let argv = live_capture_argv(&live, "h720", std::path::Path::new("/tmp/x.ts"), None);
    assert!(
        !argv
            .iter()
            .any(|a| a.starts_with("--cookies-from-browser=")),
        "fresh jar must not trigger keyring extraction: {argv:?}"
    );
    let ci = argv
        .iter()
        .position(|a| a == "--cookies")
        .expect("jar flag");
    assert_eq!(argv[ci + 1], path.to_string_lossy().into_owned());
    assert!(argv.iter().any(|a| a == "HandoffUA/1"));
    assert!(ci < argv.iter().position(|a| a == "--").expect("--"));
    let mut vod = direct_test_job();
    vod.page_url = url.into();
    vod.cookies_browser = "brave".into();
    let argv = unified_download_argv(
        &vod,
        "bv*+ba/b",
        false,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        std::path::Path::new("/tmp/x.mp4"),
        None,
    );
    assert!(
        !argv
            .iter()
            .any(|a| a.starts_with("--cookies-from-browser="))
    );
    let ci = argv
        .iter()
        .position(|a| a == "--cookies")
        .expect("jar flag");
    assert_eq!(argv[ci + 1], path.to_string_lossy().into_owned());
    discard_handoff_cookies(url);
}

#[test]
fn live_argv_uses_browser_cookies_without_a_handoff() {
    let mut live = live_test_job();
    live.page_url = "https://no-handoff-argv.invalid/v/1".into();
    live.cookies_browser = "brave".into();
    let argv = live_capture_argv(&live, "h720", std::path::Path::new("/tmp/x.ts"), None);
    assert!(
        argv.iter()
            .any(|a| a.starts_with("--cookies-from-browser=")),
        "configured browser must still be used: {argv:?}"
    );
    assert!(!argv.iter().any(|a| a == "--cookies"));
}

#[test]
fn live_argv_pins_planner_id_in_mpegts() {
    let job = live_test_job();
    let out = std::path::Path::new("/tmp/staging/grab-1.mp4");
    // Pins are ignored; height-based selection instead.
    let argv = live_capture_argv(&job, "h1080", out, None);
    let f = argv.iter().position(|a| a == "-f").expect("has -f");
    assert_eq!(argv[f + 1], live_hls_format_spec("720p", None));
    assert!(argv.contains(&"--hls-use-mpegts".to_string()));
    // FFmpeg handles both native HLS and generic HTTPS manifest formats.
    let downloaders: Vec<&str> = argv
        .windows(2)
        .filter(|w| w[0] == "--downloader")
        .map(|w| w[1].as_str())
        .collect();
    assert_eq!(downloaders, vec!["m3u8:ffmpeg", "http:ffmpeg"]);
    assert!(!argv.iter().any(|a| a == "--fragment-retries"));
    // Record-now means the live edge: no live-from-start, no unbounded wait loop.
    assert!(!argv.iter().any(|a| a == "--live-from-start"));
    assert!(!argv.iter().any(|a| a == "--wait-for-video"));
    let o = argv.iter().position(|a| a == "-o").expect("has -o");
    assert_eq!(argv[o + 1], "/tmp/staging/grab-1.mp4");
    assert_eq!(argv[argv.len() - 2], "--");
    assert_eq!(argv[argv.len() - 1], "https://x.com/u/status/1");
    let mut pinned = live_test_job();
    pinned.video_format_id = Some("h720".into());
    let argv = live_capture_argv(&pinned, "h720", out, None);
    let f = argv.iter().position(|a| a == "-f").expect("has -f");
    // Pins are ignored even when set; height-based selection.
    assert_eq!(argv[f + 1], live_hls_format_spec("720p", None));
}

#[test]
fn live_remux_argv_strips_control_characters_from_the_metadata_comment() {
    let argv = live_remux_argv(
        std::path::Path::new("/tmp/st/grab-1.mp4.part"),
        std::path::Path::new("/tmp/st/final.mp4.part"),
        false,
        false,
        false,
        " https://x.com/watch?v=abc\r\n\u{1b}[31m ",
    );
    assert_eq!(
        argv.windows(2)
            .find(|pair| pair[0] == "-metadata")
            .map(|pair| pair[1].as_str()),
        Some("comment=https://x.com/watch?v=abc[31m"),
        "the provenance comment must not carry control characters"
    );
}

#[test]
fn live_remux_argv_copies_with_fixup_and_carries_provenance() {
    // Preserve normal input stream mapping, stream-copy, ADTS fixup, faststart.
    // Dests are the `.part` remux targets production passes: ffmpeg can't guess a
    // container from that name, so `-f` must be pinned from the real extension.
    let argv = live_remux_argv(
        std::path::Path::new("/tmp/st/grab-1.mp4.part"),
        std::path::Path::new("/tmp/st/final.mp4.part"),
        false,
        true,
        false,
        "https://x.com/watch?v=abc123",
    );
    assert!(argv.windows(2).any(|w| w == ["-map", "0"]));
    assert!(!argv.windows(2).any(|w| w == ["-map", "0:v?"]));
    assert!(!argv.windows(2).any(|w| w == ["-map", "0:a?"]));
    assert!(argv.windows(2).any(|w| w == ["-c", "copy"]));
    assert!(argv.windows(2).any(|w| w == ["-bsf:a", "aac_adtstoasc"]));
    assert!(argv.windows(2).any(|w| w[0] == "-bsf:v"));
    assert!(argv.windows(2).any(|w| w == ["-f", "mp4"]));
    assert!(argv.windows(2).any(|w| w == ["-movflags", "+faststart"]));
    assert!(!argv.iter().any(|a| a == "-vn"));
    assert_eq!(argv[argv.len() - 2], "--");
    assert_eq!(argv[argv.len() - 1], "/tmp/st/final.mp4.part");
    // The bare retry drops the fixup.
    let argv = live_remux_argv(
        std::path::Path::new("/tmp/st/grab-1.mp4.part"),
        std::path::Path::new("/tmp/st/final.mp4.part"),
        false,
        false,
        false,
        "https://x.com/watch?v=abc123",
    );
    assert!(!argv.iter().any(|a| a == "-bsf:a"));
    // Audio-only maps audio alone; m4a has no ffmpeg muxer, the mp4 muxer writes it.
    let argv = live_remux_argv(
        std::path::Path::new("/tmp/st/live.m4a.part"),
        std::path::Path::new("/tmp/st/final.m4a.part"),
        true,
        false,
        false,
        "https://x.com/watch?v=abc123",
    );
    assert!(argv.windows(2).any(|w| w == ["-map", "0:a?"]));
    assert!(argv.windows(2).any(|w| w == ["-f", "mp4"]));
    assert!(!argv.iter().any(|a| a == "-bsf:a"));
    assert!(!argv.iter().any(|a| a == "-bsf:v"));
}

#[test]
fn live_remux_argv_stamps_the_source_url_so_the_id_survives() {
    // yt-dlp can't post-process a growing capture, so Grab remuxes itself: this is the only provenance pass, set explicitly.
    let argv = live_remux_argv(
        std::path::Path::new("/tmp/st/grab-1.mp4.part"),
        std::path::Path::new("/tmp/st/final.mp4.part"),
        false,
        true,
        false,
        "  https://x.com/watch?v=abc123  ",
    );
    let at = argv
        .iter()
        .position(|a| a == "-metadata")
        .expect("live captures must carry their source URL");
    assert_eq!(
        argv[at + 1],
        "comment=https://x.com/watch?v=abc123",
        "the URL must be trimmed: a padded value is a different string to \
         anything reading the tag back"
    );
    // An output option, so it has to precede the output filename.
    let out_at = argv.iter().position(|a| a == "--").expect("output");
    assert!(
        at < out_at,
        "-metadata after the output filename is not an output option and \
         ffmpeg would treat it as a trailing input"
    );

    // A row with no usable page URL gets no half-formed tag.
    let argv = live_remux_argv(
        std::path::Path::new("/tmp/st/grab-1.mp4.part"),
        std::path::Path::new("/tmp/st/final.mp4.part"),
        false,
        true,
        false,
        "   ",
    );
    assert!(
        !argv.iter().any(|a| a == "-metadata"),
        "an empty source URL must not become comment="
    );
}

/// Fake yt-dlp for live: emits one progress line, writes the `.part` shell (or fails barren).
/// Every yt-dlp fake answers the impersonation probe the way the real binary
/// does: `--list-impersonate-targets` is recognized and exits immediately.
/// Fakes have no curl_cffi, so the faithful answer is an empty table (exit 0,
/// no output), which the probe reads as unsupported. Without this the probe
/// would run the fake's main behavior — sleeps, spawned descendants, stray
/// files — and burn its whole timeout before the test's real spawn.
fn probe_guard(script: &str) -> String {
    script.replacen(
        "#!/bin/sh\n",
        "#!/bin/sh\nif [ \"$1\" = \"--list-impersonate-targets\" ]; then exit 0; fi\n",
        1,
    )
}

fn fake_ytdlp_live(dir: &std::path::Path, fail: bool) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-live");
    std::fs::write(
        &bin,
        probe_guard(if fail {
            "#!/bin/sh\necho \"ERROR: [Video] 1: Got error 404\" >&2\nexit 1\n"
        } else {
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo "[Grab];downloading;3;100;100;1000;5"
printf 'tsbytes' > "$out.part"
exit 0
"#
        }),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Fake yt-dlp for a recorder that dies mid-capture: writes a partial `.part`
/// shell, prints yt-dlp's error line followed by its traceback, exits nonzero.
fn fake_ytdlp_live_crash(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-live-crash");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo "[Grab];downloading;3;100;100;1000;5"
printf 'tsbytes' > "$out.part"
echo "ERROR: ffmpeg exited with code 183" >&2
echo '  File "yt_dlp/YoutubeDL.py", line 1092, in trouble' >&2
exit 1
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Fake ffmpeg remux: copies its `-i` input to the trailing output.
fn fake_ffmpeg_copy(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ffmpeg-copy");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
input=""
prev=""
last=""
for a in "$@"; do
    if [ "$prev" = "-i" ]; then input="$a"; fi
    prev="$a"
    last="$a"
done
cat "$input" > "$last"
exit 0
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn live_capture_adopts_part_and_remuxes() {
    let dir = std::env::temp_dir().join(format!("grab-fakelive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live(&dir, false);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    // Force the probe-info temp through the runner: it must be private scratch,
    // never a file beside the finished download.
    job.info_json = Some(serde_json::json!({"id": "grabtest"}));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    // Natural end with a `.part` shell: adopted, remuxed, delivered.
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"tsbytes");
    // The download dir holds only the payload and the test's fake binaries:
    // manifest and probe JSON are bookkeeping, kept in the state/runtime roots.
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".json"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "JSON left in the download dir: {leftovers:?}"
    );
    assert!(
        read_manifest(&staging, job.item_id).is_none(),
        "delivered live row kept its resume manifest"
    );
    assert!(
        !dir.join("v.1.mp4.part").exists(),
        "capture shell must not leak beside the finished file"
    );
    // The row must leave Resolving the moment capture starts.
    let phases: Vec<String> = {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let crate::engine_msg::EngineMsg::Phase(p) = msg {
                out.push(p);
            }
        }
        out
    };
    assert!(
        phases.iter().any(|p| p.contains("Recording")),
        "phases seen: {phases:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_capture_empty_fails_with_detail() {
    let dir = std::env::temp_dir().join(format!("grab-fakelive-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live(&dir, true);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    match res {
        Err(e) => assert!(e.to_string().contains("404"), "yt-dlp line surfaces: {e}"),
        ok => panic!("expected failure, got {ok:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_capture_crash_fails_instead_of_adopting() {
    // A recorder that exits nonzero on its own must fail the row with yt-dlp's
    // error line — adopting its partial as Finished claims a capture that never ran.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live_crash(&dir);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    match res {
        Err(e) => assert!(
            e.to_string().contains("ffmpeg exited with code 183"),
            "yt-dlp's error line surfaces, not the traceback: {e}"
        ),
        ok => panic!("expected failure, got {ok:?}"),
    }
    assert!(!job.dest.exists(), "crashed partial must not deliver");
    assert!(
        dir.join("v.1.mp4.part").exists(),
        "raw shell kept for salvage, hidden in staging"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp for an abortable capture: records a partial, writes the `.ytdl` state file, then sleeps until killed.
fn fake_ytdlp_slow(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-slow");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo "[Grab];downloading;1;100;100;1000;5"
printf 'partial' > "$out.part"
printf '{"downloader": {"current_fragment": {"index": 0}}}' > "$out.ytdl"
sleep 60
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn live_capture_stale_staging_never_adopts() {
    // Crashed-run leftovers are wiped first, so a barren run fails instead of delivering stale bytes.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(dir.join("v.1.mp4.part"), b"stale").unwrap();
    let fake_yt = fake_ytdlp_live(&dir, true);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    assert!(res.is_err(), "barren run must fail, got {res:?}");
    assert!(!job.dest.exists(), "stale bytes must not deliver");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_capture_refuses_existing_dest() {
    // Overwrite pre-flight: a finished file at dest refuses before recording; the row fails Parabolic-style.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-ow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live(&dir, false);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    std::fs::write(&job.dest, b"already").unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    match res {
        Err(e) => assert_eq!(e.to_string(), crate::engine_msg::DEST_EXISTS, "{e}"),
        ok => panic!("expected pre-flight refusal, got {ok:?}"),
    }
    assert!(
        !dir.join("v.1.mp4.part").exists(),
        "no capture shell: the fake must never have run"
    );
    let prefix = format!("grab-{}-", job.item_id);
    assert!(
        !std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e
                .file_name()
                .to_str()
                .map(|n| n.starts_with(&prefix))
                .unwrap_or(false)),
        "staging untouched by the refusal"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_capture_refusal_reclaims_stale_scratch() {
    // Crashed stem's shell would never be swept again (requeue uses a fresh name): the refusal is the last chance to reclaim it.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-reclaim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    std::fs::write(&job.dest, b"already").unwrap();
    // Stale shell is beside the dest (dest_part_path), not in the staging subdir.
    std::fs::write(dir.join("v.1.mp4.part"), b"crashed").unwrap();
    std::fs::write(dir.join("v.1.mp4.ytdl"), b"fragment-3").unwrap();
    let fake_yt = fake_ytdlp_live(&dir, false);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.join("staging");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    match res {
        Err(e) => assert_eq!(e.to_string(), crate::engine_msg::DEST_EXISTS, "{e}"),
        ok => panic!("expected pre-flight refusal, got {ok:?}"),
    }
    assert_eq!(
        std::fs::read(&job.dest).unwrap(),
        b"already",
        "the finished file at dest must never be touched by a parts sweep"
    );
    // The crashed run's shell and state file SURVIVE: without a manifest or
    // marker, `v.1.mp4.part` is indistinguishable from a user's own file.
    // Deletion requires certainty; ID reuse is prevented by staging_occupied.
    assert!(
        dir.join("v.1.mp4.part").exists(),
        "ambiguous id-in-name sidecar must not be pattern-deleted"
    );
    assert!(
        dir.join("v.1.mp4.ytdl").exists(),
        "ambiguous id-in-name state file must not be pattern-deleted"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_capture_abort_adopts_partial() {
    // User stop mid-capture: recorded partial is adopted and remuxed, row completes Done.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-abort-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_slow(&dir);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let res = crate::runtime::tokio_rt().block_on(async {
        let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
        // Id-in-name scheme: v.1.mp4.ytdl in dest dir
        let state = dir.join("v.1.mp4.ytdl");
        let seen = dir.join("abort-saw-state");
        tokio::spawn(async move {
            // Wait for the state file before stopping: a fixed sleep would race and pass vacuously.
            let mut observed = false;
            for _ in 0..200 {
                if state.exists() {
                    observed = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            if observed {
                std::fs::write(&seen, b"1").ok();
            }
            let _ = abort_tx.send(crate::video::StopIntent::Finish);
        });
        run_live_ytdlp(
            &YtdlpAttemptContext {
                youtube_bin: &fake_yt,
                ffmpeg_bin: &fake_ff,
                staging: &staging,
                gate: &AttemptGate::new(),
                timeout: std::time::Duration::from_secs(30),
                tx,
                playlist_index: None,
            },
            &job,
            "https://youtu.be/grabtest",
            "h1080",
            abort_rx,
        )
        .await
    });
    assert!(
        matches!(res, Ok(Some(_))),
        "abort must complete Done, got {res:?}"
    );
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"partial");
    // The fixture must really have produced the state file, or the sweep assertion passes vacuously.
    assert!(
        dir.join("abort-saw-state").exists(),
        "fixture never wrote the .ytdl before the abort: test is vacuous"
    );
    // A killed yt-dlp never removes its `.ytdl` file, so the post-capture sweep owns it.
    assert!(
        !dir.join("v.1.mp4.ytdl").exists(),
        "killed capture left its .ytdl state file behind"
    );
    assert!(
        !dir.join("v.1.mp4.part").exists(),
        "killed capture left its .part shell behind"
    );
    assert!(
        !dir.join("v.1.mp4.part").exists(),
        "capture shell must not leak beside the finished file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp that records `.part` + `.ytdl` and exits cleanly (the sweep must own the stranded state either way).
fn fake_ytdlp_live_with_state(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-live-state");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo "[Grab];downloading;8;100;100;1000;5"
printf 'recorded' > "$out.part"
printf '{"downloader": {"current_fragment": {"index": 7}}}' > "$out.ytdl"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Fake ffmpeg that fails, optionally after writing a partial output (which the non-recursive sweep must remove itself).
fn fake_ffmpeg_fail(dir: &std::path::Path, partial: bool) -> std::path::PathBuf {
    let bin = dir.join("fake-ffmpeg-fail");
    let body = if partial {
        r#"#!/bin/sh
last=""
for a in "$@"; do last="$a"; done
printf 'partial-remux' > "$last"
echo "ffmpeg: gave up halfway" >&2
exit 1
"#
    } else {
        "#!/bin/sh\necho \"ffmpeg: nope\" >&2\nexit 1\n"
    };
    std::fs::write(&bin, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn live_capture_remux_failure_sweeps_state_but_keeps_recording() {
    // Failed remux keeps the shell (only copy for salvage) but drops the `.ytdl` scratch.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-remuxfail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live_with_state(&dir);
    let fake_ff = fake_ffmpeg_fail(&dir, true);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    assert!(res.is_err(), "failed remux must fail the row, got {res:?}");
    assert!(
        res.unwrap_err().to_string().contains("recording kept in"),
        "the failure must name where the salvaged recording lives"
    );
    assert!(
        !dir.join("v.1.mp4.ytdl").exists(),
        "failed remux left its .ytdl state file behind"
    );
    assert_eq!(
        std::fs::read(dir.join("v.1.mp4.part")).unwrap(),
        b"recorded",
        "the recording is the only copy: it must survive a failed remux"
    );
    assert!(!job.dest.exists(), "no file is delivered on a failed remux");
    // A failed ffmpeg can leave a partial `final.<n>.mp4`: worthless, and the non-recursive sweep must remove it.
    // Staging itself survives: it now holds the salvaged shell.
    // Filter out the fake binaries and the manifest: the staging dir also holds test fixtures.
    let mut names: Vec<_> = std::fs::read_dir(&staging)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with("fake-") && !n.ends_with(".manifest.json"))
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["v.1.mp4.part"],
        "staging must hold only the salvaged shell after a failed remux"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp that records nothing but still writes a state file (barren exit must not strand it).
fn fake_ytdlp_live_barren_with_state(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-live-barren-state");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
printf '{"downloader": {"current_fragment": {"index": 0}}}' > "$out.ytdl"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn live_capture_barren_start_sweeps_state_file() {
    // Barren run records nothing: the state file must not outlive the row.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-barren-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live_barren_with_state(&dir);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    assert!(res.is_err(), "barren run must fail, got {res:?}");
    assert!(
        !dir.join("v.1.mp4.ytdl").exists(),
        "barren run left its .ytdl state file behind"
    );
    assert!(!job.dest.exists(), "no file is delivered from a barren run");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn a_discard_signal_reaps_the_whole_recorder_group_and_delivers_nothing() {
    // Real runner: assert the full nested result and both leader + descendant, not just the timeout or leader.
    let dir = std::env::temp_dir().join(format!("grab-discardreal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live_abortable(&dir);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let dest = job.dest.clone();
    let pidfile = dir.join("recorder-pid");
    let childpid_file = dir.join("recorder-child-pid");

    let task = crate::runtime::tokio_rt().spawn({
        let staging = staging.clone();
        let pidfile = pidfile.clone();
        async move {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
            // Discard only once the recorder is genuinely up, so this
            // cannot pass by taking a stop-before-start path.
            tokio::spawn(async move {
                for _ in 0..500 {
                    if pidfile.exists() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let _ = stop_tx.send(StopIntent::Discard);
            });
            run_live_ytdlp(
                &YtdlpAttemptContext {
                    youtube_bin: &fake_yt,
                    ffmpeg_bin: &fake_ff,
                    staging: &staging,
                    gate: &AttemptGate::new(),
                    timeout: std::time::Duration::from_secs(600),
                    tx,
                    playlist_index: None,
                },
                &job,
                "https://youtu.be/grabtest",
                "h1080",
                stop_rx,
            )
            .await
        }
    });

    let leader = read_pid(&pidfile);
    let mut cleanup = GroupCleanup(Some(leader));
    // Assert the full nested result: inner Err/JoinError must fail here, not read as a timeout.
    let outcome = crate::runtime::tokio_rt()
        .block_on(async { tokio::time::timeout(std::time::Duration::from_secs(30), task).await });
    let inner = outcome
        .expect(
            "the discard signal did not end the capture: it only finished \
                 because the wait timed out",
        )
        .expect("the capture task itself was cancelled or panicked");
    assert!(
        matches!(inner, Ok(None)),
        "a discarded capture must report no delivery, got {inner:?}"
    );
    assert!(
        !dest.exists(),
        "a discarded live capture was delivered: the row is gone, so a file \
         at the destination would have no row to belong to"
    );

    let descendant = crate::runtime::tokio_rt().block_on(async {
        for _ in 0..200 {
            if childpid_file.exists() {
                return read_pid(&childpid_file);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        libc::pid_t::from(0)
    });
    assert_ne!(
        descendant, 0,
        "the fixture never reported its descendant, so this cannot prove the \
         whole group died"
    );
    // Oracle is "can no longer execute": SIGKILLed processes stay visible as zombies until reaped. A zombie is dead.
    let mut leader_dead = false;
    let mut descendant_dead = false;
    crate::runtime::tokio_rt().block_on(async {
        for _ in 0..500 {
            leader_dead = !still_running(leader);
            descendant_dead = !still_running(descendant);
            if leader_dead && descendant_dead {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    });
    assert!(
        leader_dead,
        "the recorder (pid {leader}) can still run after a discard"
    );
    assert!(
        descendant_dead,
        "the recorder's descendant (pid {descendant}) can still run: only the \
         direct child was killed, so an ffmpeg would be orphaned"
    );
    cleanup.disarm();
    drop(cleanup);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake ffmpeg that blocks until the test releases the remux. The release file is the ordering guarantee a sleep can't give.
fn fake_ffmpeg_release_signalled(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ffmpeg-release-signalled");
    let marker = dir.join("ffmpeg-started");
    let release = dir.join("ffmpeg-release");
    std::fs::write(
        &bin,
        format!(
            r#"#!/bin/sh
input=""
prev=""
last=""
for a in "$@"; do
    if [ "$prev" = "-i" ]; then input="$a"; fi
    prev="$a"
    last="$a"
done
: > '{}'
while [ ! -e '{}' ]; do sleep 0.05; done
cat "$input" > "$last"
exit 0
"#,
            marker.display(),
            release.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn a_discard_that_lands_mid_remux_still_delivers_nothing() {
    // Removal during remux must claim the gate: the stop prompt sits unread, so only the pre-rename commit arbitrates delivery.
    let dir = std::env::temp_dir().join(format!("grab-discardremux-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // A recorder that finishes on its own, so the discard lands after the select.
    let fake_yt = fake_ytdlp_live(&dir, false);
    let fake_ff = fake_ffmpeg_release_signalled(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let dest = job.dest.clone();
    let marker = dir.join("ffmpeg-started");
    let release = dir.join("ffmpeg-release");
    let gate = AttemptGate::new();

    let task = crate::runtime::tokio_rt().spawn({
        let staging = staging.clone();
        let marker = marker.clone();
        let release = release.clone();
        let gate = std::sync::Arc::clone(&gate);
        async move {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
            tokio::spawn({
                let gate = std::sync::Arc::clone(&gate);
                async move {
                    for _ in 0..500 {
                        if marker.exists() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    let _ = stop_tx.send(StopIntent::Discard);
                    // The prompt is unread this late, so only the gate claim stops delivery.
                    let _ = gate.discard();
                    // Unblock only after the discard, so the removal provably landed mid-remux.
                    let _ = std::fs::write(&release, b"release");
                }
            });
            run_live_ytdlp(
                &YtdlpAttemptContext {
                    youtube_bin: &fake_yt,
                    ffmpeg_bin: &fake_ff,
                    staging: &staging,
                    gate: &gate,
                    timeout: std::time::Duration::from_secs(60),
                    tx,
                    playlist_index: None,
                },
                &job,
                "https://youtu.be/grabtest",
                "h1080",
                stop_rx,
            )
            .await
        }
    });

    let inner = crate::runtime::tokio_rt()
        .block_on(async { tokio::time::timeout(std::time::Duration::from_secs(30), task).await })
        .expect("the run never finished")
        .expect("the task was cancelled or panicked");
    assert!(
        matches!(inner, Ok(None)),
        "a capture discarded during its remux must report no delivery, got {inner:?}"
    );
    assert!(
        !dest.exists(),
        "a removal that landed mid-remux still delivered: the gate was \
         never claimed, so the commit went ahead"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_non_live_sweep_keeps_a_live_recordings_remux() {
    // A rerouted retry shares staging with the live path: the finishing leg must step around the unplaceable recording (#178).
    let staging = std::env::temp_dir().join(format!("grab-sweepscope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).unwrap();
    // Scratch the finishing leg owns (item 42), and a recording it does not (item 99).
    std::fs::write(staging.join(".grab-42-manifest.json"), b"{}").unwrap();
    std::fs::write(staging.join("grab-42-video.f137.mp4"), b"part").unwrap();
    std::fs::write(staging.join("grab-99-final.1.mp4"), b"a live recording").unwrap();
    std::fs::write(staging.join("grab-99-final.1.mp4.lease"), b"").unwrap();
    std::fs::write(staging.join("unrelated.txt"), b"keep").unwrap();

    sweep_staging_preserving_recordings(&staging, 42);

    assert_eq!(
        std::fs::read(staging.join("grab-99-final.1.mp4")).unwrap(),
        b"a live recording",
        "a non-live leg destroyed a live attempt's completed remux"
    );
    assert!(
        staging.join("grab-99-final.1.mp4.lease").exists(),
        "the lease marks a claimed remux slot and must survive with it"
    );
    assert!(
        !staging.join(".grab-42-manifest.json").exists(),
        "the finishing leg's manifest was reclaimed"
    );
    // Under manifest-only cleanup, the video file without a valid manifest
    // staging_name is preserved (no ownership proof).
    assert!(
        staging.join("grab-42-video.f137.mp4").exists(),
        "manifest-less scratch is preserved (safe)"
    );
    assert!(
        staging.join("unrelated.txt").exists(),
        "unrelated files are never touched"
    );
    assert!(
        staging.exists(),
        "the dest dir is never removed, even when empty of staging files"
    );
    let _ = std::fs::remove_dir_all(&staging);
}

#[test]
fn sweep_never_touches_bystander_with_id_like_name() {
    // Regression: the old `.{id}.` substring match deleted user files like
    // `linux-5.4.0.tar.gz` (row id 4) or `v1.2.3.zip` (row id 2).
    // The sweep must use exact manifest names only.
    let staging = std::env::temp_dir().join(format!("grab-bystander-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).unwrap();
    // Bystanders that the old loose pattern would have deleted.
    std::fs::write(staging.join("linux-5.4.0.tar.gz"), b"kernel").unwrap();
    std::fs::write(staging.join("v1.2.3.zip"), b"release").unwrap();
    std::fs::write(staging.join("x.4.y"), b"bystander").unwrap();
    // Our own staging (item 4) with a manifest tracking the exact name.
    let manifest = crate::video_staging::VideoManifest {
        page_url: "https://example.com".into(),
        quality: "720p".into(),
        video_format_id: None,
        video_ext: "mp4".into(),
        audio_format_id: String::new(),
        audio_ext: String::new(),
        final_bytes: None,
        staging_name: Some("My Video.mp4".into()),
        staging_prefix: None,
        dest_dir: Some(staging.clone()),
    };
    let manifest_file = manifest_path(&staging, 4);
    std::fs::create_dir_all(manifest_file.parent().unwrap()).unwrap();
    std::fs::write(&manifest_file, serde_json::to_string(&manifest).unwrap()).unwrap();
    std::fs::write(staging.join("My Video.mp4.part"), b"partial").unwrap();

    sweep_staging_preserving_recordings(&staging, 4);

    // Bystanders survive.
    assert_eq!(
        std::fs::read(staging.join("linux-5.4.0.tar.gz")).unwrap(),
        b"kernel"
    );
    assert_eq!(
        std::fs::read(staging.join("v1.2.3.zip")).unwrap(),
        b"release"
    );
    assert_eq!(std::fs::read(staging.join("x.4.y")).unwrap(), b"bystander");
    // Our staging is reclaimed.
    assert!(!staging.join("My Video.mp4.part").exists());
    assert!(!manifest_file.exists());
    let _ = std::fs::remove_dir_all(&staging);
}

#[test]
fn hls_sweep_is_item_scoped() {
    // Staging is the user's destination dir: row 1's manifest sweep must
    // reclaim only row 1's HLS namespace, never row 2's parts or a user file
    // that merely looks like HLS scratch.
    let staging = std::env::temp_dir().join(format!("grab-hls-owner-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).unwrap();
    let dest = staging.join("Clip.mp4");
    let mine = dest_part_path(&hls_part_dest(&dest, 1), "hls", "mp4");
    let theirs = dest_part_path(&hls_part_dest(&dest, 2), "hls", "mp4");
    let legacy_user = staging.join("Clip.hls.backup.mp4");
    std::fs::write(&mine, b"row 1").unwrap();
    std::fs::write(&theirs, b"row 2").unwrap();
    std::fs::write(&legacy_user, b"user data").unwrap();
    for id in [1u64, 2] {
        let manifest = VideoManifest {
            page_url: "https://example.com".into(),
            quality: "720p".into(),
            video_format_id: Some("h1080".into()),
            video_ext: String::new(),
            audio_format_id: String::new(),
            audio_ext: String::new(),
            final_bytes: None,
            staging_name: None,
            staging_prefix: Some(hls_staging_prefix(&dest, id)),
            dest_dir: Some(staging.clone()),
        };
        let manifest_file = manifest_path(&staging, id);
        std::fs::create_dir_all(manifest_file.parent().unwrap()).unwrap();
        std::fs::write(&manifest_file, serde_json::to_string(&manifest).unwrap()).unwrap();
    }

    sweep_staging_preserving_recordings(&staging, 1);

    assert!(!mine.exists(), "row 1's own HLS part must be reclaimed");
    assert!(theirs.exists(), "row 2's HLS part belongs to row 2");
    assert!(legacy_user.exists(), "a user file is not HLS scratch");
    let _ = std::fs::remove_dir_all(&staging);
}

#[test]
fn legacy_hls_manifest_prefix_is_reclaimed_before_rescoping() {
    // Pre-upgrade parts sit under the shared `{stem}.hls.` prefix, owned only
    // by the old manifest. Rewriting the manifest must not orphan them.
    let staging = std::env::temp_dir().join(format!("grab-hls-legacy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).unwrap();
    let dest = staging.join("Clip.mp4");
    let legacy = staging.join("Clip.hls.mp4");
    let other = staging.join("Clip.2.hls.mp4");
    std::fs::write(&legacy, b"pre-upgrade").unwrap();
    std::fs::write(&other, b"another row").unwrap();
    let manifest = VideoManifest {
        page_url: "https://example.com".into(),
        quality: "720p".into(),
        video_format_id: Some("h1080".into()),
        video_ext: String::new(),
        audio_format_id: String::new(),
        audio_ext: String::new(),
        final_bytes: None,
        staging_name: None,
        staging_prefix: Some("Clip.hls.".to_string()),
        dest_dir: Some(staging.clone()),
    };
    let manifest_file = manifest_path(&staging, 1);
    std::fs::create_dir_all(manifest_file.parent().unwrap()).unwrap();
    std::fs::write(&manifest_file, serde_json::to_string(&manifest).unwrap()).unwrap();

    assert!(hls_manifest_has_legacy_prefix(&staging, 1, &dest));
    clean_staging_files(&staging, 1);

    assert!(!legacy.exists(), "pre-upgrade HLS parts must be reclaimed");
    assert!(other.exists(), "another row's namespace is untouched");
    assert!(!manifest_file.exists(), "the spent manifest is removed");
    let _ = std::fs::remove_dir_all(&staging);
}

#[test]
fn a_crashed_remux_leaves_only_a_partial_and_it_is_reclaimable() {
    // A remux writes `final.<id>.<n>.<ext>.part` and renames only on success, so a row's own partials are sweepable by construction once their lease shows they were ours.
    let dir = std::env::temp_dir().join(format!("grab-partialremux-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("final.7.1.mp4.part"), b"half a remux").unwrap();
    std::fs::write(staging.join("final.7.1.mp4.lease"), b"").unwrap();
    std::fs::write(staging.join("final.7.2.mp4"), b"a completed recording").unwrap();
    std::fs::write(staging.join("final.7.2.mp4.lease"), b"").unwrap();
    std::fs::write(staging.join("manifest.json"), b"{}").unwrap();

    sweep_partial_remuxes(&staging, 7);

    assert!(
        !staging.join("final.7.1.mp4.part").exists(),
        "a partial remux from a crashed attempt was not reclaimed"
    );
    assert!(
        !staging.join("final.7.1.mp4.lease").exists(),
        "the reclaimed partial's lease was left behind"
    );
    assert_eq!(
        std::fs::read(staging.join("final.7.2.mp4")).unwrap(),
        b"a completed recording",
        "bounded retention must never cost a completed recording -- that is \
         the whole reason the partial is named differently"
    );
    assert!(staging.join("final.7.2.mp4.lease").exists(), "lease lost");
    assert!(
        staging.join("manifest.json").exists(),
        "this sweep is only about partials; other scratch is the finishing \
         leg's business"
    );
    // A file that merely contains "part" is not a partial remux.
    std::fs::write(staging.join("final.7.3.partial.mp4"), b"not a partial").unwrap();
    sweep_partial_remuxes(&staging, 7);
    assert!(
        staging.join("final.7.3.partial.mp4").exists(),
        "the sweep matched a name that is not a partial remux"
    );
    // Another row's partial is never ours to reclaim, lease or not.
    std::fs::write(staging.join("final.8.1.mp4.part"), b"a neighbour's remux").unwrap();
    std::fs::write(staging.join("final.8.1.mp4.lease"), b"").unwrap();
    // A partial with no lease has no proof it was Grab's scratch: keep it.
    std::fs::write(
        staging.join("final.7.4.mp4.part"),
        b"no lease, not provably ours",
    )
    .unwrap();
    sweep_partial_remuxes(&staging, 7);
    assert!(
        staging.join("final.8.1.mp4.part").exists(),
        "a sweep for one row reclaimed another row's remux"
    );
    assert!(
        staging.join("final.7.4.mp4.part").exists(),
        "a partial with no lease was deleted on a guess"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_bsf_remux_retries_bare_over_its_own_partial() {
    // The first attempt can leave a partial output behind; the bare retry must still run.
    let dir = std::env::temp_dir().join(format!("grab-remuxbsf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("v.1.mp4.part");
    std::fs::write(&src, b"recorded").unwrap();
    let final_tmp = dir.join("final.1.mp4");
    let marker = dir.join("first-ran");
    let bin = dir.join("fake-ffmpeg-bsf-then-ok");
    let script = r#"#!/bin/sh
input=""
prev=""
last=""
for a in "$@"; do
    if [ "$prev" = "-i" ]; then input="$a"; fi
    prev="$a"
    last="$a"
done
if [ ! -f "MARKER" ]; then
    touch "MARKER"
    printf 'partial' > "$last"
    echo "ffmpeg: first attempt failed" >&2
    exit 1
fi
cat "$input" > "$last"
exit 0
"#;
    let script = script.replace("MARKER", &marker.display().to_string());
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let gate = crate::video::AttemptGate::new();
    let res = crate::runtime::tokio_rt().block_on(remux_live_capture(
        &bin,
        &src,
        &final_tmp,
        false,
        std::time::Duration::from_secs(30),
        "https://x.com/watch?v=abc123",
        &gate,
    ));
    assert!(
        res.is_ok(),
        "the bare retry never ran; the failed attempt's partial blocked it: {res:?}"
    );
    assert_eq!(std::fs::read(&final_tmp).unwrap(), b"recorded");
    assert!(!dir.join("final.1.mp4.part").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_successful_live_remux_is_only_named_final_once_ffmpeg_succeeds() {
    // The rename is the mechanism: until then the file is a sweepable `.part`.
    let dir = std::env::temp_dir().join(format!("grab-remuxrename-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("v.1.mp4.part");
    std::fs::write(&src, b"recorded").unwrap();
    let final_tmp = dir.join("final.1.mp4");
    let fake_ff = fake_ffmpeg_copy(&dir);

    let gate = crate::video::AttemptGate::new();
    let res = crate::runtime::tokio_rt().block_on(remux_live_capture(
        &fake_ff,
        &src,
        &final_tmp,
        false,
        std::time::Duration::from_secs(30),
        "https://x.com/watch?v=abc123",
        &gate,
    ));
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(
        std::fs::read(&final_tmp).unwrap(),
        b"recorded",
        "a successful remux must land under its final name"
    );
    assert!(
        !dir.join("final.1.mp4.part").exists(),
        "the partial was left behind after the rename"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_live_capture_in_flight_keeps_its_destination_stem_reserved() {
    // #179 overlap: the recorder's shell reserves the stem until teardown, so a new row can't claim the filename.
    let dir = std::env::temp_dir().join(format!("grab-stemreserve-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("v.mp4");
    // The name a live capture actually writes beside the destination.
    let shell = dest_part_path(&dest, "live", "mp4").with_extension("mp4.part");
    std::fs::write(&shell, b"recording").unwrap();

    let names = dir_file_names(&dir);
    assert!(
        stem_reserved_in(&names, "v"),
        "intake could claim the stem while a live capture is still writing to \
         it, so a new row would land on the same filename"
    );
    assert!(
        !stem_reserved_in(&names, "other"),
        "an unrelated stem must still be claimable"
    );

    // Unowned destination-side files are intentionally not swept by filename
    // pattern: without an ownership record, cleanup cannot prove they belong
    // to this capture. The active-looking file therefore remains reserved.
    assert!(
        stem_reserved_in(&names, "v"),
        "an unowned part-like file must remain untouched"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_live_remux_leaves_no_partial_behind() {
    // A failure must leave no half-written file that looks like a recording.
    let dir = std::env::temp_dir().join(format!("grab-remuxfail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("v.1.mp4.part");
    std::fs::write(&src, b"recorded").unwrap();
    let final_tmp = dir.join("final.1.mp4");
    let fake_ff = fake_ffmpeg_fail(&dir, true);

    let gate = crate::video::AttemptGate::new();
    let res = crate::runtime::tokio_rt().block_on(remux_live_capture(
        &fake_ff,
        &src,
        &final_tmp,
        false,
        std::time::Duration::from_secs(30),
        "https://x.com/watch?v=abc123",
        &gate,
    ));
    assert!(res.is_err(), "the remux must fail");
    assert!(
        !final_tmp.exists(),
        "a failed remux published a file under the name a completed \
         recording would take"
    );
    assert!(
        !dir.join("final.1.mp4.part").exists(),
        "a failed remux left a partial behind for a later sweep to clean"
    );
    assert_eq!(
        std::fs::read(&src).unwrap(),
        b"recorded",
        "the raw capture was taken"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake recorder that writes a caller-chosen payload, so two attempts on the same row can be told apart.
#[test]
fn a_remux_slot_is_claimed_exactly_once() {
    // Scan-then-claim races: the lease makes the slot claim atomic.
    let dir = std::env::temp_dir().join(format!("grab-remuxslot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let first = reserve_remux_temp(&staging, 7, "mp4").unwrap();
    assert_eq!(first.file_name().unwrap(), "final.7.1.mp4");
    assert!(
        first.with_extension("mp4.lease").exists(),
        "the slot must be claimed with a lease, not merely observed free"
    );

    // A second claim cannot land on the same slot, even without a temp file yet.
    let second = reserve_remux_temp(&staging, 7, "mp4").unwrap();
    assert_eq!(second.file_name().unwrap(), "final.7.2.mp4");
    assert_ne!(second, first, "two claims shared one remux slot");

    // An occupied temp is skipped too, not just an occupied lease.
    crate::runtime::tokio_rt().block_on(release_remux_lease(&first));
    std::fs::write(&first, b"an earlier recording").unwrap();
    let third = reserve_remux_temp(&staging, 7, "mp4").unwrap();
    assert_eq!(
        third.file_name().unwrap(),
        "final.7.3.mp4",
        "an existing completed remux must never be handed out as a new slot"
    );

    // A stray partial occupies its slot as well.
    std::fs::write(staging.join("final.7.4.mp4.part"), b"leftover").unwrap();
    let fifth = reserve_remux_temp(&staging, 7, "mp4").unwrap();
    assert_eq!(
        fifth.file_name().unwrap(),
        "final.7.5.mp4",
        "a slot with a stray partial was handed out"
    );

    // Slots are namespaced by row: another row starts at 1 and never collides.
    let other = reserve_remux_temp(&staging, 8, "mp4").unwrap();
    assert_eq!(other.file_name().unwrap(), "final.8.1.mp4");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_sweep_never_removes_another_attempts_remux() {
    // A failing attempt must not sweep an earlier attempt's completed remux (the only copy).
    let base = std::env::temp_dir().join(format!("grab-othersremux-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("dest");
    let staging = base.join("staging");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    let survivor = staging.join("final.1.mp4");
    std::fs::write(&survivor, b"earlier-attempt").unwrap();

    // A barren attempt records nothing, so it never reaches the remux.
    let fake_yt = fake_ytdlp_live_barren_with_state(&dir);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_a, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    assert!(res.is_err(), "a barren attempt must fail the row");
    assert_eq!(
        std::fs::read(&survivor).unwrap(),
        b"earlier-attempt",
        "a failing attempt swept an earlier attempt's completed remux out of staging"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Fake yt-dlp for the live-edge retry: barren first attempt forces the downgrade; second records whether stale `.ytdl` survived.
fn fake_ytdlp_live_retry(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-live-retry");
    std::fs::write(
        &bin,
        probe_guard(&format!(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
n=0
[ -f '{count}' ] && n=$(cat '{count}')
n=$((n + 1))
printf '%s' "$n" > '{count}'
if [ "$n" = "1" ]; then
    printf 'fragment-3' > "$out.ytdl"
    exit 0
fi
if [ -f "$out.ytdl" ]; then
    printf 'stale' > '{marker}'
fi
printf 'recorded' > "$out.part"
exit 0
"#,
            count = dir.join("retry-count").display(),
            marker = dir.join("retry-saw-stale-state").display(),
        )),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn live_capture_retry_never_inherits_stale_state() {
    // A stale `.ytdl` would resume fragment 3 against a wiped shell: corrupt recording, not litter.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-retry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    job.live_from_start = true;
    let fake_yt = fake_ytdlp_live_retry(&dir);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.join("staging");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    assert!(
        matches!(res, Ok(Some(_))),
        "the live-edge retry must deliver, got {res:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("retry-count")).unwrap(),
        "2",
        "the barren from-start attempt must have been retried once"
    );
    assert!(
        !dir.join("retry-saw-stale-state").exists(),
        "the retry inherited a stale .ytdl and would have resumed a deleted shell"
    );
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"recorded");
    assert!(!dir.join("v.1.mp4.ytdl").exists(), "state must not survive");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake recorder that reports its pid, lays scratch, then blocks (aborting the owner simulates shutdown). Linux-only: needs procfs.
#[cfg(target_os = "linux")]
fn fake_ytdlp_live_abortable(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-live-abortable");
    std::fs::write(
        &bin,
        probe_guard(&format!(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
printf 'partial' > "$out.part"
printf '{{"downloader": {{}}}}' > "$out.ytdl"
# Report the group leader (this shell) and a descendant in the same
# group, so the test can prove the *group* died rather than just the
# leader. A direct-child-only kill passes a leader-only oracle.
# Ordering: the descendant is spawned and reported first, the leader
# pid last, so a waiter that sees the leader marker knows the
# descendant already exists.
sleep 600 &
printf '%s' "$!" > '{childpid}'
printf '%s' "$$" > '{pidfile}'
wait
exit 0
"#,
            pidfile = dir.join("recorder-pid").display(),
            childpid = dir.join("recorder-child-pid").display(),
        )),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Test-only group SIGKILL on drop, so a failing abort test leaves no long-running orphan.
/// Disarm once the group is gone, so no recycled PGID is signalled.
#[cfg(target_os = "linux")]
struct GroupCleanup(Option<libc::pid_t>);

#[cfg(target_os = "linux")]
impl GroupCleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(target_os = "linux")]
impl Drop for GroupCleanup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: this helper is constructed only with the leader PID of
            // a process group spawned by the current test.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
}

/// Whether a pid can still execute: in `/proc` and not a zombie. Zombies stay visible until reaped, so pid-existence is the wrong oracle.
/// Fails closed: only `NotFound` reads as dead, so missing procfs can't fake a kill.
#[cfg(target_os = "linux")]
fn still_running(pid: libc::pid_t) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // `comm` may contain spaces/parens, so state follows the last ')'.
        Ok(stat) => match stat.rsplit_once(')') {
            Some((_, rest)) => !rest.trim_start().starts_with('Z'),
            None => true,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Oracle check: an exited-but-unreaped zombie must read as dead (the condition that broke CI).
#[cfg(target_os = "linux")]
#[test]
fn an_unreaped_exited_child_reads_as_dead() {
    let mut child = std::process::Command::new("sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let pid = child.id() as libc::pid_t;
    // Poll for zombie state: a fixed sleep could mistake "not exited yet" for "dead".
    let mut state = None;
    for _ in 0..500 {
        state = scheduler_state(pid);
        if matches!(state, Some('Z')) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        state,
        Some('Z'),
        "the child should have exited and become a zombie, but its scheduler \
         state was {state:?} — the fixture is not reproducing the CI condition"
    );
    // The pid is still very much present: this is exactly what the old
    // pid-existence oracle asserted against, and why it failed in CI.
    // SAFETY: signal 0 checks existence and delivers nothing.
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "the zombie should still hold its pid, since nothing reaped it"
    );
    assert!(
        !still_running(pid),
        "a zombie can never run again and must not read as running"
    );
    let _ = child.wait();
}

/// Scheduler state from `/proc/<pid>/stat`, or `None` when gone/unreadable (only ever confirms a state, never infers one).
#[cfg(target_os = "linux")]
fn scheduler_state(pid: libc::pid_t) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // State follows the last ')' since comm may contain spaces/parens.
    let (_, rest) = stat.rsplit_once(')')?;
    rest.trim_start().chars().next()
}

/// Read a fixture-written pid, panicking if missing/malformed.
#[cfg(target_os = "linux")]
fn read_pid(path: &std::path::Path) -> libc::pid_t {
    for _ in 0..200 {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<libc::pid_t>()
        {
            return pid;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("{} never appeared or held a pid", path.display());
}

// Linux-gated: the zombie oracle needs /proc; elsewhere pid-existence can't tell them apart.
#[cfg(target_os = "linux")]
#[test]
fn aborting_a_live_capture_kills_the_recorder() {
    // Tokio doesn't kill a child on handle drop, so shutdown needs a Drop guard killing the whole group.
    let dir = std::env::temp_dir().join(format!("grab-abortlive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live_abortable(&dir);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let dest = job.dest.clone();
    let pidfile = dir.join("recorder-pid");

    let recorder = crate::runtime::tokio_rt().spawn({
        let staging_for_task = staging.clone();
        async move {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            // Never fires: the only way this ends is the abort below.
            let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
            // A long stall timeout so the capture cannot finish on its own.
            let _ = run_live_ytdlp(
                &YtdlpAttemptContext {
                    youtube_bin: &fake_yt,
                    ffmpeg_bin: &fake_ff,
                    staging: &staging_for_task,
                    gate: &AttemptGate::new(),
                    timeout: std::time::Duration::from_secs(600),
                    tx,
                    playlist_index: None,
                },
                &job,
                "https://youtu.be/grabtest",
                "h1080",
                abort_rx,
            )
            .await;
        }
    });

    // Wait until the fake is up before aborting: aborting a not-yet-spawned task passes vacuously. Both pids prove a group kill.
    let leader = read_pid(&pidfile);
    let mut cleanup = GroupCleanup(Some(leader));
    let childpid_file = dir.join("recorder-child-pid");
    let descendant = crate::runtime::tokio_rt().block_on(async {
        for _ in 0..200 {
            if childpid_file.exists() {
                return read_pid(&childpid_file);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the fake recorder never reported its descendant pid");
    });
    assert!(
        still_running(leader),
        "the recorder must be running before the abort"
    );
    assert!(
        still_running(descendant),
        "the fixture's descendant must be running before the abort"
    );

    recorder.abort();
    crate::runtime::tokio_rt().block_on(async {
        let _ = recorder.await;
    });

    // Poll both leader and descendant for "can no longer execute"; pid-absence is the wrong oracle (zombies stay visible).
    let mut leader_dead = false;
    let mut descendant_dead = false;
    crate::runtime::tokio_rt().block_on(async {
        for _ in 0..500 {
            leader_dead = !still_running(leader);
            descendant_dead = !still_running(descendant);
            if leader_dead && descendant_dead {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    });
    // Assert before disarming, so the guard still reaps the 600s fixture on failure.
    assert!(
        leader_dead,
        "the recorder (pid {leader}) can still run after the abort of its task: an \
         app shutdown would leave yt-dlp executing with no supervisor"
    );
    assert!(
        descendant_dead,
        "the recorder's descendant (pid {descendant}) can still run: only the \
         direct child was killed, so an ffmpeg would be orphaned on every shutdown"
    );
    // Both are dead, so release the PGID: nothing left to signal.
    cleanup.disarm();
    drop(cleanup);

    // File half: partial media is kept, scratch state must go, nothing is delivered.
    assert!(
        !dir.join("v.1.mp4.ytdl").exists(),
        "the abort left yt-dlp's state file behind: a later attempt would resume \
         fragment N against a shell Grab wipes first, producing a corrupt recording"
    );
    // Staging is NOT swept on abort: it may park a completed remux another attempt reuses.
    assert!(
        staging.exists(),
        "staging must be left alone on an abort: a blanket sweep would destroy a \
         parked completed remux from an earlier attempt"
    );
    assert_eq!(
        std::fs::read(dir.join("v.1.mp4.part")).unwrap(),
        b"partial",
        "the partial recording must not be destroyed by an involuntary shutdown"
    );
    assert!(
        !dest.exists(),
        "nothing is delivered from an aborted capture"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake recorder that stays blocked, so only the group kill under test can end it.
fn fake_sleeper(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-sleeper");
    std::fs::write(&bin, probe_guard("#!/bin/sh\nsleep 600\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[cfg(unix)]
#[test]
fn reap_child_reaps_the_signalled_child() {
    schema_env_once();
    // Signalling isn't reaping: an unreaped child lingers as a zombie holding its pid until waited on (ESRCH).
    let dir = std::env::temp_dir().join(format!("grab-fakesleeper-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sleeper = fake_sleeper(&dir);

    // Spawn inside the runtime: tokio's process API needs a reactor.
    let pid = crate::runtime::tokio_rt().block_on(async {
        let mut child = ytdlp_command(&sleeper).await.spawn().unwrap();
        let pid = child.id().expect("freshly spawned child has a pid") as libc::pid_t;
        let mut group = ProcessGroupGuard::new(&child);
        reap_child(&mut child, &mut group).await;
        assert!(
            child.id().is_none(),
            "the child was signalled but never waited on: its pid is still cached. \
             A SIGKILLed `sleep` exits at once, so the reap must have returned"
        );
        // reap_child disarms: the reaped PGID is no longer ours to signal.
        assert!(
            !group.is_armed(),
            "reap_child must disarm the group guard: the reaped leader's PGID \
             is no longer ours to signal"
        );
        pid
    });

    // Supplementary pid probe: corroboration only, not race-free (pid could recycle in the gap).
    // SAFETY: signal 0 only probes existence.
    let probe = unsafe { libc::kill(pid, 0) };
    assert_eq!(
        probe, -1,
        "the recorder is still in the process table: it was signalled but never reaped \
         (pid {pid} survived the kill)"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "the recorder's pid must be released, not left held by a zombie"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp for the stuck-full row: scripted wobble, then writes `-o` output and prints its path.
fn fake_ytdlp_hls_scripted(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls-scripted");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo '[Grab];downloading;1000000;2000000;2000000;NA;NA'
echo '[Grab];downloading;2000000;2000000;2000000;NA;NA'
echo '[Grab];downloading;2000000;100000000;100000000;NA;NA'
echo '[Grab];downloading;44000000;100000000;100000000;NA;NA'
echo '[Grab];downloading;46000000;40000000;40000000;NA;NA'
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
printf '%s\n' "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn hls_map_survives_estimate_wobble() {
    // Stuck-full regression: downward wobble must leave the bar at ~46%, not flood it.
    use crate::engine_msg::EngineMsg;
    let dir = std::env::temp_dir().join(format!("grab-fakehls-wobble-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_scripted(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    let mut last = (0u64, None);
    let mut segments = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        match msg {
            EngineMsg::Progress {
                downloaded, total, ..
            } => {
                last = (downloaded, total);
            }
            // HLS sends no bitmap traffic: bar and grid share one fraction.
            EngineMsg::SegmentsInit { .. } | EngineMsg::PieceDone(_) => {
                segments.push(());
            }
            _ => {}
        }
    }
    assert!(
        segments.is_empty(),
        "HLS must not emit SegmentsInit/PieceDone"
    );
    // Downward wobble must leave the bar at ~46%, not flood it: the last
    // Progress carries 46M of 100M (the collapse below downloaded bytes is
    // refused, so the denominator stays honest).
    assert_eq!(last, (46_000_000u64, Some(100_000_000u64)), "{last:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp modeling an HLS estimate that refines UP by less than 2x:
/// the grid is built for 640 MB, the download reaches 639.7 MB (grid nearly
/// full), then the total is refined to 1.1 GB. The grid must rebuild instead
/// of staying flood-lit at ~100% while the bar shows ~56%.
fn fake_ytdlp_hls_upward_wobble(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls-upwobble");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo '[Grab];downloading;1000000;640000000;640000000;NA;NA'
echo '[Grab];downloading;639700000;640000000;640000000;NA;NA'
echo '[Grab];downloading;639700000;1100000000;1100000000;NA;NA'
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
printf '%s\n' "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn hls_map_rebuilds_on_upward_wobble() {
    // Flood-lit regression: a refined-up total under 2x must move the
    // denominator; the bar tracks ~58% (639.7/1100 MB), never stuck
    // near-full on the stale total.
    use crate::engine_msg::EngineMsg;
    let dir = std::env::temp_dir().join(format!("grab-fakehls-upwobble-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_upward_wobble(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    let mut last = (0u64, None);
    let mut segments = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        match msg {
            EngineMsg::Progress {
                downloaded, total, ..
            } => {
                last = (downloaded, total);
            }
            // HLS sends no bitmap traffic: bar and grid share one fraction.
            EngineMsg::SegmentsInit { .. } | EngineMsg::PieceDone(_) => {
                segments.push(());
            }
            _ => {}
        }
    }
    assert!(
        segments.is_empty(),
        "HLS must not emit SegmentsInit/PieceDone"
    );
    // The 640 MB -> 1.1 GB refinement must move the denominator: the bar
    // tracks ~58% (639.7/1100 MB), never stuck near-full on the stale total.
    assert_eq!(last, (639_700_000u64, Some(1_100_000_000u64)), "{last:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp modeling an HLS estimate spike that collapses: the estimate
/// runs 640 MB -> 1.01 GB (spike) -> 533 MB (sharp downward revision, the
/// real shape captured from yt-dlp 2026.08.19). The sticky max must adopt
/// the correction instead of sizing the grid for the phantom 1 GB peak.
fn fake_ytdlp_hls_spike_collapse(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls-spikecollapse");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo '[Grab];downloading;1000000;NA;640000000;NA;NA'
echo '[Grab];downloading;18000000;NA;1013792256;NA;NA'
echo '[Grab];downloading;18500000;NA;533418666;NA;NA'
echo '[Grab];downloading;400000000;NA;533418666;NA;NA'
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
printf '%s\n' "$out"
exit 0
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn hls_map_adopts_estimate_collapse() {
    // Spike-collapse regression: after the 1.01 GB -> 533 MB revision the
    // denominator must adopt 533 MB; the bar must track ~75% (400/533 MB),
    // not stall at ~40% on the phantom 1 GB total.
    use crate::engine_msg::EngineMsg;
    let dir =
        std::env::temp_dir().join(format!("grab-fakehls-spikecollapse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_spike_collapse(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    let mut last = (0u64, None);
    let mut segments = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        match msg {
            EngineMsg::Progress {
                downloaded, total, ..
            } => {
                last = (downloaded, total);
            }
            // HLS sends no bitmap traffic: bar and grid share one fraction.
            EngineMsg::SegmentsInit { .. } | EngineMsg::PieceDone(_) => {
                segments.push(());
            }
            _ => {}
        }
    }
    assert!(
        segments.is_empty(),
        "HLS must not emit SegmentsInit/PieceDone"
    );
    // After the 1.01 GB -> 533 MB revision the bar must track ~75%
    // (400/533 MB), not stall at ~40% on the phantom peak.
    assert_eq!(last, (400_000_000u64, Some(533_418_666u64)), "{last:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp modeling a two-leg HLS download (Twitter shape): an 11 MB
/// video leg with per-leg-reset bytes, then a 400 KB audio leg. The bar must
/// move 96.5% -> 100% across the second leg instead of freezing at 100% when
/// it starts (M1) — and repeated leg-2 lines must not re-bank completed bytes.
fn fake_ytdlp_hls_two_legs(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls-two-legs");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo '[Grab];downloading;0;11000000;11000000;NA;NA'
echo '[Grab];downloading;5000000;11000000;11000000;NA;NA'
echo '[Grab];downloading;11000000;11000000;11000000;NA;NA'
echo '[Grab];finished;11000000;11000000;11000000;NA;NA'
echo '[Grab];downloading;0;400000;400000;NA;NA'
echo '[Grab];downloading;200000;400000;400000;NA;NA'
echo '[Grab];downloading;400000;400000;400000;NA;NA'
echo '[Grab];finished;400000;400000;400000;NA;NA'
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
printf '%s\n' "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn hls_progress_moves_through_second_leg() {
    // M1 regression: with sticky max accounting the first leg-2 Progress
    // reads (11M, 11M) — frozen at 100% for the whole audio leg. Sum-of-legs
    // must read (11M, 11.4M) = 96.5% and climb to (11.4M, 11.4M), with every
    // total staying within the two known legs (repeated boundary lines must
    // not re-bank completed bytes into ever-growing totals).
    use crate::engine_msg::EngineMsg;
    let dir = std::env::temp_dir().join(format!("grab-fakehls-twolegs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_two_legs(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    let mut seen = Vec::new();
    let mut segments = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        match msg {
            EngineMsg::Progress {
                downloaded, total, ..
            } => {
                seen.push((downloaded, total));
            }
            // HLS sends no bitmap traffic: bar and grid share one fraction.
            EngineMsg::SegmentsInit { .. } | EngineMsg::PieceDone(_) => {
                segments.push(());
            }
            _ => {}
        }
    }
    assert!(
        segments.is_empty(),
        "HLS must not emit SegmentsInit/PieceDone"
    );
    // The first leg-2 message carries the honest cumulative total: banked 11M
    // plus the 400KB leg, not the frozen (11M, 11M).
    let first_leg2 = seen
        .iter()
        .find(|(_, t)| *t == Some(11_400_000u64))
        .expect("leg 2 must introduce the 11.4M cumulative total");
    assert_eq!(
        first_leg2.0, 11_000_000u64,
        "leg 2 must start at banked 11M/11.4M (96.5%), not frozen 100%: {seen:?}"
    );
    // Completion lands exactly on the cumulative total.
    assert_eq!(
        seen.last(),
        Some(&(11_400_000u64, Some(11_400_000u64))),
        "{seen:?}"
    );
    // Bounded state: every total is one of the two known legs. Per-line
    // re-banking would explode totals past 11.4M within lines.
    for (_, t) in &seen {
        assert!(
            *t == Some(11_000_000u64) || *t == Some(11_400_000u64),
            "total escaped the known legs (re-banked?): {seen:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp modeling two similar-sized HLS legs: an 11 MB video leg then
/// a 9 MB audio leg. The `finished` lines are the authoritative boundary.
/// The bar must move 55% -> 100% across leg 2.
fn fake_ytdlp_hls_similar_legs(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls-similar-legs");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo '[Grab];downloading;0;11000000;11000000;NA;NA'
echo '[Grab];downloading;11000000;11000000;11000000;NA;NA'
echo '[Grab];finished;11000000;11000000;11000000;NA;NA'
echo '[Grab];downloading;0;9000000;9000000;NA;NA'
echo '[Grab];downloading;4500000;9000000;9000000;NA;NA'
echo '[Grab];downloading;9000000;9000000;9000000;NA;NA'
echo '[Grab];finished;9000000;9000000;9000000;NA;NA'
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
printf '%s\n' "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn hls_progress_moves_through_similar_sized_legs() {
    // Similar-size legs (11M + 9M): without `finished` banking the heuristic
    // misdetects the transition and the bar freezes at 100% for all of leg 2.
    // With `finished`, leg 2 must read (11M, 20M) = 55% climbing to 100%.
    use crate::engine_msg::EngineMsg;
    let dir = std::env::temp_dir().join(format!("grab-fakehls-similar-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_similar_legs(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    let mut seen = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let EngineMsg::Progress {
            downloaded, total, ..
        } = msg
        {
            seen.push((downloaded, total));
        }
    }
    // The first leg-2 message carries the cumulative total: banked 11M plus
    // the 9M leg = 20M, not the frozen (11M, 11M).
    let first_leg2 = seen
        .iter()
        .find(|(_, t)| *t == Some(20_000_000u64))
        .expect("leg 2 must introduce the 20M cumulative total: {seen:?}");
    assert_eq!(
        first_leg2.0, 11_000_000u64,
        "leg 2 must start at banked 11M/20M (55%), not frozen 100%: {seen:?}"
    );
    // Completion lands exactly on the cumulative total.
    assert_eq!(
        seen.last(),
        Some(&(20_000_000u64, Some(20_000_000u64))),
        "{seen:?}"
    );
    // Bounded state: every total is one of the two known legs.
    for (_, t) in &seen {
        assert!(
            *t == Some(11_000_000u64) || *t == Some(20_000_000u64),
            "total escaped the known legs (re-banked?): {seen:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp that prints one progress line then goes silent: the stall
/// watchdog must kill it instead of parking the row until a wall clock.
fn fake_ytdlp_hls_goes_silent(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls-silent");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
echo '[Grab];downloading;1000000;2000000;2000000;NA;NA'
sleep 30
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Fake yt-dlp that keeps talking: steady progress lines must keep resetting
/// the stall watchdog, so a slow-but-progressing download is never killed.
fn fake_ytdlp_hls_keeps_talking(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls-talking");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
i=0
while [ $i -lt 10 ]; do
    echo '[Grab];downloading;1000000;2000000;2000000;NA;NA'
    i=$((i+1))
    sleep 0.5
done
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
printf '%s\n' "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn hls_stall_watchdog_kills_silent_download() {
    // One progress line, then silence: the 2s stall budget must fail the
    // attempt with "stalled", not wait out a wall clock.
    let dir = std::env::temp_dir().join(format!("grab-hls-stall-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_goes_silent(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(2),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    let err = res.expect_err("silent yt-dlp should stall out");
    assert!(
        err.to_string().contains("stalled"),
        "expected a stall failure, got {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hls_stall_watchdog_spares_progressing_download() {
    // A line every 0.5s against a 2s stall budget: the attempt must survive
    // ~5s of "downloading" and finish normally.
    let dir = std::env::temp_dir().join(format!("grab-hls-talking-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_keeps_talking(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(2),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hls_stall_watchdog_spares_silent_merge() {
    // Merge marker on stdout, then ~4s of silence on both streams against a
    // 2s stall budget: yt-dlp captures ffmpeg's output instead of forwarding
    // it, so a real merge looks exactly like this. The attempt must survive
    // and finish normally instead of dying as `stalled`.
    let dir = std::env::temp_dir().join(format!("grab-hls-silmerge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_silent_merge(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(2),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp that emits a merge marker on stdout, then stays silent on both
/// streams (like a real merge: ffmpeg's output is captured, not forwarded),
/// then writes the output and exits 0.
fn fake_ytdlp_hls_silent_merge(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls-silmerge");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo '[Merger] Merging formats into "v.mp4"'
sleep 4
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
printf '%s\n' "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Fake yt-dlp for VOD HLS: logs argv, expands `%(ext)s`, writes bytes for discover.
fn fake_ytdlp_hls(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-hls");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo "$@" >> "$(dirname "$out").argv.log"
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn vod_hls_pins_planner_variant_id() {
    // Height-based selection, no pin.
    let dir = std::env::temp_dir().join(format!("grab-fakehls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls(&dir);
    let staging = dir.join("staging");
    let job = VideoJob {
        referer: None,
        item_id: 1,
        page_url: "https://x.com/u/status/1".into(),
        playlist_item_id: None,
        quality: "best".into(),
        audio_only: false,
        dest: dir.join("v.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: true,
        cookies_browser: "none".into(),
        login_config: None,
        login_password: None,
        subtitles: None,
        embed_subs: false,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: None,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let gate = AttemptGate::new();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &gate,
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"hlsbytes");
    assert!(
        gate.was_delivered(),
        "the HLS leg delivered a file without recording it: the orphan \
         finalizer would never know to reclaim it"
    );
    // Parts download beside the finished file, never into staging.
    let logged = std::fs::read_to_string(dir.with_extension("argv.log")).unwrap();
    assert!(
        logged.contains(&hls_staging_prefix(&job.dest, job.item_id)),
        "{logged}"
    );
    let f = logged
        .split_whitespace()
        .position(|a| a == "-f")
        .expect("has -f");
    assert_eq!(
        logged.split_whitespace().nth(f + 1).expect("spec"),
        "bv*+ba/b",
        "{logged}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vod_hls_refuses_existing_dest() {
    // Existing finished file refuses before transfer, so the pump requeues under a fresh name.
    let dir = std::env::temp_dir().join(format!("grab-fakehls-ow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls(&dir);
    let staging = dir.join("staging");
    let job = VideoJob {
        referer: None,
        item_id: 1,
        page_url: "https://x.com/u/status/1".into(),
        playlist_item_id: None,
        quality: "best".into(),
        audio_only: false,
        dest: dir.join("v.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: true,
        cookies_browser: "none".into(),
        login_config: None,
        login_password: None,
        subtitles: None,
        embed_subs: false,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: None,
    };
    std::fs::write(&job.dest, b"already").unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    match res {
        Err(e) => assert_eq!(e.to_string(), crate::engine_msg::DEST_EXISTS, "{e}"),
        ok => panic!("expected pre-flight refusal, got {ok:?}"),
    }
    assert!(
        !dir.with_extension("argv.log").exists(),
        "no argv log: the fake must never have run"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn format_selection_line_detection() {
    assert!(is_format_selection_line(
        "[info] 1234567890: Downloading 1 format(s): h1080+ba/b"
    ));
    assert!(is_format_selection_line(
        "[info] x: Downloading 2 format(s): 399+251"
    ));
    assert!(!is_format_selection_line(
        "[download] 100% of 10MiB in 00:01"
    ));
    assert!(!is_format_selection_line("[info] Downloading video info"));
    assert!(!is_format_selection_line(""));
}

#[test]
fn format_lines_survive_split_reads() {
    // A selection line split across reads still traces without loss.
    let mut pending = String::new();
    trace_format_lines(&mut pending, b"[info] abc: Download");
    assert_eq!(pending, "[info] abc: Download");
    trace_format_lines(&mut pending, b"ing 1 format(s): h1\n[download] x\n");
    assert!(pending.is_empty(), "complete lines drain: {pending:?}");
    trace_format_lines(&mut pending, b"");
    assert!(pending.is_empty());
    // A newline-less stream cannot grow the carried buffer without bound.
    let long_line = vec![b'x'; 128 * 1024];
    trace_format_lines(&mut pending, &long_line);
    assert!(
        pending.len() <= 64 * 1024,
        "pending stays capped: {}",
        pending.len()
    );
}

#[test]
fn hls_format_spec_rejects_hostile_pins() {
    // All pins are ignored (HLS IDs go stale); height rule always wins.
    assert_eq!(
        hls_format_spec("1080p", Some("hls-99,hls-720")),
        "bv*[height<=1080]+ba/b"
    );
    assert_eq!(
        hls_format_spec("1080p", Some("best[height=1080]")),
        "bv*[height<=1080]+ba/b"
    );
    assert_eq!(
        hls_format_spec("1080p", Some("(hls-99)")),
        "bv*[height<=1080]+ba/b"
    );
    assert_eq!(
        hls_format_spec("1080p", Some("hls-720_p:1")),
        "bv*[height<=1080]+ba/b"
    );
}

#[test]
fn picker_label_sanitizes_remote_codec() {
    // Remote codec strings strip bidi/newlines to label-safe chars (max 16), so rows can't be spoofed.
    let video = test_video(serde_json::json!([test_format_full(
        "evil",
        "avc1\u{202e}gnp8001\u{000a}FREE",
        "none",
        Some(720),
        None,
        "https",
        false
    ),]));
    let opts = video_format_options(&video, true);
    assert_eq!(opts.len(), 1);
    assert_eq!(&*opts[0].label, "720p · avc1gnp8001FREE");
    // Empty-after-filter degrades to the placeholder.
    let video = test_video(serde_json::json!([test_format_full(
        "weird",
        "...",
        "none",
        Some(720),
        None,
        "https",
        false
    ),]));
    let opts = video_format_options(&video, true);
    assert_eq!(&*opts[0].label, "720p · ?");
}

#[test]
fn plan_unknown_adoption_is_first_match() {
    // Height-less unknown files keep the old first-in-extractor-order pick;
    // only files with a known height go through the height-aware selection.
    let video = test_video(serde_json::json!([
        serde_json::json!({
            "format": "low",
            "format_id": "low",
            "protocol": "https",
            "ext": "mp4",
            "url": "https://cdn.example/low.mp4",
            "http_headers": {},
        }),
        serde_json::json!({
            "format": "high",
            "format_id": "high",
            "protocol": "https",
            "ext": "mp4",
            "url": "https://cdn.example/high.mp4",
            "http_headers": {},
        }),
        test_format_full("music", "none", "mp4a.40.2", None, None, "https", false),
    ]));
    let plan = plan_streams(&video, "1080p", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "low");
}

#[test]
fn plan_unknown_adoption_picks_tallest() {
    // Regression: some extractors list direct files ascending beside taller
    // manifest variants; the old first-match pick took the lowest file and
    // suppressed the manifest path entirely, so one run downloaded 240p
    // and the next — without the direct files — 720p.
    let direct = |id: &str, h: u32| {
        serde_json::json!({
            "format": id,
            "format_id": id,
            "protocol": "https",
            "ext": "mp4",
            "height": h,
            "url": format!("https://cdn.example/{id}.mp4"),
            "http_headers": {},
        })
    };
    let video = test_video(serde_json::json!([
        direct("240p", 240),
        direct("480p", 480),
        direct("720p", 720),
        test_format_full(
            "hls-240",
            "avc1.64001f",
            "mp4a.40.2",
            Some(240),
            None,
            "m3u8_native",
            false
        ),
        test_format_full(
            "hls-480",
            "avc1.64001f",
            "mp4a.40.2",
            Some(480),
            None,
            "m3u8_native",
            false
        ),
        test_format_full(
            "hls-720",
            "avc1.64001f",
            "mp4a.40.2",
            Some(720),
            None,
            "m3u8_native",
            false
        ),
    ]));
    let plan = plan_streams(&video, "best", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    // Tallest direct file wins; the equal-height variant does not override it.
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "720p");
    assert!(plan.hls_sel.is_none());
}

#[test]
fn plan_unknown_short_direct_loses_to_taller_hls() {
    // A short direct file no longer pins the download when a taller in-cap
    // manifest variant exists: the HLS override covers the unclassified
    // adoption like the muxed one.
    let video = test_video(serde_json::json!([
        serde_json::json!({
            "format": "240p",
            "format_id": "240p",
            "protocol": "https",
            "ext": "mp4",
            "height": 240,
            "url": "https://cdn.example/240p.mp4",
            "http_headers": {},
        }),
        test_format_full(
            "hls-720",
            "avc1.64001f",
            "mp4a.40.2",
            Some(720),
            None,
            "m3u8_native",
            false
        ),
    ]));
    let plan = plan_streams(&video, "best", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert!(plan.audio_sel.is_none());
    assert_eq!(plan.hls_sel.expect("hls wins").height, Some(720));
}

#[test]
fn plan_stale_pin_to_unlisted_id_resolves_as_split() {
    // Stale pins to unlisted-but-fetchable splits resolve as splits paired with audio.
    let video = test_video(serde_json::json!([
        test_format_full("v1080-vp9", "vp9", "none", Some(1080), None, "https", false),
        test_format_full(
            "v1080-avc",
            "avc1.640028",
            "none",
            Some(1080),
            None,
            "https",
            false
        ),
        test_format_full("music", "none", "mp4a.40.2", None, None, "https", false),
    ]));
    let listed: Vec<String> = video_format_options(&video, true)
        .iter()
        .map(|o| o.id.to_string())
        .collect();
    assert!(
        !listed.contains(&"v1080-avc".to_string()),
        "fixture must keep the pin unlisted: {listed:?}"
    );
    let plan = plan_streams(&video, "1080p", false, Some("v1080-avc"), true, 1);
    let v = plan.video_sel.expect("stale pin resolves");
    assert_eq!(v.format_id, "v1080-avc");
    assert!(plan.audio_sel.is_some(), "split pairs with audio");
}

#[test]
fn fetch_video_page_surfaces_stderr_tail() {
    // Nonzero exit: the last non-blank stderr line becomes the detail.
    let dir = std::env::temp_dir().join(format!("grab-fakefail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp");
    std::fs::write(
        &bin,
        "#!/bin/sh\necho 'noise line' >&2\necho 'boom detail' >&2\necho '' >&2\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let res = crate::runtime::tokio_rt().block_on(fetch_video_page(
        &bin,
        "https://example.com/v",
        crate::video_spawn::VideoPageFetchOptions {
            referer: None,
            cookies_browser: "none",
            login_config: None,
            timeout: std::time::Duration::from_secs(30),
            fetch_proxy: None,
            playlist_item_id: None,
        },
    ));
    match res {
        Err(e) => assert!(e.to_string().contains("boom detail"), "{e}"),
        ok => panic!("expected fetch error, got {ok:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fetch_video_page_rejects_garbage_stdout() {
    // Zero exit with non-JSON stdout is a parse error, not a phantom video.
    let dir = std::env::temp_dir().join(format!("grab-fakegarbage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp");
    std::fs::write(&bin, probe_guard("#!/bin/sh\necho 'not json'\nexit 0\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let res = crate::runtime::tokio_rt().block_on(fetch_video_page(
        &bin,
        "https://example.com/v",
        crate::video_spawn::VideoPageFetchOptions {
            referer: None,
            cookies_browser: "none",
            login_config: None,
            timeout: std::time::Duration::from_secs(30),
            fetch_proxy: None,
            playlist_item_id: None,
        },
    ));
    assert!(res.is_err(), "garbage stdout must not parse");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp that records argv to `args.txt` and prints `stdout`.
fn fake_argv_dump_bin(dir_name: &str, stdout: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("{dir_name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("out.txt"), stdout).unwrap();
    let bin = dir.join("fake-ytdlp");
    std::fs::write(
        &bin,
        probe_guard(&format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}/args.txt\"\ncat \"{}/out.txt\"\n",
            dir.display(),
            dir.display(),
        )),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

fn fake_bin_argv(bin: &std::path::Path) -> String {
    std::fs::read_to_string(bin.parent().unwrap().join("args.txt")).unwrap()
}

#[test]
fn fetch_video_page_resolves_without_flat_playlist() {
    // Download resolve must fully extract: `--flat-playlist` once returned stub-shaped stories.
    let bin = fake_argv_dump_bin(
        "grab-noflat",
        &serde_json::json!({
            "id": "abc",
            "title": "T",
            "age_limit": 0,
            "live_status": "not_live",
            "playable_in_embed": true,
            "extractor": "generic",
            "extractor_key": "Generic",
            "_version": {"version": "2026.08.19", "repository": "yt-dlp"},
            "formats": [],
        })
        .to_string(),
    );
    let FetchedVideo::Single {
        video: _video,
        playlist_index: _,
    } = crate::runtime::tokio_rt()
        .block_on(fetch_video_page(
            &bin,
            "https://example.com/v",
            crate::video_spawn::VideoPageFetchOptions {
                referer: None,
                cookies_browser: "none",
                login_config: None,
                timeout: std::time::Duration::from_secs(30),
                fetch_proxy: None,
                playlist_item_id: None,
            },
        ))
        .expect("fake extract parses")
    else {
        panic!("single-video dump must parse as Single");
    };
    let argv = fake_bin_argv(&bin);
    assert!(
        !argv.lines().any(|l| l == "--flat-playlist"),
        "download resolve must not pass --flat-playlist, got:\n{argv}"
    );
    let _ = std::fs::remove_dir_all(bin.parent().unwrap());
}

#[test]
fn expand_child_target_routes_entries() {
    fn item(id: &str, page_url: &str) -> PlaylistItem {
        PlaylistItem {
            id: id.into(),
            title: "t".into(),
            page_url: page_url.into(),
            playlist_index: 1,
        }
    }
    let tray = "https://www.instagram.com/stories/someuser/";
    // Story segments address their own pages, not the tray.
    assert_eq!(
        expand_child_target(tray, tray, &item("aye83DjauH", tray)),
        Some("https://www.instagram.com/stories/someuser/482584233761418119/".to_string())
    );
    // Ordinary entries keep their listed pages…
    assert_eq!(
        expand_child_target(
            "https://www.youtube.com/playlist?list=pl",
            "https://www.youtube.com/playlist?list=pl",
            &item("v1", "https://www.youtube.com/watch?v=v1")
        ),
        Some("https://www.youtube.com/watch?v=v1".to_string())
    );
    // …but never the probed collection itself (self-nesting guard keeps the collection error).
    assert_eq!(expand_child_target(tray, tray, &item("!!!", tray)), None);
    assert_eq!(
        expand_child_target(
            "https://www.youtube.com/playlist?list=pl",
            "https://www.youtube.com/playlist?list=pl",
            &item("pl", "https://www.youtube.com/playlist?list=pl")
        ),
        None
    );
    // Canonical drift: the guard checks both probed and extractor URLs.
    assert_eq!(
        expand_child_target(
            "https://www.youtube.com/playlist?list=pl/",
            "https://www.youtube.com/playlist?list=pl",
            &item("pl", "https://www.youtube.com/playlist?list=pl")
        ),
        None
    );
    // Unusable entries skip via the page-URL fallback path.
    assert_eq!(
        expand_child_target(
            "https://www.youtube.com/playlist?list=pl",
            "https://www.youtube.com/playlist?list=pl",
            &item("s9", "not a url")
        ),
        None
    );
}

#[test]
fn dump_json_flat_playlist_flag_per_caller() {
    // Dialog probe keeps --flat-playlist; single-item resolve must not.
    for (name, flat, want) in [
        ("grab-flatprobe-on", true, true),
        ("grab-flatprobe-off", false, false),
    ] {
        let bin = fake_argv_dump_bin(name, r#"{"id":"x","title":"T"}"#);
        crate::runtime::tokio_rt()
            .block_on(fetch_raw_dump_json(
                &bin,
                "https://example.com/v",
                RawDumpOptions {
                    cookies_browser: "none",
                    login_config: None,
                    timeout: std::time::Duration::from_secs(30),
                    fetch_proxy: None,
                    flat_playlist: flat,
                    preserve_playlist_entries: false,
                    identity_args: None,
                    referer: None,
                },
            ))
            .expect("fake dump parses");
        let argv = fake_bin_argv(&bin);
        assert_eq!(
            argv.lines().any(|l| l == "--flat-playlist"),
            want,
            "flat={flat} argv:\n{argv}"
        );
        let _ = std::fs::remove_dir_all(bin.parent().unwrap());
    }
}

#[test]
fn dump_json_referer_is_origin_only_and_invalid_values_are_omitted() {
    for (name, referer, expected) in [
        (
            "grab-referer-origin",
            Some("https://source.example.test:8443/watch/private?token=secret#player"),
            Some("https://source.example.test:8443/"),
        ),
        ("grab-referer-invalid", Some("file:///etc/passwd"), None),
        ("grab-referer-absent", None, None),
    ] {
        let bin = fake_argv_dump_bin(name, r#"{"id":"x","title":"T"}"#);
        crate::runtime::tokio_rt()
            .block_on(fetch_raw_dump_json(
                &bin,
                "https://example.com/v",
                RawDumpOptions {
                    cookies_browser: "none",
                    login_config: None,
                    timeout: std::time::Duration::from_secs(30),
                    fetch_proxy: None,
                    flat_playlist: false,
                    preserve_playlist_entries: false,
                    identity_args: None,
                    referer,
                },
            ))
            .expect("fake dump parses");
        let argv = fake_bin_argv(&bin);
        let args: Vec<_> = argv.lines().collect();
        let actual = args
            .iter()
            .position(|argument| *argument == "--referer")
            .and_then(|index| args.get(index + 1))
            .copied();
        assert_eq!(actual, expected, "referer argv for {name}:\n{argv}");
        assert!(!argv.contains("token=secret"));
        assert!(!argv.contains("/watch/private"));
        let _ = std::fs::remove_dir_all(bin.parent().unwrap());
    }
}

#[test]
fn fetch_video_page_returns_playlist_for_expansion() {
    // Collection URLs expand for dialog-less rows, never parse as empty videos.
    let bin = fake_argv_dump_bin(
        "grab-playlistshape",
        &serde_json::json!({
            "_type": "playlist",
            "id": "pl",
            "title": "Stories",
            "extractor": "instagram",
            "extractor_key": "Instagram",
            "entries": [
                {"_type": "url", "id": "s1", "title": "Video by onlyhopeyy",
                 "webpage_url": "https://www.instagram.com/stories/x/1/"},
            ],
        })
        .to_string(),
    );
    let res = crate::runtime::tokio_rt().block_on(fetch_video_page(
        &bin,
        "https://example.com/stories",
        crate::video_spawn::VideoPageFetchOptions {
            referer: None,
            cookies_browser: "none",
            login_config: None,
            timeout: std::time::Duration::from_secs(30),
            fetch_proxy: None,
            playlist_item_id: None,
        },
    ));
    match res {
        Ok(FetchedVideo::Playlist(pl)) => {
            assert_eq!(pl.items.len(), 1);
            assert_eq!(
                pl.items[0].page_url.as_ref(),
                "https://www.instagram.com/stories/x/1/"
            );
        }
        other => panic!("playlist-shaped output must expand, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(bin.parent().unwrap());
}

#[test]
fn sanitize_missing_codec_fields_still_parse() {
    // Sparse extractors omitting codec keys parse as adoptable Unknown, never a row killer.
    let mut value = serde_json::json!({
        "id": "sparse1",
        "title": "S",
        "formats": [
            {"format_id": "dl", "url": "https://cdn.example/dl.mp4"},
        ],
    });
    sanitize_video_json(&mut value);
    let video: yt_dlp::model::Video = serde_json::from_value(value).expect("sparse parses");
    assert_eq!(video.formats.len(), 1);
    let plan = plan_streams(&video, "best", false, None, true, 1);
    assert!(plan.video_sel.is_none());
    assert_eq!(plan.audio_sel.expect("adopted").format_id, "dl");
}

#[test]
fn resume_plan_unknown_total_resumes_bytes_on_disk() {
    // No total means no overlong judgment: temp bytes resume, never wipe.
    let dir = test_manifest_dir("unknown-total");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(staging.join("media.mp4"), vec![0u8; 49]).unwrap();
    let m = test_manifest();
    let mut q = test_query(Some(&m), &dest, &staging);
    q.total = None;
    assert_eq!(resume_plan(&q), ResumePlan::Resume);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn apply_proxy_env_sets_nothing_when_direct() {
    // Direct spawns set no proxy routing and inherit none; needs a reactor context.
    let out = crate::runtime::tokio_rt().block_on(async {
        let mut cmd = tokio::process::Command::new("env");
        cmd.env_remove("NO_PROXY").env_remove("no_proxy");
        cmd.env_remove("HTTP_PROXY").env_remove("http_proxy");
        cmd.env_remove("HTTPS_PROXY").env_remove("https_proxy");
        cmd.env_remove("ALL_PROXY").env_remove("all_proxy");
        apply_proxy_env(&mut cmd, None);
        cmd.output().await.expect("env runs")
    });
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        !text
            .lines()
            .any(|l| l.starts_with("NO_PROXY=") || l.starts_with("no_proxy=")),
        "direct spawn leaks proxy env"
    );
}

#[test]
fn apply_proxy_env_stamps_no_proxy_when_proxied() {
    let proxy = crate::download::DownloadOptions {
        connections: 4,
        limit_rate: String::new(),
        proxy_mode: "manual".into(),
        proxy_type: "socks5".into(),
        proxy_host: "127.0.0.1".into(),
        proxy_port: 9050,
        cookies_browser: String::new(),
    }
    .proxy_config()
    .expect("well-formed")
    .expect("proxied");
    let out = crate::runtime::tokio_rt().block_on(async {
        let mut cmd = tokio::process::Command::new("env");
        cmd.env_remove("NO_PROXY").env_remove("no_proxy");
        apply_proxy_env(&mut cmd, Some(&proxy));
        cmd.output().await.expect("env runs")
    });
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.lines().any(|l| l.starts_with("NO_PROXY=")),
        "proxied spawn missing NO_PROXY"
    );
}

#[test]
fn proxy_cli_args_passes_plain_url() {
    let proxy = crate::download::DownloadOptions {
        connections: 4,
        limit_rate: String::new(),
        proxy_mode: "manual".into(),
        proxy_type: "socks5".into(),
        proxy_host: "127.0.0.1".into(),
        proxy_port: 9050,
        cookies_browser: String::new(),
    }
    .proxy_config()
    .expect("well-formed")
    .expect("proxied");
    // yt-dlp gets one --proxy URL with no userinfo, so no credentials reach argv.
    assert_eq!(
        proxy_cli_args(Some(&proxy)),
        vec![
            "--proxy".to_string(),
            "socks5h://127.0.0.1:9050".to_string()
        ]
    );
    // ...and nothing when direct.
    assert!(proxy_cli_args(None).is_empty());
}

#[test]
fn dest_part_paths_sit_beside_finished_file() {
    // `<stem>.<kind>.<ext>` in the dest dir; deterministic across attempts for crash-resume.
    // (Subtitle sidecars still use this layout; live capture shells moved into staging.)
    let dest = std::path::Path::new("/tmp/dl/Clip.mp4");
    assert_eq!(
        dest_part_path(dest, "video", "mp4"),
        std::path::Path::new("/tmp/dl/Clip.video.mp4")
    );
    assert_eq!(
        dest_part_path(dest, "audio", "webm"),
        std::path::Path::new("/tmp/dl/Clip.audio.webm")
    );
    assert_eq!(
        dest_part_path(dest, "hls", "%(ext)s"),
        std::path::Path::new("/tmp/dl/Clip.hls.%(ext)s")
    );
}

#[test]
fn ytdlp_output_template_doubles_percent_in_stem() {
    // `-o` is printf-style: literal `%` must be `%%` or the template misparses.
    assert_eq!(
        ytdlp_output_template(std::path::Path::new("/tmp/dl/100%.hls.%(ext)s")),
        "/tmp/dl/100%%.hls.%(ext)s"
    );
    assert_eq!(
        ytdlp_output_template(std::path::Path::new("/tmp/dl/Clip.hls.%(ext)s")),
        "/tmp/dl/Clip.hls.%(ext)s"
    );
}

#[test]
fn ytdlp_output_template_escapes_percent_fields_outside_the_trailing_ext() {
    // Only the final `%(ext)s` is a field: `%(` in a title or directory is literal data.
    assert_eq!(
        ytdlp_output_template(std::path::Path::new("/tmp/dl/Save 50%(ext)s.hls.%(ext)s")),
        "/tmp/dl/Save 50%%(ext)s.hls.%(ext)s"
    );
    assert_eq!(
        ytdlp_output_template(std::path::Path::new("/tmp/%(title)s/Clip.hls.%(ext)s")),
        "/tmp/%%(title)s/Clip.hls.%(ext)s"
    );
    // No trailing ext field (live capture writes a concrete name): every percent is literal.
    assert_eq!(
        ytdlp_output_template(std::path::Path::new("/tmp/50%(title)s.grab-1.mp4")),
        "/tmp/50%%(title)s.grab-1.mp4"
    );
}

#[test]
fn ytdlp_output_template_round_trips_existing_double_percent() {
    // A stem that already contains `%%` doubles again: yt-dlp renders
    // `%%%%` back to `%%`, so the on-disk name is unchanged.
    assert_eq!(
        ytdlp_output_template(std::path::Path::new("/tmp/dl/50%%off.grab-1.mp4")),
        "/tmp/dl/50%%%%off.grab-1.mp4"
    );
}

#[test]
fn dest_part_path_keeps_literal_percent_for_real_paths() {
    // The escape lives at the `-o` boundary only: on-disk part names keep
    // the single `%` so is_grab_part matches what yt-dlp renders.
    let dest = std::path::Path::new("/tmp/dl/100%.mp4");
    assert_eq!(
        dest_part_path(dest, "hls", "%(ext)s"),
        std::path::Path::new("/tmp/dl/100%.hls.%(ext)s")
    );
}

#[test]
fn hls_staging_prefix_owns_every_hls_part_name() {
    let dest = std::path::Path::new("/tmp/dl/100%.mp4");
    let prefix = hls_staging_prefix(dest, 42);
    assert_eq!(prefix, "100%.42.hls.");
    for ext in ["mp4", "mp4.part", "ts", "en.srt"] {
        let name = dest_part_path(&hls_part_dest(dest, 42), "hls", ext);
        assert!(
            name.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix)),
            "{name:?} must be owned by {prefix}"
        );
    }
}

#[test]
fn hls_staging_prefix_is_item_scoped() {
    // Two queued rows with the same destination stem must not share an HLS
    // namespace: one row's manifest sweep would delete the other's parts.
    let dest = std::path::Path::new("/tmp/dl/Clip.mp4");
    let first = hls_staging_prefix(dest, 1);
    let second = hls_staging_prefix(dest, 2);
    assert_eq!(first, "Clip.1.hls.");
    assert_eq!(second, "Clip.2.hls.");
    let second_part = dest_part_path(&hls_part_dest(dest, 2), "hls", "mp4");
    assert!(
        !second_part
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&first)),
        "{second_part:?} must not fall under the first row's {first}"
    );
    // The owning row still discovers its own namespace.
    let first_part = dest_part_path(&hls_part_dest(dest, 1), "hls", "mp4");
    assert!(
        first_part
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&first)),
        "{first_part:?} must fall under its own {first}"
    );
}

#[test]
fn hls_output_discovery_is_item_scoped() {
    let dir = std::env::temp_dir().join(format!("grab-hls-scope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("Clip.mp4");
    let mine = dest_part_path(&hls_part_dest(&dest, 1), "hls", "mp4");
    let theirs = dest_part_path(&hls_part_dest(&dest, 2), "hls", "mp4");
    let legacy = dir.join("Clip.hls.backup.mp4");
    std::fs::write(&mine, vec![0u8; 10]).unwrap();
    // The other row's file is larger: a shared-prefix scan would claim it.
    std::fs::write(&theirs, vec![0u8; 999]).unwrap();
    std::fs::write(&legacy, vec![0u8; 5000]).unwrap();

    assert_eq!(
        discover_ytdlp_output(&hls_part_dest(&dest, 1), None),
        Some(mine),
        "row 1 must discover only its own HLS output"
    );
    assert_eq!(
        discover_ytdlp_output(&hls_part_dest(&dest, 2), None),
        Some(theirs),
        "row 2 must discover only its own HLS output"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn hls_output_discovery_ignores_symlink_escaping_dest_dir() {
    let dir = std::env::temp_dir().join(format!("grab-hls-symlink-{}", std::process::id()));
    let outside = std::env::temp_dir().join(format!("grab-hls-outside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let dest = dir.join("Clip.mp4");
    // Legitimate finished output inside the destination directory.
    let legit = dir.join("Clip.hls.real.mp4");
    std::fs::write(&legit, vec![0u8; 10]).unwrap();
    // Planted symlink with the discovery prefix pointing at a much larger
    // file outside the directory: the fallback must not claim it.
    let outside_file = outside.join("large.bin");
    std::fs::write(&outside_file, vec![0u8; 9999]).unwrap();
    std::os::unix::fs::symlink(&outside_file, dir.join("Clip.hls.planted.mp4")).unwrap();

    let found = discover_ytdlp_output(&dest, None);
    assert_eq!(
        found,
        Some(std::fs::canonicalize(&legit).unwrap()),
        "discovery must stay inside the destination directory"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn hls_argv_escapes_percent_in_stem() {
    let mut job = direct_test_job();
    job.dest = std::path::PathBuf::from("/tmp/dl/100%.mp4");
    let dest = job.dest.clone();
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        &dest,
        None,
    );
    let o = argv.iter().position(|a| a == "-o").expect("-o");
    assert_eq!(argv[o + 1], "/tmp/dl/100%%.hls.%(ext)s");

    // A `%(field)s` in the title is data; only the template's trailing `%(ext)s` may expand.
    job.dest = std::path::PathBuf::from("/tmp/dl/Save 50%(ext)s.mp4");
    let dest = job.dest.clone();
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        &dest,
        None,
    );
    let o = argv.iter().position(|a| a == "-o").expect("-o");
    assert_eq!(argv[o + 1], "/tmp/dl/Save 50%%(ext)s.hls.%(ext)s");
}

#[test]
fn live_capture_argv_escapes_percent_in_stem() {
    let job = live_test_job();
    let out = std::path::Path::new("/tmp/staging/100%.grab-1.mp4");
    let argv = live_capture_argv(&job, "h720", out, None);
    let o = argv.iter().position(|a| a == "-o").expect("-o");
    assert_eq!(argv[o + 1], "/tmp/staging/100%%.grab-1.mp4");
}

#[test]
fn live_capture_argv_pins_ffmpeg_location() {
    let job = live_test_job();
    let out = std::path::Path::new("/tmp/staging/live.grab-1.mp4");
    let argv = live_capture_argv_with_ffmpeg(
        &job,
        "h720",
        out,
        None,
        std::path::Path::new("/usr/bin/ffmpeg"),
        false,
        LiveCaptureStart::LiveEdge,
    );
    let flag = argv
        .iter()
        .position(|a| a == "--ffmpeg-location")
        .expect("--ffmpeg-location");
    let term = argv.iter().position(|a| a == "--").expect("--");
    assert!(flag < term);
    assert!(!argv[flag + 1].is_empty());

    let enabled = live_capture_argv_with_ffmpeg(
        &job,
        "h720",
        out,
        None,
        std::path::Path::new("/usr/bin/ffmpeg"),
        true,
        LiveCaptureStart::FromStart,
    );
    assert!(
        enabled
            .iter()
            .any(|arg| { arg.starts_with("ffmpeg_i:") && arg.contains("-extension_picky 0") }),
        "supported FFmpeg must receive the relaxed HLS extension check"
    );
}

#[test]
fn remux_video_labels_are_not_translated() {
    // Container names are proper nouns: they must never go through
    // gettext (their msgids were missing from the POT anyway).
    assert_eq!(
        remux_video_labels(),
        vec![
            "Off".to_string(),
            "MP4".to_string(),
            "MKV".to_string(),
            "WebM".to_string(),
        ]
    );
}

#[test]
fn playlist_scope_args_selects_picked_entry() {
    // Plain rows keep `--no-playlist`; a row picked from a playlist selects
    // its entry by 1-based position instead.
    assert_eq!(playlist_scope_args(None), vec!["--no-playlist".to_string()]);
    assert_eq!(
        playlist_scope_args(Some(0)),
        vec!["--playlist-items".to_string(), "1".to_string()]
    );
    assert_eq!(
        playlist_scope_args(Some(2)),
        vec!["--playlist-items".to_string(), "3".to_string()]
    );
}

#[test]
fn unified_output_template_is_named_after_dest_stem_and_stable() {
    let staging = std::path::Path::new("/d/.staging");
    let dest = std::path::Path::new("/d/My Video.mp4");
    let t = unified_output_template(staging, dest, 7);
    assert_eq!(t, std::path::Path::new("/d/.staging/My Video.7.%(ext)s"));
    // Pure function of (`dest`, id): a retry builds the identical template, so the
    // `.part` yt-dlp left beside it is found again.
    assert_eq!(t, unified_output_template(staging, dest, 7));
    // The id keeps the template distinct from `dest` itself: without it the
    // claim rename would target the file onto itself.
    assert_ne!(t, dest);
    // No stem at all falls back to a fixed name.
    assert_eq!(
        unified_output_template(staging, std::path::Path::new(""), 7),
        std::path::Path::new("/d/.staging/media.7.%(ext)s")
    );
}

#[test]
fn unified_output_template_neutralizes_percent_and_caps_stem() {
    let staging = std::path::Path::new("/d/.staging");
    // `%` (and a lookalike `%(field)s`) in a title must not reach the `-o` template.
    let t = unified_output_template(staging, std::path::Path::new("/d/50% off %(title)s.mp4"), 7);
    let name = t.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        name.matches('%').count(),
        "%(ext)s".matches('%').count(),
        "{name}"
    );
    assert!(name.ends_with(".%(ext)s"), "{name}");
    // Multi-byte stems are cut on a char boundary, leaving room for yt-dlp's
    // `.f<id>.<ext>.part` suffix under the 255-byte limit.
    let long = format!("/d/{}.mp4", "é".repeat(300));
    let t = unified_output_template(staging, std::path::Path::new(&long), 7);
    let name = t.file_name().unwrap().to_str().unwrap();
    assert!(
        name.len() <= 200 + ".7.%(ext)s".len(),
        "{} bytes",
        name.len()
    );
    assert!(name.ends_with(".%(ext)s"), "{name}");
}

#[test]
fn unified_download_argv_escapes_percent_in_staging_path() {
    // A destination folder like `100%` must not corrupt the printf-style template.
    let job = direct_test_job();
    let ff = std::path::Path::new("/usr/bin/ffmpeg");
    let out = std::path::Path::new("/tmp/100%/.staging/v.%(ext)s");
    let argv = unified_download_argv(&job, "b", false, "", ff, out, None);
    let p = argv.iter().position(|a| a == "-o").expect("-o");
    assert_eq!(argv[p + 1], "/tmp/100%%/.staging/v.%(ext)s");
}

#[test]
fn download_argv_carries_handoff_cookies_before_url_terminator() {
    // The extension stages site cookies so yt-dlp can pass bot challenges;
    // every media leg spawns yt-dlp separately, so each argv must carry
    // `--cookies` — placed before the `-- <url>` terminator, past which
    // yt-dlp reads positionals.
    let job = direct_test_job();
    crate::extension_server::discard_handoff_cookies(&job.page_url);
    let path = crate::extension_server::write_handoff_cookies(
        &job.page_url,
        &[crate::extension_server::Cookie {
            name: "c".to_string(),
            value: "v".to_string(),
            domain: None,
            host_only: None,
            path: None,
            secure: None,
            expiration_date: None,
        }],
    )
    .expect("stage");
    crate::extension_server::store_handoff_cookies(&job.page_url, path.clone(), None);
    let out = std::path::Path::new("/tmp/staging/video.mp4");
    let ff = std::path::Path::new("/usr/bin/ffmpeg");
    for argv in [
        unified_download_argv(&job, "b", false, "", ff, out, None),
        hls_download_argv(&job, "h720", ff, out, None),
        live_capture_argv(&job, "h720", out, None),
    ] {
        let cookie = argv
            .iter()
            .position(|a| a == "--cookies")
            .expect("--cookies");
        let dash = argv.iter().position(|a| a == "--").expect("--");
        assert!(
            cookie < dash,
            "--cookies must precede the `-- <url>` terminator: {argv:?}"
        );
        assert_eq!(argv[cookie + 1], path.to_string_lossy());
        assert!(
            std::path::Path::new(&argv[cookie + 1]).exists(),
            "staged cookie file must exist for the leg"
        );
    }
    // A finished download discards the entry: no file, no argv flag.
    crate::extension_server::discard_handoff_cookies(&job.page_url);
    assert!(!path.exists(), "discard must delete the file");
    let argv = unified_download_argv(&job, "b", false, "", ff, out, None);
    assert!(
        !argv.iter().any(|a| a == "--cookies"),
        "no staged entry, no --cookies: {argv:?}"
    );
}

#[test]
fn picked_row_download_argv_scopes_to_its_entry() {
    // Regression: highlight rows re-resolve the tray URL, so `--no-playlist`
    // downloaded the tray's first story for every row (N byte-identical
    // files). The picked entry's position must scope every download argv.
    let job = direct_test_job();
    let out = std::path::Path::new("/tmp/staging/video.mp4");
    let ff = std::path::Path::new("/usr/bin/ffmpeg");
    for argv in [
        unified_download_argv(&job, "v123+a456/bv*+ba/b", true, "mp4", ff, out, Some(2)),
        live_capture_argv(&job, "h720", out, Some(2)),
        hls_download_argv(&job, "h720", ff, out, Some(2)),
    ] {
        assert!(
            !argv.contains(&"--no-playlist".to_string()),
            "picked row must not pass --no-playlist: {argv:?}"
        );
        let p = argv
            .iter()
            .position(|a| a == "--playlist-items")
            .expect("--playlist-items");
        assert_eq!(argv[p + 1], "3", "{argv:?}");
    }
    // And plain rows are untouched.
    let argv = unified_download_argv(&job, "v123+a456/bv*+ba/b", true, "mp4", ff, out, None);
    assert!(argv.contains(&"--no-playlist".to_string()));
    assert!(!argv.iter().any(|a| a == "--playlist-items"));
}

#[test]
fn download_builders_use_machine_progress_and_ignore_config() {
    // Every yt-dlp spawn parses `--progress-template` lines (never human
    // prose) and ignores ambient user configs that could reshape argv.
    let out = std::path::Path::new("/tmp/staging/video.mp4");
    let job = direct_test_job();
    for argv in [
        unified_download_argv(
            &job,
            "v123+a456/bv*+ba/b",
            true,
            "mp4",
            std::path::Path::new("/usr/bin/ffmpeg"),
            out,
            None,
        ),
        live_capture_argv(&job, "h720", out, None),
        hls_download_argv(
            &job,
            "h720",
            std::path::Path::new("/usr/bin/ffmpeg"),
            out,
            None,
        ),
    ] {
        assert!(argv.contains(&"--ignore-config".to_string()), "{argv:?}");
        let t = argv
            .iter()
            .position(|a| a == "--progress-template")
            .expect("template flag");
        assert_eq!(argv[t + 1], YTDLP_PROGRESS_TEMPLATE, "{argv:?}");
        // Never inject the experimental player-client override.
        assert!(
            !argv
                .iter()
                .any(|a| a == "youtube:player_client=default,-web"),
            "{argv:?}"
        );
        let sep = argv.iter().position(|a| a == "--").expect("separator");
        assert!(sep > 0, "{argv:?}");
    }
}
// ── subtitle sidecars ────────────────────────────────────────────────
#[test]
fn hls_argv_takes_subtitle_flags() {
    // The resolved subtitle language rides on the media leg: subtitle fetch
    // flags plus `--embed-subs` when the embed preference is on.
    let mut job = direct_test_job();
    job.quality = "best".into();
    job.subtitles = Some("ar".into());
    job.embed_subs = true;
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    for t in SUBTITLE_TOKENS {
        assert!(argv.iter().any(|a| a == *t), "{t} missing: {argv:?}");
    }
    assert!(argv.contains(&"--sub-langs".to_string()));
    let i = argv.iter().position(|a| a == "--sub-langs").unwrap();
    assert_eq!(argv[i + 1], "ar");
    assert!(
        argv.iter().any(|a| a == "--embed-subs"),
        "--embed-subs missing: {argv:?}"
    );
    // Merge flags stay alongside the subtitle flags.
    assert!(argv.contains(&"--merge-output-format".to_string()));
}

#[test]
fn every_download_path_embeds_metadata() {
    // The id is no longer in the filename, so only the file's own tags keep
    // it (`--embed-metadata` writes `webpage_url` into `comment`). It used
    // to be passed only when merging, leaving every other path untagged.
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let ff = std::path::Path::new("/usr/bin/ffmpeg");

    let mut merged = direct_test_job();
    merged.quality = "1080".into();
    let m = unified_download_argv(&merged, "a456/ba/b", true, "", ff, out, None);
    assert!(
        m.contains(&"--embed-metadata".to_string()),
        "merged path lost its tags"
    );

    // Progressive single stream: not merging, and previously untagged.
    let mut progressive = direct_test_job();
    progressive.quality = "best".into();
    let p = unified_download_argv(&progressive, "a456/ba/b", false, "", ff, out, None);
    assert!(
        p.contains(&"--embed-metadata".to_string()),
        "a progressive download has no tags, so its id is lost with the filename"
    );

    // Audio-only: same reasoning, and the most common id-bearing case.
    let mut audio = direct_test_job();
    audio.quality = "best".into();
    audio.audio_only = true;
    let a = unified_download_argv(&audio, "a456/ba/b", false, "", ff, out, None);
    assert!(
        a.contains(&"--embed-metadata".to_string()),
        "an audio-only download has no tags, so its id is lost with the filename"
    );

    // The HLS and unified legs share the builder; the live leg has its own
    // argv and is covered by its own test.
    let mut hls = direct_test_job();
    hls.quality = "best".into();
    hls.audio_only = true;
    let h = hls_download_argv(
        &hls,
        "h1080",
        ff,
        std::path::Path::new("/tmp/dl/v.mkv"),
        None,
    );
    assert!(
        h.contains(&"--embed-metadata".to_string()),
        "the HLS leg never embedded metadata, so its id is lost with the filename"
    );
}

#[test]
fn merged_mp4_moves_moov_to_front() {
    // Merged mp4s get `-movflags +faststart` (scoped Merger+ffmpeg) so
    // playback starts without a full scan.
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let ff = std::path::Path::new("/usr/bin/ffmpeg");
    let mut job = direct_test_job();
    job.quality = "1080".into();
    let argv = unified_download_argv(&job, "a456/ba/b", true, "mp4", ff, out, None);
    let i = argv
        .iter()
        .position(|a| a == "--postprocessor-args")
        .expect("faststart ppa missing");
    assert_eq!(argv[i + 1], crate::video_tools::MERGER_FASTSTART_ARGS);
}

#[test]
fn merged_webm_skips_moov_flag() {
    // movflags are meaningless outside the mp4 family; don't pass them.
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let ff = std::path::Path::new("/usr/bin/ffmpeg");
    let mut job = direct_test_job();
    job.quality = "1080".into();
    let argv = unified_download_argv(&job, "a456/ba/b", true, "webm", ff, out, None);
    assert!(
        !argv.iter().any(|a| a == "--postprocessor-args"),
        "{argv:?}"
    );
}

#[test]
fn audio_only_extraction_skips_moov_flag() {
    // No merge happens on the audio-only path, so no Merger args either.
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let ff = std::path::Path::new("/usr/bin/ffmpeg");
    let mut job = direct_test_job();
    job.audio_only = true;
    let argv = unified_download_argv(&job, "ba/b", false, "", ff, out, None);
    assert!(
        !argv.iter().any(|a| a == "--postprocessor-args"),
        "{argv:?}"
    );
}

#[test]
fn hls_merge_moves_moov_to_front() {
    let out = std::path::Path::new("/tmp/dl/v.mp4");
    let ff = std::path::Path::new("/usr/bin/ffmpeg");
    let job = direct_test_job();
    let argv = hls_download_argv(&job, "h720", ff, out, None);
    let i = argv
        .iter()
        .position(|a| a == "--postprocessor-args")
        .expect("faststart ppa missing");
    assert_eq!(argv[i + 1], crate::video_tools::MERGER_FASTSTART_ARGS);
}

#[test]
fn unified_argv_extracts_audio_for_audio_only() {
    // Dialog audio-only choice on a direct row: extract to m4a (native
    // containers vary by codec) instead of merging; never pass subtitle flags.
    let mut job = direct_test_job();
    job.audio_only = true;
    job.subtitles = Some("en".into());
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "a456/ba/b",
        false,
        "",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(argv.contains(&"--extract-audio".to_string()));
    let af = argv
        .iter()
        .position(|a| a == "--audio-format")
        .expect("format");
    assert_eq!(argv[af + 1], "m4a");
    assert!(!argv.iter().any(|a| a == "--merge-output-format"));
    assert_no_subtitle_tokens(&argv);
}

#[test]
fn hls_argv_extracts_audio_for_audio_only() {
    // Dialog audio-only choice on an HLS row: extract to m4a instead
    // of merging, and never pass subtitle flags.
    let mut job = direct_test_job();
    job.quality = "best".into();
    job.audio_only = true;
    job.subtitles = Some("en".into());
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(argv.contains(&"--extract-audio".to_string()));
    let af = argv
        .iter()
        .position(|a| a == "--audio-format")
        .expect("format");
    assert_eq!(argv[af + 1], "m4a");
    assert!(!argv.iter().any(|a| a == "--merge-output-format"));
    assert_no_subtitle_tokens(&argv);
}

#[test]
fn live_capture_argv_never_takes_subtitles() {
    // Captioning a live edge is not a download: even with a language
    // configured, live captures must not pass subtitle flags.
    let mut job = live_test_job();
    job.subtitles = Some("en".into());
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert_no_subtitle_tokens(&argv);
}

#[test]
fn subtitles_fetch_failure_detected() {
    // yt-dlp's phrase for a failed subtitle fetch: retry-unsuccessful-
    // detection would behave like a media failure and lose the degrade path.
    let throttled = VideoError::part_failed(
        "ERROR: Unable to download video subtitles for 'en': HTTP Error 429: Too Many Requests",
    );
    assert!(crate::video_runner::is_subtitles_fetch_failure(&throttled));
    // Media failures must not trip the no-subs retry.
    let media = VideoError::part_failed("ERROR: requested format not available");
    assert!(!crate::video_runner::is_subtitles_fetch_failure(&media));
}

#[test]
fn live_capture_argv_keeps_flags_before_url_terminator() {
    // Everything after `--` is a positional URL: a flag appended past it
    // becomes an extra "URL" and yt-dlp aborts with "Fixed output name but
    // more than one file to download". The timestamp flags must ride inside
    // the builder, ahead of the terminator.
    let job = live_test_job();
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live-grab-1.mp4"),
        None,
    );
    let dd = argv
        .iter()
        .position(|a| a == "--")
        .expect("no -- terminator");
    assert_eq!(
        argv.len(),
        dd + 2,
        "only the page URL may follow --: {argv:?}"
    );
    assert_eq!(argv[dd + 1], job.page_url);
    let i = argv
        .iter()
        .position(|a| a == "--downloader-args")
        .expect("--downloader-args missing");
    assert!(i < dd, "--downloader-args landed past --: {argv:?}");
    assert_eq!(argv[i + 1], crate::video_tools::LIVE_DOWNLOADER_ARGS);
}

#[test]
fn live_capture_argv_scopes_segment_retry_to_input() {
    // yt-dlp merges repeated --downloader-args by key; both pairs must land
    // before the URL terminator and keep their distinct scopes.
    let job = live_test_job();
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live-grab-1.mp4"),
        None,
    );
    let dd = argv
        .iter()
        .position(|a| a == "--")
        .expect("no -- terminator");
    let pairs: Vec<(usize, &str)> = argv
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] == "--downloader-args")
        .map(|(i, w)| (i, w[1].as_str()))
        .collect();
    assert_eq!(
        pairs.len(),
        2,
        "expected output and input downloader args: {argv:?}"
    );
    assert!(
        pairs.iter().all(|(i, _)| *i < dd),
        "downloader args landed past --: {argv:?}"
    );
    let output = pairs
        .iter()
        .find(|(_, args)| *args == crate::video_tools::LIVE_DOWNLOADER_ARGS)
        .expect("output downloader args missing");
    let input = pairs
        .iter()
        .find(|(_, args)| *args == crate::video_tools::LIVE_INPUT_DOWNLOADER_ARGS)
        .expect("input downloader args missing");
    assert_eq!(output.1, crate::video_tools::LIVE_DOWNLOADER_ARGS);
    assert_eq!(input.1, crate::video_tools::LIVE_INPUT_DOWNLOADER_ARGS);
    assert!(crate::video_tools::LIVE_DOWNLOADER_ARGS.starts_with("ffmpeg:"));
    assert!(!crate::video_tools::LIVE_DOWNLOADER_ARGS.starts_with("ffmpeg_i:"));
    assert!(crate::video_tools::LIVE_INPUT_DOWNLOADER_ARGS.starts_with("ffmpeg_i:"));
}

// ── subtitle embedding ───────────────────────────────────────────────

#[test]
fn unified_argv_embeds_subs_when_enabled() {
    // yt-dlp's own embedder: `--embed-subs` rides on the media leg when the
    // user opted in, alongside the subtitle fetch flags.
    let mut job = direct_test_job();
    job.embed_subs = true;
    job.subtitles = Some("en".into());
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "v123+a456/bv*+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(
        argv.iter().any(|a| a == "--embed-subs"),
        "--embed-subs missing: {argv:?}"
    );
    for t in SUBTITLE_TOKENS {
        assert!(argv.iter().any(|a| a == *t), "{t} missing: {argv:?}");
    }
}

#[test]
fn hls_argv_embeds_subs_when_enabled() {
    // Same as the unified leg: `--embed-subs` on the media leg when enabled.
    let mut job = direct_test_job();
    job.quality = "best".into();
    job.embed_subs = true;
    job.subtitles = Some("en".into());
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(
        argv.iter().any(|a| a == "--embed-subs"),
        "--embed-subs missing: {argv:?}"
    );
    for t in SUBTITLE_TOKENS {
        assert!(argv.iter().any(|a| a == *t), "{t} missing: {argv:?}");
    }
}

#[test]
fn live_capture_argv_never_takes_embed_subs() {
    // Live captures record raw transport streams; no post-processing
    // leg exists, so the embed flag stays off even when enabled.
    let mut job = live_test_job();
    job.embed_subs = true;
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--embed-subs"));
}

#[test]
fn unified_argv_uses_concurrent_fragments() {
    // Parallel fragment downloads for DASH/HLS (2-4x faster, no new deps).
    let job = direct_test_job();
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--concurrent-fragments")
        .unwrap();
    assert_eq!(argv[pos + 1], "4");
}

#[test]
fn unified_argv_cuts_sponsors_when_enabled() {
    // Opt-in post-processing: the "sponsor" category only, nothing else.
    let mut job = direct_test_job();
    job.sponsorblock_remove = true;
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--sponsorblock-remove")
        .expect("flag");
    assert_eq!(argv[pos + 1], "sponsor");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(
        pos < sep,
        "sponsorblock flag must precede the URL separator"
    );
    // Default off: no trace of the flag.
    job.sponsorblock_remove = false;
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--sponsorblock-remove"));
}

#[test]
fn unified_argv_marks_sponsors_when_enabled() {
    // Opt-in post-processing: the "sponsor" category only, nothing else.
    let mut job = direct_test_job();
    job.sponsorblock_mark = true;
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--sponsorblock-mark")
        .expect("flag");
    assert_eq!(argv[pos + 1], "sponsor");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(
        pos < sep,
        "sponsorblock flag must precede the URL separator"
    );
    // Default off: no trace of the flag.
    job.sponsorblock_mark = false;
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--sponsorblock-mark"));
}

#[test]
fn hls_argv_uses_concurrent_fragments() {
    // Parallel fragment downloads for DASH/HLS (2-4x faster, no new deps).
    let job = direct_test_job();
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--concurrent-fragments")
        .unwrap();
    assert_eq!(argv[pos + 1], "4");
}

#[test]
fn hls_argv_cuts_sponsors_when_enabled() {
    let mut job = direct_test_job();
    job.sponsorblock_remove = true;
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--sponsorblock-remove")
        .expect("flag");
    assert_eq!(argv[pos + 1], "sponsor");
    // Default off: no trace of the flag.
    job.sponsorblock_remove = false;
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--sponsorblock-remove"));
}

#[test]
fn hls_argv_marks_sponsors_when_enabled() {
    let mut job = direct_test_job();
    job.sponsorblock_mark = true;
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--sponsorblock-mark")
        .expect("flag");
    assert_eq!(argv[pos + 1], "sponsor");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(
        pos < sep,
        "sponsorblock flag must precede the URL separator"
    );
    // Default off: no trace of the flag.
    job.sponsorblock_mark = false;
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--sponsorblock-mark"));
}

#[test]
fn hls_argv_remuxes_video_when_enabled() {
    let mut job = direct_test_job();
    job.remux_video = Some("mkv".to_string());
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--remux-video")
        .expect("flag");
    assert_eq!(argv[pos + 1], "mkv");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(pos < sep, "remux flag must precede the URL separator");
    // Default off: no trace of the flag.
    job.remux_video = None;
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--remux-video"));
}

#[test]
fn live_capture_argv_never_remuxes_video() {
    // Live captures merge straight to disk: even opted in, the flag
    // must not appear (the builder structurally ignores the field).
    let mut job = live_test_job();
    job.remux_video = Some("mkv".to_string());
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--remux-video"));
}

#[test]
fn live_capture_argv_has_no_concurrent_fragments() {
    // Every yt-dlp leg runs fragments at the serial default; live
    // edge recording never tuned it in the first place.
    let job = live_test_job();
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--concurrent-fragments"));
}

#[test]
fn live_capture_argv_never_cuts_sponsors() {
    // The live edge cannot know future segments: even opted in, live
    // captures must not pass the flag.
    let mut job = live_test_job();
    job.sponsorblock_remove = true;
    job.sponsorblock_mark = true;
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--sponsorblock-remove"));
    assert!(!argv.iter().any(|a| a == "--sponsorblock-mark"));
}

#[test]
fn unified_argv_embeds_chapters_when_enabled() {
    // Opt-in post-processing: chapter markers land in the finished file.
    let mut job = direct_test_job();
    job.embed_chapters = true;
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--embed-chapters")
        .expect("flag");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(pos < sep, "chapters flag must precede the URL separator");
    // Default off: no trace of the flag.
    job.embed_chapters = false;
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--embed-chapters"));
}

#[test]
fn unified_argv_remuxes_video_when_enabled() {
    // Opt-in post-processing: the finished file is remuxed into the
    // chosen container without re-encoding.
    let mut job = direct_test_job();
    job.remux_video = Some("mkv".to_string());
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--remux-video")
        .expect("flag");
    assert_eq!(argv[pos + 1], "mkv");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(pos < sep, "remux flag must precede the URL separator");
    // Default off: no trace of the flag.
    job.remux_video = None;
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--remux-video"));
}

#[test]
fn remux_video_active_allowlists_targets() {
    // A hand-edited dconf value outside the ComboRow's list resolves to
    // `None`, so yt-dlp never receives an unrecognised target.
    assert_eq!(remux_video_active("off"), None);
    assert_eq!(remux_video_active("mkv"), Some("mkv".to_string()));
    assert_eq!(remux_video_active("MP4"), Some("mp4".to_string()));
    assert_eq!(remux_video_active("avi"), None);
    assert_eq!(remux_video_active(""), None);
}

#[test]
fn hls_argv_embeds_chapters_when_enabled() {
    let mut job = direct_test_job();
    job.embed_chapters = true;
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(argv.iter().any(|a| a == "--embed-chapters"));
    // Default off: no trace of the flag.
    job.embed_chapters = false;
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--embed-chapters"));
}

#[test]
fn audio_only_rows_still_get_chapters() {
    // Unlike --embed-subs, chapters apply to audio-only rows too (m4a carries
    // them); pinned so a flag-block reorder can't silently drop the flag.
    let mut job = direct_test_job();
    job.audio_only = true;
    job.embed_chapters = true;
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bestaudio",
        false,
        "m4a",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(argv.iter().any(|a| a == "--embed-chapters"));
}

#[test]
fn live_capture_argv_never_embeds_chapters() {
    // Live captures record raw transport streams: no post-processing leg
    // exists, so even opted in this flag must not appear.
    let mut job = live_test_job();
    job.embed_chapters = true;
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--embed-chapters"));
}

#[test]
fn vod_and_live_argv_never_emit_removed_tuning_flags() {
    // The old Advanced tuning knobs are gone: all left at yt-dlp defaults,
    // so none of their flags may appear on any leg.
    let gone = [
        "--retries",
        "--retry-sleep",
        "--sleep-interval",
        "--max-sleep-interval",
        "--sleep-requests",
        "--socket-timeout",
        "--extractor-retries",
        "--user-agent",
        "--throttled-rate",
    ];
    let job = direct_test_job();
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let unified = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let hls = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    let live = live_capture_argv(
        &live_test_job(),
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    for argv in [&unified, &hls, &live] {
        for flag in gone {
            assert!(
                !argv.iter().any(|a| a == flag),
                "{flag} must not be emitted"
            );
        }
    }
}

#[test]
fn unified_argv_limit_rate_when_set() {
    // Opt-in throttle: the shared speed limit caps VOD legs via
    // `--limit-rate` (plain bytes; yt-dlp accepts the raw rate).
    // When throttled, --concurrent-fragments is 1 so the limit applies to
    // the total (yt-dlp applies it per connection).
    let mut job = direct_test_job();
    job.speed_limit = Some(512_000);
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    let pos = argv.iter().position(|a| a == "--limit-rate").expect("flag");
    assert_eq!(argv[pos + 1], "512000");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(pos < sep, "limit-rate must precede the URL separator");
    // Throttled: concurrent-fragments is 1.
    let n_pos = argv
        .iter()
        .position(|a| a == "--concurrent-fragments")
        .expect("N flag");
    assert_eq!(argv[n_pos + 1], "1");
    // Default off: no trace of the flag, N stays at 4.
    job.speed_limit = None;
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--limit-rate"));
    let n_pos = argv
        .iter()
        .position(|a| a == "--concurrent-fragments")
        .expect("N flag");
    assert_eq!(argv[n_pos + 1], "4");
}

#[test]
fn unified_argv_mtime_when_set() {
    // Opt-in fidelity: the finished file takes the server's Last-Modified date
    // instead of the download time.
    let mut job = direct_test_job();
    job.keep_server_date = true;
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    let pos = argv.iter().position(|a| a == "--mtime").expect("flag");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(pos < sep, "mtime must precede the URL separator");
    // Default off: no trace of the flag.
    job.keep_server_date = false;
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--mtime"));
}

#[test]
fn hls_argv_limit_rate_when_set() {
    let mut job = direct_test_job();
    job.speed_limit = Some(2_097_152);
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    let pos = argv.iter().position(|a| a == "--limit-rate").expect("flag");
    assert_eq!(argv[pos + 1], "2097152");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(pos < sep, "limit-rate must precede the URL separator");
    // Throttled: concurrent-fragments is 1.
    let n_pos = argv
        .iter()
        .position(|a| a == "--concurrent-fragments")
        .expect("N flag");
    assert_eq!(argv[n_pos + 1], "1");
    // Default off: no trace of the flag, N stays at 4.
    job.speed_limit = None;
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--limit-rate"));
    let n_pos = argv
        .iter()
        .position(|a| a == "--concurrent-fragments")
        .expect("N flag");
    assert_eq!(argv[n_pos + 1], "4");
}

#[test]
fn live_capture_argv_never_limit_rate() {
    // Throttling an endless capture would fall behind the live edge, so
    // even opted in the flag must not appear.
    let mut job = live_test_job();
    job.speed_limit = Some(512_000);
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--limit-rate"));
}

#[test]
fn hls_argv_mtime_when_set() {
    let mut job = direct_test_job();
    job.keep_server_date = true;
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    let pos = argv.iter().position(|a| a == "--mtime").expect("flag");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(pos < sep, "mtime must precede the URL separator");
    // Default off: no trace of the flag.
    job.keep_server_date = false;
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--mtime"));
}

#[test]
fn live_capture_argv_never_mtime() {
    // The live path remuxes through ffmpeg after capture, clobbering any
    // mtime yt-dlp set: excluded like the other VOD-only opt-ins.
    let mut job = live_test_job();
    job.keep_server_date = true;
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--mtime"));
}

#[test]
fn audio_only_legs_never_pass_an_extraction_quality() {
    // The preference is gone: audio-only extraction always runs at
    // yt-dlp's own default, so the flag must not appear on any leg.
    let mut job = direct_test_job();
    job.audio_only = true;
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "ba/b",
        false,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(argv.contains(&"--extract-audio".to_string()));
    assert!(argv.contains(&"--audio-format".to_string()));
    assert!(!argv.iter().any(|a| a == "--audio-quality"));
    let dest = std::path::Path::new("/tmp/dl/v.m4a");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(argv.contains(&"--extract-audio".to_string()));
    assert!(argv.contains(&"--audio-format".to_string()));
    assert!(!argv.iter().any(|a| a == "--audio-quality"));
    // Video legs never extract, so the flag must not appear there either.
    job.audio_only = false;
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--audio-quality"));
}

#[test]
fn live_capture_argv_never_audio_quality() {
    // Live rows remux through ffmpeg after capture — there is no
    // yt-dlp extraction step, so the flag must not appear.
    let mut job = live_test_job();
    job.audio_only = true;
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--audio-quality"));
}

#[test]
fn live_capture_argv_live_from_start_when_enabled() {
    // Opt-in live capture: record from the beginning of the stream
    // instead of the live edge.
    let mut job = live_test_job();
    job.live_from_start = true;
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    let pos = argv
        .iter()
        .position(|a| a == "--live-from-start")
        .expect("flag");
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert!(pos < sep, "flag must precede the URL separator");
    // Disabled: no trace of the flag.
    job.live_from_start = false;
    let argv = live_capture_argv(
        &job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--live-from-start"));
}

#[test]
fn fallback_to_live_edge_retries_unstopped_from_start_miss() {
    // The from-start attempt recorded nothing and wasn't stopped: one
    // retry from the live edge.
    assert!(fallback_to_live_edge(true, true, false, false));
}

#[test]
fn fallback_to_live_edge_never_overrides_or_repeats() {
    // Toggle off: the user's choice stands, no retry.
    assert!(!fallback_to_live_edge(true, false, false, false));
    // Not a live row: the builder never passes the flag anyway.
    assert!(!fallback_to_live_edge(false, true, false, false));
    // Stopped attempt: Stop must never come back as a fresh capture.
    assert!(!fallback_to_live_edge(true, true, true, false));
    // Already retried: exactly once, then the error stands.
    assert!(!fallback_to_live_edge(true, true, false, true));
}

#[test]
fn live_from_start_unsupported_matches_ytdlp_rejection() {
    // yt-dlp's exact wording (YoutubeDL.py `raise_no_formats`): the flag was
    // passed but no formats are downloadable from the start.
    let log = "[download] Sleeping 1 seconds ...\n\
         ERROR: [SomeSite] abc123: --live-from-start is passed, but there are no formats \
         that can be downloaded from the start. If you want to download from the current \
         time, use --no-live-from-start\n";
    assert!(live_from_start_unsupported(log));
}

#[test]
fn live_from_start_unsupported_ignores_other_errors() {
    // A generic failure mentioning the flag must not trigger the retry.
    assert!(!live_from_start_unsupported(
        "ERROR: --live-from-start is only supported with --wait-for-video 10\n"
    ));
    // The formats half alone is not the rejection either.
    assert!(!live_from_start_unsupported(
        "ERROR: no formats that can be downloaded from the start were listed\n"
    ));
    assert!(!live_from_start_unsupported(""));
}

#[test]
fn live_from_start_stays_off_non_live_rows() {
    // The flag is live-only: a non-live row never emits it, even with the
    // preference opted in — no live edge exists to rewind to.
    let mut job = direct_test_job();
    job.live_from_start = true;
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "bv+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--live-from-start"));
    let dest = std::path::Path::new("/tmp/dl/v.mp4");
    let argv = hls_download_argv(
        &job,
        "h1080",
        std::path::Path::new("/usr/bin/ffmpeg"),
        dest,
        None,
    );
    assert!(!argv.iter().any(|a| a == "--live-from-start"));
    // Even the live builder refuses a misrouted non-live row.
    let mut live_job = live_test_job();
    live_job.is_live = false;
    let argv = live_capture_argv(
        &live_job,
        "h720",
        std::path::Path::new("/tmp/dl/v.live.ts"),
        None,
    );
    assert!(!argv.iter().any(|a| a == "--live-from-start"));
}

#[test]
fn subtitle_language_index_value_round_trip() {
    assert_eq!(subtitle_language_index("off"), 0);
    assert_eq!(subtitle_language_value(0), "off");
    assert_eq!(subtitle_language_index("en"), 1);
    assert_eq!(subtitle_language_value(1), "en");
    assert_eq!(subtitle_language_index("zh"), 17);
    assert_eq!(subtitle_language_value(17), "zh");
    // Unknown settings and bad indexes fall back to Off (the schema default).
    assert_eq!(subtitle_language_index("xx"), 0);
    assert_eq!(subtitle_language_index(""), 0);
    assert_eq!(subtitle_language_value(99), "off");
    assert_eq!(
        subtitle_language_labels().len(),
        SUBTITLE_LANGUAGE_VALUES.len()
    );
}

/// Subtitle tokens that must never leak onto non-video legs. (`--ffmpeg-location`
/// is excluded: HLS always carries it; the part/live builders must not.)
const SUBTITLE_TOKENS: &[&str] = &[
    "--write-subs",
    "--sub-langs",
    "--write-auto-subs",
    "--convert-subs",
];

fn assert_no_subtitle_tokens(argv: &[String]) {
    for t in SUBTITLE_TOKENS {
        assert!(!argv.iter().any(|a| a == *t), "{t} leaked: {argv:?}");
    }
}

#[test]
fn subtitle_lang_active_allowlist() {
    // The configured code resolves verbatim; `off`, empty and unknown codes
    // (hand-edited dconf) resolve to off — never passed to `--sub-langs`.
    assert_eq!(subtitle_lang_active("en"), Some("en".to_string()));
    assert_eq!(subtitle_lang_active("zh"), Some("zh".to_string()));
    assert_eq!(subtitle_lang_active("off"), None);
    assert_eq!(subtitle_lang_active(""), None);
    assert_eq!(subtitle_lang_active("xx"), None);
    assert_eq!(subtitle_lang_active(" "), None);
    // Normalization: surrounding whitespace and case fold onto the list.
    assert_eq!(subtitle_lang_active(" EN "), Some("en".to_string()));
    // Regex-shaped values never reach yt-dlp (`--sub-langs` accepts
    // patterns, so only exact allowlist hits pass).
    assert_eq!(subtitle_lang_active("en,fr"), None);
    assert_eq!(subtitle_lang_active("en.*"), None);
}

fn subtitle_available(langs: &[&str]) -> std::collections::HashSet<String> {
    langs.iter().map(|l| l.to_string()).collect()
}

#[test]
fn pick_subtitle_lang_prefers_exact_match() {
    // The preferred language wins when the video offers it verbatim.
    let avail = subtitle_available(&["en", "fr", "de"]);
    assert_eq!(
        pick_subtitle_lang(&avail, &["fr", "en"]),
        Some("fr".to_string())
    );
}

#[test]
fn pick_subtitle_lang_falls_back_to_english() {
    // Preferred language missing: English is the fallback when offered.
    let avail = subtitle_available(&["en", "es"]);
    assert_eq!(
        pick_subtitle_lang(&avail, &["de", "en"]),
        Some("en".to_string())
    );
}

#[test]
fn pick_subtitle_lang_accepts_region_variant() {
    // `en` matches `en-us`: the concrete offered key is returned so
    // `--sub-langs` matches exactly.
    let avail = subtitle_available(&["en-us", "fr"]);
    assert_eq!(
        pick_subtitle_lang(&avail, &["en", "en"]),
        Some("en-us".to_string())
    );
}

#[test]
fn pick_subtitle_lang_none_when_nothing_offered() {
    // Neither the preference nor English is available: no subtitles.
    let avail = subtitle_available(&["fr", "de"]);
    assert_eq!(pick_subtitle_lang(&avail, &["ja", "en"]), None);
    let empty = subtitle_available(&[]);
    assert_eq!(pick_subtitle_lang(&empty, &["en", "en"]), None);
}

#[test]
fn pick_subtitle_lang_rejects_prefix_collisions() {
    // `en` must not match `eng` — only a `-`/`_` region separator counts.
    let avail = subtitle_available(&["eng", "fr"]);
    assert_eq!(pick_subtitle_lang(&avail, &["en", "en"]), None);
}

/// Fake yt-dlp for the subtitle language probe: prints the given info JSON on
/// `--dump-json`, fails otherwise.
fn fake_ytdlp_probe(dir: &std::path::Path, json: &str, fail: bool) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-probe");
    let script = if fail {
        "#!/bin/sh\nexit 1\n".to_string()
    } else {
        "#!/bin/sh\nfor a in \"$@\"; do\n    if [ \"$a\" = \"--dump-json\" ]; then\n        printf '%s' 'JSON'\n        exit 0\n    fi\ndone\nexit 1\n"
            .replace("JSON", &json.replace('\'', "'\"'\"'"))
    };
    std::fs::write(&bin, probe_guard(&script)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

fn probe_test_job(subtitles: Option<&str>) -> VideoJob {
    let mut job = direct_test_job();
    job.subtitles = subtitles.map(|s| s.to_string());
    job
}

#[test]
fn resolve_subtitle_lang_picks_preferred_when_offered() {
    let dir = std::env::temp_dir().join(format!("grab-probe-pref-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_probe(
        &dir,
        r#"{"subtitles":{"fr":[{"url":"http://x/fr","ext":"vtt"}]},"automatic_captions":{"en":[{"url":"http://x/en","ext":"vtt"}]}}"#,
        false,
    );
    let job = probe_test_job(Some("fr"));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        &fake,
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(Some("fr".to_string())));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_subtitle_lang_falls_back_to_english() {
    // Preferred language not offered, but English is (via automatic
    // captions): the English fallback wins.
    let dir = std::env::temp_dir().join(format!("grab-probe-en-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_probe(
        &dir,
        r#"{"subtitles":{"fr":[{"url":"http://x/fr","ext":"vtt"}]},"automatic_captions":{"en":[{"url":"http://x/en","ext":"vtt"}]}}"#,
        false,
    );
    let job = probe_test_job(Some("de"));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        &fake,
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(Some("en".to_string())));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_subtitle_lang_probe_failure_drops_subtitles() {
    // A dead probe (network, HTTP 429) yields no subtitles rather than
    // failing: the media download proceeds without subtitle flags.
    let dir = std::env::temp_dir().join(format!("grab-probe-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_probe(&dir, "", true);
    let job = probe_test_job(Some("en"));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        &fake,
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(None));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_subtitle_lang_no_preference_means_no_probe() {
    // Subtitles off: resolves to None without spawning anything.
    let job = probe_test_job(None);
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        std::path::Path::new("/nonexistent/yt-dlp"),
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(None));
}

#[test]
fn resolve_subtitle_lang_spawn_failure_drops_subtitles() {
    // The probe binary can't even start: the download must proceed without
    // subtitles (`Ok(None)`), not stop as if aborted (`Err`).
    let job = probe_test_job(Some("en"));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        std::path::Path::new("/nonexistent/yt-dlp"),
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(None));
}

#[test]
fn resolve_subtitle_lang_reuses_probe_json_without_probing() {
    // The media leg loads the probe's info JSON (--load-info-json): it
    // already lists the offered tracks, so the language comes from it with
    // no second extraction. The binary can't even start, so a probe would
    // yield `None` — the pick proves the JSON path.
    let mut job = probe_test_job(Some("en"));
    job.info_json = Some(serde_json::json!({
        "automatic_captions": {"en": [{"url": "http://x/en", "ext": "vtt"}]},
    }));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        std::path::Path::new("/nonexistent/yt-dlp"),
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(Some("en".to_string())));
}

#[test]
fn resolve_subtitle_lang_probe_json_outranks_a_fresh_probe() {
    // The probe JSON offers only French while the live page would offer
    // English: the JSON decides, so the fresh probe must not have run.
    let dir = std::env::temp_dir().join(format!("grab-probe-json-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_probe(
        &dir,
        r#"{"subtitles":{"en":[{"url":"http://x/en","ext":"vtt"}]}}"#,
        false,
    );
    let mut job = probe_test_job(Some("en"));
    job.info_json = Some(serde_json::json!({
        "subtitles": {"fr": [{"url": "http://x/fr", "ext": "vtt"}]},
    }));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        &fake,
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(None));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_subtitle_lang_probe_json_without_subtitle_info_falls_through() {
    // An extraction that emitted no subtitle maps says nothing about the
    // tracks: the fresh probe must still run.
    let dir = std::env::temp_dir().join(format!("grab-probe-nosub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_probe(
        &dir,
        r#"{"subtitles":{"fr":[{"url":"http://x/fr","ext":"vtt"}]}}"#,
        false,
    );
    let mut job = probe_test_job(Some("fr"));
    job.info_json = Some(serde_json::json!({"id": "abc", "title": "no subtitle maps"}));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        &fake,
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(Some("fr".to_string())));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_subtitle_lang_probes_when_probe_json_subtitle_maps_are_empty() {
    // A sanitized probe JSON carries empty subtitle maps. Key presence alone
    // must not conclude "no subtitles": the fresh probe still finds them.
    let dir = std::env::temp_dir().join(format!("grab-probe-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_probe(
        &dir,
        r#"{"subtitles":{"en":[{"url":"http://x/en","ext":"vtt"}]}}"#,
        false,
    );
    let mut job = probe_test_job(Some("en"));
    job.info_json = Some(serde_json::json!({
        "id": "abc",
        "subtitles": {},
        "automatic_captions": {},
        "chapters": [],
    }));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        &fake,
        &job,
        &mut abort_rx,
        None,
    ));
    assert_eq!(res, Ok(Some("en".to_string())));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp for the subtitle probe that emits an info JSON larger than the
/// OS pipe buffer (>64 KiB): real `--dump-json` output gets there on videos
/// with many subtitle tracks.
fn fake_ytdlp_big_probe(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-big-probe");
    let script = "#!/bin/sh\nfor a in \"$@\"; do\n    if [ \"$a\" = \"--dump-json\" ]; then\n        printf '{\"subtitles\":{\"en\":[{\"url\":\"http://x/en\",\"ext\":\"vtt\"}]},\"pad\":\"'\n        head -c 100000 /dev/zero | tr '\\000' 'x'\n        printf '\"}'\n        exit 0\n    fi\ndone\nexit 1\n";
    std::fs::write(&bin, probe_guard(script)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn resolve_subtitle_lang_drains_large_probe_output() {
    // Regression: the probe waited for the child before draining stdout, so
    // an info JSON larger than the pipe buffer stalled to the 60 s timeout
    // and subtitles were silently dropped. The drain must run concurrently
    // with the wait, so a big-but-fast probe resolves promptly.
    let dir = std::env::temp_dir().join(format!("grab-probe-big-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_big_probe(&dir);
    let job = probe_test_job(Some("en"));
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let start = std::time::Instant::now();
    let res = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        &fake,
        &job,
        &mut abort_rx,
        None,
    ));
    let elapsed = start.elapsed();
    assert_eq!(res, Ok(Some("en".to_string())));
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "probe stalled on >64 KiB output: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn merge_wait_is_bounded_by_wall_clock() {
    // Regression: a hung merge used to wait unbounded, parking the row and
    // its slot forever. The merge wall-clock must bound it instead.
    let mut child = tokio::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("sleep binary");
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        await_child(
            &mut child,
            true,
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(2),
        ),
    )
    .await;
    let _ = child.kill().await;
    match res {
        Ok(Err(_elapsed)) => {}
        other => panic!("hung merge was not bounded by the wall-clock: {other:?}"),
    }
}

#[tokio::test]
async fn await_child_still_bounds_stall_when_not_merging() {
    // The non-merge path is unchanged: the stall budget still applies while
    // downloading.
    let mut child = tokio::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("sleep binary");
    let res = await_child(
        &mut child,
        false,
        std::time::Duration::from_secs(2),
        std::time::Duration::from_secs(60),
    )
    .await;
    let _ = child.kill().await;
    assert!(
        res.is_err(),
        "stall budget did not fire while downloading: {res:?}"
    );
}

#[tokio::test]
async fn live_retry_aborts_stale_recording_watcher() {
    // Regression: the live-edge retry spawned a second file-growth watcher
    // without stopping the first, so "Recording…" was announced twice. The
    // guard must abort the stale watcher before the retry's watcher starts.
    let dir = std::env::temp_dir().join(format!("grab-watcher-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let shell = dir.join("v.1.mp4.part");
    let out = dir.join("grab-1.mp4");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // Attempt 1's watcher, aborted as the retry path does; the abort is
    // confirmed before bytes land so no race can double-announce.
    let w1 = spawn_recording_watcher(tx.clone(), shell.clone(), out.clone());
    w1.abort();
    assert!(w1.await.unwrap_err().is_cancelled());

    // Attempt 2's watcher, owned by the guard like the live loop does.
    let _w2 = RecordingWatcherGuard::new(spawn_recording_watcher(
        tx.clone(),
        shell.clone(),
        out.clone(),
    ));

    // The retry records: bytes land.
    tokio::fs::write(&shell, b"x").await.unwrap();

    // Exactly one "Recording…" may arrive, even across several poll cycles.
    let mut count = 0;
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(2));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            msg = rx.recv() => {
                if msg.is_none() { break; }
                count += 1;
            }
        }
    }
    assert_eq!(count, 1, "stale watcher double-announced Recording…");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sidecar_path_for_cases() {
    // yt-dlp drops `--write-subs` sidecars as `<out-stem>.<lang>.srt`
    // beside the `-o` path; Grab keeps the same shape beside the dest.
    assert_eq!(
        sidecar_path_for(std::path::Path::new("/tmp/dl/Clip.video.mp4"), "en"),
        std::path::Path::new("/tmp/dl/Clip.video.en.srt")
    );
    assert_eq!(
        sidecar_path_for(std::path::Path::new("/tmp/dl/Clip.mp4"), "ar"),
        std::path::Path::new("/tmp/dl/Clip.ar.srt")
    );
}

#[test]
fn finished_sidecars_escape_part_namespace() {
    // Structural: a collected `<stem>.<lang>.srt` can never match Grab's part
    // infixes, so `clean_dest_parts` leaves finished sidecars alone.
    for lang in SUBTITLE_LANGUAGE_VALUES {
        if *lang == "off" {
            continue;
        }
        let name = format!("Clip.{lang}.srt");
        assert!(!is_grab_part(&name, "Clip"), "{name} must not match");
    }
}

#[test]
fn collect_sidecar_moves_and_ignores_missing() {
    let dir = std::env::temp_dir().join(format!("grab-sidecar-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("Clip.video.mp4");
    let dest = dir.join("Clip.mp4");
    std::fs::write(dir.join("Clip.video.en.srt"), b"subs").unwrap();
    collect_sidecar(&sidecar_path_for(&out, "en"), &dest, "en");
    assert_eq!(std::fs::read(dir.join("Clip.en.srt")).unwrap(), b"subs");
    assert!(!dir.join("Clip.video.en.srt").exists());
    // A page that published no subtitles: missing source is a quiet no-op.
    collect_sidecar(&sidecar_path_for(&out, "fr"), &dest, "fr");
    assert!(!dir.join("Clip.fr.srt").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp for HLS. Phase-aware like the real two-phase flow: the media leg
/// writes bytes, the `--skip-download` subtitle leg drops an `en` sidecar
/// beside the `-o` template (what the real binary does for `--write-subs`).
fn fake_ytdlp_hls_subs(dir: &std::path::Path) -> std::path::PathBuf {
    // Simulates yt-dlp for the HLS subtitle flow: the language probe
    // (`--dump-json`) reports en/fr subtitles; the media leg writes the media
    // file plus the `<stem>.<id>.hls.en.srt` sidecar that `--write-subs` produces.
    let bin = dir.join("fake-ytdlp-hls-subs");
    std::fs::write(
        &bin,
        probe_guard(r#"#!/bin/sh
out=""
dump=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    if [ "$a" = "--dump-json" ]; then dump="1"; fi
    prev="$a"
done
if [ -n "$dump" ]; then
    printf '{"subtitles":{"en":[{"url":"http://x/en","ext":"vtt"}],"fr":[{"url":"http://x/fr","ext":"vtt"}]},"automatic_captions":{}}'
    exit 0
fi
stem="$(basename "$out" | sed 's/%(ext)s/mp4/')"
media="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$media"
side="$(printf '%s' "$stem" | sed 's/\.mp4$//').en.srt"
printf 'subbytes' > "$(dirname "$out")/$side"
exit 0
"#),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn hls_collects_sidecar_beside_finished_file() {
    // End to end on the Critical path: the sidecar dropped as
    // `<stem>.<id>.hls.en.srt` must be collected as `<stem>.en.srt` — never
    // orphaned under the part name.
    let dir = std::env::temp_dir().join(format!("grab-fakehls-subs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_subs(&dir);
    let staging = dir.join("staging");
    let job = VideoJob {
        referer: None,
        item_id: 1,
        page_url: "https://x.com/u/status/1".into(),
        playlist_item_id: None,
        quality: "best".into(),
        audio_only: false,
        dest: dir.join("v.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: true,
        cookies_browser: "none".into(),
        login_config: None,
        login_password: None,
        subtitles: Some("en".into()),
        embed_subs: false,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: None,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"hlsbytes");
    assert_eq!(std::fs::read(dir.join("v.en.srt")).unwrap(), b"subbytes");
    let hls_prefix = hls_staging_prefix(&job.dest, job.item_id);
    assert!(
        !dir.join(format!("{hls_prefix}en.srt")).exists(),
        "part-namespaced sidecar must be collected, not orphaned"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hls_embed_skips_sidecar_collection() {
    // Embed mode lets yt-dlp mux the tracks itself (`--embed-subs`): the part
    // sidecar it also wrote must be deleted outright, never collected.
    let dir = std::env::temp_dir().join(format!("grab-fakehls-embed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls_subs(&dir);
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    job.subtitles = Some("en".into());
    job.embed_subs = true;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"hlsbytes");
    assert!(
        !dir.join("v.en.srt").exists(),
        "embedded subtitles must not leave a sidecar"
    );
    let hls_prefix = hls_staging_prefix(&job.dest, job.item_id);
    assert!(
        !dir.join(format!("{hls_prefix}en.srt")).exists(),
        "part-namespaced sidecar must not be orphaned"
    );
    assert!(
        !dir.join("v.mp4.embedtmp").exists(),
        "embed temp must be renamed away, not littered"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subtitle_leg_failure_cannot_sink_media() {
    // The 429 regression, end to end: the subtitle language probe fails like
    // an HTTP 429. The download must still succeed with the media intact and
    // no subtitles — the probe failure only logs, and the media leg runs
    // without subtitle flags.
    let dir = std::env::temp_dir().join(format!("grab-fakehls-subfail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp-subfail");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
skip=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    if [ "$a" = "--skip-download" ]; then skip="1"; fi
    prev="$a"
done
if [ -n "$skip" ]; then
    echo "ERROR: [Video] 1: Unable to download subtitles: HTTP Error 429: Too Many Requests" >&2
    exit 1
fi
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
printf 'hlsbytes' > "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let staging = dir.join("staging");
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    job.subtitles = Some("en".into());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &bin,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut abort_rx,
    ));
    assert!(
        matches!(res, Ok(Some(_))),
        "subtitle 429 must not fail the download: {res:?}"
    );
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"hlsbytes");
    assert!(
        !dir.join("v.en.srt").exists(),
        "no subtitles were fetched, so no sidecar may appear"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp for the unified path: expands `%(ext)s`, prints template
/// progress + a merge line + the after_move path. Phase-aware like the real
/// two-phase flow: the media leg writes bytes, the `--skip-download` subtitle
/// leg writes only the sidecar.
fn fake_ytdlp(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
dump=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    if [ "$a" = "--dump-json" ]; then dump="1"; fi
    prev="$a"
done
echo "$@" >> "$(dirname "$out").argv.log"
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/; s/%(title)s/Test Title/')"
stem="$(basename "$out" .mp4)"
if [ -n "$dump" ]; then
    printf '{"subtitles":{"en":[{"url":"http://x/en","ext":"vtt"}]},"automatic_captions":{}}'
    exit 0
fi
echo "[Grab];downloading;7;7;7;1000;0"
echo "[Merger] Merging formats"
echo "$out"
printf 'unified' > "$out"
printf 'subtitles' > "$(dirname "$out")/$stem.en.srt"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Fake yt-dlp that fails like a 403: surfaces the tail, no retry.
fn fake_ytdlp_fail(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-fail");
    std::fs::write(
        &bin,
        probe_guard(
            "#!/bin/sh\necho 'ERROR: [Video] 1: Unable to download: 403 Forbidden' >&2\nexit 1\n",
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}
/// Fake yt-dlp for live that behaves like a killed recorder: bytes land in
/// the `.part` shell, no progress line, then a clean exit after a beat.
fn fake_ytdlp_live_shell_only(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-live-shell");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
printf 'tsbytes' > "$out.part"
sleep 2
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn live_part_shell_announces_recording_and_is_swept() {
    // Two live bugs in one: the watcher polled the `-o` path (empty until
    // finalize) instead of the growing `.part` shell; the shell also survived stop.
    let dir = std::env::temp_dir().join(format!("grab-fakelive-shell-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live_shell_only(&dir);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"tsbytes");
    let phases: Vec<String> = {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let crate::engine_msg::EngineMsg::Phase(p) = msg {
                out.push(p);
            }
        }
        out
    };
    assert!(
        phases.iter().any(|p| p.contains("Recording")),
        "shell growth must announce Recording, phases seen: {phases:?}"
    );
    assert!(
        !dir.join("v.1.mp4.part").exists(),
        "stopped capture must not leave its shell behind"
    );
    assert!(
        !dir.join("v.1.mp4.part").exists(),
        "capture shell must not leak beside the finished file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stem_reserved_in_matches_namespace_only() {
    let names: Vec<String> = [
        "Clip.video.mp4",
        "Clip.video.mp4.part",
        "Clip.audio.webm",
        "Clip.hls.mp4",
        "Clip.2.hls.mp4",
        "Clip.live.ts",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert!(stem_reserved_in(&names, "Clip"));
    // Finished files, foreign stems and lookalikes reserve nothing.
    // (Sidecars live in the `subs` list below — they reserve by design.)
    let clean: Vec<String> = [
        "Clip.mp4",
        "Other.video.mp4",
        "Clip.video-notes.txt",
        "Clip.mp4.part",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert!(!stem_reserved_in(&clean, "Clip"));
    assert!(!stem_reserved_in(&names, "Other"));
    // Dot boundary: a longer stem sharing the prefix does not match.
    assert!(!stem_reserved_in(&names, "Clippy"));
    // Empty stems never match, even against dotfiles shaped like parts.
    assert!(!stem_reserved_in(&[".video.mp4".to_string()], ""));
    assert!(!stem_reserved_in(&[], "Clip"));
    // Subtitle sidecars reserve the stem (delete trashes every offered code);
    // bare or unknown-code names do not.
    let subs: Vec<String> = ["Clip.en.srt", "Clip.fr.srt"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert!(stem_reserved_in(&subs, "Clip"));
    let bare: Vec<String> = ["Clip.srt", "Clip.eng.srt", "Clip.EN.srt"]
        // "eng" is unknown *today*: if it ever joins the offered list,
        // this case flips to reserving (correctly) — update then.
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert!(!stem_reserved_in(&bare, "Clip"));
}

#[test]
fn dir_file_names_snapshots_dir() {
    let dir = std::env::temp_dir().join(format!("grab-dirnames-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.iso"), b"x").unwrap();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let mut names = dir_file_names(&dir);
    names.sort();
    assert_eq!(names, vec!["a.iso".to_string(), "sub".to_string()]);
    assert!(dir_file_names(&dir.join("missing-dir")).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn collect_sidecar_never_clobbers() {
    // A foreign sidecar arriving mid-download survives collection: ours stays
    // beside the part file for row removal to sweep.
    let dir = std::env::temp_dir().join(format!("grab-sidecar-noclobber-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("Clip.video.mp4");
    let dest = dir.join("Clip.mp4");
    std::fs::write(dir.join("Clip.video.en.srt"), b"ours").unwrap();
    std::fs::write(dir.join("Clip.en.srt"), b"foreign").unwrap();
    collect_sidecar(&sidecar_path_for(&out, "en"), &dest, "en");
    assert_eq!(std::fs::read(dir.join("Clip.en.srt")).unwrap(), b"foreign");
    assert_eq!(
        std::fs::read(dir.join("Clip.video.en.srt")).unwrap(),
        b"ours"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── unified direct downloads (fake yt-dlp) ───────────────────────────

#[test]
fn unified_runner_downloads_claims_and_collects() {
    // One spawn: merge flags on the wire, after_move discovery, atomic claim,
    // sidecar collected, Merging phase announced, progress reported.
    let dir = std::env::temp_dir().join(format!("grab-fakeunified-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    job.subtitles = Some("en".into());
    // Exercise the probe-info temp path: it must live in private scratch, not
    // beside the finished download.
    job.info_json = Some(serde_json::json!({"id": "v123"}));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let gate = AttemptGate::new();
    let res = crate::runtime::tokio_rt().block_on(run_unified_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &gate,
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "v123+a456/bv*+ba/b",
        Some("mp4"),
        Some(7),
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(7))), "got {res:?}");
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"unified");
    assert!(
        gate.was_delivered(),
        "the unified leg delivered a file without recording it: the orphan \
         finalizer would never know to reclaim it"
    );
    assert_eq!(std::fs::read(dir.join("v.en.srt")).unwrap(), b"subtitles");
    // Nothing JSON may remain in the download dirs: the probe temp is runtime
    // scratch and the manifest lives under the state root.
    for dir in [&dir, &staging] {
        let leftovers: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".json"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "JSON left in {}: {leftovers:?}",
            dir.display()
        );
    }
    let mut progress = false;
    let mut merging = false;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            crate::engine_msg::EngineMsg::Progress { downloaded: 7, .. } => progress = true,
            crate::engine_msg::EngineMsg::Phase(p) if p.contains("Merging") => merging = true,
            _ => {}
        }
    }
    assert!(progress, "progress reported");
    assert!(merging, "merge phase announced");
    let logged = std::fs::read_to_string(dir.join("staging.argv.log")).unwrap();
    assert!(logged.contains("-f v123+a456/bv*+ba/b"), "{logged}");
    assert!(logged.contains("--merge-output-format mp4"), "{logged}");
    // Staging output is named after the row's dest stem plus the item id
    // (stable across attempts), never the re-resolved title. The id keeps
    // the template distinct from `dest` itself.
    assert!(logged.contains("v.1.%(ext)s"), "{logged}");
    assert!(!logged.contains("%(title)s"), "{logged}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_unified_leg_finishing_over_a_live_recording_leaves_it_alone() {
    // End-to-end proof for the wiring, not just the sweep helper: a VOD retry
    // shares the row's staging with the live path and used to end in
    // `remove_dir_all`, and the unplaceable recording is often the only copy.
    let dir = std::env::temp_dir().join(format!("grab-unified-keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let recording = staging.join("final.1.mp4");
    std::fs::write(&recording, b"an unplaceable live recording").unwrap();
    std::fs::write(staging.join("final.1.mp4.lease"), b"").unwrap();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel();
    let res = crate::runtime::tokio_rt().block_on(run_unified_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "v123+a456/bv*+ba/b",
        Some("mp4"),
        Some(7),
        &mut abort_rx,
    ));
    assert!(
        matches!(res, Ok(Some(7))),
        "the VOD leg itself must succeed: {res:?}"
    );
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"unified");
    assert_eq!(
        std::fs::read(&recording).unwrap(),
        b"an unplaceable live recording",
        "a non-live leg finishing over a live recording destroyed it: the \
         row rerouted and the recording went with it"
    );
    assert!(recording.with_extension("mp4.lease").exists(), "lease lost");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unified_runner_surfaces_failure_tail() {
    // A 403-style failure surfaces yt-dlp's line and claims nothing.
    let dir = std::env::temp_dir().join(format!("grab-fakeunified-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_fail(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_unified_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "v123+a456/bv*+ba/b",
        Some("mp4"),
        None,
        &mut abort_rx,
    ));
    match res {
        Err(e) => assert!(e.to_string().contains("403"), "tail surfaces: {e}"),
        ok => panic!("expected failure, got {ok:?}"),
    }
    assert!(!job.dest.exists(), "nothing claimed");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unified_runner_abort_stays_quiet() {
    // Dropping the abort sender mid-spawn resolves Ok(None) — the
    // caller (pauser/canceller) owns the row state, so no error.
    let dir = std::env::temp_dir().join(format!("grab-fakeunified-abort-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp");
    std::fs::write(&bin, probe_guard("#!/bin/sh\nsleep 60\nexit 0\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let handle = std::thread::spawn(move || {
        crate::runtime::tokio_rt().block_on(run_unified_ytdlp(
            &YtdlpAttemptContext {
                youtube_bin: &bin,
                ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
                staging: &staging,
                gate: &AttemptGate::new(),
                timeout: std::time::Duration::from_secs(30),
                tx,
                playlist_index: None,
            },
            &job,
            "v123+a456/bv*+ba/b",
            Some("mp4"),
            None,
            &mut abort_rx,
        ))
    });
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(abort_tx);
    let res = handle.join().expect("thread joins");
    assert!(matches!(res, Ok(None)), "abort is quiet, got {res:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unified_runner_refuses_existing_dest() {
    // Overwrite pre-flight at the claim: a finished file at dest fails the
    // row for requeue instead of clobbering it.
    let dir = std::env::temp_dir().join(format!("grab-fakeunified-ow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    std::fs::write(&job.dest, b"already").unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_unified_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "v123+a456/bv*+ba/b",
        Some("mp4"),
        None,
        &mut abort_rx,
    ));
    match res {
        Err(e) => assert_eq!(e.to_string(), crate::engine_msg::DEST_EXISTS, "{e}"),
        ok => panic!("expected pre-flight refusal, got {ok:?}"),
    }
    assert_eq!(std::fs::read(&job.dest).unwrap(), b"already");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unified_runner_rejects_empty_output() {
    // A zero-byte "completed" download must fail, not claim an empty
    // Done row: the old split path enforced the same contract.
    let dir = std::env::temp_dir().join(format!("grab-fakeunified-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fake-ytdlp-empty");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
: > "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_unified_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &bin,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "v123+a456/bv*+ba/b",
        Some("mp4"),
        None,
        &mut abort_rx,
    ));
    match res {
        Err(e) => assert!(e.to_string().contains("empty stream"), "got {e}"),
        ok => panic!("expected empty-stream failure, got {ok:?}"),
    }
    assert!(!job.dest.exists(), "nothing claimed");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── unified direct-download spec ─────────────────────────────────────

#[test]
fn unified_format_spec_matrix() {
    // No ID pinning: height-based video + best audio, always.
    assert_eq!(
        unified_format_spec(Some("v123"), "a456", "1080p", false),
        ("bv*[height<=1080]+ba/b".to_string(), true)
    );
    // Best quality (no height cap): unbounded video fallback.
    assert_eq!(
        unified_format_spec(Some("v1"), "a2", "best", false),
        ("bv*+ba/b".to_string(), true)
    );
    // Adopted single file: height-based video + best audio.
    assert_eq!(
        unified_format_spec(None, "m789", "1080p", false),
        ("bv*[height<=1080]+ba/b".to_string(), true)
    );
    // Dialog audio-only choice: best audio, never merges, never drifts into video.
    assert_eq!(
        unified_format_spec(Some("v123"), "a456", "1080p", true),
        ("ba/b".to_string(), false)
    );
    // IDs are ignored entirely.
    assert_eq!(
        unified_format_spec(Some("v1/a2"), "a456", "1080p", false),
        ("bv*[height<=1080]+ba/b".to_string(), true)
    );
    assert_eq!(
        unified_format_spec(Some("v123"), "a[456]", "1080p", false),
        ("bv*[height<=1080]+ba/b".to_string(), true)
    );
    assert_eq!(
        unified_format_spec(Some(""), "a456", "1080p", false),
        ("bv*[height<=1080]+ba/b".to_string(), true)
    );
    assert_eq!(
        unified_format_spec(None, "a,456", "1080p", false),
        ("bv*[height<=1080]+ba/b".to_string(), true)
    );
}

#[test]
fn merge_output_ext_maps_supported_or_mp4() {
    assert_eq!(merge_output_ext("mp4"), "mp4");
    assert_eq!(merge_output_ext("webm"), "webm");
    assert_eq!(merge_output_ext("mkv"), "mkv");
    // Unsupported containers fall back to mp4 (a working file beats a
    // failed merge); matching is case-insensitive.
    assert_eq!(merge_output_ext("avi"), "mp4");
    assert_eq!(merge_output_ext("mov"), "mp4");
    assert_eq!(merge_output_ext("WEBM"), "webm");
    assert_eq!(merge_output_ext(""), "mp4");
}

#[test]
fn unified_candidate_names_claimable_output() {
    // Merge-fragment leftovers, `.part` shells, sidecars and metadata
    // droppings are never claimed, on either discovery path.
    // The template is named after the dest stem, but the staging dir is dedicated
    // to this download, so any non-hidden media file is a candidate. "other.mp4"
    // is claimable because it could be a video titled "other".
    assert!(unified_candidate("My Video.mp4"));
    assert!(
        unified_candidate("Clip.MP4"),
        "extension match is case-insensitive"
    );
    assert!(unified_candidate("Clip.mka") && unified_candidate("Clip.ts"));
    for junk in [
        "Clip.jpg",
        "Clip.webp",
        "Clip.info.json",
        "Clip.description",
        "Clip",
    ] {
        assert!(!unified_candidate(junk), "{junk} is not a claimable output");
    }
    assert!(unified_candidate("media.mp4"));
    assert!(unified_candidate("other.mp4"));
    assert!(!unified_candidate("media.f399.mp4"));
    assert!(!unified_candidate("media.f251.webm"));
    assert!(!unified_candidate("media.mp4.part"));
    assert!(!unified_candidate("media.en.srt"));
    assert!(!unified_candidate("media.ytdl"));
    assert!(!unified_candidate("media.temp"));
    assert!(!unified_candidate(".hidden.mp4"));
}

#[test]
fn is_ytdlp_fragment_names_merge_temps() {
    assert!(is_ytdlp_fragment("media.f399.mp4"));
    assert!(is_ytdlp_fragment("media.f251.webm"));
    assert!(!is_ytdlp_fragment("media.mp4"));
    assert!(!is_ytdlp_fragment("media.en.srt"));
    assert!(!is_ytdlp_fragment("media.mp4.part"));
    assert!(!is_ytdlp_fragment("media.f.mp4"));
    assert!(!is_ytdlp_fragment("media.%(ext)s"));
}

#[test]
fn discover_unified_output_prefers_after_move_and_excludes() {
    // after_move wins when valid; otherwise the largest owned temp wins the
    // scan, whatever else litters staging.
    let dir = std::env::temp_dir().join(format!("grab-discover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let prefix = "media.42.";
    std::fs::write(staging.join("media.42.f399.mp4"), b"fragment").unwrap();
    std::fs::write(staging.join("media.42.mp4.part"), b"partial").unwrap();
    std::fs::write(staging.join("media.en.srt"), b"subs").unwrap();
    // A user's own media file, larger than ours: never claimed by the scan.
    std::fs::write(staging.join("media.mp4"), vec![b'x'; 64]).unwrap();
    std::fs::write(staging.join("media.42.mp4"), b"output12").unwrap();
    let out = staging.join("media.42.mp4");
    assert_eq!(
        discover_unified_output(&staging, prefix, Some(out.to_str().unwrap())),
        Some(out.clone())
    );
    // after_move pointing outside staging, at an excluded name, or at a file
    // outside this attempt's prefix falls back to the scoped scan instead of
    // claiming foreign bytes.
    assert_eq!(
        discover_unified_output(&staging, prefix, Some("/tmp/elsewhere.mp4")),
        Some(out.clone())
    );
    assert_eq!(
        discover_unified_output(
            &staging,
            prefix,
            Some(staging.join("media.en.srt").to_str().unwrap()),
        ),
        Some(out.clone())
    );
    assert_eq!(
        discover_unified_output(
            &staging,
            prefix,
            Some(staging.join("media.mp4").to_str().unwrap()),
        ),
        Some(out.clone())
    );
    // A symlink with this row's prefix is still not a file this attempt owns.
    // A bigger target makes an unsafe follow in the fallback scan observable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let external = dir.join("foreign-large.mp4");
        std::fs::write(&external, vec![b'x'; 4096]).unwrap();
        let link = staging.join("media.42.foreign.mp4");
        symlink(&external, &link).unwrap();
        assert_eq!(
            discover_unified_output(&staging, prefix, None),
            Some(out.clone()),
            "the fallback scan must ignore symlinked output candidates"
        );

        // The after_move fast path must reject the link itself before
        // canonicalizing it. A target inside a nested staging directory has
        // a matching basename but is not a direct output candidate.
        let nested = staging.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let nested_target = nested.join("media.42.foreign-target.mp4");
        std::fs::write(&nested_target, vec![b'x'; 8192]).unwrap();
        let after_move_link = staging.join("media.42.foreign-link.mp4");
        symlink(&nested_target, &after_move_link).unwrap();
        assert_eq!(
            discover_unified_output(&staging, prefix, Some(after_move_link.to_str().unwrap()),),
            Some(out.clone()),
            "after_move must not adopt a symlink target from a nested directory"
        );
    }

    // Nothing owned at all: no output, even with foreign media present.
    let foreign_only = dir.join("foreign");
    std::fs::create_dir_all(&foreign_only).unwrap();
    std::fs::write(foreign_only.join("media.mp4"), b"user media").unwrap();
    std::fs::write(foreign_only.join("media.f1.mp4"), b"frag").unwrap();
    assert_eq!(discover_unified_output(&foreign_only, prefix, None), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unified_argv_takes_subtitle_flags() {
    // The resolved subtitle language rides on the media leg: fetch flags plus
    // `--embed-subs` when the embed preference is on.
    let mut job = direct_test_job();
    job.subtitles = Some("en".into());
    job.embed_subs = true;
    let out = std::path::Path::new("/tmp/staging/media.%(ext)s");
    let argv = unified_download_argv(
        &job,
        "v123+a456/bv*+a456/bv*+ba/b",
        true,
        "mp4",
        std::path::Path::new("/usr/bin/ffmpeg"),
        out,
        None,
    );
    for t in SUBTITLE_TOKENS {
        assert!(argv.iter().any(|a| a == *t), "{t} missing: {argv:?}");
    }
    assert!(
        argv.iter().any(|a| a == "--embed-subs"),
        "--embed-subs missing: {argv:?}"
    );
    let sep = argv.iter().position(|a| a == "--").expect("separator");
    assert_eq!(argv[argv.len() - 1], "https://x.com/u/status/1");
    assert!(sep < argv.len() - 1, "{argv:?}");
}

/// Fake yt-dlp emitting two format legs like a real merged download: video
/// 0→100 + `finished`, audio 0→50 + `finished`, then merge line and after_move.
fn fake_ytdlp_two_legs(dir: &std::path::Path) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-two-legs");
    std::fs::write(
        &bin,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
out="$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')"
echo "[Grab];downloading;0;100;100;1000;5"
echo "[Grab];downloading;100;100;100;1000;0"
echo "[Grab];finished;100;100;100;0;0"
echo "[Grab];downloading;0;50;50;1000;5"
echo "[Grab];downloading;50;50;50;1000;0"
echo "[Grab];finished;50;50;50;0;0"
echo "[Merger] Merging formats"
echo "$out"
printf 'twolegs' > "$out"
exit 0
"#,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn unified_runner_sums_two_leg_progress() {
    // `downloaded_bytes` resets per leg; banking each on its `finished` line
    // must report the SUM (100+50) — plain max would stall the bar at ~66%.
    let dir = std::env::temp_dir().join(format!("grab-faketwolegs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_two_legs(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<crate::video::StopIntent>();
    let res = crate::runtime::tokio_rt().block_on(run_unified_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &AttemptGate::new(),
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "v1+a2/bv*+a2/bv*+ba/b",
        Some("mp4"),
        Some(150),
        &mut abort_rx,
    ));
    assert!(matches!(res, Ok(Some(_))), "got {res:?}");
    let mut max_seen = 0u64;
    while let Ok(msg) = rx.try_recv() {
        if let crate::engine_msg::EngineMsg::Progress { downloaded, .. } = msg {
            max_seen = max_seen.max(downloaded);
        }
    }
    assert_eq!(max_seen, 150, "progress must sum both legs");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn has_fetchable_media_matrix() {
    // Dialog probe criterion: mirror the worker's acceptance (plain
    // HTTPS, URL present, no DRM) without container specifics.
    let yes = test_video(serde_json::json!([test_format_full(
        "v",
        "avc1.640028",
        "none",
        Some(720),
        None,
        "https",
        false,
    ),]));
    assert!(has_fetchable_media(&yes));
    // Empty extraction: plain file fallback.
    let none = test_video(serde_json::json!([]));
    assert!(!has_fetchable_media(&none));
    // DRM-only page: nothing fetchable. Explicit no-DRM behaves
    // like absent (the worker treats both as fetchable).
    let drm = test_video(serde_json::json!([test_format_full(
        "d",
        "avc1.640028",
        "none",
        Some(720),
        None,
        "https",
        true
    ),]));
    assert!(!has_fetchable_media(&drm));
    // Non-manifest transports (DASH segments, RTMP) are not fetchable.
    let dash = test_video(serde_json::json!([
        {
            "format": "d1",
            "format_id": "d1",
            "protocol": "http_dash_segments",
            "ext": "mp4",
            "url": "https://cdn.example/d1.mp4",
            "vcodec": "avc1.640028",
            "acodec": "none",
            "http_headers": {},
        },
    ]));
    assert!(!has_fetchable_media(&dash));
    // Explicit no-DRM: same as absent, per the DRM case above.
    let nodrm = test_video(serde_json::json!([
        {
            "format": "v",
            "format_id": "v",
            "protocol": "https",
            "ext": "mp4",
            "url": "https://cdn.example/v.mp4",
            "vcodec": "avc1.640028",
            "acodec": "none",
            "has_drm": false,
            "http_headers": {},
        },
    ]));
    assert!(has_fetchable_media(&nodrm));
    // HLS-manifest page: the worker pulls variants itself.
    let hls = test_video(serde_json::json!([test_format_full(
        "h",
        "avc1",
        "mp4a.40.2",
        Some(720),
        None,
        "m3u8_native",
        false
    ),]));
    assert!(has_fetchable_media(&hls));
}

#[test]
fn is_http_url_matrix() {
    assert!(is_http_url("https://example.com/f.iso"));
    assert!(is_http_url("http://example.com/v"));
    assert!(!is_http_url("magnet:?xt=urn:btih:abc"));
    assert!(!is_http_url("file:///tmp/x.mp4"));
    assert!(!is_http_url("not a url"));
    assert!(!is_http_url(""));
}

#[test]
fn is_direct_file_url_matrix() {
    // Obvious files skip the probe: archives, installers, documents,
    // and direct media (the plain engine handles those better anyway).
    for url in [
        "https://example.com/f.iso",
        "https://example.com/a.ZIP",
        "https://example.com/v.mp4?download=1",
        "https://example.com/song.mp3#t=10",
        "https://example.com/archive.tar.gz",
        "https://example.com/x.torrent",
        "https://example.com/setup.pkg",
        "http://example.com/doc.pdf",
        "https://example.com/com.brave.Origin.flatpakref",
        "https://example.com/app.AppImage",
        "https://example.com/photo.heic",
        "https://example.com/book.epub",
        "https://example.com/data.sqlite",
    ] {
        assert!(is_direct_file_url(url), "{url}");
    }
    // Pages, scripts, streams, feeds and odd schemes always probe. Extensionless
    // terminals are not extensions: `/md` must probe like any page.
    for url in [
        "https://www.youtube.com/watch?v=x",
        "https://example.com/article",
        "https://example.com/",
        "https://example.com",
        "https://example.com/download",
        "https://example.com/md",
        "https://example.com/raw",
        "https://example.com/page.html",
        "https://example.com/app.php",
        "https://example.com/feed.xml",
        "https://example.com/stream.m3u",
        "https://example.com/stream.m3u8",
        "https://example.com/list.pls",
        "https://example.com/seg.ts",
        "magnet:?xt=urn:btih:abc",
        "file:///tmp/x.mp4",
        "not a url",
        "",
    ] {
        assert!(!is_direct_file_url(url), "{url}");
    }
}

#[test]
fn is_stream_manifest_url_matrix() {
    // DASH/HLS manifests are never plain downloads: URI activation must open
    // the card (which probes them) instead of saving the manifest XML as a file.
    for url in [
        "https://example.com/video.mpd",
        "https://example.com/V.MPD",
        "https://example.com/video.mpd?token=abc",
        "https://example.com/stream.m3u8",
        "https://example.com/stream.m3u",
        "https://example.com/list.pls",
        "http://example.com/live.m3u8#frag",
    ] {
        assert!(is_stream_manifest_url(url), "{url}");
    }
    // Direct files, segments, pages and odd schemes are not manifests.
    for url in [
        "https://example.com/v.mp4",
        "https://example.com/seg.ts",
        "https://www.youtube.com/watch?v=x",
        "https://example.com/article",
        "https://example.com/",
        "https://example.com/mpd",
        "https://example.com/video.mpd.bak",
        "magnet:?xt=urn:btih:abc",
        "file:///tmp/x.mpd",
        "not a url",
        "",
    ] {
        assert!(!is_stream_manifest_url(url), "{url}");
    }
}

#[test]
fn direct_file_exts_stay_sorted() {
    // `binary_search` requires it; this fails the edit that appends
    // out of order instead of the user whose probe misroutes.
    let mut sorted = DIRECT_FILE_EXTS.to_vec();
    sorted.sort_unstable();
    if sorted != DIRECT_FILE_EXTS {
        let at = sorted
            .iter()
            .zip(DIRECT_FILE_EXTS.iter())
            .position(|(a, b)| a != b);
        panic!("DIRECT_FILE_EXTS out of order at {at:?}");
    }
}

#[test]
fn a_discard_before_the_commit_delivers_nothing() {
    // The live leg must consult the gate, not just the stop signal: the signal
    // is only a prompt, and a prompt can arrive after the worker stops looking.
    let dir = std::env::temp_dir().join(format!("grab-gate-discard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live(&dir, false);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let dest = job.dest.clone();

    let gate = AttemptGate::new();
    assert!(
        gate.discard(),
        "the removal claims the row before the worker starts"
    );

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &gate,
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        stop_rx,
    ));
    assert!(
        matches!(res, Ok(None)),
        "a discarded attempt must not deliver: {res:?}"
    );
    assert!(!dest.exists(), "a discarded capture was delivered");
    assert!(
        !gate.was_delivered(),
        "the gate must not record a delivery that never happened"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_commit_before_the_discard_delivers_and_is_recorded() {
    // The mirror: when the commit wins, the file *is* placed, and the gate
    // says so — which is what tells the finalizer there is an orphan.
    let dir = std::env::temp_dir().join(format!("grab-gate-commit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_yt = fake_ytdlp_live(&dir, false);
    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let dest = job.dest.clone();

    let gate = AttemptGate::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let res = crate::runtime::tokio_rt().block_on(run_live_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake_yt,
            ffmpeg_bin: &fake_ff,
            staging: &staging,
            gate: &gate,
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "https://youtu.be/grabtest",
        "h1080",
        stop_rx,
    ));
    assert!(
        matches!(res, Ok(Some(_))),
        "an un-discarded attempt must deliver: {res:?}"
    );
    assert!(dest.exists(), "nothing was placed");
    assert!(gate.was_delivered(), "the gate must record the delivery");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_unified_leg_honours_a_discard_before_its_commit() {
    let dir = std::env::temp_dir().join(format!("grab-gate-unified-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mp4");
    let dest = job.dest.clone();

    let gate = AttemptGate::new();
    assert!(gate.discard());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
    let res = crate::runtime::tokio_rt().block_on(run_unified_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &gate,
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "v123+a456/bv*+ba/b",
        Some("mp4"),
        Some(7),
        &mut stop_rx,
    ));
    assert!(
        matches!(res, Ok(None)),
        "a discarded VOD attempt must not deliver: {res:?}"
    );
    assert!(!dest.exists(), "a discarded VOD attempt was delivered");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_hls_leg_honours_a_discard_before_its_commit() {
    let dir = std::env::temp_dir().join(format!("grab-gate-hls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_ytdlp_hls(&dir);
    // Production staging is the destination dir itself: parts land beside dest.
    let staging = dir.clone();
    let mut job = direct_test_job();
    job.dest = dir.join("v.mkv");
    let dest = job.dest.clone();

    let gate = AttemptGate::new();
    assert!(gate.discard());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
    let res = crate::runtime::tokio_rt().block_on(run_hls_ytdlp(
        &YtdlpAttemptContext {
            youtube_bin: &fake,
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            staging: &staging,
            gate: &gate,
            timeout: std::time::Duration::from_secs(30),
            tx,
            playlist_index: None,
        },
        &job,
        "h1080",
        &mut stop_rx,
    ));
    assert!(
        matches!(res, Ok(None)),
        "a discarded HLS attempt must not deliver: {res:?}"
    );
    assert!(!dest.exists(), "a discarded HLS attempt was delivered");
    let prefix = hls_staging_prefix(&job.dest, job.item_id);
    assert!(
        std::fs::read_dir(&staging).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(&prefix)),
        "a discarded HLS attempt must reclaim its parts"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_closed_stop_receiver_preserves_an_in_flight_live_capture() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = std::env::temp_dir().join(format!("grab-gate-closed-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let fake_yt = dir.join("fake-ytdlp-live-closed");
    std::fs::write(
        &fake_yt,
        probe_guard(
            r#"#!/bin/sh
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-o" ]; then out="$a"; fi
    prev="$a"
done
echo "[Grab];downloading;3;100;100;1000;5"
printf 'tsbytes' > "$out.part"
sleep 30 & wait
"#,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_yt, std::fs::Permissions::from_mode(0o755)).unwrap();

    let fake_ff = fake_ffmpeg_copy(&dir);
    let staging = dir.clone();
    let mut job = live_test_job();
    job.dest = dir.join("v.mp4");
    let dest = job.dest.clone();
    let gate = std::sync::Arc::new(AttemptGate::new());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<StopIntent>();

    let result = crate::runtime::tokio_rt().block_on(async {
        let worker_yt = fake_yt.clone();
        let worker_ff = fake_ff.clone();
        let worker_staging = staging.clone();
        let worker_job = job.clone();
        let worker_gate = std::sync::Arc::clone(&gate);
        let worker = tokio::spawn(async move {
            run_live_ytdlp(
                &YtdlpAttemptContext {
                    youtube_bin: &worker_yt,
                    ffmpeg_bin: &worker_ff,
                    staging: &worker_staging,
                    gate: &worker_gate,
                    timeout: std::time::Duration::from_secs(30),
                    tx,
                    playlist_index: None,
                },
                &worker_job,
                "https://youtu.be/grabtest",
                "h1080",
                stop_rx,
            )
            .await
        });

        let captured_part = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let mut entries = tokio::fs::read_dir(&staging).await.unwrap();
                while let Some(entry) = entries.next_entry().await.unwrap() {
                    let path = entry.path();
                    let is_capture_part = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".mp4.part"));
                    if is_capture_part
                        && tokio::fs::metadata(&path)
                            .await
                            .is_ok_and(|metadata| metadata.len() > 0)
                    {
                        return path;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        if captured_part.is_err() {
            worker.abort();
            let _ = worker.await;
            panic!("the live recorder must write its partial before the sender closes");
        }

        // Close the manager sender only after the recorder has committed bytes.
        drop(stop_tx);
        tokio::time::timeout(std::time::Duration::from_secs(10), worker)
            .await
            .expect("the closed sender must not leave the capture running")
            .expect("the live capture worker must not panic")
    });

    assert!(
        matches!(result, Ok(Some(size)) if size > 0),
        "a closed sender must preserve and deliver the in-flight capture: {result:?}"
    );
    assert!(
        gate.was_delivered(),
        "the preserved capture must claim delivery"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"tsbytes");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn group_quiescence_waits_until_all_descendants_exit() {
    let dir = std::env::temp_dir().join(format!("grab-quiesce-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("recorder");
    let descendant_pid_file = dir.join("recorder-descendant-pid");
    std::fs::write(
        &script,
        "#!/bin/sh\nsleep 30 &\nprintf '%s' \"$!\" > \"$GRAB_TEST_DESCENDANT_PID_FILE\"\nwait\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut command = tokio::process::Command::new(&script);
    command
        .env("GRAB_TEST_DESCENDANT_PID_FILE", &descendant_pid_file)
        .process_group(0);
    let mut child = command.spawn().expect("recorder process");
    let pgid = child.id().expect("recorder process id") as i32;
    let mut group_guard = crate::video_spawn::ProcessGroupGuard::new(&child);
    let group = group_guard
        .pgid()
        .expect("retain process-group identity before reaping the leader");
    let descendant = read_pid(&descendant_pid_file);
    assert!(
        still_running(descendant),
        "the recorder descendant must be running before quiescence begins"
    );

    // Start the group wait while the recorder and its descendant are alive.
    // It must remain pending until the group is explicitly killed.
    let worker_group = group.clone();
    let quiescence =
        tokio::spawn(
            async move { crate::video_spawn::await_group_quiescence(&worker_group).await },
        );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !quiescence.is_finished(),
        "quiescence returned while the recorder descendant was still running"
    );

    // SAFETY: constant signal number; the process group belongs to this test.
    let signal_result = unsafe { libc::killpg(pgid, libc::SIGKILL) };
    assert_eq!(signal_result, 0, "the test-owned group must be terminated");
    let status = child
        .wait()
        .await
        .expect("reap recorder leader after group kill");
    assert!(
        !status.success(),
        "the recorder leader should be killed with its group"
    );
    // The retained ProcessGroupId keeps the leader PID pinned for the wait,
    // while the guard itself must stop owning a signal once the leader is reaped.
    group_guard.disarm();
    tokio::time::timeout(std::time::Duration::from_secs(5), quiescence)
        .await
        .expect("the killed recorder process group should become quiescent")
        .expect("quiescence task should not panic");
    assert!(
        !still_running(descendant),
        "the child process must no longer be able to execute after group quiescence"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── impersonation probe ──────────────────────────────────────────────

/// GSettings for tests: point at the compiled schema + memory backend
/// once (thread-serializing), the same pattern as download_tests'
/// test_settings. ytdlp_command reads the impersonation key, so every
/// test spawning it needs this first. Required because plain cargo test
/// has no installed schemas and the memory backend keeps dconf untouched.
fn schema_env_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: CI runs --test-threads=1; no other thread reads these vars.
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }
    });
}

/// Fake yt-dlp answering `--list-impersonate-targets` with `table` (exit 0
/// for the probe, 1 otherwise); `None` makes every invocation fail.
fn fake_ytdlp_impersonate(dir: &std::path::Path, table: Option<&str>) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-impersonate");
    let script = match table {
        Some(t) => "#!/bin/sh\nif [ \"$1\" = \"--list-impersonate-targets\" ]; then\nprintf '%s' 'TABLE'\nexit 0\nfi\nexit 1\n"
            .replace("TABLE", &t.replace('\'', "'\"'\"'")),
        None => "#!/bin/sh\nexit 1\n".to_string(),
    };
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

fn impersonate_test_dir(name: &str) -> std::path::PathBuf {
    // The probe cache is process-global and keyed by binary path: every test
    // needs its own dir or a sibling test's cached answer leaks in.
    let dir = std::env::temp_dir().join(format!("grab-imp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn impersonation_probe_true_when_chrome_available() {
    let dir = impersonate_test_dir("avail");
    let bin = fake_ytdlp_impersonate(
        &dir,
        Some(
            "[info] Available impersonate targets\nClient      OS       Source\nChrome-131  macOS-14   curl_cffi\n",
        ),
    );
    assert!(ytdlp_supports_impersonation(&bin).await);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn impersonation_probe_false_when_all_unavailable() {
    let dir = impersonate_test_dir("unavail");
    let bin = fake_ytdlp_impersonate(
        &dir,
        Some(
            "[info] Available impersonate targets\nClient  OS  Source\nChrome  -   curl_cffi (unavailable)\n",
        ),
    );
    assert!(!ytdlp_supports_impersonation(&bin).await);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn impersonation_probe_false_on_probe_failure() {
    let dir = impersonate_test_dir("fail");
    let bin = fake_ytdlp_impersonate(&dir, None);
    assert!(!ytdlp_supports_impersonation(&bin).await);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake yt-dlp whose `--list-impersonate-targets` sleeps `delay_secs` before
/// printing the chrome table: models a slow binary for the non-blocking test.
fn fake_ytdlp_slow_impersonate(dir: &std::path::Path, delay_secs: u64) -> std::path::PathBuf {
    let bin = dir.join("fake-ytdlp-slow-impersonate");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--list-impersonate-targets\" ]; then\nsleep {delay_secs}\nprintf '[info] Available impersonate targets\\nClient  OS  Source\\nChrome  -  curl_cffi\\n'\nexit 0\nfi\nexit 1\n"
    );
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[tokio::test]
async fn concurrent_impersonation_probes_share_one_cold_process() {
    let dir = impersonate_test_dir("deduplicated");
    let bin = dir.join("fake-ytdlp-concurrent");
    let counter = dir.join("counter");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--list-impersonate-targets\" ]; then\nprintf x >> '{}'\nsleep 0.1\nprintf 'Chrome  -  curl_cffi\\n'\nexit 0\nfi\nexit 1\n",
        counter.display()
    );
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let (first, second) = tokio::join!(
        ytdlp_supports_impersonation(&bin),
        ytdlp_supports_impersonation(&bin)
    );
    assert!(first && second);
    assert_eq!(std::fs::read(&counter).unwrap(), b"x");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn impersonation_probe_never_blocks_the_async_worker() {
    // A slow child must suspend this future, not park the Tokio worker.
    let dir = impersonate_test_dir("nonblocking");
    let bin = fake_ytdlp_slow_impersonate(&dir, 3);
    let start = std::time::Instant::now();
    let (supported, heartbeat_elapsed) = tokio::join!(ytdlp_supports_impersonation(&bin), async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        start.elapsed()
    });
    assert!(supported, "the delayed probe should report Chrome support");
    assert!(
        heartbeat_elapsed < std::time::Duration::from_secs(1),
        "the subprocess probe starved the async worker: {heartbeat_elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn impersonate_helpers_fall_back_to_none() {
    // Unknown values and out-of-range indexes fall back to None (""):
    // the defense against a stale/garbage stored value.
    assert_eq!(crate::video_prefs::impersonate_index("mystery"), 0);
    assert_eq!(crate::video_prefs::impersonate_value(0), "");
    for (i, v) in crate::video_prefs::IMPERSONATE_VALUES.iter().enumerate() {
        assert_eq!(crate::video_prefs::impersonate_index(v), i, "{v:?}");
    }
    assert_eq!(crate::video_prefs::impersonate_value(99), "");
    assert_eq!(crate::video_prefs::impersonate_value(3), "safari");
}

#[tokio::test]
async fn ytdlp_command_omits_impersonate_by_default() {
    schema_env_once();
    let dir = impersonate_test_dir("cmd-default");
    let bin = fake_ytdlp_impersonate(
        &dir,
        Some("[info] Available impersonate targets\nClient  OS  Source\nChrome  -  curl_cffi\n"),
    );
    // The default target is None: even a fully supported binary must not
    // receive --impersonate unless the user picked a browser.
    let command = ytdlp_command(&bin).await;
    let args: Vec<String> = command
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(!args.iter().any(|a| a == "--impersonate"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ytdlp_command_uses_the_selected_impersonate_target() {
    schema_env_once();
    let dir = impersonate_test_dir("cmd-selected");
    let bin = fake_ytdlp_impersonate(
        &dir,
        Some("[info] Available impersonate targets\nClient  OS  Source\nChrome  -  curl_cffi\n"),
    );
    let settings = crate::settings::AppSettings::new();
    settings
        .set_string(crate::settings::key::IMPERSONATE_BROWSER, "edge")
        .unwrap();
    let command = ytdlp_command(&bin).await;
    let args: Vec<String> = command
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // Restore the compiled default before asserting so a failure here
    // doesn't poison sibling tests in the shared memory backend.
    settings
        .set_string(crate::settings::key::IMPERSONATE_BROWSER, "")
        .unwrap();
    assert_eq!(args[..2], ["--impersonate", "edge"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ytdlp_command_skips_impersonate_when_unsupported() {
    schema_env_once();
    let dir = impersonate_test_dir("cmd-off");
    let bin = fake_ytdlp_impersonate(&dir, None);
    // A selected target exercises the whole gate order: the flag must still
    // never reach an unsupported binary.
    let settings = crate::settings::AppSettings::new();
    settings
        .set_string(crate::settings::key::IMPERSONATE_BROWSER, "edge")
        .unwrap();
    let command = ytdlp_command(&bin).await;
    let args: Vec<String> = command
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // Restore the compiled default before asserting so a failure here
    // doesn't poison sibling tests in the shared memory backend.
    settings
        .set_string(crate::settings::key::IMPERSONATE_BROWSER, "")
        .unwrap();
    assert!(!args.iter().any(|a| a == "--impersonate"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ytdlp_support_probe_reprobes_after_an_in_place_binary_update() {
    schema_env_once();
    let dir = impersonate_test_dir("probe-stamp");
    let bin = fake_ytdlp_impersonate(
        &dir,
        Some("[info] Available impersonate targets\nClient  OS  Source\nChrome  -  curl_cffi\n"),
    );
    assert!(ytdlp_supports_impersonation(&bin).await);
    // Overwrite the same path with a build that lacks curl_cffi: the
    // (mtime, len) stamp flips, so the cached answer must not survive.
    std::fs::write(&bin, "#!/bin/sh\nexit 1\n").unwrap();
    assert!(!ytdlp_supports_impersonation(&bin).await);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dash_merge_argv_maps_video_audio_and_copies() {
    let argv = dash_merge_argv(
        std::path::Path::new("/tmp/st/title.f137.mp4.part"),
        std::path::Path::new("/tmp/st/title.f140.m4a.part"),
        std::path::Path::new("/tmp/st/title.mp4"),
        "https://www.youtube.com/watch?v=abc123",
    );
    // Two inputs.
    assert_eq!(argv.iter().filter(|a| *a == "-i").count(), 2);
    // Each input may contain either track type; optional maps preserve
    // video-before-audio output ordering without depending on input size.
    for mapping in ["0:v:0?", "1:v:0?", "0:a:0?", "1:a:0?"] {
        assert!(
            argv.windows(2).any(|w| w == ["-map", mapping]),
            "missing optional stream map {mapping}"
        );
    }
    // Stream-copy, no re-encode.
    assert!(argv.windows(2).any(|w| w == ["-c", "copy"]));
    assert!(argv.windows(2).any(|w| w == ["-movflags", "+faststart"]));
    // Provenance.
    assert!(
        argv.iter()
            .any(|a| a == "comment=https://www.youtube.com/watch?v=abc123")
    );
    // Output is last.
    assert_eq!(argv[argv.len() - 2], "--");
    assert_eq!(argv[argv.len() - 1], "/tmp/st/title.mp4");
}

#[cfg(unix)]
#[test]
fn resume_plan_does_not_follow_a_symlink_to_a_finished_file() {
    use std::os::unix::fs::symlink;

    let dir = test_manifest_dir("finished-symlink");
    let target = dir.join("foreign.mp4");
    let dest = dir.join("Clip.mp4");
    let staging = test_staging(&dir);
    std::fs::write(&target, vec![0u8; 1000]).unwrap();
    symlink(&target, &dest).unwrap();

    let mut manifest = test_manifest();
    manifest.final_bytes = Some(1000);
    let query = test_query(Some(&manifest), &dest, &staging);
    assert_eq!(
        resume_plan(&query),
        ResumePlan::Resume,
        "a symlink must never prove that this row delivered its output"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
