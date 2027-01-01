//! Integration test for gallery-dl backend: runs real gallery-dl against a
//! local Python test server.
//!
//! Skipped when gallery-dl is not on PATH. Run in CI with a pinned
//! gallery-dl version.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::gallery_argv::GalleryFilter;
use crate::gallery_probe::{GalleryItem, enumerate_gallery_files_streamed};

/// Find gallery-dl on PATH, or return None to skip the test.
/// If GRAB_REQUIRE_GALLERY_DL=1 and it's missing, panic (CI must have it).
fn find_gallery_dl() -> Option<PathBuf> {
    let found = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join("gallery-dl");
            if p.is_file() { Some(p) } else { None }
        })
    });
    if found.is_none() && std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
        panic!("GRAB_REQUIRE_GALLERY_DL=1 but gallery-dl not found on PATH");
    }
    found
}

/// Check if a gallery-dl error is an internal gallery-dl bug (not a Grab bug).
/// If so, return true to skip the test.
fn is_gallery_dl_internal_bug(err: &crate::gallery_tools::GalleryError) -> bool {
    let msg = format!("{err:?}");
    msg.contains("'NoneType' object has no attribute")
}

/// Collect the shipping streamed enumeration (and its document-mode
/// fallback) into a Vec for the assertions. An errored run still reports
/// its error after draining what was listed.
async fn enumerate_all(
    tool: &std::path::Path,
    url: &str,
    filter: GalleryFilter,
) -> Result<Vec<GalleryItem>, crate::gallery_tools::GalleryError> {
    let (tx, mut rx) =
        tokio::sync::mpsc::channel(crate::gallery_probe::GALLERY_ENUMERATION_CHANNEL_CAPACITY);
    let tool = tool.to_path_buf();
    let url = url.to_string();
    let enumeration = tokio::spawn(async move {
        enumerate_gallery_files_streamed(&tool, &url, None, None, filter, tx).await
    });
    let mut items = Vec::new();
    while let Some(item) = rx.recv().await {
        items.push(item);
    }
    let result = enumeration.await.map_err(|error| {
        crate::gallery_tools::GalleryError::probe(format!(
            "gallery enumeration task failed: {error}"
        ))
    })?;
    result.map(|_| items)
}

/// Start the Python gallery test server on port 80.
/// Returns (guard, port). The guard kills the server on drop.
/// Returns None if port 80 can't be bound (need root).
/// Port 80 is required because gallery-dl's `generic:` URL prefix drops the
/// port number (the GenericExtractor regex can't match `:port` at all —
/// with one, the URL's path group parses to None and the extractor dies
/// with "'NoneType' object has no attribute 'replace'"). Tests must keep
/// the URL portless; the server listens on 80 so requests land there anyway.
fn start_server() -> Option<(ServerGuard, u16)> {
    start_server_with_request_log(None)
}

/// Start the same fixture while recording the actual HTTP headers received.
fn start_server_with_request_log(request_log: Option<&Path>) -> Option<(ServerGuard, u16)> {
    // gallery-dl's `generic:` URL prefix drops the port (the regex can't
    // match `:port` at all; see the doc comment above). Use port 80 and
    // keep the test URLs portless. If port 80 is unavailable (non-root or
    // busy), return None to skip the test.
    let port = 80;
    // Check if we can bind to port 80.
    let listener = match std::net::TcpListener::bind(format!("127.0.0.1:{port}")) {
        Ok(l) => l,
        Err(_) => return None,
    };
    drop(listener);

    let server_py = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("gallery_server.py");
    let mut command = std::process::Command::new("python3");
    command
        .arg(server_py)
        .arg(port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path) = request_log {
        command.env("GRAB_GALLERY_HEADERS_LOG", path);
    }
    let child = command.spawn().expect("failed to start gallery_server.py");
    // Give it a moment to bind.
    std::thread::sleep(Duration::from_millis(500));
    Some((ServerGuard(child), port))
}

/// Kills the test server on drop (also on panic).
struct ServerGuard(std::process::Child);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn gallery_integration_probe_download_resume() {
    let Some(tool) = find_gallery_dl() else {
        eprintln!("SKIP: gallery-dl not on PATH");
        return;
    };
    let Some((_server, port)) = start_server() else {
        if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
            panic!("GRAB_REQUIRE_GALLERY_DL=1 but cannot bind to port 80 for integration test");
        }
        eprintln!("SKIP: cannot bind to port 80 (need root for integration test)");
        return;
    };
    let url = "generic:http://127.0.0.1/".to_string();

    // 1. Probe returns items.
    let probe_result = crate::gallery_probe::probe_gallery(&tool, &url, None, None).await;
    let items = match probe_result {
        Ok(Some(items)) => items,
        Ok(None) => panic!("probe returned None"),
        Err(e) if is_gallery_dl_internal_bug(&e) => {
            // Upstream gallery-dl bug: the binary crashes internally with
            // AttributeError. Skip unless GRAB_REQUIRE_GALLERY_DL=1, in which
            // case fail with the full error.
            if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {e:?}");
            }
            eprintln!("SKIP: gallery-dl has an internal bug in this environment: {e:?}");
            return;
        }
        Err(e) => panic!("probe failed: {e:?}"),
    };
    assert_eq!(
        items.len(),
        4,
        "expected 3 images + 1 video from test server"
    );
    assert!(
        items.iter().all(|i| !i.filename.is_empty()),
        "all items need filenames"
    );

    // 2. Download produces files.
    let dest = std::env::temp_dir().join(format!("grab-gallery-test-{port}"));
    std::fs::create_dir_all(&dest).unwrap();
    let job = crate::gallery_argv::GalleryJob {
        item_id: 1,
        page_url: url.clone(),
        referer: None,
        title: "test-gallery".to_string(),
        file_count: Some(4),
        dest_dir: dest.clone(),
        filter: crate::gallery_argv::GalleryFilter::All,
        cookies_browser: "none".to_string(),
        login: None,
        speed_limit: None,
        range: None,
        selected_file_hashes: None,
        selected_file_urls: None,
        file_rows: Vec::new(),
    };
    let completed = std::cell::Cell::new(0u32);
    let result =
        match crate::gallery_runner::run_gallery_download(&job, &tool, None, None, |update| {
            completed.set(update.files_done);
        })
        .await
        {
            Ok(r) => r,
            Err(e) if is_gallery_dl_internal_bug(&e) => {
                if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                    panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {e:?}");
                }
                eprintln!("SKIP: gallery-dl has an internal bug in this environment: {e:?}");
                return;
            }
            Err(e) => panic!("download failed: {e:?}"),
        };
    assert_eq!(result.files_completed, 4, "expected 4 completed files");
    assert_eq!(completed.get(), 4, "progress should report 4 completed");
    let downloaded = std::fs::read_dir(&dest)
        .expect("list downloaded gallery files")
        .map(|entry| entry.expect("read gallery entry").path())
        .collect::<Vec<_>>();
    assert_eq!(downloaded.len(), 4, "expected 4 files on disk");
    for path in downloaded {
        assert!(
            path.is_file(),
            "downloaded gallery entry should be a file: {path:?}"
        );
    }

    // 3. Second run reports all as skipped.
    let resumed_progress = std::cell::Cell::new(0u32);
    let result2 =
        match crate::gallery_runner::run_gallery_download(&job, &tool, None, None, |update| {
            resumed_progress.set(update.files_done)
        })
        .await
        {
            Ok(r) => r,
            Err(e) if is_gallery_dl_internal_bug(&e) => {
                if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                    panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {e:?}");
                }
                eprintln!("SKIP: gallery-dl has an internal bug in this environment: {e:?}");
                return;
            }
            Err(e) => panic!("second download failed: {e:?}"),
        };
    assert_eq!(result2.files_completed, 0, "no new files on second run");
    assert_eq!(result2.skipped, 4, "all 4 files skipped on second run");
    assert_eq!(
        resumed_progress.get(),
        4,
        "skipped existing files must restore the aggregate progress on resume"
    );

    // Cleanup.
    std::fs::remove_dir_all(&dest).ok();
}

#[tokio::test]
async fn gallery_integration_filtered_download() {
    let Some(tool) = find_gallery_dl() else {
        eprintln!("SKIP: gallery-dl not on PATH");
        return;
    };
    let Some((_server, port)) = start_server() else {
        if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
            panic!("GRAB_REQUIRE_GALLERY_DL=1 but cannot bind to port 80 for integration test");
        }
        eprintln!("SKIP: cannot bind to port 80 (need root for integration test)");
        return;
    };
    let url = "generic:http://127.0.0.1/".to_string();

    // Filtered run: images only. The server also serves a video ahead of
    // the images; the filter must exclude it (3 of 4 items).
    let dest = std::env::temp_dir().join(format!("grab-gallery-filter-{port}"));
    std::fs::create_dir_all(&dest).unwrap();
    let job = crate::gallery_argv::GalleryJob {
        item_id: 2,
        page_url: url.clone(),
        referer: None,
        title: "test-gallery-filter".to_string(),
        file_count: Some(3),
        dest_dir: dest.clone(),
        filter: crate::gallery_argv::GalleryFilter::ImagesOnly,
        cookies_browser: "none".to_string(),
        login: None,
        speed_limit: None,
        range: None,
        selected_file_hashes: None,
        selected_file_urls: None,
        file_rows: Vec::new(),
    };
    let result =
        match crate::gallery_runner::run_gallery_download(&job, &tool, None, None, |_| {}).await {
            Ok(r) => r,
            Err(e) if is_gallery_dl_internal_bug(&e) => {
                if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                    panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {e:?}");
                }
                eprintln!("SKIP: gallery-dl has an internal bug in this environment: {e:?}");
                return;
            }
            Err(e) => panic!("filtered download failed: {e:?}"),
        };
    assert_eq!(
        result.files_completed, 3,
        "all 3 test images pass the ImagesOnly filter"
    );

    std::fs::remove_dir_all(&dest).ok();
}

#[tokio::test]
async fn gallery_integration_selected_download_uses_global_file_filter() {
    let Some(tool) = find_gallery_dl() else {
        eprintln!("SKIP: gallery-dl not on PATH");
        return;
    };
    let Some((_server, _port)) = start_server() else {
        if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
            panic!("GRAB_REQUIRE_GALLERY_DL=1 but cannot bind to port 80 for integration test");
        }
        eprintln!("SKIP: cannot bind to port 80 (need root for integration test)");
        return;
    };
    let url = "generic:http://127.0.0.1/".to_string();
    let items = match enumerate_all(&tool, &url, GalleryFilter::All).await {
        Ok(items) => items,
        Err(error) if is_gallery_dl_internal_bug(&error) => {
            if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {error:?}");
            }
            eprintln!("SKIP: gallery-dl has an internal bug in this environment: {error:?}");
            return;
        }
        Err(error) => panic!("gallery enumeration failed: {error:?}"),
    };
    assert_eq!(
        items.len(),
        4,
        "fixture contains one video and three images"
    );

    let selected = items
        .iter()
        .find(|item| item.extension.eq_ignore_ascii_case("jpg"))
        .expect("fixture contains a JPEG");
    let selected_url = selected
        .extra
        .get("_gallery_dl_url")
        .and_then(|value| value.as_str())
        .expect("probe keeps the file download URL");
    let selected_file_hashes = vec![crate::gallery_argv::file_selection_sha256(
        selected_url,
        &selected.filename,
        &selected.extension,
    )];

    let directory = tempfile::tempdir().expect("create selected-download directory");
    let dest = directory.path().join("selected");
    std::fs::create_dir_all(&dest).expect("create selected-download target");
    let job = crate::gallery_argv::GalleryJob {
        item_id: 4,
        page_url: url,
        referer: None,
        title: "test-gallery-selection".to_string(),
        file_count: Some(1),
        dest_dir: dest.clone(),
        filter: GalleryFilter::ImagesOnly,
        cookies_browser: "none".to_string(),
        login: None,
        speed_limit: None,
        range: Some("1".to_string()),
        selected_file_hashes: Some(selected_file_hashes),
        selected_file_urls: None,
        file_rows: Vec::new(),
    };
    let expected_stem = selected
        .filename
        .rsplit_once('.')
        .filter(|(_, suffix)| suffix.eq_ignore_ascii_case(&selected.extension))
        .map_or(selected.filename.as_str(), |(stem, _)| stem);
    let expected_filename = format!("{expected_stem}.{}", selected.extension);
    let result =
        match crate::gallery_runner::run_gallery_download(&job, &tool, None, None, |_| {}).await {
            Ok(result) => result,
            Err(error) if is_gallery_dl_internal_bug(&error) => {
                if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                    panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {error:?}");
                }
                eprintln!("SKIP: gallery-dl has an internal bug in this environment: {error:?}");
                return;
            }
            Err(error) => panic!("selected gallery download failed: {error:?}"),
        };

    assert_eq!(result.files_completed, 1);
    let mut files = std::fs::read_dir(&dest)
        .expect("read selected-download directory")
        .map(|entry| {
            entry
                .expect("read selected file entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    files.sort();
    assert_eq!(
        files,
        vec![expected_filename],
        "identity filter downloads exactly the item returned by enumeration"
    );
}

#[tokio::test]
async fn gallery_integration_range_indexes_filtered_files() {
    let Some(tool) = find_gallery_dl() else {
        eprintln!("SKIP: gallery-dl not on PATH");
        return;
    };
    let Some((_server, port)) = start_server() else {
        if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
            panic!("GRAB_REQUIRE_GALLERY_DL=1 but cannot bind to port 80 for integration test");
        }
        eprintln!("SKIP: cannot bind to port 80 (need root for integration test)");
        return;
    };
    let url = "generic:http://127.0.0.1/".to_string();

    // The picker enumerates with the download's filter and maps picks to
    // `--range` positions; gallery-dl applies `--range` to the filtered
    // list, so position 1 is the first IMAGE even though the server serves
    // a video first. Guard the fixture: if generic stops yielding the
    // video, the assertions below would pass vacuously.
    let all = match enumerate_all(&tool, &url, GalleryFilter::All).await {
        Ok(items) => items,
        Err(e) if is_gallery_dl_internal_bug(&e) => {
            if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {e:?}");
            }
            eprintln!("SKIP: gallery-dl has an internal bug in this environment: {e:?}");
            return;
        }
        Err(e) => panic!("unfiltered enumerate failed: {e:?}"),
    };
    assert_eq!(all.len(), 4, "fixture: 3 images + 1 video");
    assert_eq!(all[0].extension, "mp4", "fixture: the video comes first");

    let filter = GalleryFilter::ImagesOnly;
    let filtered = match enumerate_all(&tool, &url, filter).await {
        Ok(items) => items,
        Err(e) if is_gallery_dl_internal_bug(&e) => {
            if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {e:?}");
            }
            eprintln!("SKIP: gallery-dl has an internal bug in this environment: {e:?}");
            return;
        }
        Err(e) => panic!("filtered enumerate failed: {e:?}"),
    };
    assert_eq!(filtered.len(), 3, "the video must not survive the filter");
    assert_eq!(
        filtered[0].extension, "jpg",
        "first filtered file is an image"
    );

    // Pick the first listed file, as the picker would.
    let range = crate::gallery_argv::range_spec(&[0]).expect("range for one pick");
    assert_eq!(range, "1");

    let dest = std::env::temp_dir().join(format!("grab-gallery-range-{port}"));
    // A dest left over from a failed run would make gallery-dl skip files
    // and fail the count below for the wrong reason.
    std::fs::remove_dir_all(&dest).ok();
    std::fs::create_dir_all(&dest).unwrap();
    let job = crate::gallery_argv::GalleryJob {
        item_id: 3,
        page_url: url.clone(),
        referer: None,
        title: "test-gallery-range".to_string(),
        file_count: Some(1),
        dest_dir: dest.clone(),
        filter,
        cookies_browser: "none".to_string(),
        login: None,
        speed_limit: None,
        range: Some(range),
        selected_file_hashes: None,
        selected_file_urls: None,
        file_rows: Vec::new(),
    };
    let result =
        match crate::gallery_runner::run_gallery_download(&job, &tool, None, None, |_| {}).await {
            Ok(r) => r,
            Err(e) if is_gallery_dl_internal_bug(&e) => {
                if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
                    panic!("gallery-dl internal bug (GRAB_REQUIRE_GALLERY_DL=1): {e:?}");
                }
                eprintln!("SKIP: gallery-dl has an internal bug in this environment: {e:?}");
                return;
            }
            Err(e) => panic!("range download failed: {e:?}"),
        };
    assert_eq!(
        result.files_completed, 1,
        "range 1 selects exactly one file"
    );
    assert!(
        dest.join("img1.jpg").is_file(),
        "--range must index the filtered list, not the raw one"
    );

    std::fs::remove_dir_all(&dest).ok();
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn gallery_integration_global_picker_range_is_not_reapplied_per_child() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("create child-selection fixture");
    let tool = directory.path().join("fake-gallery-dl.py");
    let script = r#"#!/usr/bin/env python3
import hashlib
import json
import os
import re
import sys
from pathlib import Path
from urllib.parse import urlsplit

args = sys.argv[1:]
dest = Path(args[args.index("-D") + 1])
dest.mkdir(parents=True, exist_ok=True)
range_value = args[args.index("--range") + 1] if "--range" in args else None
selection_hashes = None

if "--config-json" in args:
    config_path = Path(args[args.index("--config-json") + 1])
    config = json.loads(config_path.read_text(encoding="utf-8"))
    expression = config["file-filter"]
    if isinstance(expression, list):
        expression = expression[-1]
    selection_hashes = set(re.findall(r"\b[0-9a-f]{64}\b", expression))

children = [
    ("child-a", [
        ("a1.jpg", "https://cdn.example.test/a1.jpg"),
        ("a2.jpg", "https://cdn.example.test/a2.jpg"),
        ("a3.jpg", "https://cdn.example.test/a3.jpg"),
    ]),
    ("child-b", [
        ("b1.jpg", "https://cdn.example.test/b1.jpg"),
        ("b2.jpg", "https://cdn.example.test/b2.jpg"),
        ("b3.jpg", "https://cdn.example.test/b3.jpg"),
    ]),
]

def selection_hash(url, filename):
    parsed = urlsplit(url)
    stem, extension = os.path.splitext(filename)
    volatile = {
        "access_token", "auth", "authorization", "awsaccesskeyid", "exp",
        "expire", "expires", "expiry", "googleaccessid", "hdnea", "hmac",
        "jwt", "key-pair-id", "policy", "se", "sig", "sign", "signature",
        "sp", "sr", "st", "sv", "token", "x-expires", "x-signature",
        "x-tt-sig", "x-tt-token",
    }
    query = sorted(
        part for part in parsed.query.split("&")
        if part
        and part.partition("=")[0].lower() not in volatile
        and not part.partition("=")[0].lower().startswith(("x-amz-", "x-goog-", "x-ms-"))
    )
    identity = (
        parsed.path + "\0" + "&".join(query)
        + "\0" + stem + "\0" + extension.lstrip(".").lower()
    )
    return hashlib.sha256(identity.encode("utf-8")).hexdigest()

def range_contains(index, spec):
    if not spec:
        return True
    for part in spec.split(","):
        if "-" in part:
            first, last = (int(value) for value in part.split("-", 1))
        else:
            first = last = int(part)
        if first <= index <= last:
            return True
    return False

nonce = os.environ["GRAB_GALLERY_EVENT_NONCE"]
for child_name, files in children:
    for local_index, (filename, url) in enumerate(files, 1):
        if selection_hashes is not None:
            selected = selection_hash(url, filename) in selection_hashes
        else:
            # gallery-dl applies --range within each child extractor job.
            selected = range_contains(local_index, range_value)
        if not selected:
            continue
        path = dest / filename
        path.write_text(f"{child_name}:{local_index}:{url}", encoding="utf-8")
        print(f"@GRAB:{nonce}:START:{path}", flush=True)
        print(f"@GRAB:{nonce}:DONE:{path}", flush=True)
"#;
    std::fs::write(&tool, script).expect("write fake gallery-dl");
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
        .expect("make fake gallery-dl executable");

    // The global picker selection spans two child jobs. Their local ranges
    // differ, so selected-file identities must be filtered across both jobs.
    let selected_file_hashes = vec![
        crate::gallery_argv::file_selection_sha256(
            "https://cdn.example.test/a3.jpg?token=preview",
            "a3",
            "jpg",
        ),
        crate::gallery_argv::file_selection_sha256(
            "https://cdn.example.test/b1.jpg?token=preview",
            "b1",
            "jpg",
        ),
    ];
    let dest = directory.path().join("downloads");
    let job = crate::gallery_argv::GalleryJob {
        item_id: 9,
        page_url: "https://example.test/gallery".to_string(),
        referer: None,
        title: "child selection".to_string(),
        file_count: Some(2),
        dest_dir: dest.clone(),
        filter: GalleryFilter::All,
        cookies_browser: "none".to_string(),
        login: None,
        speed_limit: None,
        range: Some("3-4".to_string()),
        selected_file_hashes: Some(selected_file_hashes),
        selected_file_urls: None,
        file_rows: Vec::new(),
    };

    let result = crate::gallery_runner::run_gallery_download(&job, &tool, None, None, |_| {})
        .await
        .expect("fake gallery-dl should complete");
    assert_eq!(result.files_completed, 2);

    let mut names = std::fs::read_dir(&dest)
        .expect("read downloaded child files")
        .map(|entry| {
            entry
                .expect("read child file entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        ["a3.jpg", "b1.jpg"],
        "global picker selections must match their file identities across child jobs"
    );
}

#[tokio::test]
async fn gallery_dl_sends_proxy_credentials_from_environment() {
    let Some(tool) = find_gallery_dl() else {
        eprintln!("SKIP: gallery-dl not on PATH");
        return;
    };

    // Exercise the real gallery-dl HTTP client with a local proxy that issues
    // the same 407 challenge as Grab's guarded proxy. The intended request stays
    // on loopback; the reserved .invalid target fails safely if the proxy is bypassed.
    let listener_result = std::net::TcpListener::bind(("127.0.0.1", 0));
    let listener = listener_result.expect("bind local test proxy");
    listener
        .set_nonblocking(true)
        .expect("make local proxy listener nonblocking");
    let proxy_addr = listener.local_addr().expect("read local proxy address");
    let proxy_url = format!("http://grab:test-token@{proxy_addr}");
    let (auth_tx, auth_rx) = std::sync::mpsc::channel();
    let proxy_thread = std::thread::spawn(move || {
        let expected = "Basic Z3JhYjp0ZXN0LXRva2Vu";
        let deadline = std::time::Instant::now() + Duration::from_secs(4);

        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(count) => {
                                request.extend_from_slice(&chunk[..count]);
                                if request.windows(4).any(|window| window == b"\r\n\r\n")
                                    || request.len() > 64 * 1024
                                {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }

                    let request = String::from_utf8_lossy(&request);
                    let has_expected_auth = request.lines().any(|line| {
                        let Some((name, value)) = line.split_once(':') else {
                            return false;
                        };
                        name.trim().eq_ignore_ascii_case("proxy-authorization")
                            && value.trim() == expected
                    });
                    if has_expected_auth {
                        let _ = stream.write_all(
                            b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        );
                        let _ = auth_tx.send(true);
                        return;
                    }

                    // A standards-based proxy challenge should make the client
                    // retry using the credentials embedded in HTTP_PROXY.
                    let _ = stream.write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"Grab integration test\"\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
        let _ = auth_tx.send(false);
    });

    let mut command = tokio::process::Command::new(&tool);
    command
        .args([
            "--config-ignore",
            "--simulate",
            "generic:http://example.invalid/",
        ])
        .env("HTTP_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .env("ALL_PROXY", "")
        .env("all_proxy", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let _output = tokio::time::timeout(Duration::from_secs(8), command.output())
        .await
        .expect("gallery-dl must finish after the local proxy refuses the request")
        .expect("run gallery-dl");

    let authenticated = auth_rx
        .recv_timeout(Duration::from_secs(6))
        .expect("test proxy should report whether client authentication arrived");
    proxy_thread.join().expect("test proxy thread should exit");
    assert!(
        authenticated,
        "gallery-dl did not send the HTTP_PROXY credentials as Proxy-Authorization"
    );
}

#[tokio::test]
async fn gallery_integration_applies_source_headers_to_extractor_and_http_downloader() {
    let Some(tool) = find_gallery_dl() else {
        eprintln!("SKIP: gallery-dl not on PATH");
        return;
    };
    let directory = tempfile::tempdir().expect("create gallery header fixture directory");
    let request_log = directory.path().join("requests.jsonl");
    let Some((_server, _port)) = start_server_with_request_log(Some(&request_log)) else {
        if std::env::var("GRAB_REQUIRE_GALLERY_DL").as_deref() == Ok("1") {
            panic!("GRAB_REQUIRE_GALLERY_DL=1 but cannot bind to port 80 for integration test");
        }
        eprintln!("SKIP: cannot bind to port 80 (need root for integration test)");
        return;
    };

    // The generic: prefix forces the generic extractor; the RefererContext
    // target remains an ordinary HTTP URL, as it is in the production job.
    let page_url = "http://127.0.0.1/";
    let gallery_url = "generic:http://127.0.0.1/";
    let source = "http://player.example.test/watch/private?token=private";
    let mut argv = crate::gallery_argv::download_argv(
        &tool,
        gallery_url,
        &directory.path().join("downloads"),
        None,
        None,
        crate::gallery_argv::GalleryDownloadOptions {
            filter: GalleryFilter::All,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            proxy: None,
            event_nonce: "origin-test",
            login_config: None,
        },
    );
    let source_args =
        crate::gallery_argv::source_context_cli_args(Some(crate::referrer::RefererContext {
            source,
            target: page_url,
        }));
    let separator = argv
        .iter()
        .position(|argument| argument == "--")
        .expect("download argv has a URL separator");
    argv.splice(separator..separator, source_args);

    let output = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new(&tool)
            .args(argv.iter().skip(1))
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("gallery-dl header fixture must finish within its deadline")
    .expect("spawn gallery-dl with Grab's generated argv");
    assert!(
        output.status.success(),
        "gallery-dl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let log = std::fs::read_to_string(&request_log).expect("read captured HTTP requests");
    let requests = log
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .expect("each captured request is valid JSON")
        })
        .collect::<Vec<_>>();
    let page_request = requests
        .iter()
        .find(|request| request["path"] == "/")
        .expect("generic extractor requested the fixture page");
    assert_eq!(
        page_request["headers"]["referer"], "http://player.example.test/",
        "the concrete extractor must receive its inherited Referer"
    );
    assert_eq!(
        page_request["headers"]["origin"], "http://player.example.test",
        "the concrete extractor must receive its inherited Origin"
    );
    assert!(
        requests.iter().any(|request| {
            request["path"]
                .as_str()
                .is_some_and(|path| path.starts_with("/img") || path.starts_with("/vid"))
                && request["headers"]["origin"] == "http://player.example.test"
        }),
        "the HTTP file downloader must receive Origin on a resource request: {requests:?}"
    );
    assert!(
        requests.iter().all(|request| {
            !request["headers"].as_object().is_some_and(|headers| {
                headers.values().any(|value| {
                    value
                        .as_str()
                        .is_some_and(|value| value.contains("token=private"))
                })
            })
        }),
        "the source query must not be forwarded in any header: {requests:?}"
    );
}
