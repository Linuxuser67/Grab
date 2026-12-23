//! Browser cookies for the direct HTTP engine, extracted via yt-dlp into an in-memory jar.
//! Temp file is owner-only and deleted after parse; values never logged, failures mean no cookies.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[cfg(test)]
use reqwest::cookie::CookieStore as _;

/// Jar reuse TTL: outlives hourly site expiries, yet browser logout takes effect without restart.
const JAR_TTL: Duration = Duration::from_secs(5 * 60);

struct CachedJar {
    /// Netscape export text; a fresh writable Jar is built from it per
    /// attempt, so Set-Cookie during one download never carries into the next.
    text: String,
    at: Instant,
}

fn jar_cache() -> &'static Mutex<std::collections::HashMap<String, CachedJar>> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<String, CachedJar>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Clone a fresh export under the cache lock, then return the text so parsing
/// and jar construction happen after the process-wide mutex has been released.
fn cached_export_text(
    cache: &Mutex<std::collections::HashMap<String, CachedJar>>,
    cookies_browser: &str,
) -> Option<String> {
    crate::runtime::lock_recover(cache)
        .get(cookies_browser)
        .filter(|cached| cached.at.elapsed() < JAR_TTL)
        .map(|cached| cached.text.clone())
}

/// Single-flight lock for one browser spec's export: concurrent attempts
/// queue behind the in-flight export and reuse its snapshot instead of
/// racing their own subprocess reads against each other.
fn export_flight(cookies_browser: &str) -> Arc<tokio::sync::Mutex<()>> {
    static FLIGHTS: OnceLock<
        Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    > = OnceLock::new();
    let flights = FLIGHTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut flights = crate::runtime::lock_recover(flights);
    flights
        .entry(cookies_browser.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// One parsed Netscape line; `None` for comments, blanks and malformed lines.
/// Returns (domain, Set-Cookie value) preserving the browser's scope:
/// host-only cookies (subdomain flag FALSE) omit `Domain`, path and expiry
/// are kept so cookies don't leak to sibling subdomains or paths.
fn parse_netscape_line(line: &str) -> Option<(String, String)> {
    let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut fields = line.split('\t');
    let domain = fields.next()?.trim();
    let subdomain = fields.next()?.trim();
    let path = fields.next()?.trim();
    let secure = fields.next()?.trim();
    let expiry = fields.next()?.trim();
    let name = fields.next()?.trim();
    let value = fields.next()?;
    if domain.is_empty() || name.is_empty() {
        return None;
    }
    // Fields are spliced into `${name}=${value}; Domain=${domain}; Path=${path}`
    // and the domain into `https://{domain}/`: each must stay in its own slot.
    if name.contains('=') || name.contains(';') || path.contains(';') {
        return None;
    }
    // Empty path is allowed (no Path attribute); a present one must be rooted.
    if !path.is_empty() && !path.starts_with('/') {
        return None;
    }
    if [domain, name, path, value]
        .iter()
        .any(|field| field.chars().any(char::is_control))
    {
        return None;
    }
    if url::Host::parse(domain.trim_start_matches('.')).is_err() {
        return None;
    }
    // A Domain cookie scoped to an entire public suffix must not be
    // adopted (parity with extension-cookie intake).
    if crate::net_types::is_public_suffix_domain(domain) {
        return None;
    }
    // Set-Cookie shape; skip `;` values rather than truncating, keep Secure https-only.
    if value.contains(';') {
        return None;
    }
    // Subdomain flag TRUE → Domain cookie (siblings included); FALSE →
    // host-only (omit Domain so it doesn't leak to subdomains).
    let domain_attr = if subdomain.eq_ignore_ascii_case("TRUE") {
        format!("; Domain={domain}")
    } else {
        String::new()
    };
    let path_attr = if path.is_empty() {
        String::new()
    } else {
        format!("; Path={path}")
    };
    let secure_attr = if secure.eq_ignore_ascii_case("TRUE") {
        "; Secure"
    } else {
        ""
    };
    // Expiry 0 = session cookie; otherwise format as an HTTP date.
    // Clamp to year 9999: httpdate panics at/past it, and huge u64s overflow UNIX_EPOCH.
    const MAX_TS: u64 = 253_402_300_799; // 9999-12-31 23:59:59 UTC
    let expires_attr = match expiry.parse::<u64>() {
        Ok(0) | Err(_) => String::new(),
        Ok(ts) => {
            let ts = ts.min(MAX_TS);
            match std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(ts)) {
                Some(t) => format!("; Expires={}", httpdate::fmt_http_date(t)),
                None => String::new(),
            }
        }
    };
    Some((
        domain.to_string(),
        format!("{name}={value}{domain_attr}{path_attr}{secure_attr}{expires_attr}"),
    ))
}

/// URL owning a cookie domain: leading dots are registry noise.
fn url_for_domain(domain: &str) -> Option<url::Url> {
    url::Url::parse(&format!("https://{}/", domain.trim_start_matches('.'))).ok()
}

/// Adopt exported cookies; one bad line can't poison the profile.
pub(crate) fn jar_from_export(text: &str) -> (Arc<reqwest::cookie::Jar>, usize) {
    use reqwest::cookie::CookieStore as _;
    let jar = Arc::new(reqwest::cookie::Jar::default());
    // Accepted candidates in line order, counted once the jar is built so
    // each URL's served header is computed a single time (checking
    // serve-back per line rebuilt it per cookie — O(n^2) on large exports).
    let mut candidates: Vec<(url::Url, String)> = Vec::new();
    for line in text.lines() {
        let Some((domain, cookie)) = parse_netscape_line(line) else {
            continue;
        };
        let Some(url) = url_for_domain(&domain) else {
            continue;
        };
        jar.add_cookie_str(&cookie, &url);
        candidates.push((
            url,
            cookie.split('=').next().unwrap_or_default().to_string(),
        ));
    }
    // add_cookie_str returns () in this reqwest version: a candidate counts
    // only if the jar actually serves its name for that URL.
    let mut served: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    let mut count = 0;
    for (url, name) in &candidates {
        let names = served.entry(url.to_string()).or_insert_with(|| {
            let mut names = std::collections::HashSet::new();
            if let Some(text) = jar
                .cookies(url)
                .and_then(|header| header.to_str().ok().map(str::to_string))
            {
                for pair in text.split(';') {
                    names.insert(
                        pair.trim()
                            .split('=')
                            .next()
                            .unwrap_or_default()
                            .to_string(),
                    );
                }
            }
            names
        });
        if names.contains(name) {
            count += 1;
        }
    }
    (jar, count)
}

/// Sweep cookie files that existed before startup began.
///
/// The caller captures the cutoff before workers or the extension listener can
/// create new files. A delayed blocking-pool sweep therefore cannot delete a
/// cookie jar staged by a cold-start handoff or a worker started meanwhile.
pub(crate) fn sweep_cookie_staging_before(startup_started_at: SystemTime) {
    // Only delete files owned by our uid: /tmp is shared, and another
    // user's grab-cookies-*.txt is not ours to remove.
    #[cfg(unix)]
    let my_uid = crate::download_net::current_uid();
    let owned_by_me = |path: &std::path::Path| -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // symlink_metadata: do not follow symlinks. A symlink-to-own-file
            // would pass a metadata() uid check vacuously, then we'd unlink
            // the link (not the target, but the check is meaningless).
            // Refuse symlinks outright.
            std::fs::symlink_metadata(path)
                .map(|m| !m.is_symlink() && m.uid() == my_uid)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            true
        }
    };
    let existed_before_startup = |path: &std::path::Path| {
        is_owned_cookie_file_older_than(path, startup_started_at, &owned_by_me)
    };
    // Clean the current dir (runtime dir, or cache fallback).
    if let Some(dir) = crate::download_net::cookie_staging_dir()
        && let Ok(entries) = std::fs::read_dir(&dir)
    {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            let name = name.to_str().unwrap_or("");
            // Only our cookie dumps, extension-handoff cookie files (the
            // latter are staged here too), and leaked login configs (only
            // swept under the same owned-by-me + pre-startup guards);
            // never touch anything else.
            if ((name.starts_with("grab-cookies-") && name.ends_with(".txt"))
                || name.starts_with("grab-handoff-cookies-")
                || (name.starts_with("grab-login-")
                    && (name.ends_with(".conf") || name.ends_with(".json"))))
                && existed_before_startup(&entry.path())
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    // One-release migration cleanup for plaintext cookie dumps left by old
    // builds. Unlike the current private staging directory, /tmp is shared:
    // never scan the legacy path unless it is a real directory owned by us.
    let legacy_dir = crate::video::staging_root();
    sweep_legacy_cookie_dumps(&legacy_dir, &existed_before_startup);
}

fn is_owned_cookie_file_older_than(
    path: &Path,
    startup_started_at: SystemTime,
    owned_by_me: &impl Fn(&Path) -> bool,
) -> bool {
    owned_by_me(path)
        && std::fs::symlink_metadata(path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified < startup_started_at)
}

/// Remove stale legacy cookie dumps from a validated directory. Kept separate
/// so the symlink-root refusal is directly regression-tested.
fn sweep_legacy_cookie_dumps(
    dir: &std::path::Path,
    owned_by_me: &impl Fn(&std::path::Path) -> bool,
) {
    if !crate::download_net::validate_secure_dir(dir) {
        tracing::debug!(path = %dir.display(), "refusing unsafe legacy cookie staging directory");
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            let name = name.to_str().unwrap_or("");
            if name.starts_with("grab-cookies-")
                && name.ends_with(".txt")
                && owned_by_me(&entry.path())
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// RAII guard for a staged cookie file. Dropping it deletes the file
/// (ignoring errors). Keeps the guard alive in the spawned future so
/// pause/cancel drops it and never leaks the file.
pub(crate) struct StagedCookies(PathBuf);

impl StagedCookies {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Atomically create an owner-only staging file and immediately return
    /// its RAII owner. Production and cancellation tests share this path so
    /// no await can occur between successful creation and ownership.
    fn create_in(dir: &Path) -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        loop {
            let candidate = dir.join(format!(
                "grab-cookies-{}-{}.txt",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            match options.open(&candidate) {
                Ok(file) => {
                    drop(file);
                    return Ok(Self(candidate));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for StagedCookies {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                // Cookie staging can be dropped on a Tokio worker during
                // success, failure, or cancellation; never unlink there.
                drop(runtime.spawn_blocking(move || std::fs::remove_file(path)));
            }
            Err(_) => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

pub(crate) async fn export_cookies_to_file(
    youtube_bin: &Path,
    cookies_browser: &str,
    page_url: &str,
    timeout: Duration,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) -> Option<StagedCookies> {
    stage_cookie_file(youtube_bin, cookies_browser, page_url, timeout, proxy).await
}

/// Dump one profile's cookies through yt-dlp to a temp file. Its RAII owner
/// unlinks it on every return path, including cancellation during the wait.
async fn export_cookies(
    youtube_bin: &Path,
    cookies_browser: &str,
    page_url: &str,
    timeout: Duration,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) -> Option<String> {
    let staged = stage_cookie_file(youtube_bin, cookies_browser, page_url, timeout, proxy).await?;
    // A full profile dump can be large: read it on the blocking pool, not a worker.
    tokio::fs::read_to_string(staged.path()).await.ok()
}

/// Stage cookies to a secure temp file. The RAII owner is created immediately
/// after atomic creation, before any later await can cancel this future.
async fn stage_cookie_file(
    youtube_bin: &Path,
    cookies_browser: &str,
    page_url: &str,
    timeout: Duration,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) -> Option<StagedCookies> {
    // Runtime readiness is managed by the caller so its deadline can cover
    // Deno provisioning plus this export subprocess.
    let dir = crate::download_net::cookie_staging_dir()?;
    // The helper returns the owner in the same synchronous call that creates
    // the file, so cancellation cannot land in an unguarded gap.
    let staged = match StagedCookies::create_in(&dir) {
        Ok(staged) => staged,
        Err(error) => {
            tracing::warn!(error = %error, "cookie export temp file failed");
            return None;
        }
    };
    let mut cmd = tokio::process::Command::new(youtube_bin);
    cmd.arg("--ignore-config")
        .arg("--no-progress")
        .arg("--cookies")
        .arg(staged.path())
        .arg("--skip-download");
    // Same identity argv as every other yt-dlp spawn (player-client
    // workaround, cookies, `--` URL guard): one helper so flags can't drift.
    // Both cookie sources are intentional here: `--cookies` is this export's
    // output file and `--cookies-from-browser` is what fills it, so this spawn
    // must not use the handoff-aware ytdlp_spawn_identity.
    let identity_args =
        crate::video_tools::ytdlp_identity_args_off_thread(cookies_browser, None, None, page_url)
            .await;
    let guarded_proxy = match crate::video_spawn::guard_untrusted_args(&identity_args) {
        Ok(guarded) => guarded,
        Err(e) => {
            tracing::warn!(error = %e, "refusing cookie export without guarded extractor networking");
            return None;
        }
    };
    // The export spawn honors the attempt's configured proxy like every
    // other yt-dlp spawn (argv before the identity args' `--` separator);
    // the guarded handoff env then overrides it for untrusted hosts.
    cmd.args(crate::video_argv::proxy_cli_args(proxy));
    crate::video_spawn::apply_configured_proxy_env(&mut cmd, proxy);
    cmd.args(&identity_args);
    crate::video_spawn::apply_guarded_proxy_env(&mut cmd, guarded_proxy.as_deref());
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(error = %error, "cookie export process could not start");
            return None;
        }
    };
    let mut group = crate::video_spawn::ProcessGroupGuard::new(&child);
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        // Clean exit: leader reaped, so disarm before post-wait work.
        Ok(Ok(status)) => {
            group.disarm();
            status
        }
        _ => {
            // Timeout/wait failure kills/reaps the child group; staged drops on return.
            crate::video_spawn::reap_child(&mut child, &mut group).await;
            return None;
        }
    };
    if !status.success() {
        tracing::warn!("cookie export failed; continuing without browser cookies");
        return None;
    }
    Some(staged)
}

#[cfg(test)]
mod cached_cookie_export_tests {
    use super::{CachedJar, JAR_TTL, cached_export_text};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Instant;

    #[test]
    fn cached_export_snapshot_releases_the_mutex_before_parsing() {
        let cache = Mutex::new(HashMap::from([(
            "firefox".to_string(),
            CachedJar {
                text: "# Netscape HTTP Cookie File\n".to_string(),
                at: Instant::now(),
            },
        )]));

        let snapshot = cached_export_text(&cache, "firefox");

        assert_eq!(snapshot.as_deref(), Some("# Netscape HTTP Cookie File\n"));
        assert!(
            cache.try_lock().is_ok(),
            "the process-wide cache mutex must be released before the caller parses the snapshot"
        );
        assert!(JAR_TTL > std::time::Duration::ZERO);
    }
}

/// Cookie jar for one browser spec, cached briefly; `None` means plain requests.
/// The jar is built fresh from the cached export text on each call, so it is
/// writable per attempt: Set-Cookie during a download stays in that attempt's
/// jar and never carries into the next download.
pub(crate) async fn jar_for_browser(
    cookies_browser: &str,
    youtube_bin: &Path,
    page_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) -> Option<Arc<reqwest::cookie::Jar>> {
    if cookies_browser.is_empty() || cookies_browser == "none" {
        return None;
    }
    if let Some(export_text) = cached_export_text(jar_cache(), cookies_browser) {
        let (jar, _) = jar_from_export(&export_text);
        return Some(jar);
    }
    // Validated here (not inside the exporter) so an unknown browser still
    // fails closed instead of exporting with no --cookies-from-browser.
    crate::video_tools::cookies_browser_spec(cookies_browser)?;
    // Single-flight per spec: wait for any in-flight export, then reuse
    // its snapshot when it landed fresh instead of exporting again.
    let flight = export_flight(cookies_browser);
    let _flight_guard = flight.lock().await;
    if let Some(export_text) = cached_export_text(jar_cache(), cookies_browser) {
        let (jar, _) = jar_from_export(&export_text);
        return Some(jar);
    }
    // Stamp the export start: a fresher entry that lands while this export
    // runs (e.g. after a browser logout) must not be overwritten by this
    // slower, older snapshot, and this snapshot's TTL runs from its start.
    let export_started_at = Instant::now();
    let text = export_cookies(
        youtube_bin,
        cookies_browser,
        page_url,
        Duration::from_secs(120),
        proxy,
    )
    .await?;
    let (jar, count) = jar_from_export(&text);
    tracing::debug!(cookies = count, "exported browser cookies");
    let fresher_export = {
        let mut cache = crate::runtime::lock_recover(jar_cache());
        if let Some(existing) = cache.get(cookies_browser)
            && existing.at > export_started_at
        {
            Some(existing.text.clone())
        } else {
            cache.insert(
                cookies_browser.to_string(),
                CachedJar {
                    text,
                    at: export_started_at,
                },
            );
            None
        }
    };
    if let Some(export_text) = fresher_export {
        let (fresh_jar, _) = jar_from_export(&export_text);
        return Some(fresh_jar);
    }
    // Empty jar is valid (logged-out profile): send no Cookie header.
    Some(jar)
}

/// `Cookie` value for one URL, if the jar holds anything in scope.
/// Test-only: production sends cookies through the client's cookie provider.
#[cfg(test)]
pub(crate) fn cookie_header_for(
    jar: &reqwest::cookie::Jar,
    url: &str,
) -> Option<reqwest::header::HeaderValue> {
    let parsed: url::Url = url.parse().ok()?;
    jar.cookies(&parsed)
}

#[cfg(test)]
mod tests {
    use super::{
        StagedCookies, is_owned_cookie_file_older_than, parse_netscape_line,
        sweep_legacy_cookie_dumps,
    };
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    #[cfg(unix)]
    #[test]
    fn legacy_cookie_sweep_refuses_symlinked_root() {
        use std::os::unix::fs::symlink;

        let unique = format!(
            "grab-cookie-sweep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let base = std::env::temp_dir().join(unique);
        let target = base.join("target");
        let link = base.join("legacy-root");
        std::fs::create_dir_all(&target).unwrap();
        let stale_cookie = target.join("grab-cookies-old.txt");
        std::fs::write(&stale_cookie, "secret cookie data").unwrap();
        symlink(&target, &link).unwrap();

        sweep_legacy_cookie_dumps(&link, &|_| true);

        assert!(
            stale_cookie.exists(),
            "a symlink target must not be scanned or modified"
        );
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn staged_cookies_drop_deletes_file() {
        // Create a temp file, wrap it, drop the guard: file must be gone.
        // Mutation: Drop does nothing → file still exists → assertion fails.
        let path = std::env::temp_dir().join(format!(
            "grab-test-staged-{}.txt",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "test").unwrap();
        assert!(path.exists());
        {
            let guard = StagedCookies(path.clone());
            assert_eq!(guard.path(), path.as_path());
            // guard drops here
        }
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn cancelling_cookie_export_drops_staged_plaintext_file() {
        let dir = std::env::temp_dir().join(format!(
            "grab-cancelled-cookie-export-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let staged = StagedCookies::create_in(&dir).unwrap();
        let path = staged.path().to_path_buf();
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let task = tokio::spawn(async move {
            let _staged = staged;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelling an export must unlink its staged file");
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn netscape_host_only_omits_domain() {
        // subdomain FALSE → host-only: no Domain attribute, so the cookie
        // must not leak to sibling subdomains.
        // Mutation: always emit Domain → this assertion fails.
        let line = "example.com\tFALSE\t/\tTRUE\t1893456000\tsid\tabc123";
        let (domain, cookie) = parse_netscape_line(line).unwrap();
        assert_eq!(domain, "example.com");
        assert!(
            !cookie.contains("Domain="),
            "host-only must omit Domain: {cookie}"
        );
        assert!(cookie.contains("Path=/"), "path kept: {cookie}");
        assert!(cookie.contains("Secure"), "secure kept: {cookie}");
        assert!(cookie.contains("Expires="), "expiry kept: {cookie}");
    }

    #[test]
    fn netscape_preserves_whitespace_in_cookie_values() {
        // Values are passed through verbatim: spaces can legitimately be
        // part of a cookie value and must not be trimmed.
        let line = "example.com\tFALSE\t/\tFALSE\t0\tsid\t a b ";
        let (_, cookie) = parse_netscape_line(line).unwrap();
        assert_eq!(cookie, "sid= a b ; Path=/");
    }

    #[test]
    fn netscape_domain_keeps_domain() {
        // subdomain TRUE → Domain cookie: Domain attribute present.
        let line = ".example.com\tTRUE\t/\tFALSE\t1893456000\tsid\tabc123";
        let (_, cookie) = parse_netscape_line(line).unwrap();
        assert!(
            cookie.contains("Domain=.example.com"),
            "domain kept: {cookie}"
        );
        assert!(
            !cookie.contains("Secure"),
            "non-secure omits Secure: {cookie}"
        );
    }

    #[test]
    fn netscape_single_label_host_domain_is_adopted() {
        // Unlisted single-label hosts (localhost, intranet names) are
        // treated as suffixes by the prevailing-rule fallback, but they
        // are hosts: their cookies must survive import.
        for line in [
            "localhost\tFALSE\t/\tFALSE\t0\tsid\tabc123",
            ".localhost\tTRUE\t/\tFALSE\t0\tsid\tabc123",
        ] {
            assert!(
                parse_netscape_line(line).is_some(),
                "single-label host domain must parse: {line:?}"
            );
        }
    }

    #[test]
    fn netscape_public_suffix_domain_is_rejected() {
        // A Domain cookie scoped to an entire public suffix must not
        // be adopted from browser-cookie imports (extension cookies
        // already reject these via the PSL check).
        for line in [
            ".co.uk\tTRUE\t/\tFALSE\t1893456000\tsid\tabc123",
            ".com\tTRUE\t/\tFALSE\t1893456000\tsid\tabc123",
        ] {
            assert!(
                parse_netscape_line(line).is_none(),
                "public-suffix domain must be rejected: {line:?}"
            );
        }
    }

    #[test]
    fn netscape_session_cookie_omits_expires() {
        // Expiry 0 = session cookie: no Expires attribute.
        let line = "example.com\tFALSE\t/\tFALSE\t0\tsid\tabc123";
        let (_, cookie) = parse_netscape_line(line).unwrap();
        assert!(
            !cookie.contains("Expires="),
            "session omits Expires: {cookie}"
        );
    }

    #[test]
    fn netscape_path_scoped() {
        // Non-root path is preserved.
        let line = "example.com\tFALSE\t/api\tFALSE\t0\ttok\txyz";
        let (_, cookie) = parse_netscape_line(line).unwrap();
        assert!(cookie.contains("Path=/api"), "path kept: {cookie}");
    }

    #[test]
    fn netscape_rejects_domain_that_is_not_a_host() {
        // Domain is spliced into `https://{domain}/` and into Domain=: only a
        // bare URL host is safe. Mutation: drop the Host validation → parses.
        for domain in ["not a host", "example.com/evil", "example.com:8080"] {
            let line = format!("{domain}\tFALSE\t/\tFALSE\t0\tsid\tabc123");
            assert!(
                parse_netscape_line(&line).is_none(),
                "must reject non-host domain: {domain}"
            );
        }
    }

    #[test]
    fn netscape_accepts_leading_dot_domain() {
        // Domain cookies export as `.example.com`; validation trims the dot
        // like url_for_domain does, so this must still parse.
        let line = ".example.com\tTRUE\t/\tFALSE\t0\tsid\tabc123";
        assert!(parse_netscape_line(line).is_some());
    }

    #[test]
    fn netscape_rejects_path_that_cannot_be_a_path_attr() {
        // Path is emitted verbatim as `; Path=...`: no leading slash or an
        // embedded `;` would escape the cookie's scope or inject an attribute.
        for path in ["api", "/; Domain=evil.example"] {
            let line = format!("example.com\tFALSE\t{path}\tFALSE\t0\tsid\tabc123");
            assert!(
                parse_netscape_line(&line).is_none(),
                "must reject unsafe path: {path}"
            );
        }
    }

    #[test]
    fn netscape_rejects_cookie_name_with_separators() {
        // `name=value` is concatenated: `=`/`;` in the name would forge or
        // split the pair.
        for name in ["na=me", "na;me"] {
            let line = format!("example.com\tFALSE\t/\tFALSE\t0\t{name}\tabc123");
            assert!(
                parse_netscape_line(&line).is_none(),
                "must reject unsafe cookie name: {name}"
            );
        }
    }

    #[test]
    fn netscape_empty_path_omits_path_attr() {
        // Empty path = "no Path attribute" (old behavior): the jar then
        // defaults to the directory of `https://{domain}/`, i.e. "/".
        // Mutation: reject empty paths → None.
        let line = "example.com\tFALSE\t\tFALSE\t0\tsid\tabc123";
        let (_, cookie) = parse_netscape_line(line).unwrap();
        assert!(
            !cookie.contains("Path="),
            "empty path must omit Path: {cookie}"
        );
    }

    #[test]
    fn netscape_rejects_control_characters() {
        // Set-Cookie is a header value: CR/LF/NUL and friends must not pass.
        let lines = [
            "example.com\tFALSE\t/\tFALSE\t0\tsid\tabc\rdef",
            "example.com\tFALSE\t/\tFALSE\t0\tsi\u{1}d\tabc123",
            "example.com\tFALSE\t/\u{1}api\tFALSE\t0\tsid\tabc123",
            "exam\u{1}ple.com\tFALSE\t/\tFALSE\t0\tsid\tabc123",
        ];
        for line in lines {
            assert!(
                parse_netscape_line(line).is_none(),
                "must reject control chars: {line:?}"
            );
        }
    }

    #[test]
    fn huge_expiry_does_not_panic() {
        // Expiry u64::MAX would overflow UNIX_EPOCH + Duration: the clamp to
        // 9999-12-31 must prevent the panic. Mutation: remove the .min(MAX_TS)
        // → this test panics.
        let line = "example.com\tFALSE\t/\tTRUE\t18446744073709551615\tsid\tabc123";
        let (domain, cookie) = parse_netscape_line(line).unwrap();
        assert_eq!(domain, "example.com");
        // Clamped to 9999-12-31, not panicked.
        assert!(
            cookie.contains("Expires="),
            "expected Expires attr: {cookie}"
        );
        assert!(
            cookie.contains("9999"),
            "expected clamped to 9999: {cookie}"
        );
    }

    #[test]
    fn startup_cutoff_preserves_cookie_files_created_after_start() {
        let dir = tempfile::tempdir().expect("temporary cookie directory");
        let path = dir.path().join("grab-handoff-cookies-test");
        std::fs::write(&path, "fixture").expect("write cookie fixture");
        let before_creation = SystemTime::now() - Duration::from_secs(1);
        let owned = |_: &Path| true;

        assert!(!is_owned_cookie_file_older_than(
            &path,
            before_creation,
            &owned
        ));

        let after_creation = SystemTime::now() + Duration::from_secs(1);
        assert!(is_owned_cookie_file_older_than(
            &path,
            after_creation,
            &owned
        ));
    }

    #[cfg(unix)]
    #[test]
    fn cookie_export_spawn_uses_configured_proxy() {
        use super::{jar_cache, jar_for_browser};
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("fake-ytdlp-proxy");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
printf 'argv:%s\n' "$*" > "$(dirname "$0")/export.log"
printf 'env:%s\n' "$HTTP_PROXY" >> "$(dirname "$0")/export.log"
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "--cookies" ]; then out="$a"; fi
    prev="$a"
done
printf '.example.com\tTRUE\t/\tFALSE\t9999999999\tsid\tabc123\n' > "$out"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::runtime::lock_recover(jar_cache()).clear();

        let proxy = crate::net_types::ResolvedProxy {
            proxies: Vec::new(),
            cli_url: "http://127.0.0.1:43123".to_string(),
            no_proxy_env: "localhost".to_string(),
        };
        let jar = crate::runtime::tokio_rt()
            .block_on(jar_for_browser(
                "firefox",
                &bin,
                "https://example.com/v",
                Some(&proxy),
            ))
            .expect("exported jar");
        assert!(
            super::cookie_header_for(&jar, "https://example.com/v").is_some(),
            "exported cookie reaches the jar"
        );
        let log = std::fs::read_to_string(dir.path().join("export.log")).unwrap();
        assert!(
            log.contains("--proxy http://127.0.0.1:43123"),
            "export spawn must carry the configured --proxy: {log}"
        );
        assert!(
            log.contains("env:http://127.0.0.1:43123"),
            "export spawn must carry the configured proxy env: {log}"
        );
        crate::runtime::lock_recover(jar_cache()).clear();
    }

    #[cfg(unix)]
    #[test]
    fn slow_cookie_export_does_not_overwrite_fresher_cache_entry() {
        use super::{CachedJar, jar_cache, jar_for_browser};
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("fake-ytdlp-slow");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
sleep 1
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "--cookies" ]; then out="$a"; fi
    prev="$a"
done
printf '.example.com\tTRUE\t/\tFALSE\t9999999999\tsid\tstale\n' > "$out"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::runtime::lock_recover(jar_cache()).clear();

        let export_bin = bin.clone();
        let jar = crate::runtime::tokio_rt()
            .block_on(async move {
                let task = tokio::spawn(async move {
                    jar_for_browser("firefox", &export_bin, "https://example.com/v", None).await
                });
                tokio::time::sleep(Duration::from_millis(200)).await;
                // A concurrent attempt exported after a browser logout and
                // cached its fresher snapshot while this export still ran.
                crate::runtime::lock_recover(jar_cache()).insert(
                    "firefox".to_string(),
                    CachedJar {
                        text: ".example.com\tTRUE\t/\tFALSE\t9999999999\tsid\tfresh\n".to_string(),
                        at: std::time::Instant::now(),
                    },
                );
                task.await.expect("export task")
            })
            .expect("jar returned");
        assert_eq!(
            super::cookie_header_for(&jar, "https://example.com/v")
                .map(|value| value.to_str().unwrap_or_default().to_string()),
            Some("sid=fresh".to_string()),
            "the fresher cached snapshot wins over the slow stale export"
        );
        let cached = crate::runtime::lock_recover(jar_cache())
            .get("firefox")
            .map(|entry| entry.text.clone())
            .unwrap_or_default();
        crate::runtime::lock_recover(jar_cache()).clear();
        assert!(
            cached.contains("fresh"),
            "fresher cache entry must survive the slow insert: {cached}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_cookie_exports_for_one_spec_run_single_flight() {
        use super::{jar_cache, jar_for_browser};
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("fake-ytdlp-counting");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
echo run >> "$(dirname "$0")/count.log"
sleep 1
out=""
prev=""
for a in "$@"; do
    if [ "$prev" = "--cookies" ]; then out="$a"; fi
    prev="$a"
done
printf '.example.com\tTRUE\t/\tFALSE\t9999999999\tsid\tabc123\n' > "$out"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::runtime::lock_recover(jar_cache()).clear();

        let bin_a = bin.clone();
        let bin_b = bin.clone();
        let (jar_a, jar_b) = crate::runtime::tokio_rt().block_on(async move {
            tokio::join!(
                jar_for_browser("firefox", &bin_a, "https://example.com/v", None),
                jar_for_browser("firefox", &bin_b, "https://example.com/v", None),
            )
        });
        assert!(
            jar_a.is_some() && jar_b.is_some(),
            "both attempts get a jar"
        );
        let runs = std::fs::read_to_string(dir.path().join("count.log"))
            .unwrap_or_default()
            .lines()
            .count();
        crate::runtime::lock_recover(jar_cache()).clear();
        assert_eq!(
            runs, 1,
            "concurrent exports for one spec must single-flight into one subprocess run"
        );
    }
}
