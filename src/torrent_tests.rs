use super::*;
use pretty_assertions::assert_eq;

const MAGNET: &str = "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3&dn=test+file";
const BARE_HASH: &str = "magnet:?xt=urn:btih:a94a8fe5ccb19ba61c4c0873d391e987982fbbd3";

#[cfg(unix)]
#[test]
fn archive_directory_sync_propagates_fsync_errors() {
    use std::os::fd::OwnedFd;

    // fsync on /dev/null returns EINVAL on Linux; it exercises the descriptor
    // error path without relying on a failing disk or privileged mount.
    let fd: OwnedFd = std::fs::File::open("/dev/null")
        .expect("open null device")
        .into();
    let archive = ArchiveDir { fd };

    assert!(
        archive.sync().is_err(),
        "directory sync errors must be returned to the metadata writer"
    );
}

#[test]
fn failed_magnet_metadata_temp_write_removes_partial_file() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "grab-magnet-temp-cleanup-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).expect("create archive root");
    let archive = ArchiveDir::open(&root).expect("open archive root");
    let temp_name = "metadata.tmp";
    let path = root.join(temp_name);

    let result = write_magnet_metadata_temp(&archive, temp_name, |_file| {
        Err(std::io::Error::other("injected write failure"))
    });

    assert!(result.is_err(), "the injected write failure must propagate");
    assert!(
        !path.exists(),
        "a failed metadata write must not leave a partial archive entry"
    );
    drop(archive);
    std::fs::remove_dir_all(&root).expect("remove test archive");
}

#[test]
fn resumed_metadata_absence_fails_closed() {
    // A session-restored handle whose metadata has not loaded must be
    // treated as unverified, never as clean.
    assert!(resumed_metadata_hostile(None));
    assert!(resumed_metadata_hostile(Some(true)));
    assert!(!resumed_metadata_hostile(Some(false)));
}

#[test]
fn classifies_magnets() {
    assert!(is_magnet("magnet:?xt=urn:btih:abc"));
    assert!(is_magnet("MAGNET:?xt=urn:btih:abc"));
    assert!(is_magnet("  magnet:?xt=urn:btih:abc"));
    assert!(!is_magnet("https://example.com/f.iso"));
    assert!(!is_magnet("magnetfoo"));
    assert!(!is_magnet(""));
}

#[test]
fn parses_valid_magnets() {
    let m = parse_magnet(MAGNET).unwrap();
    assert_eq!(m.name.as_deref(), Some("test file"));
    assert!(parse_magnet(BARE_HASH).is_ok());
    assert!(matches!(
        parse_magnet("magnet:?xt=urn:btih:xyz"),
        Err(TorrentError::InvalidMagnet(_))
    ));
    assert!(matches!(
        parse_magnet(
            "magnet:?xt=urn:btmh:1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        Err(TorrentError::UnsupportedMagnetVersion(_))
    ));
    assert!(parse_magnet("https://example.com/f.iso").is_err());
    assert!(parse_magnet("").is_err());
}

#[test]
fn classifier_never_panics_on_unicode() {
    assert!(!is_magnet("éééééééééé"));
    assert!(!is_magnet("é"));
    assert!(!is_magnet("magnet"));
}

#[test]
fn classifier_accepts_pasted_bom_before_magnet_scheme() {
    assert!(is_magnet(
        "\u{feff}magnet:?xt=urn:btih:0123456789012345678901234567890123456789"
    ));
}

#[test]
fn stub_prefers_name_then_hash() {
    assert_eq!(stub_name(MAGNET).as_deref(), Some("test file"));
    assert_eq!(
        stub_name(BARE_HASH).as_deref(),
        Some("a94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
    );
    assert_eq!(stub_name("magnet:?xt=urn:btih:xyz"), None);
}

#[test]
fn drop_selection_clears_finished_filter() {
    let url = "torrent:/tmp/grab-drop-test.torrent";
    stage_selection(url, vec![0, 2]);
    assert_eq!(get_selection(url), Some(vec![0, 2]));
    drop_selection(url);
    assert_eq!(get_selection(url), None);
    // Dropping a missing key is a no-op, never a panic.
    drop_selection(url);
}

#[test]
fn multifile_torrents_get_name_subfolder() {
    let dest = std::path::PathBuf::from("/tmp/dl");
    // Multi-file torrents land in a subfolder named after the torrent…
    let out = output_folder_for(&dest, Some("Cosmos Laundromat".to_string()), true, "abc123");
    assert_eq!(out, std::path::PathBuf::from("/tmp/dl/Cosmos Laundromat"));
    // …single-file torrents sit flat even when a name is known…
    assert_eq!(
        output_folder_for(&dest, Some("movie.mp4".to_string()), false, "abc123"),
        dest
    );
    // …and hostile names fall back to the info-hash, never the parent.
    let out = output_folder_for(&dest, Some("../evil".to_string()), true, "abc123");
    assert_eq!(out, std::path::PathBuf::from("/tmp/dl/abc123"));
    assert!(out.starts_with(&dest));
    assert_eq!(
        output_folder_for(&dest, None, true, "abc123"),
        std::path::PathBuf::from("/tmp/dl/abc123")
    );
}

#[test]
fn first_add_overwrites_only_when_data_is_owned() {
    // A retry that already owns data (live session or kept-partials hint)
    // must reopen the files instead of colliding with them.
    assert!(overwrite_on_add(true, false, true));
    // A genuinely fresh magnet never truncates existing files.
    assert!(!overwrite_on_add(false, false, true));
    // File torrents keep the intake collision-dedup policy.
    assert!(!overwrite_on_add(false, true, false));
    assert!(overwrite_on_add(false, false, false));
}

#[test]
fn add_conflict_error_is_recognized_in_a_wrapped_chain() {
    // Anyhow's alternate Display (`{e:#}`) keeps nested causes; the storage
    // error is not the outermost message. The inner text is librqbit 9.1.0's
    // context verbatim (`storage/filesystem/fs.rs`): it includes the path.
    let wrapped = "adding torrent\n\nCaused by:\n    \
        error creating a new file (because allow_overwrite = false) \"/tmp/dl/file.bin\"";
    assert!(add_conflict_error(wrapped));
    assert!(!add_conflict_error("invalid torrent file"));
}

#[tokio::test]
async fn add_conflict_error_matches_the_real_librqbit_overwrite_error() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("grab-add-conflict-{}-{unique}", std::process::id()));
    let output = root.join("output");
    std::fs::create_dir_all(&output).expect("create output folder");

    let name = "payload.bin";
    let bytes = format!(
        "d8:announce12:http://t.co/4:infod6:lengthi2e4:name{}:{}12:piece lengthi16384e6:pieces20:{}ee",
        name.len(),
        name,
        "C".repeat(20)
    )
    .into_bytes();
    // The payload already exists: with overwrite = false librqbit opens it
    // with create_new and fails.
    std::fs::write(output.join(name), b"already here").expect("write existing payload");

    let options = SessionOptions {
        dht: None,
        disable_trackers: true,
        disable_local_service_discovery: true,
        ..Default::default()
    };
    let session = Session::new_with_opts(root.join("session"), options)
        .await
        .expect("create isolated torrent session");
    let err = session
        .add_torrent(
            AddTorrent::from_bytes(bytes),
            Some(AddTorrentOptions {
                paused: true,
                overwrite: false,
                output_folder: Some(output.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        )
        .await
        .err()
        .expect("existing file must conflict when overwrite is false");

    // Pin the error the engine actually produces, not a guessed substring:
    // an upgrade that rewords it must fail here instead of silently breaking
    // the resume path.
    let chain = format!("{err:#}");
    assert!(
        chain.contains("error creating a new file (because allow_overwrite = false)"),
        "librqbit reworded the overwrite conflict: {chain}"
    );
    assert!(add_conflict_error(&chain), "unrecognized chain: {chain}");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn resume_hint_is_consumed_once() {
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let folder = std::path::Path::new("/tmp/hint-folder");
    assert!(!take_resume_hint(hash, folder));
    mark_resume_hint(hash, folder);
    assert!(take_resume_hint(hash, folder));
    assert!(!take_resume_hint(hash, folder));
}

#[test]
fn resume_hint_is_bound_to_its_folder() {
    let hash = "fedcba9876543210fedcba9876543210fedcba98";
    mark_resume_hint(hash, std::path::Path::new("/tmp/hint-folder-a"));
    assert!(
        !take_resume_hint(hash, std::path::Path::new("/tmp/hint-folder-b")),
        "a hint from one folder must not grant overwrite at another"
    );
    assert!(take_resume_hint(
        hash,
        std::path::Path::new("/tmp/hint-folder-a")
    ));
}

#[test]
#[cfg(unix)]
fn interior_symlink_escape_is_detected() {
    let root = std::env::temp_dir().join(format!("grab-interior-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let folder = root.join("out");
    let outside = root.join("outside");
    std::fs::create_dir_all(folder.join("real")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, folder.join("sub")).unwrap();
    assert!(torrent_interior_symlink_escape(
        &folder,
        &[std::path::PathBuf::from("sub/file.mkv")]
    ));
    assert!(!torrent_interior_symlink_escape(
        &folder,
        &[std::path::PathBuf::from("real/file.mkv")]
    ));
    assert!(!torrent_interior_symlink_escape(
        &folder,
        &[std::path::PathBuf::from("missing/file.mkv")]
    ));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn suggest_name_waits_until_a_real_name_is_known() {
    assert!(should_suggest_name(false, Some("Real Name"), "stub-name"));
    assert!(!should_suggest_name(false, None, "stub-name"));
    assert!(!should_suggest_name(false, Some("stub-name"), "stub-name"));
    assert!(!should_suggest_name(true, Some("Real Name"), "stub-name"));
}

#[tokio::test]
async fn resumed_handle_releases_the_active_lock() {
    // Regression: the resumed branch used to clone the handle via
    // `if let Some(h) = ACTIVE.lock()...`, whose guard lives across the
    // whole block — including `unpause_adopted`, which locks ACTIVE
    // again. Self-deadlock: resume sat on "Starting…" forever while
    // librqbit finished underneath (live-reproduced on beta.9).
    let id = 7_777_000 + std::process::id() as u64;
    // Every acquisition is timeout-guarded: if an earlier test leaked a
    // task still holding ACTIVE, fail fast (naming the contention)
    // instead of hanging the whole serial suite.
    let inserted = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        ACTIVE.lock().await.insert(
            id,
            Active {
                hash_hex: "aa".to_string(),
                folder: String::new(),
                generation: 1,
                handle: None,
                paused: false,
                resume_once: false,
            },
        )
    })
    .await;
    assert!(inserted.is_ok(), "ACTIVE lock contended before insert");
    let found = tokio::time::timeout(std::time::Duration::from_secs(2), resumed_handle(id))
        .await
        .expect("resumed_handle timed out (ACTIVE lock not released)");
    assert!(found.is_none());
    // The lock must be free again immediately: re-acquiring it (as
    // unpause_adopted does) must not block.
    let relocked = tokio::time::timeout(std::time::Duration::from_secs(2), ACTIVE.lock()).await;
    assert!(
        relocked.is_ok(),
        "ACTIVE lock still held after resumed_handle"
    );
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        ACTIVE.lock().await.remove(&id)
    })
    .await;
}

#[test]
fn durable_started_flag_owns_existing_data_across_restarts() {
    // (started, in-memory hint, session owns) -> may reopen files.
    assert!(owns_existing_data(true, false, false));
    assert!(owns_existing_data(false, true, false));
    assert!(owns_existing_data(false, false, true));
    assert!(!owns_existing_data(false, false, false));
}

#[test]
fn clear_wait_ignores_metadata_of_forgotten_entry() {
    // Cancel (forget deletes asynchronously) followed by an immediate
    // re-add: a metadata-loaded entry whose delete is still in flight
    // must not early-break the wait, or the new spawn adopts a handle
    // that the pending delete then removes underneath it.
    assert!(!should_stop_clear_wait(true, true, true));
    // A genuinely live/persisted entry still early-breaks (no ~3s wait).
    assert!(should_stop_clear_wait(true, true, false));
    // Absent entry: done waiting either way.
    assert!(should_stop_clear_wait(false, false, true));
    assert!(should_stop_clear_wait(false, false, false));
    // Metadata not loaded yet: keep waiting.
    assert!(!should_stop_clear_wait(true, false, false));
    assert!(!should_stop_clear_wait(true, false, true));
}

#[test]
fn hostile_session_entry_deleted_only_when_actually_hostile() {
    assert!(should_delete_hostile_entry(Some(true)));
    assert!(!should_delete_hostile_entry(Some(false)));
    assert!(!should_delete_hostile_entry(None));
}

#[test]
fn remove_if_generation_only_removes_the_matching_claim() {
    let sorted = |generation: u64| Active {
        hash_hex: "aa".to_string(),
        folder: String::new(),
        generation,
        handle: None,
        paused: false,
        resume_once: false,
    };
    let mut active = std::collections::HashMap::new();
    active.insert(7, sorted(2));
    // A stale spawn’s cleanup (older generation) must not remove the
    // newer registration.
    assert!(!remove_if_generation(&mut active, 7, 1));
    assert!(active.contains_key(&7));
    assert!(remove_if_generation(&mut active, 7, 2));
    assert!(!active.contains_key(&7));
}

#[test]
fn claim_slot_drops_a_stale_resume_hint_when_the_hash_changes() {
    let mut active = std::collections::HashMap::new();
    active.insert(
        7,
        Active {
            hash_hex: "aa".to_string(),
            folder: String::new(),
            generation: 1,
            handle: None,
            paused: false,
            resume_once: true,
        },
    );
    assert!(claim_slot(&mut active, 7, "bb", std::path::Path::new("/tmp")).is_ok());
    assert!(!active.get(&7).unwrap().resume_once);
}

#[test]
fn intake_plan_mirrors_engine_layout() {
    fn torrent_bytes(info: &str) -> Vec<u8> {
        // `info` leaves both dicts open; the two `e` close info then outer.
        format!("d8:announce32:https://tracker.example.com:80/a4:info{info}ee").into_bytes()
    }
    // Single file, sane name: flat layout.
    let single = torrent_bytes(
        "d6:lengthi5e4:name9:movie.mp412:piece lengthi16384e6:pieces20:01234567890123456789",
    );
    assert_eq!(intake_plan(&single), Some(("movie.mp4".to_string(), false)));
    // Multi-file: folder base is the torrent name.
    let multi = torrent_bytes(
        "d5:filesld6:lengthi5e4:pathl5:a.txteed6:lengthi5e4:pathl5:b.txteee4:name4:pack12:piece lengthi16384e6:pieces20:01234567890123456789",
    );
    assert_eq!(intake_plan(&multi), Some(("pack".to_string(), true)));
    // Hostile name: info-hash hex fallback, never a path.
    let evil = torrent_bytes("d6:lengthi0e4:name7:../evil12:piece lengthi16384e6:pieces0:");
    let (base, multi) = intake_plan(&evil).expect("parses");
    assert!(!multi);
    assert_eq!(base.len(), 40);
    assert!(base.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(!base.contains('/'));
    // Garbage is not a torrent.
    assert_eq!(intake_plan(b"not a torrent"), None);
}

#[test]
fn blocklist_url_empty_disables() {
    assert_eq!(blocklist_url_of("").unwrap(), None);
    assert_eq!(blocklist_url_of("   ").unwrap(), None);
}

#[test]
fn blocklist_url_accepts_http_schemes() {
    assert_eq!(
        blocklist_url_of("https://example.com/ipfilter.dat").unwrap(),
        Some("https://example.com/ipfilter.dat".to_string())
    );
    // Scheme match is case-insensitive; surrounding whitespace trims.
    assert_eq!(
        blocklist_url_of("  HTTP://example.com/list.txt ").unwrap(),
        Some("HTTP://example.com/list.txt".to_string())
    );
}

#[test]
fn blocklist_url_rejects_non_http() {
    assert!(matches!(
        blocklist_url_of("ftp://example.com/list.txt"),
        Err(TorrentError::InvalidBlocklistUrl(_))
    ));
    assert!(blocklist_url_of("example.com/list.txt").is_err());
    assert!(blocklist_url_of("not a url").is_err());
}

fn manual_proxy(ptype: &str) -> Option<crate::net_types::ResolvedProxy> {
    crate::download::DownloadOptions {
        limit_rate: String::new(),
        connections: 4,
        proxy_mode: "manual".into(),
        proxy_type: ptype.into(),
        proxy_host: "127.0.0.1".into(),
        proxy_port: 9050,
        cookies_browser: String::new(),
    }
    .proxy_config()
    .expect("well-formed manual proxy")
}

#[test]
fn torrent_socks_url_accepts_only_socks() {
    // socks5h normalizes to the exact scheme librqbit demands.
    let socks = manual_proxy("socks5").expect("proxied");
    assert_eq!(
        socks.torrent_socks_url().as_deref(),
        Some("socks5://127.0.0.1:9050")
    );
    // HTTP(S) proxies have no engine peer path: torrent planning fails closed on them.
    let http = manual_proxy("http").expect("proxied");
    assert_eq!(http.torrent_socks_url(), None);
}

#[test]
fn torrent_session_proxy_changes_require_restart() {
    let direct = SessionNetworkConfig {
        socks_proxy: None,
        dht: false,
        lsd: false,
        blocklist_url: None,
    };
    let socks = SessionNetworkConfig {
        socks_proxy: Some("socks5://127.0.0.1:9050".to_string()),
        dht: false,
        lsd: false,
        blocklist_url: None,
    };
    let other_socks = SessionNetworkConfig {
        socks_proxy: Some("socks5://127.0.0.1:9051".to_string()),
        dht: false,
        lsd: false,
        blocklist_url: None,
    };

    assert!(direct.ensure_matches(&direct).is_ok());
    assert!(socks.ensure_matches(&socks).is_ok());
    assert!(matches!(
        direct.ensure_matches(&socks),
        Err(TorrentError::SessionProxyMismatch(_))
    ));
    assert!(matches!(
        socks.ensure_matches(&direct),
        Err(TorrentError::SessionProxyMismatch(_))
    ));
    assert!(matches!(
        socks.ensure_matches(&other_socks),
        Err(TorrentError::SessionProxyMismatch(_))
    ));
}

#[test]
fn torrent_session_blocklist_changes_require_restart() {
    let without_blocklist = SessionNetworkConfig {
        socks_proxy: None,
        dht: false,
        lsd: false,
        blocklist_url: None,
    };
    let with_blocklist = SessionNetworkConfig {
        socks_proxy: None,
        dht: false,
        lsd: false,
        blocklist_url: Some("https://example.com/blocklist.txt".to_string()),
    };
    let other_blocklist = SessionNetworkConfig {
        socks_proxy: None,
        dht: false,
        lsd: false,
        blocklist_url: Some("https://example.com/other-blocklist.txt".to_string()),
    };

    assert!(matches!(
        without_blocklist.ensure_matches(&with_blocklist),
        Err(TorrentError::SessionProxyMismatch(_))
    ));
    assert!(matches!(
        with_blocklist.ensure_matches(&without_blocklist),
        Err(TorrentError::SessionProxyMismatch(_))
    ));
    assert!(matches!(
        with_blocklist.ensure_matches(&other_blocklist),
        Err(TorrentError::SessionProxyMismatch(_))
    ));
    assert!(with_blocklist.ensure_matches(&with_blocklist).is_ok());
}

#[test]
fn initializing_stall_requires_a_full_window_without_progress() {
    let start = std::time::Instant::now();
    assert!(!torrent_initializing_stalled(
        start,
        start + TORRENT_INITIALIZING_STALL_TIMEOUT
    ));
    assert!(torrent_initializing_stalled(
        start,
        start + TORRENT_INITIALIZING_STALL_TIMEOUT + std::time::Duration::from_secs(1)
    ));
}

#[test]
fn init_phase_names_each_startup_stage() {
    assert_eq!(
        torrent_init_phase(false),
        TorrentInitPhase::FetchingMetadata
    );
    // Metadata known: librqbit is in its initializing (hash-check) state
    // until the torrent goes live, and stats.live is None for that whole
    // window — the re-hash must not be mislabeled as peer discovery.
    assert_eq!(torrent_init_phase(true), TorrentInitPhase::CheckingFiles);
}

#[test]
fn magnet_add_announces_metadata_fetch_up_front() {
    // Magnet metadata resolves inside librqbit's add call, before any
    // poll tick exists: the row must say so instead of sitting on the
    // spawn-time "Loading…". File torrents need no pre-phase.
    assert_eq!(pre_add_phase(true).as_deref(), Some("Fetching metadata…"));
    assert_eq!(pre_add_phase(false), None);
}

#[test]
fn initializing_progress_is_examined_bytes_not_downloaded() {
    // While initializing, librqbit progress_bytes counts examined bytes;
    // the pump must see 0 so the phase text owns the row and the resumed
    // fraction stays put until the torrent goes live.
    assert_eq!(torrent_display_progress(true, 500), 0);
    assert_eq!(torrent_display_progress(false, 500), 500);
}

#[test]
fn checked_percent_scales_examined_bytes() {
    assert_eq!(checked_percent(0, 100), Some(0));
    assert_eq!(checked_percent(50, 100), Some(50));
    assert_eq!(checked_percent(150, 100), Some(100));
    assert_eq!(checked_percent(10, 0), None);
}

#[test]
fn torrent_net_plan_direct_passthrough() {
    let trackers = Some(vec![
        "udp://tracker.example:80".to_string(),
        "https://tracker.example/announce".to_string(),
    ]);
    let plan = plan_torrent_net(true, true, 6881, true, trackers.clone(), None).unwrap();
    assert!(plan.dht);
    assert!(plan.lsd);
    assert_eq!(plan.listen_port, 6881);
    assert!(plan.upnp);
    assert_eq!(plan.trackers, trackers);
    assert_eq!(plan.socks_proxy, None);
}

#[test]
fn torrent_net_plan_upnp_defaults_off() {
    // UPnP is user-configurable via the torrent-upnp setting; the plan respects the passed flag.
    let plan = plan_torrent_net(true, true, 6881, false, None, None).unwrap();
    assert!(plan.dht);
    assert_eq!(plan.listen_port, 6881);
    assert!(!plan.upnp);
    assert_eq!(plan.socks_proxy, None);
}

#[test]
fn torrent_net_plan_socks_darkens_unproxyable() {
    let socks = manual_proxy("socks5");
    let plan = plan_torrent_net(
        true,
        true,
        6881,
        true,
        Some(vec![
            "udp://tracker.example:80".to_string(),
            "https://tracker.example/announce".to_string(),
        ]),
        socks.as_ref(),
    )
    .unwrap();
    // DHT, LSD, listener and UDP trackers would leak around the tunnel.
    assert!(!plan.dht);
    assert!(!plan.lsd);
    assert_eq!(plan.listen_port, 0);
    assert!(!plan.upnp);
    assert_eq!(
        plan.trackers,
        Some(vec!["https://tracker.example/announce".to_string()])
    );
    assert_eq!(plan.socks_proxy.as_deref(), Some("socks5://127.0.0.1:9050"));
}

#[test]
fn torrent_net_plan_socks_all_udp_trackers_means_none() {
    let socks = manual_proxy("socks5");
    let plan = plan_torrent_net(
        true,
        true,
        6881,
        true,
        Some(vec!["udp://tracker.example:80".to_string()]),
        socks.as_ref(),
    )
    .unwrap();
    assert_eq!(plan.trackers, None);
    assert!(plan.socks_proxy.is_some());
}

#[test]
fn torrent_net_plan_http_proxy_fails_closed() {
    let http = manual_proxy("http");
    assert!(
        plan_torrent_net(true, true, 6881, true, None, http.as_ref()).is_err(),
        "an HTTP(S) proxy cannot carry torrent peers; refusing beats leaking the real IP"
    );
}

#[test]
fn stub_name_neutralizes_traversal() {
    // Attacker-controlled stems collapse to the final component; unsafe ones fall back to "torrent".
    assert_eq!(stub_name_for_file("../../evil.torrent"), "evil");
    assert_eq!(stub_name_for_file("subdir/name.torrent"), "name");
    assert_eq!(stub_name_for_file("..."), "torrent");
}

#[test]
fn output_folder_for_gates_hostile_names() {
    // Folder names come from torrent metadata: traversal/absolute fall back to info-hash hex.
    let dest = std::path::Path::new("/tmp/dl");
    assert_eq!(
        output_folder_for(dest, Some("../evil".into()), true, "abc123"),
        dest.join("abc123")
    );
    assert_eq!(
        output_folder_for(dest, Some("/abs".into()), true, "abc123"),
        dest.join("abc123")
    );
    assert_eq!(
        output_folder_for(dest, Some("Show.S01".into()), true, "abc123"),
        dest.join("Show.S01")
    );
    // Single-file torrents always sit flat.
    assert_eq!(
        output_folder_for(dest, Some("../evil".into()), false, "abc123"),
        dest.to_path_buf()
    );
}

#[cfg(unix)]
#[test]
fn archive_path_and_directory_creation_refuse_a_symlinked_root() {
    use std::os::unix::fs::symlink;

    let base =
        std::env::temp_dir().join(format!("grab-torrent-archive-link-{}", std::process::id()));
    let outside = base.join("outside");
    let root_link = base.join("archive-root");
    let external_torrent = outside.join("stale.torrent");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&outside).expect("create external directory");
    std::fs::write(&external_torrent, b"must survive").expect("write external torrent");
    symlink(&outside, &root_link).expect("create archive-root symlink");

    let pseudo_url = format!("torrent:{}", root_link.join("stale.torrent").display());
    assert_eq!(archive_path_for_url_in(&root_link, &pseudo_url), None);
    assert!(
        ArchiveDir::open(&root_link).is_err(),
        "archive writes must reject a symlinked root"
    );
    assert_eq!(
        std::fs::read(&external_torrent).expect("external torrent must survive"),
        b"must survive"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn archive_dir_open_tightens_loose_owned_root() {
    use std::os::unix::fs::PermissionsExt as _;

    let base =
        std::env::temp_dir().join(format!("grab-torrent-archive-loose-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("create archive root");
    // Loose pre-existing root (shared XDG base / older install): ours, so it
    // is tightened to owner-only instead of trusted loose.
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();

    ArchiveDir::open(&base).expect("owned loose archive root is tightened");

    assert_eq!(
        std::fs::metadata(&base).unwrap().permissions().mode() & 0o077,
        0,
        "archive root must be owner-only"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn archived_torrent_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let bytes = format!(
        "d8:announce12:http://t.co/4:infod5:filesld6:lengthi2e4:pathl5:a.txteed6:lengthi3e4:pathl3:sub5:b.txteee4:name3:bar12:piece lengthi16384e6:pieces20:{}ee",
        "A".repeat(20)
    )
    .into_bytes();
    let pseudo =
        archive_torrent_file(&format!("owner-only-{unique}.torrent"), &bytes).expect("archive");
    let path = pseudo.strip_prefix("torrent:").expect("archive pseudo-url");
    let mode = std::fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o077,
        0,
        "archived .torrent must be owner-only, got {mode:o}"
    );
    delete_archive_for_url(&pseudo);
}

#[cfg(unix)]
#[test]
fn read_torrent_bytes_refuses_symlinked_files() {
    use std::os::unix::fs::symlink;

    let dir = std::env::temp_dir().join(format!("grab-torrent-read-link-{}", std::process::id()));
    let target = dir.join("target.torrent");
    let link = dir.join("archive.torrent");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create directory");
    std::fs::write(&target, b"torrent metadata").expect("write target");
    symlink(&target, &link).expect("create torrent symlink");

    assert_eq!(read_torrent_bytes(&link), None);
    assert_eq!(
        std::fs::read(&target).expect("symlink target must survive"),
        b"torrent metadata"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn sweep_archives_refuses_a_symlinked_root() {
    use std::os::unix::fs::symlink;

    let base = std::env::temp_dir().join(format!("grab-torrent-sweep-link-{}", std::process::id()));
    let outside = base.join("outside");
    let root_link = base.join("archive-root");
    let stale_torrent = outside.join("stale.torrent");
    let stale_metadata = outside.join("magnet-b94a8fe5ccb19ba61c4c0873d391e987982fbbd3.meta");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&outside).expect("create external directory");
    std::fs::write(&stale_torrent, b"keep").expect("write external torrent");
    std::fs::write(&stale_metadata, b"keep").expect("write external metadata");
    symlink(&outside, &root_link).expect("create archive-root symlink");

    sweep_archives_in(&root_link, &std::collections::HashSet::new());

    assert_eq!(
        std::fs::read(&stale_torrent).expect("external torrent must survive"),
        b"keep"
    );
    assert_eq!(
        std::fs::read(&stale_metadata).expect("external metadata must survive"),
        b"keep"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn archive_entries_enumerate_through_the_verified_root() {
    use std::os::unix::fs::symlink;

    let base = std::env::temp_dir().join(format!(
        "grab-torrent-entries-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after Unix epoch")
            .as_nanos()
    ));
    let root = base.join("archive");
    let outside = base.join("outside");
    std::fs::create_dir_all(&root).expect("create archive root");
    std::fs::create_dir_all(&outside).expect("create outside directory");
    std::fs::write(root.join("inside.torrent"), b"inside").expect("write archive entry");
    std::fs::write(outside.join("outside.torrent"), b"outside").expect("write outside entry");
    let archive = ArchiveDir::open(&root).expect("open archive root");

    let moved = base.join("moved");
    std::fs::rename(&root, &moved).expect("move the verified root");
    symlink(&outside, &root).expect("swap the root path for a symlink");

    let names: Vec<std::ffi::OsString> = archive
        .entries()
        .expect("enumerate the verified root")
        .into_iter()
        .map(|entry| entry.name)
        .collect();

    assert_eq!(names, vec![std::ffi::OsString::from("inside.torrent")]);
    assert!(
        outside.join("outside.torrent").exists(),
        "enumeration must not be redirected through the swapped path"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn sweep_archives_removes_unreferenced_non_utf8_torrent_names() {
    use std::os::unix::ffi::OsStringExt as _;

    let dir = std::env::temp_dir().join(format!(
        "grab-torrent-sweep-nonutf8-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after Unix epoch")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create archive directory");
    let file_name = std::ffi::OsString::from_vec(b"stale-\xff.torrent".to_vec());
    let archive = dir.join(file_name);
    std::fs::write(&archive, b"unreferenced").expect("write non-UTF-8 archive entry");

    sweep_archives_in(&dir, &std::collections::HashSet::new());

    assert!(
        !archive.exists(),
        "the sweep must unlink the original non-UTF-8 name without lossy conversion"
    );
    std::fs::remove_dir_all(&dir).expect("remove test archive directory");
}

#[test]
fn sweep_archives_keeps_referenced_only() {
    use std::collections::HashSet;
    let dir = std::env::temp_dir().join(format!("grab-sweep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let kept = dir.join("a.torrent");
    let stale = dir.join("b.torrent");
    let other = dir.join("notes.txt");
    std::fs::write(&kept, b"a").unwrap();
    std::fs::write(&stale, b"b").unwrap();
    std::fs::write(&other, b"c").unwrap();
    let referenced: HashSet<String> = [format!("torrent:{}", kept.to_string_lossy())]
        .into_iter()
        .collect();
    sweep_archives_in(&dir, &referenced);
    assert!(kept.exists());
    assert!(!stale.exists());
    assert!(other.exists(), "non-torrent files are never swept");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn display_path_strips_spoof_chars() {
    assert_eq!(
        sanitize_display_path("dir/<b>file.iso</b>"),
        "dir/<b>file.iso</b>"
    );
    assert_eq!(sanitize_display_path("a\u{202E}exe.pdf"), "aexe.pdf");
    assert_eq!(sanitize_display_path("a\nb\tc"), "abc");
    assert_eq!(sanitize_display_path("v\u{2066}ideo"), "video");
    // U+200E/U+200F (LTR/RTL marks) were missing from the old local predicate;
    // the shared is_bidi_control must strip them too.
    assert_eq!(sanitize_display_path("a\u{200E}b\u{200F}c"), "abc");
    let long = "x".repeat(200);
    let shown = sanitize_display_path(&long);
    assert_eq!(shown.chars().count(), 121);
    assert!(shown.ends_with('…'));
    assert_eq!(sanitize_display_path(""), "");
}

#[test]
fn info_hash_for_url_resolves_magnets() {
    assert_eq!(
        info_hash_for_url(MAGNET).as_deref(),
        Some("a94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
    );
    assert_eq!(
        info_hash_for_url(BARE_HASH).as_deref(),
        Some("a94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
    );
    // Unresolvable inputs yield None, never a panic: the sweep skips them.
    assert_eq!(info_hash_for_url("magnet:?xt=urn:btih:xyz"), None);
    assert_eq!(info_hash_for_url("https://example.com/f.iso"), None);
    assert_eq!(info_hash_for_url("torrent:/no/such/file.torrent"), None);
}

#[test]
fn sweep_session_orphans_without_session_is_noop() {
    // No engine in tests: must return without creating a session as a side effect.
    let keep = std::collections::HashSet::new();
    crate::runtime::tokio_rt().block_on(sweep_session_orphans(&keep));
    assert!(session_handle().is_none());
}

#[test]
fn metadata_less_session_torrent_is_paused_not_left_running() {
    use crate::torrent::SessionTorrentDisposition;
    assert_eq!(
        session_torrent_disposition(true),
        SessionTorrentDisposition::Delete,
        "resolved metadata can be deleted from the session"
    );
    assert_eq!(
        session_torrent_disposition(false),
        SessionTorrentDisposition::PauseAndKeep,
        "metadata-less magnets panic on delete and must be paused, not left running"
    );
}

#[test]
fn socks_proxy_disables_embedded_trackers() {
    assert!(session_disables_trackers(Some("socks5://127.0.0.1:1080")));
    assert!(!session_disables_trackers(None));
}

#[test]
fn bps_maps_limits() {
    // Empty and zero mean unlimited; values beyond u32 stay unlimited instead of truncating.
    assert_eq!(bps(None), None);
    assert_eq!(bps(Some(0)), None);
    assert_eq!(bps(Some(500_000)), NonZeroU32::new(500_000));
    assert_eq!(bps(Some(u64::from(u32::MAX) + 1)), None);
}

#[test]
fn seed_limits_hit_matrix() {
    // Ratio rule only: uploaded past ratio × total finishes.
    assert!(seed_limits_hit(2.0, 0, 0, 1000, 2000));
    assert!(!seed_limits_hit(2.0, 0, 0, 1000, 1999));
    // Disabled ratio (0.0) never fires, even fully seeded.
    assert!(!seed_limits_hit(0.0, 0, 0, 1000, 100000));
    // Zero total never fires the ratio rule (no division by zero).
    assert!(!seed_limits_hit(2.0, 0, 0, 0, 2000));
    // Persisted cumulative time continues to enforce the limit after restore.
    assert!(seed_limits_hit(0.0, 60, 3600, 1000, 0));
    assert!(!seed_limits_hit(0.0, 60, 3599, 1000, 0));
}

#[test]
fn seed_upload_accumulator_handles_increment_and_counter_reset() {
    assert_eq!(accumulate_seed_upload(100, 50, 75), 125);
    assert_eq!(accumulate_seed_upload(100, 50, 10), 110);
    assert_eq!(accumulate_seed_upload(100, 50, 50), 100);
    assert_eq!(accumulate_seed_upload(u64::MAX - 1, 10, 20), u64::MAX);
}

#[test]
fn file_list_keeps_raw_path_beside_display_path() {
    // One short name, one past the 120-char display cap: display truncates, raw must not.
    let long = "x".repeat(200);
    // Info-dict keys sorted, as in the other synthetic torrents in this file.
    let mut b = b"d8:announce7:x-local4:infod5:filesl".to_vec();
    b.extend_from_slice(b"d6:lengthi2e4:pathl8:keep.isoee");
    b.extend_from_slice(format!("d6:lengthi3e4:pathl{}:{}ee", long.len(), long).as_bytes());
    b.extend_from_slice(b"e4:name4:test12:piece lengthi16384e6:pieces0:ee");
    let (_name, entries) = torrent_file_list(&b).expect("synthetic torrent must parse");
    assert_eq!(entries.len(), 2);
    let short = entries
        .iter()
        .find(|e| e.raw_path == "keep.iso")
        .expect("short entry");
    assert_eq!(short.display_path, "keep.iso");
    let long_entry = entries
        .iter()
        .find(|e| e.raw_path == long)
        .expect("long entry keeps its raw path");
    assert_eq!(long_entry.display_path.chars().count(), 121);
    assert!(long_entry.display_path.ends_with('…'));
    assert_eq!(long_entry.raw_path.chars().count(), 200);
}

#[test]
fn raw_path_collapses_distinct_invalid_utf8() {
    // `raw_path` is lossy UTF-8, not raw bytes: names differing only in invalid
    // UTF-8 collapse. Pins the known limitation documented on `TorrentFileEntry`.
    let mut b = b"d8:announce7:x-local4:infod5:filesl".to_vec();
    b.extend_from_slice(b"d6:lengthi2e4:pathl2:");
    b.extend_from_slice(b"a\xff");
    b.extend_from_slice(b"eed6:lengthi2e4:pathl2:");
    b.extend_from_slice(b"a\xfe");
    b.extend_from_slice(b"eee4:name4:test12:piece lengthi16384e6:pieces0:ee");
    let (_name, entries) = torrent_file_list(&b).expect("synthetic torrent must parse");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].raw_path, "a\u{fffd}");
    assert_eq!(entries[0].raw_path, entries[1].raw_path);
}

#[test]
fn file_list_rejects_hostile_entry_paths() {
    // Grab hands the metainfo to the torrent engine with only the output
    // folder guarded; entry paths that escape it must be refused at
    // intake, before any engine write.
    let torrent_with_path = |path_bencode: &str| {
        format!(
            "d8:announce7:x-local4:infod5:filesld6:lengthi2e4:pathl{path_bencode}ee4:name4:test12:piece lengthi16384e6:pieces0:ee"
        )
        .into_bytes()
    };
    for hostile in [
        "2:..8:evil.txte",    // ../evil.txt
        "1:a2:..8:evil.txte", // a/../../evil.txt shape: a/../evil.txt
        "0:8:evil.txte",      // leading empty component (absolute-ish)
        "1:.8:evil.txte",     // ./evil.txt
        "8:evil.txt0:",       // trailing empty component
    ] {
        let bytes = torrent_with_path(hostile);
        assert!(
            matches!(
                torrent_file_list(&bytes),
                Err(TorrentError::InvalidTorrent(_))
            ),
            "hostile entry path {hostile:?} must be rejected"
        );
    }
    // A normal nested path still parses.
    let ok = torrent_with_path("1:a8:evil.txte");
    let (_name, entries) = torrent_file_list(&ok).expect("nested path must parse");
    assert_eq!(entries[0].raw_path, "a/evil.txt");
}

#[test]
fn reject_hostile_entries_matches_intake_paths() {
    // Shared by the file listing, magnet listing, and run_torrent
    // pre-add checks (the latter two need a live session to reach).
    let hostile = [TorrentFileEntry {
        raw_path: "../evil.txt".to_string(),
        display_path: "evil.txt".to_string(),
    }];
    assert!(matches!(
        reject_hostile_entries(&hostile),
        Err(TorrentError::InvalidTorrent(_))
    ));
    let nested = [TorrentFileEntry {
        raw_path: "a/b.txt".to_string(),
        display_path: "a/b.txt".to_string(),
    }];
    assert!(reject_hostile_entries(&nested).is_ok());
}

#[cfg(unix)]
#[test]
fn descriptor_torrent_cleanup_refuses_intermediate_symlinks() {
    use std::os::unix::fs::symlink;

    let base =
        std::env::temp_dir().join(format!("grab-torrent-delete-link-{}", std::process::id()));
    let root = base.join("root");
    let outside = base.join("outside");
    let protected = outside.join("keep.txt");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(&protected, b"must survive").unwrap();
    symlink(&outside, root.join("linked")).unwrap();

    remove_file_and_prune_parents(&root.join("linked/keep.txt"), &root);

    assert_eq!(std::fs::read(&protected).unwrap(), b"must survive");
    assert!(root.join("linked").is_symlink());
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn rustix_torrent_cleanup_refuses_symlinked_root_and_unlinks_final_symlink_only() {
    use std::os::unix::fs::symlink;

    let base =
        std::env::temp_dir().join(format!("grab-torrent-rustix-links-{}", std::process::id()));
    let root = base.join("root");
    let outside = base.join("outside");
    let root_link = base.join("root-link");
    let protected = outside.join("keep.txt");
    let final_link = root.join("final-link");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(&protected, b"must survive").unwrap();
    symlink(&outside, &root_link).unwrap();

    // A symlink used as the configured root must not be followed.
    remove_file_and_prune_parents(&root_link.join("keep.txt"), &root_link);
    assert_eq!(std::fs::read(&protected).unwrap(), b"must survive");

    // unlinkat removes the final symlink itself, never its target.
    symlink(&protected, &final_link).unwrap();
    remove_file_and_prune_parents(&final_link, &root);
    assert!(!final_link.exists());
    assert_eq!(std::fs::read(&protected).unwrap(), b"must survive");

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn descriptor_torrent_cleanup_deletes_file_and_prunes_only_empty_parents() {
    let base = std::env::temp_dir().join(format!("grab-torrent-delete-ok-{}", std::process::id()));
    let root = base.join("root");
    let nested = root.join("nested/deeper");
    let file = nested.join("remove.me");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(&file, b"delete").unwrap();

    remove_file_and_prune_parents(&file, &root);

    assert!(!file.exists());
    assert!(!nested.exists());
    assert!(!root.join("nested").exists());
    assert!(
        root.is_dir(),
        "the configured download root must never be pruned"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn torrent_trash_prunes_only_empty_parent_directories_without_unlinking_target() {
    let base =
        std::env::temp_dir().join(format!("grab-torrent-trash-prune-{}", std::process::id()));
    let root = base.join("root");
    let nested = root.join("nested/deeper");
    let trashed_path = nested.join("already-in-trash.bin");
    let unrelated = root.join("notes.txt");
    let nested_unrelated = nested.join("keep-notes.txt");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(&unrelated, b"keep").unwrap();
    std::fs::write(&nested_unrelated, b"keep nested data").unwrap();

    // The media file has already been moved to Trash by GIO. Prune-only mode
    // must not unlink a new file which appears at the old path afterwards.
    std::fs::write(&trashed_path, b"user replacement").unwrap();
    prune_empty_parent_directories(&trashed_path, &root);

    assert_eq!(std::fs::read(&trashed_path).unwrap(), b"user replacement");
    assert!(nested.is_dir(), "non-empty parent must be preserved");
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");

    std::fs::remove_file(&trashed_path).unwrap();
    prune_empty_parent_directories(&trashed_path, &root);
    assert!(
        nested.is_dir(),
        "nested user data must prevent parent pruning"
    );
    assert_eq!(
        std::fs::read(&nested_unrelated).unwrap(),
        b"keep nested data"
    );

    std::fs::remove_file(&nested_unrelated).unwrap();
    prune_empty_parent_directories(&trashed_path, &root);
    assert!(!nested.exists());
    assert!(!root.join("nested").exists());
    assert!(
        root.is_dir(),
        "the torrent output root is pruned separately"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn trash_torrent_contents_rejects_a_metadata_file_replaced_by_a_directory() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "grab-trash-torrent-file-directory-{}-{unique}",
        std::process::id()
    ));
    let folder = base.join("payload");
    std::fs::create_dir_all(folder.join("a.txt")).unwrap();

    let bytes = format!(
        "d8:announce12:http://t.co/4:infod5:filesld6:lengthi2e4:pathl5:a.txteed6:lengthi3e4:pathl3:sub5:b.txteee4:name3:bar12:piece lengthi16384e6:pieces20:{}ee",
        "A".repeat(20)
    )
    .into_bytes();
    let archive_name = format!("trash-directory-replacement-{unique}.torrent");
    let pseudo = archive_torrent_file(&archive_name, &bytes).unwrap();

    let result = trash_torrent_contents(&folder, &pseudo);
    assert!(
        result.is_err(),
        "a directory cannot replace a torrent-owned regular file"
    );
    assert!(folder.join("a.txt").is_dir());
    assert!(folder.is_dir());

    delete_archive_for_url(&pseudo);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn trash_torrent_contents_reaches_a_single_file_magnet_payload() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let name = format!("magnet-trash-{}-{unique}", std::process::id());
    let bytes = format!(
        "d8:announce12:http://t.co/4:infod6:lengthi1e4:name{}:{}12:piece lengthi16384e6:pieces20:{}ee",
        name.len(),
        name,
        "A".repeat(20)
    )
    .into_bytes();
    let metadata = librqbit::torrent_from_bytes(&bytes).expect("valid synthetic metainfo");
    let info_hash = metadata.info_hash.as_string();
    let magnet = format!("magnet:?xt=urn:btih:{info_hash}");
    persist_magnet_metadata(&info_hash, &bytes).expect("persist magnet metainfo");

    let base = std::env::temp_dir().join(format!("grab-magnet-trash-{unique}"));
    let folder = base.join("payload");
    // A directory at the payload path proves the magnet was resolved: GIO is
    // never asked to trash a non-regular file, so the call must fail loudly
    // instead of silently leaving the folder behind.
    std::fs::create_dir_all(folder.join(&name)).unwrap();

    let error = trash_torrent_contents(&folder, &magnet)
        .expect_err("a single-file magnet payload path must be resolved and verified");
    assert!(
        error.contains(&name),
        "the error must name the magnet payload, got: {error}"
    );
    assert!(folder.join(&name).is_dir());

    let cached = magnet_metadata_path_in(&torrents_dir(), &info_hash).expect("cache path");
    let _ = std::fs::remove_file(cached);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn torrent_trash_prune_only_refuses_symlinked_parent_directories() {
    use std::os::unix::fs::symlink;

    let base = std::env::temp_dir().join(format!(
        "grab-torrent-trash-prune-link-{}",
        std::process::id()
    ));
    let root = base.join("root");
    let outside = base.join("outside");
    let protected = outside.join("keep.txt");
    let link = root.join("linked");
    let target = link.join("keep.txt");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(&protected, b"precious").unwrap();
    symlink(&outside, &link).unwrap();

    prune_empty_parent_directories(&target, &root);

    assert!(link.is_symlink());
    assert_eq!(std::fs::read(&protected).unwrap(), b"precious");
    assert!(root.is_dir());

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn torrent_trash_removes_output_root_only_when_empty_and_never_follows_symlink() {
    use std::os::unix::fs::symlink;

    let base = std::env::temp_dir().join(format!("grab-torrent-trash-root-{}", std::process::id()));
    let empty = base.join("empty");
    let non_empty = base.join("non-empty");
    let outside = base.join("outside");
    let link = base.join("root-link");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::create_dir_all(&non_empty).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(non_empty.join("notes.txt"), b"keep").unwrap();
    std::fs::write(outside.join("keep.txt"), b"precious").unwrap();
    symlink(&outside, &link).unwrap();

    remove_empty_torrent_output_folder(&empty);
    remove_empty_torrent_output_folder(&non_empty);
    remove_empty_torrent_output_folder(&link);

    assert!(!empty.exists());
    assert_eq!(std::fs::read(non_empty.join("notes.txt")).unwrap(), b"keep");
    assert!(link.is_symlink());
    assert_eq!(
        std::fs::read(outside.join("keep.txt")).unwrap(),
        b"precious"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn deletion_target_uses_raw_path_not_display() {
    let folder = std::path::Path::new("/tmp/dl/Cosmos");
    let long = "x".repeat(200);
    let entry = TorrentFileEntry {
        raw_path: long.clone(),
        display_path: format!("{}…", "x".repeat(120)),
    };
    // Target is the raw on-disk name: the truncated display path addresses nothing.
    assert_eq!(
        deletion_target(folder, 1, &std::collections::HashSet::new(), &entry),
        Some(folder.join(&long))
    );
}

#[test]
fn deletion_target_skips_kept_and_hostile_entries() {
    let folder = std::path::Path::new("/tmp/dl/Cosmos");
    let entry = TorrentFileEntry {
        raw_path: "keep.iso".to_string(),
        display_path: "keep.iso".to_string(),
    };
    let mut keep = std::collections::HashSet::new();
    keep.insert(0);
    assert_eq!(deletion_target(folder, 0, &keep, &entry), None);
    let hostile = TorrentFileEntry {
        raw_path: "../evil.iso".to_string(),
        display_path: "../evil.iso".to_string(),
    };
    assert_eq!(
        deletion_target(folder, 1, &std::collections::HashSet::new(), &hostile),
        None
    );
}

#[test]
fn magnet_metadata_is_cached_and_used_to_clean_unselected_files() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let name = format!("magnet-cache-{}-{unique}", std::process::id());
    let bytes = format!(
        "d8:announce12:http://t.co/4:infod5:filesld6:lengthi2e4:pathl5:a.txteed6:lengthi3e4:pathl3:sub5:b.txteee4:name{}:{}12:piece lengthi16384e6:pieces20:{}ee",
        name.len(),
        name,
        "A".repeat(20)
    )
    .into_bytes();
    let metadata = librqbit::torrent_from_bytes(&bytes).expect("valid synthetic metainfo");
    let info_hash = metadata.info_hash.as_string();
    let magnet = format!("magnet:?xt=urn:btih:{info_hash}");

    persist_magnet_metadata(&info_hash, &bytes).expect("persist magnet metainfo");
    assert_eq!(read_archive_bytes(&magnet), Some(bytes));

    let folder = std::env::temp_dir().join(format!("grab-magnet-cleanup-{unique}"));
    std::fs::create_dir_all(folder.join("sub")).expect("create output folder");
    std::fs::write(folder.join("a.txt"), b"selected").expect("write selected file");
    std::fs::write(folder.join("sub/b.txt"), b"unselected").expect("write unselected file");

    let selected_size =
        cleanup_unselected_and_measure(&folder, &magnet, Some(&[0])).expect("measure output");

    assert_eq!(selected_size, b"selected".len() as u64);
    assert_eq!(
        std::fs::read(folder.join("a.txt")).expect("selected file remains"),
        b"selected"
    );
    assert!(!folder.join("sub/b.txt").exists());
    assert!(!folder.join("sub").exists());

    // Deleting one row must not discard shared metainfo while another row
    // with the same info-hash may still need it.
    delete_archive_for_url(&magnet);
    assert!(read_archive_bytes(&magnet).is_some());
    let cached = magnet_metadata_path_in(&torrents_dir(), &info_hash).expect("cache path");
    let _ = std::fs::remove_file(cached);
    let _ = std::fs::remove_dir_all(&folder);
}

#[tokio::test]
async fn persist_magnet_metadata_from_handle_caches_validated_metainfo() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let name = format!("managed-magnet-{}-{unique}", std::process::id());
    let bytes = format!(
        "d8:announce12:http://t.co/4:infod6:lengthi2e4:name{}:{}12:piece lengthi16384e6:pieces20:{}ee",
        name.len(),
        name,
        "B".repeat(20)
    )
    .into_bytes();
    let metainfo = librqbit::torrent_from_bytes(&bytes).expect("valid synthetic metainfo");
    let info_hash = metainfo.info_hash.as_string();
    let magnet = format!("magnet:?xt=urn:btih:{info_hash}");
    let root = std::env::temp_dir().join(format!("grab-managed-magnet-{unique}"));
    let session_dir = root.join("session");
    let output = root.join("output");
    std::fs::create_dir_all(&root).expect("create isolated torrent test directory");

    let options = SessionOptions {
        dht: None,
        disable_local_service_discovery: true,
        ..Default::default()
    };
    let session = Session::new_with_opts(session_dir, options)
        .await
        .expect("create isolated torrent session");
    let response = session
        .add_torrent(
            AddTorrent::from_bytes(bytes.clone()),
            Some(AddTorrentOptions {
                paused: true,
                output_folder: Some(output.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        )
        .await
        .expect("add local torrent bytes");
    let handle = response.into_handle().expect("torrent handle");
    handle
        .wait_until_initialized()
        .await
        .expect("local torrent initializes without peers");

    let cache_path = magnet_metadata_path_in(&torrents_dir(), &info_hash).expect("cache path");
    let _ = std::fs::remove_file(&cache_path);
    assert!(read_archive_bytes(&magnet).is_none());

    persist_magnet_metadata_from_handle(&handle)
        .await
        .expect("persist metainfo from the managed handle");
    assert_eq!(read_archive_bytes(&magnet), Some(bytes));

    session
        .delete(TorrentIdOrHash::Hash(handle.info_hash()), false)
        .await
        .expect("remove test torrent from session");
    let _ = std::fs::remove_file(cache_path);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn sweep_archives_keeps_referenced_magnet_metadata_only() {
    let dir = std::env::temp_dir().join(format!("grab-magnet-sweep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create metadata directory");
    let hash = "a94a8fe5ccb19ba61c4c0873d391e987982fbbd3";
    let cached = magnet_metadata_path_in(&dir, hash).expect("valid info hash");
    let stale = magnet_metadata_path_in(&dir, "b94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
        .expect("valid info hash");
    std::fs::write(&cached, b"cached").expect("write cached metadata");
    std::fs::write(&stale, b"stale").expect("write stale metadata");
    let referenced: std::collections::HashSet<String> = [format!("magnet:?xt=urn:btih:{hash}")]
        .into_iter()
        .collect();

    sweep_archives_in(&dir, &referenced);

    assert!(cached.exists());
    assert!(!stale.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn archive_sweep_preserves_files_newer_than_the_queue_snapshot() {
    use std::time::{Duration, SystemTime};

    let dir = std::env::temp_dir().join(format!("grab-magnet-sweep-cutoff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create metadata directory");

    let stale_archive = dir.join("stale.torrent");
    let fresh_archive = dir.join("fresh.torrent");
    let stale_meta = magnet_metadata_path_in(&dir, "b94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
        .expect("valid stale info hash");
    let fresh_meta = magnet_metadata_path_in(&dir, "c94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
        .expect("valid fresh info hash");
    std::fs::write(&stale_archive, b"old archive").expect("write stale archive");
    std::fs::write(&stale_meta, b"old metadata").expect("write stale metadata");

    let snapshot_time = SystemTime::now();
    let past = snapshot_time - Duration::from_secs(60);
    let future = snapshot_time + Duration::from_secs(60);
    std::fs::File::open(&stale_archive)
        .expect("open stale archive")
        .set_times(std::fs::FileTimes::new().set_modified(past))
        .expect("age stale archive");
    std::fs::File::open(&stale_meta)
        .expect("open stale metadata")
        .set_times(std::fs::FileTimes::new().set_modified(past))
        .expect("age stale metadata");

    std::fs::write(&fresh_archive, b"new archive").expect("write new archive");
    std::fs::write(&fresh_meta, b"new metadata").expect("write new metadata");
    std::fs::File::open(&fresh_archive)
        .expect("open fresh archive")
        .set_times(std::fs::FileTimes::new().set_modified(future))
        .expect("mark fresh archive newer than snapshot");
    std::fs::File::open(&fresh_meta)
        .expect("open fresh metadata")
        .set_times(std::fs::FileTimes::new().set_modified(future))
        .expect("mark fresh metadata newer than snapshot");

    sweep_archives_in_before(&dir, &std::collections::HashSet::new(), Some(snapshot_time));

    assert!(!stale_archive.exists());
    assert!(!stale_meta.exists());
    assert!(fresh_archive.exists());
    assert!(fresh_meta.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_torrent_bytes_enforces_single_bounded_open() {
    let dir = std::env::temp_dir().join(format!("grab-torrent-read-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let small = dir.join("small.torrent");
    std::fs::write(&small, b"d4:infod4:name4:testee").unwrap();
    assert_eq!(
        read_torrent_bytes(&small),
        Some(b"d4:infod4:name4:testee".to_vec())
    );
    // Over the cap: rejected, never read unbounded.
    let big = dir.join("big.torrent");
    let f = std::fs::File::create(&big).unwrap();
    f.set_len(MAX_TORRENT_BYTES + 1).unwrap();
    assert_eq!(read_torrent_bytes(&big), None);
    assert_eq!(read_torrent_bytes(&dir.join("missing.torrent")), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_archive_bytes_rejects_unresolvable_urls() {
    // Not a pseudo-URL, relative, or absolute path outside the archive dir: unresolvable.
    assert_eq!(read_archive_bytes("magnet:?xt=urn:btih:abc"), None);
    assert_eq!(read_archive_bytes("torrent:relative.torrent"), None);
    assert_eq!(read_archive_bytes("torrent:/tmp/evil.torrent"), None);
}

#[cfg(unix)]
#[test]
fn guard_output_folder_dedupes_planted_symlink() {
    let base = std::env::temp_dir().join(format!("grab-torrent-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let target =
        std::env::temp_dir().join(format!("grab-torrent-guard-target-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&target);
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, base.join("Big Torrent")).unwrap();

    let guarded = guard_output_folder(&base, base.join("Big Torrent")).expect("guarded folder");
    // Deduped past the squatter, never through it.
    assert_ne!(guarded, base.join("Big Torrent"));
    assert!(guarded.is_dir() && !guarded.is_symlink());
    // Nothing was written through the link.
    assert!(std::fs::read_dir(&target).unwrap().next().is_none());

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&target);
}

#[test]
fn guard_output_folder_reuses_real_dir() {
    let base = std::env::temp_dir().join(format!("grab-torrent-reuse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let existing = base.join("Big Torrent");
    std::fs::create_dir_all(&existing).unwrap();

    assert_eq!(
        guard_output_folder(&base, existing.clone()).expect("guarded folder"),
        existing
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn guard_output_folder_defers_creation_to_the_backend() {
    let base = std::env::temp_dir().join(format!("grab-torrent-lazy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let guarded = guard_output_folder(&base, base.join("Big Torrent")).expect("guarded folder");
    assert_eq!(guarded, base.join("Big Torrent"));
    assert!(
        !guarded.exists(),
        "librqbit creates the output tree on its first write; a failed or empty torrent must leave no folder"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn guard_output_folder_leaves_flat_dest_alone() {
    let base = std::env::temp_dir().join(format!("grab-torrent-flat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    // The dest dir itself (flat single-file download): no leaf to guard.
    assert_eq!(
        guard_output_folder(&base, base.clone()).expect("guarded folder"),
        base
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn listen_config_seed_off_forces_both_off() {
    // Seed-off users never bind, even with a port configured (backend matches UI gating).
    assert_eq!(resolve_listen_config(false, 6881, true), (0, false));
    assert_eq!(resolve_listen_config(false, 6881, false), (0, false));
    assert_eq!(resolve_listen_config(false, 0, true), (0, false));
}

#[test]
fn listen_config_seed_on_passes_through() {
    // Seed-on: port and UPnP pass through independently (UPnP is a separate opt-in).
    assert_eq!(resolve_listen_config(true, 6881, true), (6881, true));
    assert_eq!(resolve_listen_config(true, 6881, false), (6881, false));
    assert_eq!(resolve_listen_config(true, 0, true), (0, true));
    assert_eq!(resolve_listen_config(true, 0, false), (0, false));
}

#[test]
fn listen_port_default_is_zero() {
    // Fresh installs must not bind an inbound listener (handoff-34 Critical #1).
    // Mutation: revert gschema default to 6881 → this test must fail.
    let xml = std::fs::read_to_string("data/io.github.linuxuser67.Grab.gschema.xml")
        .expect("gschema.xml readable from crate root");
    // Find the torrent-listen-port key and assert its default is 0.
    let key_start = xml
        .find("<key name=\"torrent-listen-port\"")
        .expect("torrent-listen-port key exists");
    let key_section = &xml[key_start..key_start + 500];
    assert!(
        key_section.contains("<default>0</default>"),
        "torrent-listen-port default must be 0 (disabled), not 6881"
    );
}

#[test]
fn upnp_default_is_false() {
    // UPnP must not be forced on (handoff-34 Critical #2).
    let xml = std::fs::read_to_string("data/io.github.linuxuser67.Grab.gschema.xml")
        .expect("gschema.xml readable from crate root");
    let key_start = xml
        .find("<key name=\"torrent-upnp\"")
        .expect("torrent-upnp key exists");
    let key_section = &xml[key_start..key_start + 500];
    assert!(
        key_section.contains("<default>false</default>"),
        "torrent-upnp default must be false (opt-in)"
    );
}

#[test]
fn clamp_listen_port_rejects_out_of_range() {
    // Valid ports pass through.
    assert_eq!(clamp_listen_port(0).unwrap(), 0);
    assert_eq!(clamp_listen_port(6881).unwrap(), 6881);
    assert_eq!(clamp_listen_port(65535).unwrap(), 65535);
    // Out of range fails loudly (not silent truncation via `as u16`).
    // Mutation: revert to `as u16` → 70000 becomes 4464, test must fail.
    assert!(matches!(
        clamp_listen_port(65536),
        Err(TorrentError::InvalidListenPort(_))
    ));
    assert!(clamp_listen_port(70000).is_err());
    assert!(clamp_listen_port(-1).is_err());
}

#[test]
fn https_proxy_uses_https_scheme() {
    // The https proxy type must build an https:// URL (TLS to the proxy itself),
    // not http://.
    let https = manual_proxy("https").expect("proxied");
    assert!(
        https.cli_url.starts_with("https://"),
        "https proxy URL must use https scheme, got: {}",
        https.cli_url
    );
}

#[test]
fn piece_map_keeps_all_pieces_covered_by_selected_files() {
    let have = [true, false, true, false];
    let all_selected_pieces = 0..4;

    assert_eq!(
        project_piece_haves(&have, std::slice::from_ref(&all_selected_pieces)),
        Some(have.to_vec())
    );
}

#[test]
fn piece_map_projects_sparse_selected_file_ranges() {
    let have = [true, false, true, false, true, true, false];
    let selected_ranges = [1..3, 5..7];

    assert_eq!(
        project_piece_haves(&have, &selected_ranges),
        Some(vec![false, true, true, false])
    );
}

#[test]
fn piece_map_counts_a_piece_shared_by_selected_files_once() {
    let have = [true, false, true, false, true];
    let selected_ranges = [0..3, 2..5];

    assert_eq!(
        project_piece_haves(&have, &selected_ranges),
        Some(have.to_vec())
    );
}

#[test]
fn piece_map_preserves_empty_selection_and_rejects_invalid_ranges() {
    let have = [true, false, true];

    assert_eq!(project_piece_haves(&have, &[]), Some(Vec::new()));

    let out_of_bounds = 0..4;
    let reversed = Range { start: 2, end: 1 };
    assert_eq!(
        project_piece_haves(&have, std::slice::from_ref(&out_of_bounds)),
        None
    );
    assert_eq!(
        project_piece_haves(&have, std::slice::from_ref(&reversed)),
        None
    );
}

#[test]
fn piece_projection_sends_only_on_change() {
    // First projection always sends; identical re-polls do not.
    assert!(piece_projection_is_new(None, &[true, false]));
    let sent = Some(vec![true, false]);
    assert!(!piece_projection_is_new(sent.as_deref(), &[true, false]));
    assert!(piece_projection_is_new(sent.as_deref(), &[true, true]));
    assert!(piece_projection_is_new(sent.as_deref(), &[true]));
}
