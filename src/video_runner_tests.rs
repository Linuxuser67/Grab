//! Tests for the live-capture runner's private cleanup policy: the sweep helper
//! and exit/staging enums are private to `video_runner`, so their retention
//! contract is only observable from in here.

use super::*;

use crate::video_argv::VideoJob;

#[test]
fn hls_vod_abort_sweeps_staging_only_for_discard_intent() {
    assert!(!should_sweep_hls_staging_on_abort(Some(StopIntent::Pause)));
    assert!(!should_sweep_hls_staging_on_abort(Some(StopIntent::Finish)));
    assert!(should_sweep_hls_staging_on_abort(Some(StopIntent::Discard)));
    assert!(!should_sweep_hls_staging_on_abort(None));
}

#[test]
fn dash_partial_merge_only_runs_for_finish_intent() {
    assert!(should_merge_dash_partials(Some(StopIntent::Finish)));
    assert!(!should_merge_dash_partials(Some(StopIntent::Pause)));
    assert!(!should_merge_dash_partials(Some(StopIntent::Discard)));
    assert!(!should_merge_dash_partials(None));
}

/// A removal that wins before the final claim must keep the partial in staging
/// and must not create the final destination.
#[test]
fn dash_preserve_does_not_deliver_after_discard_wins() {
    let base =
        std::env::temp_dir().join(format!("grab-dash-preserve-discard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let part = staging.join("video.7.f137.mp4");
    let part_content = vec![b'p'; 2048];
    std::fs::write(&part, &part_content).unwrap();
    let dest = base.join("video.mp4");
    let gate = AttemptGate::new();
    assert!(gate.discard());

    let result = crate::runtime::tokio_rt().block_on(try_merge_dash_partials(
        std::path::Path::new("unused-ffmpeg"),
        &staging,
        &dest,
        7,
        "https://example.com/video",
        &gate,
    ));

    assert_eq!(result, None);
    assert!(!dest.exists());
    assert!(part.exists());
    assert_eq!(std::fs::read(&part).unwrap(), part_content);
    assert!(!gate.was_delivered());
    let _ = std::fs::remove_dir_all(&base);
}

/// Successful preservation marks delivery so a concurrent row removal can
/// reclaim the delivered orphan after the worker exits.
#[test]
fn dash_preserve_success_marks_delivery() {
    let base =
        std::env::temp_dir().join(format!("grab-dash-preserve-success-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let part = staging.join("video.7.f137.mp4");
    let part_content = vec![b'p'; 2048];
    std::fs::write(&part, &part_content).unwrap();
    let dest = base.join("video.mp4");
    let gate = AttemptGate::new();

    let result = crate::runtime::tokio_rt().block_on(async {
        let result = try_merge_dash_partials(
            std::path::Path::new("unused-ffmpeg"),
            &staging,
            &dest,
            7,
            "https://example.com/video",
            &gate,
        )
        .await;
        gate.wait_for_rollbacks().await;
        result
    });

    assert_eq!(result, Some(part_content.len() as u64));
    assert_eq!(std::fs::read(&dest).unwrap(), part_content);
    assert!(!part.exists());
    assert!(gate.was_delivered());
    let _ = std::fs::remove_dir_all(&base);
}

/// A leftover from another row (or the user) sharing the destination dir is
/// never merged, renamed or deleted: only this item's staging prefix is ours.
#[test]
fn dash_preserve_ignores_foreign_parts_in_destination() {
    let base =
        std::env::temp_dir().join(format!("grab-dash-preserve-foreign-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let owned = staging.join("video.7.f137.mp4");
    let owned_content = vec![b'o'; 2048];
    std::fs::write(&owned, &owned_content).unwrap();
    // Bigger than ours, so an unscoped scan would pick it first.
    let foreign = staging.join("video.f140.m4a");
    let foreign_content = vec![b'f'; 4096];
    std::fs::write(&foreign, &foreign_content).unwrap();

    let dest = base.join("video.mp4");
    let gate = AttemptGate::new();
    let result = crate::runtime::tokio_rt().block_on(try_merge_dash_partials(
        std::path::Path::new("unused-ffmpeg"),
        &staging,
        &dest,
        7,
        "https://example.com/video",
        &gate,
    ));

    assert_eq!(result, Some(owned_content.len() as u64));
    assert_eq!(std::fs::read(&dest).unwrap(), owned_content);
    assert!(!owned.exists());
    assert_eq!(
        std::fs::read(&foreign).unwrap(),
        foreign_content,
        "a foreign part must survive untouched"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A fragment-shaped symlink is not an owned DASH file. The scanner must not
/// follow it or publish the link as the completed download.
#[cfg(unix)]
#[test]
fn dash_preserve_ignores_symlinked_parts() {
    use std::os::unix::fs::symlink;

    let base =
        std::env::temp_dir().join(format!("grab-dash-preserve-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let foreign = base.join("foreign.m4a");
    let foreign_content = vec![b'f'; 4096];
    std::fs::write(&foreign, &foreign_content).unwrap();
    let link = staging.join("video.7.f140.m4a");
    symlink(&foreign, &link).unwrap();

    let dest = base.join("video.mp4");
    let gate = AttemptGate::new();
    let result = crate::runtime::tokio_rt().block_on(try_merge_dash_partials(
        std::path::Path::new("unused-ffmpeg"),
        &staging,
        &dest,
        7,
        "https://example.com/video",
        &gate,
    ));

    assert_eq!(result, None);
    assert!(!dest.exists());
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&foreign).unwrap(), foreign_content);
    let _ = std::fs::remove_dir_all(&base);
}

/// A destination created after download preflight must never be replaced when
/// preserving a single completed DASH part on Stop.
#[test]
fn dash_preserve_single_part_does_not_clobber_existing_destination() {
    let base =
        std::env::temp_dir().join(format!("grab-dash-preserve-single-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let part = staging.join("video.7.f137.mp4");
    let part_content = vec![b'p'; 2048];
    std::fs::write(&part, &part_content).unwrap();
    let dest = base.join("video.mp4");
    let user_content = b"user-created file".to_vec();
    std::fs::write(&dest, &user_content).unwrap();
    let gate = AttemptGate::new();

    let result = crate::runtime::tokio_rt().block_on(try_merge_dash_partials(
        std::path::Path::new("unused-ffmpeg"),
        &staging,
        &dest,
        7,
        "https://example.com/video",
        &gate,
    ));

    assert_eq!(result, None);
    assert_eq!(std::fs::read(&dest).unwrap(), user_content);
    assert_eq!(std::fs::read(&part).unwrap(), part_content);
    let _ = std::fs::remove_dir_all(&base);
}

/// A failed final claim after FFmpeg has produced the merged temporary must
/// leave the pre-existing destination and both source fragments intact.
#[cfg(unix)]
#[test]
fn dash_preserve_merge_does_not_clobber_existing_destination() {
    use std::os::unix::fs::PermissionsExt as _;

    let base =
        std::env::temp_dir().join(format!("grab-dash-preserve-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let video_part = staging.join("video.7.f137.mp4");
    let audio_part = staging.join("video.7.f140.m4a");
    std::fs::write(&video_part, vec![b'v'; 2048]).unwrap();
    std::fs::write(&audio_part, vec![b'a'; 2048]).unwrap();

    let fake_ffmpeg = base.join("fake-ffmpeg");
    std::fs::write(
        &fake_ffmpeg,
        "#!/bin/sh\nfor output do :; done\nprintf 'merged output' > \"$output\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_ffprobe = base.join("ffprobe");
    std::fs::write(&fake_ffprobe, "#!/bin/sh\nprintf 'video\\naudio\\n'\n").unwrap();
    std::fs::set_permissions(&fake_ffprobe, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dest = base.join("video.mp4");
    let user_content = b"user-created file".to_vec();
    std::fs::write(&dest, &user_content).unwrap();
    let user_temp = base.join("video.merged.tmp");
    let user_temp_content = b"unrelated user file".to_vec();
    std::fs::write(&user_temp, &user_temp_content).unwrap();
    let gate = AttemptGate::new();

    let result = crate::runtime::tokio_rt().block_on(try_merge_dash_partials(
        &fake_ffmpeg,
        &staging,
        &dest,
        7,
        "https://example.com/video",
        &gate,
    ));

    assert_eq!(result, None);
    assert_eq!(std::fs::read(&dest).unwrap(), user_content);
    assert_eq!(
        std::fs::read(&user_temp).unwrap(),
        user_temp_content,
        "the user's similarly named temp file must be untouched"
    );
    assert!(video_part.exists(), "video fragment must remain resumable");
    assert!(audio_part.exists(), "audio fragment must remain resumable");
    assert!(
        std::fs::read_dir(&staging).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".grab-dash-merge-")),
        "private merge workspace must be cleaned up"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn dash_merge_probe_parses_codec_types() {
    let mixed = ProbedStreams::parse("video\nsubtitle\naudio\n");
    assert!(
        mixed.video && mixed.audio,
        "codec types are matched by name"
    );

    let audio_only = ProbedStreams::parse("audio\n");
    assert!(audio_only.audio && !audio_only.video);
}

#[test]
fn dash_merge_probe_requires_video_and_audio() {
    let complete = ProbedStreams::parse("video\naudio\n");
    assert_eq!(complete.missing_required(), None);

    let video_only = ProbedStreams::parse("video\nsubtitle\n");
    assert_eq!(
        video_only.missing_required(),
        Some("audio"),
        "a DASH merge that lost its audio must not be reported complete"
    );

    let audio_only = ProbedStreams::parse("audio\n");
    assert_eq!(audio_only.missing_required(), Some("video"));

    let empty = ProbedStreams::parse("");
    assert_eq!(empty.missing_required(), Some("video"));
}

/// A successful FFmpeg exit is not proof of a complete download: when the
/// merged output has no audio stream it must not be published, and both parts
/// must stay in staging for resume.
#[cfg(unix)]
#[test]
fn dash_preserve_rejects_merge_missing_a_stream() {
    use std::os::unix::fs::PermissionsExt as _;

    let base =
        std::env::temp_dir().join(format!("grab-dash-preserve-missing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let video_part = staging.join("video.7.f137.mp4");
    let audio_part = staging.join("video.7.f140.m4a");
    std::fs::write(&video_part, vec![b'v'; 4096]).unwrap();
    std::fs::write(&audio_part, vec![b'a'; 2048]).unwrap();

    let fake_ffmpeg = base.join("fake-ffmpeg");
    std::fs::write(
        &fake_ffmpeg,
        "#!/bin/sh\nfor output do :; done\nprintf 'merged output' > \"$output\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The merge exits 0, but the muxed result only kept the video stream.
    let fake_ffprobe = base.join("ffprobe");
    std::fs::write(&fake_ffprobe, "#!/bin/sh\nprintf 'video\\n'\n").unwrap();
    std::fs::set_permissions(&fake_ffprobe, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dest = base.join("video.mp4");
    let gate = AttemptGate::new();
    let result = crate::runtime::tokio_rt().block_on(try_merge_dash_partials(
        &fake_ffmpeg,
        &staging,
        &dest,
        7,
        "https://example.com/video",
        &gate,
    ));

    assert_eq!(result, None);
    assert!(!dest.exists(), "an incomplete merge must not land as done");
    assert!(video_part.exists(), "video fragment must remain resumable");
    assert!(audio_part.exists(), "audio fragment must remain resumable");
    assert!(!gate.was_delivered());
    let _ = std::fs::remove_dir_all(&base);
}

fn ffmpeg_tools_available() -> bool {
    let available = ["ffmpeg", "ffprobe"].into_iter().all(|program| {
        std::process::Command::new(program)
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success())
    });
    if available {
        return true;
    }
    assert!(
        std::env::var_os("GRAB_REQUIRE_FFMPEG_MANIFEST").is_none(),
        "GRAB_REQUIRE_FFMPEG_MANIFEST=1 requires both ffmpeg and ffprobe"
    );
    eprintln!("SKIP DASH merge stream validation: ffmpeg/ffprobe unavailable");
    false
}

/// End-to-end with the real FFmpeg: merging two video-only parts exits 0 and
/// writes a playable video, but it is not the video+audio download the user
/// asked for, so it must not be published as complete.
#[test]
fn dash_preserve_rejects_real_merge_without_audio() {
    if !ffmpeg_tools_available() {
        return;
    }
    let base = std::env::temp_dir().join(format!("grab-dash-preserve-real-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();

    let make_video_part = |name: &str, size: &str| {
        let path = staging.join(name);
        let source = format!("testsrc2=size={size}:rate=10");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                source.as_str(),
                "-t",
                "1",
                "-threads",
                "1",
                "-c:v",
                "mpeg4",
                "-q:v",
                "5",
            ])
            .arg(&path)
            .status()
            .expect("run ffmpeg to generate a DASH part");
        assert!(status.success(), "ffmpeg could not generate {name}");
        path
    };
    let first_part = make_video_part("video.7.f137.mp4", "160x90");
    let second_part = make_video_part("video.7.f140.mp4", "320x180");

    let dest = base.join("video.mp4");
    let gate = AttemptGate::new();
    let result = crate::runtime::tokio_rt().block_on(try_merge_dash_partials(
        std::path::Path::new("ffmpeg"),
        &staging,
        &dest,
        7,
        "https://example.com/video",
        &gate,
    ));

    assert_eq!(
        result, None,
        "an FFmpeg merge that produced no audio must not report complete"
    );
    assert!(!dest.exists());
    assert!(first_part.exists(), "first part must stay resumable");
    assert!(second_part.exists(), "second part must stay resumable");
    assert!(!gate.was_delivered());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn live_remux_retry_policy_repairs_timestamps_before_dropping_aac_filter() {
    assert_eq!(
        next_live_remux_attempt(true, false, "non-monotonous DTS in output"),
        Some((true, true))
    );
    assert_eq!(
        next_live_remux_attempt(true, true, "non-monotonous DTS in output"),
        Some((false, true))
    );
    assert_eq!(
        next_live_remux_attempt(false, true, "generic failure"),
        None
    );
}

#[test]
fn live_remux_retry_policy_drops_aac_filter_once_for_other_errors() {
    assert_eq!(
        next_live_remux_attempt(true, false, "disk I/O error"),
        Some((false, false))
    );
    assert_eq!(
        next_live_remux_attempt(false, false, "disk I/O error"),
        None
    );
}

/// `Exit::RenameFailed` keeps the user's only copy: nothing re-records, nothing is
/// swept except `.ytdl` state. Also pins the non-recursive staging sweep, which is
/// what keeps an earlier attempt's unplaceable remux durable.
#[test]
fn rename_failed_exit_keeps_media_and_staging_but_sweeps_state() {
    let dir = std::env::temp_dir().join(format!("grab-sweep-rename-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    // Both dest-side shapes: clean exit renames `.part` away, kill leaves the shell.
    let out = dir.join("v.live.mp4");
    let part = dir.join("v.live.mp4.part");
    let state = dir.join("v.live.mp4.ytdl");
    let final_tmp = staging.join("final.1.mp4");
    let sibling = staging.join("final.9.mp4");
    std::fs::write(&out, b"finalized").unwrap();
    std::fs::write(&part, b"shell").unwrap();
    std::fs::write(&state, b"fragment-3").unwrap();
    std::fs::write(&final_tmp, b"recorded").unwrap();
    std::fs::write(&sibling, b"earlier-attempt").unwrap();

    crate::runtime::tokio_rt().block_on(async {
        sweep_live_capture(
            &out,
            &part,
            &state,
            &staging,
            None,
            Staging::Keep,
            Exit::RenameFailed,
        )
        .await;
    });

    assert_eq!(
        std::fs::read(&out).unwrap(),
        b"finalized",
        "the finalized capture shell is the user's only copy and must survive"
    );
    assert_eq!(
        std::fs::read(&part).unwrap(),
        b"shell",
        "the raw .part shell must survive for salvage"
    );
    assert!(
        !state.exists(),
        "the .ytdl state file is scratch on every exit and must be swept"
    );
    assert_eq!(
        std::fs::read(&final_tmp).unwrap(),
        b"recorded",
        "the completed remux must survive: Staging::Keep means no temp is removed"
    );
    assert_eq!(
        std::fs::read(&sibling).unwrap(),
        b"earlier-attempt",
        "an earlier attempt's completed remux must survive: the sweep is not recursive"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The sweeping exits remove exactly the temp they were handed, and leave
/// every sibling alone.
#[test]
fn a_sweep_removes_only_its_own_temp() {
    let dir = std::env::temp_dir().join(format!("grab-sweep-own-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let out = dir.join("v.live.mp4");
    let part = dir.join("v.live.mp4.part");
    let state = dir.join("v.live.mp4.ytdl");
    let mine = staging.join("final.1.mp4");
    let sibling = staging.join("final.2.mp4");
    std::fs::write(&mine, b"mine").unwrap();
    std::fs::write(&sibling, b"sibling").unwrap();

    crate::runtime::tokio_rt().block_on(async {
        sweep_live_capture(
            &out,
            &part,
            &state,
            &staging,
            Some(&mine),
            Staging::Sweep,
            Exit::Delivered,
        )
        .await;
    });

    assert!(!mine.exists(), "this attempt's own temp must be swept");
    assert_eq!(
        std::fs::read(&sibling).unwrap(),
        b"sibling",
        "a sibling attempt's completed remux must survive the sweep"
    );
    assert!(
        staging.exists(),
        "the directory must stay while a sibling temp is in it"
    );

    // With the last temp gone, the now-empty directory is reclaimed.
    std::fs::remove_file(&sibling).unwrap();
    crate::runtime::tokio_rt().block_on(async {
        sweep_live_capture(
            &out,
            &part,
            &state,
            &staging,
            None,
            Staging::Sweep,
            Exit::Delivered,
        )
        .await;
    });
    // Staging is the dest dir itself: it is never removed, only the item's
    // `grab-<id>-*` files are swept.
    assert!(
        staging.exists(),
        "the dest dir is never removed by the sweep"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sweep must follow reap: sweeping first could delete a file the recorder still writes.
/// A real `Child` can't show this (both orders look the same when reap is quick), so
/// the sequence is driven by controlled futures instead.
#[test]
fn the_sweep_follows_the_reap() {
    let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (reap_log, sweep_log) = (log.clone(), log.clone());
    crate::runtime::tokio_rt()
        .block_on(reap_then_sweep(
            async move {
                reap_log.borrow_mut().push("reap");
            },
            None,
            move || async move {
                sweep_log.borrow_mut().push("sweep");
            },
        ))
        .expect("quiescent group should permit scratch sweep");
    assert_eq!(
        *log.borrow(),
        ["reap", "sweep"],
        "the recorder must be reaped before its scratch is reclaimed"
    );
}

/// Non-vacuity guard: a stalled reap must stall the sweep, or scratch is reclaimed
/// under a still-running recorder.
#[test]
fn a_stalled_reap_blocks_the_sweep() {
    let swept = std::rc::Rc::new(std::cell::Cell::new(false));
    let sweep_flag = swept.clone();
    crate::runtime::tokio_rt().block_on(async {
        tokio::select! {
            _ = reap_then_sweep(
                std::future::pending::<()>(),
                None,
                move || async move { sweep_flag.set(true); },
            ) => {}
            // Nothing can satisfy the reap arm: give the sequence a real window to misbehave.
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
        }
    });
    assert!(
        !swept.get(),
        "the sweep ran while the recorder had not been reaped: scratch would be \
         deleted under a live writer"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn hls_group_quiescence_waits_for_extractor_descendants() {
    let base = std::env::temp_dir().join(format!("grab-hls-quiescence-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let bin = base.join("fake-ytdlp-background-child");
    let marker = base.join("descendant-finished");
    std::fs::write(
        &bin,
        "#!/bin/sh\n(sleep 1; printf done > \"$MARKER_PATH\") &\nexit 0\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    crate::runtime::tokio_rt().block_on(async {
        let mut command = tokio::process::Command::new(&bin);
        command.process_group(0);
        command
            .env("MARKER_PATH", &marker)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().unwrap();
        let mut group = ProcessGroupGuard::new(&child);
        let pgid = group.pgid();
        assert!(pgid.is_some());

        let status = child.wait().await.unwrap();
        assert!(status.success());
        group.disarm();
        assert!(
            !marker.exists(),
            "the descendant must still be running after its leader exits"
        );

        await_ytdlp_group_quiescence(pgid.as_ref())
            .await
            .expect("extractor descendants must become quiescent");
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            b"done",
            "quiescence must wait until extractor descendants finish"
        );
    });
    let _ = std::fs::remove_dir_all(&base);
}

/// Item 3: the post-wait drain must be bounded — a child that exits while a
/// grandchild keeps its stdout pipe open must not stall the subtitle probe.
/// The fake binary prints valid subtitle JSON, exits at once, and leaves
/// `sleep 30` holding the pipe: without the drain timeout the probe blocks
/// ~30 s and returns the parsed language; with it, it gives up after 5 s and
/// yields `None`.
#[cfg(unix)]
#[test]
fn subtitle_probe_drain_times_out_when_pipe_stays_open() {
    let base = std::env::temp_dir().join(format!("grab-drain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let bin = base.join("fake-ytdlp-hanging-pipe");
    std::fs::write(
        &bin,
        "#!/bin/sh\nprintf '{\"subtitles\": {\"en\": [{\"url\": \"http://x/y.vtt\"}]}}'\n( sleep 30 >&1 & )\nexit 0\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let job = VideoJob {
        item_id: 1,
        page_url: "https://example.com/v".into(),
        referer: None,
        playlist_item_id: None,
        quality: "1080p".into(),
        audio_only: false,
        dest: base.join("v.mp4"),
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
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<StopIntent>();
    let start = std::time::Instant::now();
    let result =
        crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(&bin, &job, &mut abort_rx, None));
    let elapsed = start.elapsed();
    assert_eq!(
        result,
        Ok(None),
        "the drain must give up on a pipe that outlives the child, not parse the late output"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(20),
        "the probe stalled on the drain: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Oversized extractor metadata is discarded at the same hard ceiling as the main JSON probe.
#[cfg(unix)]
#[test]
fn subtitle_probe_rejects_oversized_json_output() {
    let base = std::env::temp_dir().join(format!("grab-subtitle-oversize-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let bin = base.join("fake-ytdlp-oversized-output");
    let output_bytes = crate::video_spawn::MAX_STDOUT_BYTES + 1;
    std::fs::write(
        &bin,
        format!("#!/bin/sh\nhead -c {output_bytes} /dev/zero\n"),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let job = VideoJob {
        item_id: 1,
        page_url: "https://example.com/v".into(),
        referer: None,
        playlist_item_id: None,
        quality: "1080p".into(),
        audio_only: false,
        dest: base.join("v.mp4"),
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
    let (_abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<StopIntent>();
    let result =
        crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(&bin, &job, &mut abort_rx, None));

    assert_eq!(
        result,
        Ok(None),
        "oversized extractor metadata must be rejected without failing the media download"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn subtitle_probe_disarms_group_after_leader_is_reaped() {
    let base = std::env::temp_dir().join(format!("grab-subtitle-reaped-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let bin = base.join("fake-ytdlp-exit");
    std::fs::write(&bin, "#!/bin/sh\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    crate::runtime::tokio_rt().block_on(async {
        let mut command = tokio::process::Command::new(&bin);
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let mut group = ProcessGroupGuard::new(&child);
        assert!(group.is_armed());

        let status = child.wait().await.unwrap();
        assert!(!status.success());
        assert!(
            group.is_armed(),
            "the test must exercise a reaped, armed guard"
        );

        finish_subtitle_probe_child(&mut child, &mut group).await;
        assert!(
            !group.is_armed(),
            "a reaped child must disarm its group guard before it is dropped"
        );
    });
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn subtitle_probe_cleanup_reaps_a_live_process_group() {
    let base = std::env::temp_dir().join(format!("grab-subtitle-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let bin = base.join("fake-ytdlp-sleep");
    std::fs::write(&bin, "#!/bin/sh\nsleep 30\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    crate::runtime::tokio_rt().block_on(async {
        let mut command = tokio::process::Command::new(&bin);
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let mut group = ProcessGroupGuard::new(&child);
        assert!(group.is_armed());

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            finish_subtitle_probe_child(&mut child, &mut group),
        )
        .await
        .expect("subtitle probe cleanup must reap a live child promptly");

        assert!(child.id().is_none(), "the live probe leader must be reaped");
        assert!(!group.is_armed(), "cleanup must disarm the group guard");
    });
    let _ = std::fs::remove_dir_all(&base);
}

/// Item 2 (handoff-4): on drain timeout the drain task must be aborted, not
/// detached — dropping the `JoinHandle` leaves the task parked on the pipe
/// until the grandchild exits (~30 s). The guard sender fires only when the
/// task's future is actually dropped, so a detached task fails this test.
#[test]
fn drain_with_timeout_aborts_lingering_task() {
    crate::runtime::tokio_rt().block_on(async {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        struct AbortGuard(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for AbortGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let lingering: tokio::task::JoinHandle<std::io::Result<Vec<u8>>> =
            tokio::spawn(async move {
                let _guard = AbortGuard(Some(tx));
                std::future::pending::<std::io::Result<Vec<u8>>>().await
            });
        let result = drain_with_timeout(lingering, std::time::Duration::from_millis(50)).await;
        assert!(
            result.is_none(),
            "a drain that outlives its bound must yield None"
        );
        let aborted = tokio::time::timeout(std::time::Duration::from_secs(5), rx).await;
        assert!(
            aborted.is_ok(),
            "drain task lingered after the timeout instead of being aborted"
        );
    });
}

/// Item 7: the guard's handle must stay private — construction goes through the
/// constructor so the abort-on-drop invariant can't be bypassed — and dropping
/// the guard must abort the watcher task.
/// RED was compile-time: the test calls `RecordingWatcherGuard::new()`, which
/// doesn't exist pre-GREEN (E0599) — an API-constraint RED, failing for the
/// right reason (no way to build the guard except through the constructor).
#[test]
fn recording_watcher_guard_aborts_on_drop() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let flag = std::sync::Arc::new(AtomicBool::new(false));
    let flag2 = flag.clone();
    crate::runtime::tokio_rt().block_on(async {
        let handle = tokio::spawn(async move {
            loop {
                flag2.store(true, Ordering::SeqCst);
                tokio::task::yield_now().await;
            }
        });
        {
            let _guard = RecordingWatcherGuard::new(handle);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(
                flag.load(Ordering::SeqCst),
                "test setup: the task must be running inside the guard"
            );
        }
        // The guard dropped: abort() is asynchronous, so give the worker a
        // chance to deliver it before clearing the flag — otherwise a task
        // still mid-iteration could set the flag after we clear it and the
        // assert below would flake. Once the abort has landed, an aborted
        // task can never set the flag again.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        flag.store(false, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !flag.load(Ordering::SeqCst),
            "dropping the guard must abort the watcher task"
        );
    });
}

#[cfg(unix)]
#[test]
fn live_staging_preflight_rejects_dangling_destination_symlink() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().expect("temporary live staging root");
    let staging = root.path().join("staging");
    std::fs::create_dir(&staging).expect("create live staging directory");
    let destination = root.path().join("video.mp4");
    symlink(root.path().join("missing-target"), &destination)
        .expect("create dangling destination symlink");

    let result = prepare_live_staging(&staging, &destination, 77, "mp4");
    assert!(
        result.is_err(),
        "a dangling final-destination symlink must prevent a live recording"
    );
    assert!(
        std::fs::symlink_metadata(&destination)
            .expect("inspect preserved destination symlink")
            .file_type()
            .is_symlink(),
        "the user's dangling symlink must remain untouched"
    );
    assert!(
        !root.path().join("video.77.mp4.part").exists(),
        "the rejected attempt must release its staging claim"
    );
}

/// Staging claim skips existing base files: if the user has Title.1.mp4,
/// the claim must choose Title.1-1.mp4 and leave Title.1.mp4 byte-identical.
/// Regression test for the live-staging collision data loss.
#[cfg(unix)]
#[test]
fn staging_claim_skips_dangling_symlink() {
    use std::os::unix::fs::symlink;

    let dir = std::env::temp_dir().join(format!(
        "grab-staging-dangling-symlink-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let occupied = dir.join("Title.1.mp4");
    symlink(dir.join("missing-target"), &occupied).unwrap();
    let dest = dir.join("Title.mp4");

    let (out, staging_name) = claim_staging_name(&dest, 1, "mp4").unwrap();
    assert_eq!(staging_name, "Title.1-1.mp4");
    assert_eq!(out, dir.join("Title.1-1.mp4"));
    assert!(
        std::fs::symlink_metadata(&occupied)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the user's dangling symlink must remain untouched"
    );
    assert!(dir.join("Title.1-1.mp4.part").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn staging_claim_skips_existing_base_file() {
    let dir = std::env::temp_dir().join(format!("grab-staging-claim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // User's existing file: Title.1.mp4 with known content.
    let user_file = dir.join("Title.1.mp4");
    let user_content = b"user's precious video content";
    std::fs::write(&user_file, user_content).unwrap();

    // Simulate a VideoJob with dest Title.mp4 in the same dir.
    let job = VideoJob {
        item_id: 1,
        page_url: "https://example.com/v".into(),
        referer: None,
        playlist_item_id: None,
        quality: "1080p".into(),
        audio_only: false,
        dest: dir.join("Title.mp4"),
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

    // Claim a staging name: should skip Title.mp4 (== dest) and Title.1.mp4 (exists),
    // landing on Title.1-1.mp4.
    let (out, staging_name) = claim_staging_name(&job.dest, job.item_id, "mp4").unwrap();

    assert_eq!(staging_name, "Title.1-1.mp4");
    assert_eq!(out, dir.join("Title.1-1.mp4"));

    // User's file must be byte-identical.
    assert_eq!(std::fs::read(&user_file).unwrap(), user_content);

    // The .part claim file should exist (we claimed it).
    let part = dir.join("Title.1-1.mp4.part");
    assert!(part.exists());

    // Cleanup
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_info_json_args_none_is_empty() {
    assert!(live_info_json_args(None).is_empty());
}

#[test]
fn live_info_json_args_some_emits_flag_pair() {
    let args = live_info_json_args(Some(std::path::Path::new("/tmp/.grab-live-1.json")));
    assert_eq!(
        args,
        vec![
            "--load-info-json".to_string(),
            "/tmp/.grab-live-1.json".to_string()
        ]
    );
}

#[test]
fn splice_before_terminator_inserts_before_dashes() {
    let mut argv = vec![
        "-f".to_string(),
        "best".to_string(),
        "--".to_string(),
        "https://example.com".to_string(),
    ];
    splice_before_terminator(
        &mut argv,
        vec!["--load-info-json".to_string(), "/tmp/info.json".to_string()],
    );
    let flag_pos = argv.iter().position(|a| a == "--load-info-json").unwrap();
    let term_pos = argv.iter().position(|a| a == "--").unwrap();
    assert!(flag_pos < term_pos);
    assert_eq!(
        argv,
        vec![
            "-f",
            "best",
            "--load-info-json",
            "/tmp/info.json",
            "--",
            "https://example.com"
        ]
    );
}

#[test]
fn splice_before_terminator_empty_is_noop() {
    let mut argv = vec!["-f".to_string(), "--".to_string(), "url".to_string()];
    splice_before_terminator(&mut argv, vec![]);
    assert_eq!(argv, vec!["-f", "--", "url"]);
}

#[test]
fn splice_before_terminator_missing_terminator_is_noop() {
    let mut argv = vec!["-f".to_string(), "best".to_string()];
    splice_before_terminator(&mut argv, vec!["--flag".to_string()]);
    assert_eq!(argv, vec!["-f", "best"]);
}

#[test]
fn live_remux_retries_known_mp4_timestamp_mux_failures_only() {
    assert!(needs_live_timestamp_repair(
        "[out#0/mp4] Error writing trailer: Not yet implemented in FFmpeg, patches welcome"
    ));
    assert!(needs_live_timestamp_repair(
        "[mp4] pts/dts pair unsupported"
    ));
    assert!(needs_live_timestamp_repair(
        "Non-monotonous DTS in output stream 0:1"
    ));
    assert!(
        !needs_live_timestamp_repair("Error writing trailer: No space left on device"),
        "unrelated output failures must not trigger another full remux"
    );
}

#[tokio::test]
async fn ytdlp_stdout_reader_lossily_decodes_and_continues_after_invalid_utf8() {
    let bytes = b"before\ninvalid:\xff\nafter\n".to_vec();
    let mut reader = super::YtdlpStdoutReader::new(std::io::Cursor::new(bytes));

    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::Line("before".to_string())
    );
    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::Line("invalid:\u{fffd}".to_string())
    );
    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::Line("after".to_string())
    );
    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::Eof
    );
}

#[tokio::test]
async fn ytdlp_stdout_reader_discards_oversized_records_and_keeps_draining() {
    let mut bytes = vec![b'x'; super::MAX_YTDLP_STDOUT_LINE_BYTES + 1];
    bytes.extend_from_slice(b"\nvalid\n");
    let mut reader = super::YtdlpStdoutReader::new(std::io::Cursor::new(bytes));

    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::SkippedOversized
    );
    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::Line("valid".to_string())
    );
    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::Eof
    );
}

#[tokio::test]
async fn ytdlp_stdout_reader_emits_a_final_record_without_a_newline() {
    let mut reader = super::YtdlpStdoutReader::new(std::io::Cursor::new(b"final".to_vec()));

    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::Line("final".to_string())
    );
    assert_eq!(
        reader.next_line().await.unwrap(),
        super::YtdlpStdoutLine::Eof
    );
}

#[test]
fn split_format_total_is_unknown_on_overflow() {
    assert_eq!(combined_format_size(Some(12), Some(30)), Some(42));
    assert_eq!(combined_format_size(Some(u64::MAX), Some(1)), None);
    assert_eq!(combined_format_size(Some(12), None), None);
}

#[test]
fn cumulative_progress_saturates_instead_of_wrapping() {
    assert_eq!(add_progress_bytes(12, 30), 42);
    assert_eq!(add_progress_bytes(u64::MAX, 1), u64::MAX);
}

#[tokio::test]
async fn video_resolution_stop_drops_the_pending_probe_future() {
    struct DropNotice(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for DropNotice {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    let (stop_sender, stop_receiver) = tokio::sync::oneshot::channel();
    let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
    let (dropped_sender, dropped_receiver) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut abort = stop_receiver;
        let operation = async move {
            let _drop_notice = DropNotice(Some(dropped_sender));
            let _ = started_sender.send(());
            std::future::pending::<()>().await;
        };
        await_video_operation_or_stop(&mut abort, operation).await
    });

    started_receiver.await.expect("probe future must start");
    stop_sender
        .send(StopIntent::Pause)
        .expect("probe receiver must remain active");
    assert_eq!(
        task.await.expect("stop race task must complete"),
        Err(StopIntent::Pause)
    );
    dropped_receiver
        .await
        .expect("stop intent must drop the pending probe future");
}

#[cfg(unix)]
#[tokio::test]
async fn live_remux_does_not_overwrite_a_foreign_final_slot() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("create remux test directory");
    let ffmpeg = directory.path().join("fake-ffmpeg");
    std::fs::write(&ffmpeg, "#!/bin/sh\nfor arg in \"$@\"; do output=\"$arg\"; done\nprintf partial > \"$output\"\ndest=\"${output%.part}\"\nprintf foreign > \"$dest\"\n")
        .expect("write fake FFmpeg executable");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
        .expect("make fake FFmpeg executable");
    let source = directory.path().join("capture.ts");
    std::fs::write(&source, b"source").expect("write fake capture");
    let final_slot = directory.path().join("final.mp4");
    let gate = AttemptGate::new();

    let result = remux_live_capture(
        &ffmpeg,
        &source,
        &final_slot,
        false,
        Duration::from_secs(5),
        "https://example.com/live",
        &gate,
    )
    .await;

    assert!(result.is_err());
    assert_eq!(std::fs::read(&final_slot).unwrap(), b"foreign");
    assert!(!directory.path().join("final.mp4.part").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn discarding_during_live_remux_reaps_ffmpeg_and_removes_its_partial() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("create remux test directory");
    let ffmpeg = directory.path().join("fake-ffmpeg");
    let script = "#!/bin/sh\nfor arg in \"$@\"; do output=\"$arg\"; done\nprintf partial > \"$output\"\nexec sleep 30\n";
    std::fs::write(&ffmpeg, script).expect("write fake FFmpeg executable");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
        .expect("make fake FFmpeg executable");
    let source = directory.path().join("capture.ts");
    std::fs::write(&source, b"source").expect("write fake capture");
    let final_slot = directory.path().join("final.mp4");
    let partial = directory.path().join("final.mp4.part");
    let gate = AttemptGate::new();
    let worker_gate = gate.clone();
    let worker_ffmpeg = ffmpeg.clone();
    let worker_source = source.clone();
    let worker_final_slot = final_slot.clone();
    let worker = tokio::spawn(async move {
        remux_live_capture(
            &worker_ffmpeg,
            &worker_source,
            &worker_final_slot,
            false,
            Duration::from_secs(30),
            "https://example.com/live",
            &worker_gate,
        )
        .await
    });

    let partial_ready = tokio::time::timeout(Duration::from_secs(3), async {
        while !partial.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    if partial_ready.is_err() {
        worker.abort();
        let _ = worker.await;
        panic!("fake FFmpeg must create its partial output");
    }
    if !gate.discard() {
        worker.abort();
        let _ = worker.await;
        panic!("discard must win before remux publication");
    }
    let mut worker = worker;
    let result = match tokio::time::timeout(Duration::from_secs(8), &mut worker).await {
        Ok(joined) => joined.expect("remux task must not panic"),
        Err(_) => {
            worker.abort();
            let _ = worker.await;
            panic!("discard must stop the remux promptly");
        }
    };

    assert!(result.is_err());
    assert!(
        !partial.exists(),
        "quiescent discarded partial must be removed"
    );
    assert!(
        !final_slot.exists(),
        "discarded remux must not publish a final slot"
    );
}

#[test]
fn closed_live_capture_stop_channel_preserves_recorded_media() {
    assert_eq!(
        live_capture_abort_result::<()>(Err(())),
        (true, false),
        "a dropped stop sender must preserve an in-progress recording"
    );
}

#[test]
fn explicit_live_capture_discard_does_not_adopt_recorded_media() {
    assert_eq!(
        live_capture_abort_result::<()>(Ok(crate::video::StopIntent::Discard)),
        (true, true)
    );
}

#[test]
fn live_capture_pause_and_finish_preserve_recorded_media() {
    assert_eq!(
        live_capture_abort_result::<()>(Ok(crate::video::StopIntent::Pause)),
        (true, false)
    );
    assert_eq!(
        live_capture_abort_result::<()>(Ok(crate::video::StopIntent::Finish)),
        (true, false)
    );
}

#[cfg(unix)]
#[test]
fn destination_preflight_rejects_a_dangling_symlink() {
    use std::os::unix::fs::symlink;

    let dir = std::env::temp_dir().join(format!("grab-destination-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let destination = dir.join("dangling.mp4");
    symlink(dir.join("missing-target"), &destination).unwrap();

    let result = crate::runtime::tokio_rt().block_on(ensure_destination_unclaimed(&destination));
    assert!(
        result.is_err(),
        "a dangling symlink still occupies the destination path"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn destination_preflight_allows_missing_and_rejects_regular_files() {
    let dir =
        std::env::temp_dir().join(format!("grab-destination-preflight-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let destination = dir.join("video.mp4");

    assert!(
        crate::runtime::tokio_rt()
            .block_on(ensure_destination_unclaimed(&destination))
            .is_ok()
    );
    std::fs::write(&destination, b"foreign").unwrap();
    assert!(
        crate::runtime::tokio_rt()
            .block_on(ensure_destination_unclaimed(&destination))
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn spawn_supervision_child() -> (tokio::process::Child, ProcessGroupGuard) {
    let mut command = tokio::process::Command::new("sleep");
    command
        .arg("30")
        .process_group(0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let child = command.spawn().expect("spawn supervision test child");
    let group = ProcessGroupGuard::new(&child);
    (child, group)
}

#[cfg(unix)]
fn pending_supervision_drains() -> (
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
    [tokio::task::AbortHandle; 2],
) {
    let progress = tokio::spawn(std::future::pending::<()>());
    let logs = tokio::spawn(std::future::pending::<()>());
    let drains = [progress.abort_handle(), logs.abort_handle()];
    (progress, logs, drains)
}

#[cfg(unix)]
#[tokio::test]
async fn ytdlp_supervision_returns_completed_status_after_group_quiescence() {
    let mut command = tokio::process::Command::new("true");
    command.process_group(0);
    let mut child = command.spawn().expect("spawn completed child");
    let mut group = ProcessGroupGuard::new(&child);
    let pgid = group.pgid();
    let (_abort_sender, mut abort) = tokio::sync::oneshot::channel::<StopIntent>();
    let last_progress = std::sync::Mutex::new(std::time::Instant::now());
    let merging = std::sync::atomic::AtomicBool::new(false);
    let (progress, logs, drains) = pending_supervision_drains();

    let result = {
        let mut supervision = YtdlpSupervision {
            child: &mut child,
            group: &mut group,
            pgid: pgid.as_ref(),
            abort: &mut abort,
            last_progress: &last_progress,
            merging: &merging,
            stall_timeout: Duration::from_secs(2),
            merge_timeout: Duration::from_secs(2),
            drains: &drains,
        };
        supervision.wait().await.expect("completed child result")
    };

    assert!(
        matches!(result, YtdlpSupervisionOutcome::Exited(status) if status.success()),
        "a clean child exit must be returned after process-group quiescence"
    );
    assert!(!group.is_armed(), "a reaped child must disarm its guard");
    progress.abort();
    logs.abort();
    let _ = progress.await;
    let _ = logs.await;
}

#[cfg(unix)]
#[tokio::test]
async fn ytdlp_supervision_preserves_explicit_stop_intent() {
    let (mut child, mut group) = spawn_supervision_child();
    let pgid = group.pgid();
    let (abort_sender, mut abort) = tokio::sync::oneshot::channel::<StopIntent>();
    abort_sender
        .send(StopIntent::Pause)
        .expect("supervision receiver is waiting");
    let last_progress = std::sync::Mutex::new(std::time::Instant::now());
    let merging = std::sync::atomic::AtomicBool::new(false);
    let (progress, logs, drains) = pending_supervision_drains();

    let result = {
        let mut supervision = YtdlpSupervision {
            child: &mut child,
            group: &mut group,
            pgid: pgid.as_ref(),
            abort: &mut abort,
            last_progress: &last_progress,
            merging: &merging,
            stall_timeout: Duration::from_secs(30),
            merge_timeout: Duration::from_secs(30),
            drains: &drains,
        };
        supervision.wait().await.expect("abort supervision result")
    };

    assert!(
        matches!(
            result,
            YtdlpSupervisionOutcome::Aborted(Some(StopIntent::Pause))
        ),
        "the stop reason must reach the caller unchanged"
    );
    assert!(child.id().is_none(), "abort must reap the child");
    assert!(!group.is_armed(), "abort must disarm the child-group guard");
    assert!(
        progress.await.is_err(),
        "abort must stop the progress reader"
    );
    assert!(logs.await.is_err(), "abort must stop the log reader");
}

#[cfg(unix)]
#[tokio::test]
async fn ytdlp_supervision_terminates_a_silent_child_at_the_stall_deadline() {
    let (mut child, mut group) = spawn_supervision_child();
    let pgid = group.pgid();
    let (_abort_sender, mut abort) = tokio::sync::oneshot::channel::<StopIntent>();
    let last_progress = std::sync::Mutex::new(std::time::Instant::now());
    let merging = std::sync::atomic::AtomicBool::new(false);
    let (progress, logs, drains) = pending_supervision_drains();

    let result = {
        let mut supervision = YtdlpSupervision {
            child: &mut child,
            group: &mut group,
            pgid: pgid.as_ref(),
            abort: &mut abort,
            last_progress: &last_progress,
            merging: &merging,
            stall_timeout: Duration::from_millis(20),
            merge_timeout: Duration::from_secs(30),
            drains: &drains,
        };
        tokio::time::timeout(Duration::from_secs(5), supervision.wait())
            .await
            .expect("stall supervision must finish promptly")
            .expect("stall supervision must not fail quiescence")
    };

    assert!(
        matches!(result, YtdlpSupervisionOutcome::Stalled),
        "silence past the stall deadline must be terminal"
    );
    assert!(child.id().is_none(), "stall must reap the child");
    assert!(!group.is_armed(), "stall must disarm the child-group guard");
    assert!(
        progress.await.is_err(),
        "stall must stop the progress reader"
    );
    assert!(logs.await.is_err(), "stall must stop the log reader");
}

#[cfg(unix)]
#[tokio::test]
async fn ytdlp_supervision_applies_the_merge_wall_clock_after_merge_starts() {
    let (mut child, mut group) = spawn_supervision_child();
    let pgid = group.pgid();
    let (_abort_sender, mut abort) = tokio::sync::oneshot::channel::<StopIntent>();
    let last_progress = std::sync::Mutex::new(std::time::Instant::now());
    let merging = std::sync::atomic::AtomicBool::new(true);
    let (progress, logs, drains) = pending_supervision_drains();

    let result = {
        let mut supervision = YtdlpSupervision {
            child: &mut child,
            group: &mut group,
            pgid: pgid.as_ref(),
            abort: &mut abort,
            last_progress: &last_progress,
            merging: &merging,
            stall_timeout: Duration::from_secs(30),
            merge_timeout: Duration::from_millis(20),
            drains: &drains,
        };
        tokio::time::timeout(Duration::from_secs(5), supervision.wait())
            .await
            .expect("merge timeout supervision must finish promptly")
            .expect("merge timeout must quiesce its child group")
    };

    assert!(
        matches!(result, YtdlpSupervisionOutcome::MergeTimedOut),
        "an active merge that exceeds its wall-clock must fail"
    );
    assert!(child.id().is_none(), "merge timeout must reap the child");
    assert!(
        !group.is_armed(),
        "merge timeout must disarm the child-group guard"
    );
    assert!(
        progress.await.is_err(),
        "merge timeout must stop the progress reader"
    );
    assert!(
        logs.await.is_err(),
        "merge timeout must stop the log reader"
    );
}

#[test]
fn postprocessing_flags_do_not_displace_cached_info_json_from_the_option_prefix() {
    let job = VideoJob {
        item_id: 7,
        page_url: "https://example.test/video".to_string(),
        referer: None,
        playlist_item_id: None,
        quality: "1080p".to_string(),
        dest: std::path::PathBuf::from("/tmp/video.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: false,
        audio_only: false,
        cookies_browser: "none".to_string(),
        login_config: None,
        login_password: None,
        subtitles: Some("en".to_string()),
        embed_subs: true,
        sponsorblock_remove: false,
        sponsorblock_mark: true,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: None,
    };
    let mut args = crate::video_argv::unified_download_argv_with_subtitles(
        &job,
        crate::video_argv::UnifiedDownloadOptions {
            spec: "bv*+ba/b",
            merging: true,
            merge_ext: "mp4",
            ffmpeg_bin: std::path::Path::new("/usr/bin/ffmpeg"),
            out: std::path::Path::new("/tmp/video.mp4"),
            playlist_index: None,
            subtitle_language: job.subtitles.as_deref(),
        },
    );
    splice_before_terminator(
        &mut args,
        vec![
            "--load-info-json".to_string(),
            "/tmp/probed-video.json".to_string(),
        ],
    );

    let separator = args
        .iter()
        .position(|argument| argument == "--")
        .expect("yt-dlp URL separator");
    let load_info_json = args
        .iter()
        .position(|argument| argument == "--load-info-json")
        .expect("cached probe JSON must be loaded");
    assert!(load_info_json < separator);
    assert_eq!(args[load_info_json + 1], "/tmp/probed-video.json");
    assert!(
        args[..separator]
            .iter()
            .any(|argument| argument == "--embed-subs")
    );
    assert!(
        args[..separator]
            .windows(2)
            .any(|pair| pair[0] == "--sponsorblock-mark" && pair[1] == "sponsor")
    );
    assert!(
        args[..separator]
            .iter()
            .any(|argument| argument == "--embed-chapters")
    );
    assert_eq!(
        args.last().map(String::as_str),
        Some("https://example.test/video")
    );
}

#[test]
fn cached_probe_subtitle_maps_skip_a_second_ytdlp_resolution() {
    let job = VideoJob {
        item_id: 7,
        page_url: "https://example.test/video".to_string(),
        referer: None,
        playlist_item_id: None,
        quality: "1080p".to_string(),
        dest: std::path::PathBuf::from("/tmp/video.mp4"),
        speed_limit: None,
        keep_server_date: false,
        video_format_id: None,
        is_live: false,
        live_from_start: false,
        newest_codecs: false,
        audio_only: false,
        cookies_browser: "none".to_string(),
        login_config: None,
        login_password: None,
        subtitles: Some("en".to_string()),
        embed_subs: true,
        sponsorblock_remove: false,
        sponsorblock_mark: false,
        remux_video: None,
        embed_chapters: false,
        embed_thumbnail: false,
        proxy: None,
        info_json: Some(serde_json::json!({
            "subtitles": {"en": []},
            "automatic_captions": {}
        })),
    };
    let (_stop_sender, mut abort) = tokio::sync::oneshot::channel::<StopIntent>();

    let language = crate::runtime::tokio_rt().block_on(resolve_subtitle_lang(
        std::path::Path::new("/path/that/does/not/exist/yt-dlp"),
        &job,
        &mut abort,
        None,
    ));

    assert_eq!(
        language,
        Ok(Some("en".to_string())),
        "the cached probe maps must resolve the subtitle language without spawning yt-dlp"
    );
}

#[test]
fn probe_stream_kinds_whitelists_file_protocol() {
    // Server-controlled bytes must never reach ffprobe without a
    // protocol whitelist: a fake ".ts" whose content is an HLS playlist
    // would otherwise make ffprobe fetch LAN/metadata URLs directly.
    let dir = std::env::temp_dir().join(format!("grab-probe-whitelist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let argv_file = dir.join("argv.txt");
    let ffprobe = dir.join("ffprobe");
    std::fs::write(
        &ffprobe,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho video\n",
            argv_file.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let input = dir.join("partial.ts");
    std::fs::write(&input, b"#EXTM3U\nnot really media").unwrap();

    let streams = crate::runtime::tokio_rt()
        .block_on(probe_stream_kinds(&dir.join("ffmpeg"), &input))
        .expect("fake ffprobe streams");
    assert!(streams.video);
    let argv = std::fs::read_to_string(&argv_file).expect("fake ffprobe argv recorded");
    let args: Vec<&str> = argv.lines().collect();
    let whitelist_at = args
        .windows(2)
        .position(|pair| pair == ["-protocol_whitelist", "file"])
        .expect("ffprobe argv must whitelist the file protocol");
    let input_at = args
        .iter()
        .position(|arg| *arg == input.to_string_lossy())
        .expect("ffprobe argv must end at the input path");
    assert!(whitelist_at < input_at, "whitelist must precede the input");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn playlist_drain_join_is_bounded_when_pipe_owners_outlive_the_child() {
    let progress = tokio::spawn(std::future::pending::<super::PlaylistStreamSummary>());
    let logs = tokio::spawn(std::future::pending::<String>());
    let progress_abort = progress.abort_handle();
    let logs_abort = logs.abort_handle();

    let joined = tokio::time::timeout(
        std::time::Duration::from_secs(7),
        super::join_playlist_drains(progress, logs),
    )
    .await;
    // Cancelling the join future drops its JoinHandles but detaches their tasks.
    // Keep abort handles so the test can clean up even when the bound fails.
    progress_abort.abort();
    logs_abort.abort();

    let (summary, log_tail) =
        joined.expect("playlist pipe drains must not wait indefinitely for orphaned writers");
    assert!(summary.finished_ids.is_empty());
    assert_eq!(summary.total_size, 0);
    assert!(log_tail.is_empty());
}

#[cfg(unix)]
#[test]
fn run_ytdlp_attempt_logs_stderr_when_backend_debug_is_enabled() {
    const CHILD_BINARY_ENV: &str = "GRAB_TEST_YTDLP_ATTEMPT_ECHO_BINARY";

    if let Some(binary) = std::env::var_os(CHILD_BINARY_ENV) {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .try_init()
            .expect("install backend debug test subscriber");
        crate::backend_debug::init();
        let binary = std::path::PathBuf::from(binary);
        let argv = vec!["--".to_string(), "file:///tmp/video".to_string()];
        let (stop_sender, mut abort) = tokio::sync::oneshot::channel();
        let result = crate::runtime::tokio_rt().block_on(super::run_ytdlp_attempt(
            &binary,
            &argv,
            std::sync::Arc::new(|_, _| {}),
            None,
            None,
            &mut abort,
            std::time::Duration::from_secs(5),
        ));
        drop(stop_sender);
        assert!(
            matches!(
                &result,
                Ok(super::YtdlpAttemptOutcome::Completed { after_move: None })
            ),
            "fake yt-dlp attempt should succeed, got {result:?}"
        );
        return;
    }

    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("create fake yt-dlp directory");
    let binary = directory.path().join("fake-ytdlp");
    std::fs::write(
        &binary,
        "#!/bin/sh\nprintf 'video-attempt-debug-stderr-marker\\n' >&2\nexit 0\n",
    )
    .expect("write fake yt-dlp executable");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))
        .expect("make fake yt-dlp executable");

    let output = std::process::Command::new(
        std::env::current_exe().expect("locate current Rust test executable"),
    )
    .arg("--nocapture")
    .arg("run_ytdlp_attempt_logs_stderr_when_backend_debug_is_enabled")
    .env(CHILD_BINARY_ENV, &binary)
    .env("GRAB_DEBUG_BACKEND", "1")
    .output()
    .expect("run the isolated backend-debug test process");
    assert!(
        output.status.success(),
        "child test failed; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("video-attempt-debug-stderr-marker"),
        "run_ytdlp_attempt must emit its stderr line through tracing when GRAB_DEBUG_BACKEND=1; stderr was: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let quiet = std::process::Command::new(
        std::env::current_exe().expect("locate current Rust test executable"),
    )
    .arg("--nocapture")
    .arg("run_ytdlp_attempt_logs_stderr_when_backend_debug_is_enabled")
    .env(CHILD_BINARY_ENV, &binary)
    .env_remove("GRAB_DEBUG_BACKEND")
    .output()
    .expect("run the isolated backend-debug test process without the flag");
    assert!(
        quiet.status.success(),
        "child test failed; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&quiet.stdout),
        String::from_utf8_lossy(&quiet.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&quiet.stderr).contains("video-attempt-debug-stderr-marker"),
        "run_ytdlp_attempt must not echo backend stderr unless GRAB_DEBUG_BACKEND is set; stderr was: {}",
        String::from_utf8_lossy(&quiet.stderr)
    );
}

#[cfg(unix)]
#[test]
fn run_ytdlp_attempt_preserves_stop_intent_when_aborted() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("create fake yt-dlp directory");
    let binary = directory.path().join("fake-ytdlp");
    let marker = directory.path().join("started");
    let marker_literal = format!("'{}'", marker.to_string_lossy().replace('\'', "'\\''"));
    std::fs::write(
        &binary,
        format!("#!/bin/sh\n: > {marker_literal}\nexec sleep 30\n"),
    )
    .expect("write fake yt-dlp executable");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))
        .expect("make fake yt-dlp executable");

    crate::runtime::tokio_rt().block_on(async {
        let argv = vec!["--".to_string(), "file:///tmp/video".to_string()];
        let (abort_sender, mut abort_receiver) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            super::run_ytdlp_attempt(
                &binary,
                &argv,
                std::sync::Arc::new(|_, _| {}),
                None,
                None,
                &mut abort_receiver,
                std::time::Duration::from_secs(30),
            )
            .await
        });
        let worker_abort = worker.abort_handle();

        if tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !marker.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .is_err()
        {
            worker_abort.abort();
            panic!("fake yt-dlp must start before sending the stop intent");
        }

        abort_sender
            .send(super::StopIntent::Pause)
            .expect("attempt must still be observing the stop channel");
        let attempt_abort = worker.abort_handle();
        let result = match tokio::time::timeout(std::time::Duration::from_secs(8), worker).await {
            Ok(result) => result.expect("attempt task must not panic"),
            Err(_) => {
                attempt_abort.abort();
                panic!("aborting yt-dlp must finish within the process-group bound");
            }
        };
        assert!(
            matches!(
                &result,
                Ok(super::YtdlpAttemptOutcome::Aborted(Some(
                    super::StopIntent::Pause
                )))
            ),
            "the abort result must retain the exact stop intent; got {result:?}"
        );
    });
}
