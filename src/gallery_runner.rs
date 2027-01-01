//! gallery-dl download runner: spawn, parse progress, collect results.
//!
//! Spawns gallery-dl with the argv from [`gallery_argv`](crate::gallery_argv),
//! feeds the merged child output stream through [`gallery_progress`](crate::gallery_progress),
//! and reports via callbacks. Cancellation: drop the future; the child is
//! killed via ProcessGroupGuard.

use std::path::Path;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::backend_debug::redact_query_tokens;
use crate::gallery_argv::{GalleryDownloadOptions, GalleryJob, download_argv};
use crate::gallery_progress::{GalleryProgress, ProgressLine, parse_progress_line};
use crate::gallery_tools::GalleryError;
use crate::video_spawn::ProcessGroupGuard;

fn gallery_selection_config_file(
    job: &GalleryJob,
) -> Result<Option<tempfile::NamedTempFile>, GalleryError> {
    use std::io::Write as _;

    let Some(hashes) = job.selected_file_hashes.as_deref() else {
        return Ok(None);
    };
    if hashes.is_empty()
        || hashes.len() > crate::gallery_argv::MAX_STORED_GALLERY_SELECTED_FILES
        || hashes
            .iter()
            .any(|hash| !crate::gallery_argv::valid_file_url_sha256(hash))
    {
        return Err(GalleryError::probe(
            "invalid gallery file selection".to_string(),
        ));
    }

    let mut file = tempfile::Builder::new()
        .prefix("grab-gallery-selection-")
        .suffix(".json")
        .tempfile()
        .map_err(|error| {
            GalleryError::runtime(format!("couldn't create gallery selection config: {error}"))
        })?;
    let config = crate::gallery_argv::selection_filter_config(job.filter, hashes);
    serde_json::to_writer(&mut file, &config).map_err(|error| {
        GalleryError::runtime(format!("couldn't write gallery selection config: {error}"))
    })?;
    file.flush().map_err(|error| {
        GalleryError::runtime(format!("couldn't flush gallery selection config: {error}"))
    })?;
    Ok(Some(file))
}

/// Outcome of a gallery download.
#[derive(Debug)]
pub struct GalleryResult {
    /// Number of files completed by gallery-dl.
    pub files_completed: u32,
    /// Files skipped (already existed).
    pub skipped: u32,
    /// Non-zero gallery-dl exit code after partial success; signal termination
    /// is represented by -1. `None` means clean success.
    pub exit_code: Option<i32>,
}

/// Total files handled (downloaded + skipped), for internal progress bookkeeping.
/// Skipped files were already on disk from a previous run.
pub fn done_count(files_completed: u32, skipped: u32) -> u32 {
    files_completed.saturating_add(skipped)
}

impl GalleryResult {
    /// Exact filtered collection size, available only after a clean run.
    /// A partial failure reports a lower bound, not a complete total.
    pub fn exact_file_count(&self) -> Option<u32> {
        self.exit_code
            .is_none()
            .then(|| done_count(self.files_completed, self.skipped))
    }
}

#[cfg(test)]
mod done_count_tests {
    use super::done_count;

    #[test]
    fn includes_downloaded_and_previously_skipped_files() {
        assert_eq!(done_count(5, 0), 5);
        assert_eq!(done_count(0, 3), 3);
        assert_eq!(done_count(2, 3), 5);
    }

    #[test]
    fn saturates_the_total_file_count() {
        assert_eq!(done_count(u32::MAX, 1), u32::MAX);
    }

    #[test]
    fn only_a_clean_run_provides_an_exact_gallery_total() {
        let clean = super::GalleryResult {
            files_completed: 7,
            skipped: 3,
            exit_code: None,
        };
        assert_eq!(clean.exact_file_count(), Some(10));

        let partial = super::GalleryResult {
            files_completed: 7,
            skipped: 3,
            exit_code: Some(4),
        };
        assert_eq!(partial.exact_file_count(), None);
    }

    #[test]
    fn signal_terminated_run_does_not_provide_an_exact_gallery_total() {
        let signal_terminated = super::GalleryResult {
            files_completed: 7,
            skipped: 3,
            exit_code: Some(-1),
        };
        assert_eq!(signal_terminated.exact_file_count(), None);
    }
}

/// Progress update from the runner.
#[derive(Debug, Clone)]
pub struct GalleryProgressUpdate {
    pub files_done: u32,
    /// Percentage reported for the current file, when its size is known.
    pub current_file_percent: Option<u8>,
    /// Full path announced by gallery-dl's start event, if a file is active.
    pub current_file_path: Option<String>,
    /// The stdout file event that caused this update. Progress-only updates use None.
    pub event: Option<ProgressLine>,
    /// Last completed file path for the aggregate gallery detail.
    pub last_completed_file: Option<String>,
}

/// Run a gallery download.
///
/// - `job`: the gallery job (URL, dest, filter, cookies)
/// - `on_progress`: called for file completion, skips, and gallery-dl's
///   per-file percentage updates (not for log noise)
/// - `on_started`: called immediately after the gallery-dl child process
///   successfully spawns, before its output is consumed
/// - Returns the downloaded files on success, or a GalleryError.
///
/// Cancellation: drop the future; the child and its whole process group are
/// SIGKILLed (own process group + `ProcessGroupGuard` + `kill_on_drop`).
#[cfg(test)]
pub async fn run_gallery_download(
    job: &GalleryJob,
    tool: &Path,
    cookies_file: Option<&Path>,
    user_agent: Option<&str>,
    on_progress: impl Fn(GalleryProgressUpdate),
) -> Result<GalleryResult, GalleryError> {
    run_gallery_download_with_proxy(
        job,
        tool,
        cookies_file,
        user_agent,
        None,
        on_progress,
        || {},
    )
    .await
}

pub async fn run_gallery_download_with_proxy(
    job: &GalleryJob,
    tool: &Path,
    cookies_file: Option<&Path>,
    user_agent: Option<&str>,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    on_progress: impl Fn(GalleryProgressUpdate),
    on_started: impl Fn(),
) -> Result<GalleryResult, GalleryError> {
    let untrusted_handoff = url::Url::parse(&job.page_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .is_some_and(|host| crate::download_net::is_untrusted_handoff_host(&host));
    // Never let a user-configured proxy supersede or compete with the guarded
    // proxy for an untrusted browser handoff.
    if untrusted_handoff && proxy.is_some() {
        return Err(GalleryError::probe(
            "Cannot safely use a configured proxy for an untrusted browser handoff".to_string(),
        ));
    }
    let event_nonce = crate::event_nonce::new_event_nonce().map_err(|error| {
        GalleryError::runtime(format!("couldn't generate gallery event nonce: {error}"))
    })?;
    let login_config_guard = match &job.login {
        Some(l) => Some(
            crate::download_auth::StagedLoginConfig::for_gallery(l).map_err(|e| {
                GalleryError::probe(format!(
                    "{}: {e}",
                    gettextrs::gettext("Could not stage sign-in credentials")
                ))
            })?,
        ),
        None => None,
    };
    let selected_file_urls =
        crate::gallery_argv::usable_selected_item_urls(job.selected_file_urls.as_deref());
    // Direct item URLs need no identity filter. Keep this guard alive until
    // gallery-dl exits; its Drop removes the temporary filter file on success,
    // failure, or cancellation.
    let selection_config_guard = if selected_file_urls.is_some() {
        None
    } else {
        gallery_selection_config_file(job)?
    };
    let mut argv = download_argv(
        tool,
        &job.page_url,
        &job.dest_dir,
        cookies_file,
        user_agent,
        GalleryDownloadOptions {
            filter: job.filter,
            speed_limit: job.speed_limit,
            range: job.range.as_deref(),
            selected_file_hashes: job.selected_file_hashes.as_deref(),
            selected_file_urls,
            proxy,
            event_nonce: &event_nonce,
            login_config: login_config_guard.as_ref().map(|guard| guard.path()),
        },
    );
    if let Some(config) = selection_config_guard.as_ref() {
        let separator = argv
            .iter()
            .position(|argument| argument == "--")
            .unwrap_or(argv.len());
        argv.splice(
            separator..separator,
            [
                "--config-json".to_string(),
                config.path().to_string_lossy().into_owned(),
            ],
        );
    }
    let source_context_args =
        crate::gallery_argv::source_context_cli_args(job.referer.as_deref().map(|source| {
            crate::referrer::RefererContext {
                source,
                target: &job.page_url,
            }
        }));
    if !source_context_args.is_empty() {
        let separator = argv
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(argv.len());
        argv.splice(separator..separator, source_context_args);
    }
    let guarded_proxy = if untrusted_handoff {
        crate::video_spawn::validate_guarded_proxy_args(&argv).map_err(GalleryError::probe)?;
        Some(crate::subprocess_proxy::ensure_started().map_err(GalleryError::probe)?)
    } else {
        None
    };

    // gallery-dl writes file lifecycle markers to stdout and byte progress
    // to stderr. Merge both streams in the child so the runner observes their
    // write order; separate pipes can deliver a fast file's final percentage
    // after its completion event and misattribute it to the next file.
    //
    // Arguments stay positional: the URL, cookie path and proxy flags are not
    // interpolated into the shell script or subject to shell expansion.
    let mut cmd = Command::new("/bin/sh");
    crate::video_spawn::prepend_user_lib_to_path(&mut cmd);
    cmd.arg("-c").arg("exec \"$@\" 2>&1").arg("grab-gallery-dl");
    cmd.args(&argv);
    crate::video_spawn::apply_configured_proxy_env(&mut cmd, proxy);
    crate::video_spawn::apply_guarded_proxy_env(&mut cmd, guarded_proxy.as_deref());
    // Python output must be flushed promptly so merged file and progress records
    // preserve the order observed by the runner.
    cmd.env("PYTHONUNBUFFERED", "1");
    // Only the test fixture needs the nonce through its environment. Production
    // gallery-dl receives the run identity through its output templates.
    #[cfg(test)]
    cmd.env("GRAB_GALLERY_EVENT_NONCE", &event_nonce);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    // Null stdin (like probe/enumeration); the staged login config also
    // sets input:false, since getpass could reach /dev/tty on a terminal
    // launch despite the null stdin.
    cmd.stdin(std::process::Stdio::null());
    // Own process group + kill-on-drop: cancel/abort/shutdown drops this
    // future, and only a group kill reaches gallery-dl's grandchildren too
    // (mirrors ytdlp_command; a bare killpg on the raw pid is an ESRCH
    // no-op when the child never became a group leader).
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.kill_on_drop(true);

    // Debug: log the full argv before spawning.
    crate::backend_debug::log_command(&cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| GalleryError::runtime(format!("couldn't spawn gallery-dl: {e}")))?;
    // Kill the child's group if the future is dropped (user cancel, app quit).
    let mut guard = ProcessGroupGuard::new(&child);
    on_started();

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| GalleryError::runtime("gallery-dl output not piped"))?;

    // stdout and stderr were redirected onto the same child pipe above.
    // Parse all events in that single ordered stream rather than trying to
    // reconstruct ordering between independently scheduled readers.
    const MAX_OUTPUT_RECORD_BYTES: usize = 64 * 1024;
    let mut reader = BufReader::new(stdout);
    let mut line_buf = Vec::new();
    let mut chunk = [0; 4096];
    let mut discard_line = false;
    let mut diagnostic_lines = Vec::<String>::new();

    let mut progress = GalleryProgress::new();
    let mut last_completed: Option<String> = None;

    let mut process_line = |line: String| {
        let parsed = parse_progress_line(&line, &event_nonce);
        match parsed {
            ProgressLine::Progress(percent) => {
                progress.feed(ProgressLine::Progress(percent));
                on_progress(GalleryProgressUpdate {
                    files_done: progress.files_done(),
                    current_file_percent: progress.current_file_percent,
                    current_file_path: progress.current_file_path.clone(),
                    event: None,
                    last_completed_file: last_completed.clone(),
                });
            }
            ProgressLine::Other(line) => {
                if !line.is_empty() {
                    crate::backend_debug::echo_line(&line);
                    diagnostic_lines.push(line);
                    if diagnostic_lines.len() > 20 {
                        diagnostic_lines.remove(0);
                    }
                }
            }
            event => {
                if let ProgressLine::Completed(path) = &event {
                    last_completed = Some(path.clone());
                }
                progress.feed(event.clone());
                on_progress(GalleryProgressUpdate {
                    files_done: progress.files_done(),
                    current_file_percent: progress.current_file_percent,
                    current_file_path: progress.current_file_path.clone(),
                    event: Some(event),
                    last_completed_file: last_completed.clone(),
                });
            }
        }
    };

    let mut last_activity = tokio::time::Instant::now();
    loop {
        let deadline = last_activity + GALLERY_STALL_TIMEOUT;
        let read = match tokio::time::timeout_at(deadline, reader.read(&mut chunk)).await {
            Ok(read) => read.map_err(|error| {
                GalleryError::runtime(format!("couldn't read gallery-dl output: {error}"))
            })?,
            Err(_) => {
                if gallery_read_stalled(last_activity, tokio::time::Instant::now()) {
                    return Err(GalleryError::runtime(format!(
                        "gallery-dl stalled: no output for {}s",
                        GALLERY_STALL_TIMEOUT.as_secs()
                    )));
                }
                continue;
            }
        };
        if read == 0 {
            break;
        }
        last_activity = tokio::time::Instant::now();

        for &byte in &chunk[..read] {
            if matches!(byte, b'\r' | b'\n') {
                if !discard_line && !line_buf.is_empty() {
                    let line = String::from_utf8_lossy(&line_buf).into_owned();
                    process_line(line);
                }
                line_buf.clear();
                discard_line = false;
            } else if !discard_line {
                if line_buf.len() >= MAX_OUTPUT_RECORD_BYTES {
                    line_buf.clear();
                    discard_line = true;
                } else {
                    line_buf.push(byte);
                }
            }
        }
    }
    if !discard_line && !line_buf.is_empty() {
        process_line(String::from_utf8_lossy(&line_buf).into_owned());
    }
    // Release the closure's mutable borrows before reading the final counters.
    drop(process_line);

    let status = child
        .wait()
        .await
        .map_err(|e| GalleryError::runtime(format!("couldn't wait for gallery-dl: {e}")))?;
    // Reaped: disarm so Drop can't reach a recycled PGID (guard contract).
    guard.disarm();

    if !status.success() {
        let code = status.code();
        let stderr_tail = diagnostic_lines.join("\n");
        // Log a redacted tail (gallery-dl failure lines embed media URLs with
        // signed query tokens; the journal gets no query strings). The
        // returned error is redacted too: the engine persists it to the
        // queue store and logs it, so the full tail must not leave here.
        tracing::warn!(stderr = %redact_query_tokens(&stderr_tail), "gallery-dl stderr tail");
        // Partial success: files were downloaded/skipped before the failure.
        // Return Ok with the exit code so the row shows Done with a warning.
        if progress.files_completed > 0 || progress.files_skipped > 0 {
            return Ok(GalleryResult {
                files_completed: progress.files_completed,
                skipped: progress.files_skipped,
                exit_code: Some(code.unwrap_or(-1)),
            });
        }
        // Total failure: include the full stderr tail and a mapped message.
        // gallery-dl exit codes are bit flags:
        // 1=unspecified, 2=cmdline, 4=http, 8=challenge,
        // 16=auth, 32=input, 128=os. Check the most specific bits first.
        let msg = match code.unwrap_or(0) {
            c if c & 128 != 0 => "gallery-dl: OS error",
            c if c & 16 != 0 => "gallery-dl: authentication failed",
            c if c & 8 != 0 => "gallery-dl: challenge error (Cloudflare/DDoS-Guard)",
            c if c & 32 != 0 => "gallery-dl: invalid input",
            c if c & 4 != 0 => "gallery-dl: HTTP error",
            c if c & 2 != 0 => "gallery-dl: invalid command-line arguments",
            c if c & 1 != 0 => "gallery-dl: unspecified error",
            _ => "gallery-dl failed",
        };
        return Err(GalleryError::runtime(format!(
            "{msg} (exit {}):\n{}",
            code.unwrap_or(-1),
            crate::backend_debug::redact_query_tokens(&stderr_tail)
        )));
    }

    // Classify the result: clean exit with zero files is a visible failure.
    classify_result(progress.files_completed, progress.files_skipped, None)
        .map_err(GalleryError::runtime)?;

    Ok(GalleryResult {
        files_completed: progress.files_completed,
        skipped: progress.files_skipped,
        exit_code: None,
    })
}

/// Classify a gallery-dl run result for the UI.
/// A non-clean exit with completed or skipped files remains a partial success.
/// Silence budget for gallery-dl output: progress records arrive at
/// sub-second intervals when healthy, so minutes of silence mean wedged.
pub(crate) const GALLERY_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Whether gallery-dl output has been silent past the stall budget.
pub(crate) fn gallery_read_stalled(
    last_activity: tokio::time::Instant,
    now: tokio::time::Instant,
) -> bool {
    now.saturating_duration_since(last_activity) > GALLERY_STALL_TIMEOUT
}

pub(crate) fn classify_result(
    files_completed: u32,
    skipped: u32,
    exit_code: Option<i32>,
) -> Result<(), String> {
    // Clean exit with zero files and zero skipped: visible failure, not Done.
    if exit_code.is_none() && files_completed == 0 && skipped == 0 {
        return Err("gallery-dl found no files (check login or filter)".to_string());
    }
    Ok(())
}

/// Speed limit for gallery downloads, from settings.
/// Shared by the card enqueue and the video-fallback path.
pub fn gallery_speed_limit(settings: &crate::settings::AppSettings) -> Option<u64> {
    crate::download_rate::parse_rate(settings.speed_limit().trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gallery_argv::GalleryFilter;
    use std::path::PathBuf;

    #[test]
    fn gallery_stall_only_after_the_silence_budget() {
        let last = tokio::time::Instant::now();
        assert!(!gallery_read_stalled(
            last,
            last + std::time::Duration::from_secs(10)
        ));
        assert!(gallery_read_stalled(
            last,
            last + GALLERY_STALL_TIMEOUT + std::time::Duration::from_secs(1)
        ));
    }

    #[test]
    fn classify_result_clean_no_files_is_failure() {
        // Clean exit (None), zero files, zero skipped: visible failure.
        // Mutation: return Ok → assertion on Err fails.
        let err = classify_result(0, 0, None).unwrap_err();
        assert_eq!(err, "gallery-dl found no files (check login or filter)");
    }

    #[test]
    fn classify_result_with_files_is_ok() {
        assert!(classify_result(1, 0, None).is_ok());
    }

    #[test]
    fn classify_result_skipped_only_is_ok() {
        // All skipped (not downloaded): not a failure, just nothing new.
        assert!(classify_result(0, 3, None).is_ok());
    }

    #[test]
    fn classify_result_partial_with_exit_code_is_ok() {
        // Non-clean exit but files present: partial success (handled upstream).
        assert!(classify_result(1, 0, Some(4)).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn signal_terminated_gallery_run_does_not_claim_an_exact_total() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = tempfile::tempdir().expect("create signal-exit fixture directory");
        let dir = fixture.path().to_path_buf();
        let tool = dir.join("fake-gallery-dl.sh");
        let completed = dir.join("one.jpg");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"@GRAB:$GRAB_GALLERY_EVENT_NONCE:START:{}\"\nprintf '%s\\n' \"@GRAB:$GRAB_GALLERY_EVENT_NONCE:DONE:{}\"\nkill -KILL 0\n",
            completed.display(),
            completed.display()
        );
        std::fs::write(&tool, script).expect("write fake gallery-dl");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
            .expect("make fake gallery-dl executable");

        let job = GalleryJob {
            item_id: 8,
            page_url: "https://example.com/gallery".to_string(),
            referer: None,
            title: "Gallery".to_string(),
            file_count: None,
            dest_dir: dir.clone(),
            filter: GalleryFilter::All,
            cookies_browser: "none".to_string(),
            login: None,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            file_rows: Vec::new(),
        };
        let result = run_gallery_download(&job, &tool, None, None, |_| {})
            .await
            .expect("a signal exit after one completed file is a partial success");

        assert_eq!(result.files_completed, 1);
        assert_eq!(result.exit_code, Some(-1));
        assert_eq!(result.exact_file_count(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_preserves_order_of_start_progress_and_completion_events() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().expect("create runner fixture directory");
        let tool = dir.path().join("fake-gallery-dl.sh");
        let first = dir.path().join("one.jpg");
        let second = dir.path().join("two.jpg");
        let script = format!(
            "#!/bin/sh\n[ \"$PYTHONUNBUFFERED\" = \"1\" ] || exit 99\nprintf '%s\\n' \"@GRAB:$GRAB_GALLERY_EVENT_NONCE:START:{}\"\nprintf '@GRAB:%s:PROGRESS:50%%\\n' \"$GRAB_GALLERY_EVENT_NONCE\" >&2\nprintf '%s\\n' \"@GRAB:$GRAB_GALLERY_EVENT_NONCE:DONE:{}\"\nprintf '%s\\n' \"@GRAB:$GRAB_GALLERY_EVENT_NONCE:SKIP:{}\"\n",
            first.display(),
            first.display(),
            second.display(),
        );
        std::fs::write(&tool, script).expect("write fake gallery-dl");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
            .expect("make fake gallery-dl executable");

        let job = GalleryJob {
            item_id: 7,
            page_url: "https://example.com/gallery".to_string(),
            referer: None,
            title: "Gallery".to_string(),
            file_count: Some(2),
            dest_dir: dir.path().to_path_buf(),
            filter: GalleryFilter::All,
            cookies_browser: "none".to_string(),
            login: None,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            file_rows: Vec::new(),
        };
        let updates = Arc::new(Mutex::new(Vec::<GalleryProgressUpdate>::new()));
        let captured = Arc::clone(&updates);
        let start_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let captured_start_count = Arc::clone(&start_count);
        let result = run_gallery_download_with_proxy(
            &job,
            &tool,
            None,
            None,
            None,
            move |update| {
                captured.lock().expect("progress updates lock").push(update);
            },
            move || {
                captured_start_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .expect("fixture gallery download");
        assert_eq!(start_count.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert_eq!(result.files_completed, 1);
        assert_eq!(result.skipped, 1);
        let first_path = first.to_string_lossy().into_owned();
        let second_path = second.to_string_lossy().into_owned();
        let updates = updates.lock().expect("progress updates lock");
        assert!(updates.iter().any(|update| {
            matches!(
                update.event.as_ref(),
                Some(ProgressLine::Started(path)) if path == &first_path
            ) && update.current_file_path.as_deref() == Some(first_path.as_str())
        }));
        assert!(updates.iter().any(|update| {
            update.event.is_none()
                && update.current_file_path.as_deref() == Some(first_path.as_str())
                && update.current_file_percent == Some(50)
        }));
        assert!(updates.iter().any(|update| {
            matches!(
                update.event.as_ref(),
                Some(ProgressLine::Skipped(path)) if path == &second_path
            )
        }));

        let started_at = updates
            .iter()
            .position(|update| matches!(update.event, Some(ProgressLine::Started(_))))
            .expect("start event");
        let progress_at = updates
            .iter()
            .position(|update| update.event.is_none() && update.current_file_percent == Some(50))
            .expect("per-file progress event");
        let completed_at = updates
            .iter()
            .position(|update| matches!(update.event, Some(ProgressLine::Completed(_))))
            .expect("completion event");
        let skipped_at = updates
            .iter()
            .position(|update| matches!(update.event, Some(ProgressLine::Skipped(_))))
            .expect("skip event");
        assert!(started_at < progress_at);
        assert!(progress_at < completed_at);
        assert!(completed_at < skipped_at);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_kills_the_download_process_group() {
        // run_gallery_download must own a process group: dropping the future
        // (cancel/abort/shutdown) kills the child and everything it spawned —
        // the guard's killpg is a no-op unless the child became a group
        // leader. A fake tool writes a heartbeat file every 200 ms; after
        // the abort the heartbeat must freeze.
        let dir = tempfile::tempdir().expect("create runner fixture directory");
        let tool = dir.path().join("fake-gallery-dl.sh");
        let log = dir.path().join("heartbeat");
        std::fs::write(
            &tool,
            format!(
                "#!/bin/sh\nfor _ in $(seq 1 600); do echo tick >> '{}'; sleep 0.2; done\n",
                log.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let job = GalleryJob {
            item_id: 1,
            page_url: "https://example.com/x".to_string(),
            referer: None,
            title: "x".to_string(),
            file_count: None,
            dest_dir: dir.path().to_path_buf(),
            filter: GalleryFilter::All,
            cookies_browser: "none".to_string(),
            login: None,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            file_rows: Vec::new(),
        };
        let task =
            tokio::spawn(
                async move { run_gallery_download(&job, &tool, None, None, |_| {}).await },
            );

        // In flight: the heartbeat file exists and freshens.
        let started = std::time::Instant::now();
        while !log.exists() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "fake gallery-dl never wrote its first heartbeat"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;

        // Cancel like the DownloadManager does: abort the runner future.
        task.abort();
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let after = std::fs::metadata(&log).unwrap().modified().unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let settled = std::fs::metadata(&log).unwrap().modified().unwrap();
        assert_eq!(
            after, settled,
            "heartbeat must freeze once the future is dropped (process-group kill); \
             a surviving child would freshen it every 200 ms"
        );
    }

    #[test]
    fn stderr_url_tokens_are_redacted_for_the_journal() {
        let raw = "[instagram][warning] 404 https://media.example/file?token=abc#frag plain";
        assert_eq!(
            redact_query_tokens(raw),
            "[instagram][warning] 404 https://media.example/file(...) plain"
        );
        // Words that are not URLs keep their glyph bytes.
        assert_eq!(redact_query_tokens("a?b#c"), "a?b#c");
        // Plain text passes through untouched.
        assert_eq!(redact_query_tokens("no urls here"), "no urls here");
        // Quoted and bracketed contexts used to dodge the redaction because
        // Url::parse rejects the word with its delimiter; both are scanned
        // out now.
        assert_eq!(
            redact_query_tokens("'https://media.example/file?token=abc'"),
            "'https://media.example/file(...)'"
        );
        assert_eq!(
            redact_query_tokens("(https://media.example/file?token=abc)(more)"),
            "(https://media.example/file(...))(more)"
        );
        assert_eq!(
            redact_query_tokens("]https://media.example/file#frag[ok"),
            "]https://media.example/file(...)[ok"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_uses_selected_item_urls_without_re_enumerating_source() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("create selected-item fixture directory");
        let tool = dir.path().join("fake-gallery-dl.sh");
        let log = dir.path().join("argv.log");
        let script = r#"#!/bin/sh
log="@LOG@"
for arg in "$@"; do
    printf '%s\n' "$arg" >> "$log"
done
dest=""
previous=""
after_separator=0
for arg in "$@"; do
    if [ "$previous" = "-D" ]; then dest="$arg"; fi
    if [ "$after_separator" = "1" ]; then
        name="${arg##*/}"
        name="${name%%\?*}"
        : > "$dest/$name"
        printf '%s\n' "@GRAB:$GRAB_GALLERY_EVENT_NONCE:START:$dest/$name"
        printf '%s\n' "@GRAB:$GRAB_GALLERY_EVENT_NONCE:DONE:$dest/$name"
    fi
    if [ "$arg" = "--" ]; then after_separator=1; fi
    previous="$arg"
done
"#
        .replace("@LOG@", &log.display().to_string());
        std::fs::write(&tool, script).expect("write fake gallery-dl");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
            .expect("make fake gallery-dl executable");

        let page_url = "http://127.0.0.1/profile";
        let item_url = "http://127.0.0.1/media/selected.jpg?token=preview";
        let selected_file_hashes = vec![crate::gallery_argv::file_selection_sha256(
            item_url, "selected", "jpg",
        )];
        let job = GalleryJob {
            item_id: 11,
            page_url: page_url.to_string(),
            referer: None,
            title: "Selected".to_string(),
            file_count: Some(1),
            dest_dir: dir.path().to_path_buf(),
            filter: GalleryFilter::All,
            cookies_browser: "none".to_string(),
            login: None,
            speed_limit: None,
            range: Some("2".to_string()),
            selected_file_hashes: Some(selected_file_hashes),
            selected_file_urls: Some(vec![item_url.to_string()]),
            file_rows: Vec::new(),
        };

        let result = run_gallery_download(&job, &tool, None, None, |_| {})
            .await
            .expect("selected item download should complete");
        assert_eq!(result.files_completed, 1);
        assert!(dir.path().join("selected.jpg").is_file());

        let argv = std::fs::read_to_string(&log).expect("read logged argv");
        let argv: Vec<&str> = argv.lines().collect();
        let separator = argv
            .iter()
            .position(|arg| *arg == "--")
            .expect("argv must terminate options with --");
        assert_eq!(
            &argv[separator + 1..],
            [item_url],
            "download must submit the selected item URL, not the source page"
        );
        assert!(
            !argv.contains(&"--range"),
            "an exact item URL needs no positional range: {argv:?}"
        );
        assert!(
            !argv.contains(&"--config-json"),
            "an exact item URL must not re-enumerate with an identity filter: {argv:?}"
        );
        assert!(
            !argv.contains(&page_url),
            "the original source page must not be re-enumerated: {argv:?}"
        );
    }

    #[test]
    fn gallery_job_serializes() {
        // Queue store round-trip. item_id is #[serde(skip)]: restore assigns
        // a fresh id via claim_id, so it round-trips as 0.
        let job = GalleryJob {
            item_id: 42,
            page_url: "https://example.com/gallery".to_string(),
            referer: None,
            title: "Test Gallery".to_string(),
            file_count: Some(10),
            dest_dir: PathBuf::from("/tmp/dest"),
            filter: GalleryFilter::ImagesOnly,
            cookies_browser: "none".to_string(),
            login: None,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            file_rows: Vec::new(),
        };
        let json = serde_json::to_string(&job).unwrap();
        // item_id skipped on serialize.
        assert!(!json.contains("item_id"));
        let back: GalleryJob = serde_json::from_str(&json).unwrap();
        assert_eq!(back.item_id, 0);
        assert_eq!(back.filter, GalleryFilter::ImagesOnly);
        assert_eq!(back.title, "Test Gallery");
        assert_eq!(back.file_count, Some(10));
    }
}
