//! gallery-dl argv builders: pure functions for download and count commands.
//!
//! All argv construction is pure (no I/O) for testability. The caller spawns
//! the process and parses output via [`gallery_progress`](crate::gallery_progress).

use std::path::{Path, PathBuf};

/// Instagram request throttling args: gallery-dl recommends 3s between
/// requests to avoid rate-limiting and temporary IP blocks.
/// `include_download_sleep`: also add `--sleep 1.5` (delay before each file
/// download). Only meaningful for actual downloads, not probes/counts.
pub fn instagram_throttle_args(url: &str, include_download_sleep: bool) -> Vec<String> {
    if is_instagram_url(url) {
        let mut args = vec!["--sleep-request".to_string(), "3".to_string()];
        if include_download_sleep {
            args.push("--sleep".to_string());
            args.push("1.5".to_string());
        }
        args
    } else {
        Vec::new()
    }
}

/// Video extensions recognized for gallery classification and filtering.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "webm", "mov", "mkv", "m4v", "avi", "ts", "flv", "wmv", "mpg", "mpeg", "3gp", "3g2",
    "ogv", "m2ts", "mts", "asf", "f4v",
];

/// Image extensions recognized for gallery classification and filtering.
pub const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "webp", "gif", "avif", "bmp", "svg", "tiff", "tif",
    "heic", "heif",
];

/// Filters for the gallery download (user's Images/Videos/All picker).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize)]
pub enum GalleryFilter {
    #[default]
    All,
    ImagesOnly,
    VideosOnly,
}

impl<'de> serde::Deserialize<'de> for GalleryFilter {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "ImagesOnly" => Ok(GalleryFilter::ImagesOnly),
            "VideosOnly" => Ok(GalleryFilter::VideosOnly),
            // Unknown (or "All") → All. A bad filter value must not
            // quarantine the queue entry.
            _ => Ok(GalleryFilter::All),
        }
    }
}

impl GalleryFilter {
    /// gallery-dl filter shared by preview, enumeration, and download so
    /// picker indices stay aligned. Every mode excludes metadata-only avatars.
    pub fn to_filter_expr(self) -> String {
        const DOWNLOADABLE_TYPE: &str = "type != 'avatar'";

        fn extension_expr(exts: &[&str]) -> String {
            let list = exts
                .iter()
                .map(|extension| format!("'{extension}'"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("extension.lower() in ({list})")
        }

        match self {
            Self::All => DOWNLOADABLE_TYPE.to_string(),
            Self::ImagesOnly => format!(
                "{} and {DOWNLOADABLE_TYPE}",
                extension_expr(IMAGE_EXTENSIONS)
            ),
            Self::VideosOnly => format!(
                "{} and {DOWNLOADABLE_TYPE}",
                extension_expr(VIDEO_EXTENSIONS)
            ),
        }
    }
}

/// Build the gallery-dl download argv.
///
/// - `-D`: exact destination directory (not `-d`, which nests under base-directory)
/// - `-f '/O'`: original filenames (not extractor-specific templates)
/// - `extractor.directory=[]`: flat output (no category/subcategory nesting)
/// - `extractor.cookies-update=false`: don't mutate Grab's staged cookies
/// - `downloader.http.progress=0.5`: emit per-file progress to stderr
/// - `output.progress=false`: disable multi-URL progress indicator
/// - custom `output.mode`: emit tagged start/success/skip paths and
///   parseable per-file progress; the runner merges both streams in order
///
/// Build a gallery-dl `--range` spec from 0-based selected indices.
/// gallery-dl uses 1-based indices; consecutive runs compress to `a-b`.
/// Empty input returns `None` (caller should reject empty selections).
/// Example: [0, 1, 2, 4, 6, 7] -> "1-3,5,7-8".
pub fn range_spec(selected: &[usize]) -> Option<String> {
    if selected.is_empty() {
        return None;
    }
    let mut sorted: Vec<usize> = selected.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts = Vec::new();
    let mut run_start = sorted[0];
    let mut run_end = sorted[0];
    for &i in &sorted[1..] {
        if i == run_end + 1 {
            run_end = i;
        } else {
            parts.push(format_range(run_start, run_end));
            run_start = i;
            run_end = i;
        }
    }
    parts.push(format_range(run_start, run_end));
    Some(parts.join(","))
}

/// Format one 0-based inclusive run as a 1-based gallery-dl range.
fn format_range(start: usize, end: usize) -> String {
    // gallery-dl indices are 1-based.
    let s = start + 1;
    let e = end + 1;
    if s == e {
        s.to_string()
    } else {
        format!("{s}-{e}")
    }
}

/// Whether an enumerated gallery item carries a usable direct HTTP(S) URL.
pub(crate) fn usable_gallery_item_url(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return false;
    }
    url::Url::parse(url).ok().is_some_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
    })
}

/// Selected item URLs when the selection carries at least one row and every
/// row has a usable direct HTTP(S) URL; otherwise `None` falls back to the
/// original page's range/identity path.
pub(crate) fn usable_selected_item_urls(urls: Option<&[String]>) -> Option<&[String]> {
    urls.filter(|urls| !urls.is_empty() && urls.iter().all(|url| usable_gallery_item_url(url)))
}

/// Runtime options that affect one gallery-dl command's download behavior.
pub(crate) struct GalleryDownloadOptions<'a> {
    pub filter: GalleryFilter,
    pub speed_limit: Option<u64>,
    pub range: Option<&'a str>,
    pub selected_file_hashes: Option<&'a [String]>,
    pub selected_file_urls: Option<&'a [String]>,
    pub proxy: Option<&'a crate::net_types::ResolvedProxy>,
    pub event_nonce: &'a str,
    pub login_config: Option<&'a Path>,
}

/// Build gallery-dl's source headers for extractors, HTTP downloads and ytdl delegation.
#[must_use]
pub(crate) fn source_context_cli_args(
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> Vec<String> {
    let Some(referer) = crate::referrer::origin_for_target(referer_context) else {
        return Vec::new();
    };
    // gallery-dl documents extractor-wide defaults with the `extractor.*`
    // notation, but its CLI config lookup walks the `extractor` node and
    // then the concrete category/subcategory. The literal "*" node is never
    // visited, so use the root extractor defaults here.
    let mut args = vec!["-o".to_string(), format!("extractor.referer={referer}")];
    // gallery-dl delegates to yt-dlp and needs the same Origin rule as the
    // standalone yt-dlp argv, which keeps the Origin on a same-origin handoff.
    if let Some(origin) = crate::referrer::ytdlp_origin_for_target(referer_context) {
        args.extend([
            "-o".to_string(),
            format!("extractor.headers.Origin={origin}"),
            "-o".to_string(),
            format!("downloader.http.headers.Origin={origin}"),
            // gallery-dl embeds YoutubeDL separately for ytdl extraction and
            // delegated downloads; those clients do not inherit the HTTP
            // extractor/downloader header maps above.
            "-o".to_string(),
            format!("extractor.ytdl.raw-options.http_headers.Origin={origin}"),
            "-o".to_string(),
            format!("downloader.ytdl.raw-options.http_headers.Origin={origin}"),
        ]);
    }
    args
}

pub fn download_argv(
    tool: &Path,
    url: &str,
    dest_dir: &Path,
    cookies_file: Option<&Path>,
    user_agent: Option<&str>,
    options: GalleryDownloadOptions<'_>,
) -> Vec<String> {
    let GalleryDownloadOptions {
        filter,
        speed_limit,
        range,
        selected_file_hashes,
        selected_file_urls,
        proxy,
        event_nonce,
        login_config,
    } = options;
    let selected_file_urls = usable_selected_item_urls(selected_file_urls);
    let picker_selection = selected_file_hashes.is_some() || selected_file_urls.is_some();
    let mut argv = vec![
        tool.to_string_lossy().to_string(),
        "--config-ignore".to_string(),
        "-D".to_string(),
        dest_dir.to_string_lossy().to_string(),
        "-f".to_string(),
        "/O".to_string(),
        "-o".to_string(),
        "extractor.directory=[]".to_string(),
        "-o".to_string(),
        "extractor.cookies-update=false".to_string(),
        "-o".to_string(),
        "downloader.http.progress=0.5".to_string(),
        "-o".to_string(),
        "output.progress=false".to_string(),
        "-o".to_string(),
        "output.shorten=false".to_string(),
        "-o".to_string(),
        // All three path templates are required by gallery-dl's CustomOutput.
        // Omitting one triggers AttributeError in output.py _make_func.
        // Lifecycle markers are scoped to this invocation to avoid parsing log text as events.
        format!(
            "output.mode={}",
            serde_json::json!({
                "start": format!("@GRAB:{event_nonce}:START:{{}}\n"),
                "success": format!("@GRAB:{event_nonce}:DONE:{{}}\n"),
                "skip": format!("@GRAB:{event_nonce}:SKIP:{{}}\n"),
                "progress": format!("@GRAB:{event_nonce}:PROGRESS:?\n"),
                "progress-total": format!("@GRAB:{event_nonce}:PROGRESS:{{3}}%\n"),
            })
        ),
    ];
    if let Some(cookies) = cookies_file {
        argv.push("-C".to_string());
        argv.push(cookies.to_string_lossy().to_string());
    }
    if let Some(ua) = user_agent {
        argv.push("--user-agent".to_string());
        argv.push(ua.to_string());
    }
    // A picker submits exact item URLs or stable file identities; either
    // replaces both the shared type filter and positional range.
    if !picker_selection {
        push_filter(&mut argv, filter);
    }
    if let Some(limit) = speed_limit {
        argv.push("-r".to_string());
        argv.push(limit.to_string());
    }
    // Legacy queue entries still use --range; picker entries submit exact
    // item URLs or filter by identity instead.
    if !picker_selection && let Some(spec) = range {
        argv.push("--range".to_string());
        argv.push(spec.to_string());
    }
    // Instagram rate-limits aggressively: throttle requests.
    argv.extend(instagram_throttle_args(url, true));
    argv.extend(crate::video_argv::proxy_cli_args(proxy));
    argv.extend(crate::download_auth::gallery_config_args(login_config));
    // Guarded browser handoffs reject configured proxies rather than bypassing public-address checks.
    // `--` guards against URLs starting with `-` being parsed as options.
    argv.push("--".to_string());
    if let Some(urls) = selected_file_urls {
        argv.extend(urls.iter().cloned());
    } else {
        argv.push(url.to_string());
    }
    argv
}

/// Whether a URL is Instagram (rate-limited; skip extra enumerations).
pub fn is_instagram_url(url: &str) -> bool {
    let host = crate::video_probe::page_host(url);
    host == "instagram.com" || host.ends_with(".instagram.com")
}

/// Build cookie arguments for gallery-dl. A private handoff jar takes precedence
/// over browser-profile access; otherwise gallery-dl reads the selected profile.
pub(crate) fn cookie_source_args(
    cookies_file: Option<&Path>,
    cookies_browser: Option<&str>,
) -> Vec<String> {
    if let Some(cookies) = cookies_file {
        return vec!["-C".into(), cookies.to_string_lossy().into_owned()];
    }
    match cookies_browser.filter(|browser| !browser.is_empty() && *browser != "none") {
        Some(browser) => vec!["--cookies-from-browser".into(), browser.to_string()],
        None => Vec::new(),
    }
}

/// SHA-256 fingerprint for one gallery file, stable across signed-query refreshes.
pub(crate) fn file_selection_sha256(url: &str, filename: &str, extension: &str) -> String {
    use sha2::Digest as _;

    let parsed = url::Url::parse(url).ok();
    // The same gallery file can move between CDN hosts. Keep identity tied
    // to the stable resource path/query and its file metadata, not the host.
    let path = parsed.as_ref().map_or(url, |parsed| parsed.path());
    let mut query = parsed
        .as_ref()
        .and_then(|parsed| parsed.query())
        .unwrap_or("")
        .split('&')
        .filter(|part| !part.is_empty() && !is_ephemeral_gallery_query_parameter(part))
        .collect::<Vec<_>>();
    query.sort_unstable();
    let query = query.join("&");
    // Probe JSON may return the display filename with its extension, while
    // gallery-dl's file-filter metadata separates the stem and extension.
    // Derive the extension if older extractors omit it from probe JSON.
    let mut filename = filename;
    let mut extension = extension.to_ascii_lowercase();
    if let Some((stem, suffix)) = filename.rsplit_once('.') {
        if extension.is_empty() {
            filename = stem;
            extension = suffix.to_ascii_lowercase();
        } else if suffix.eq_ignore_ascii_case(&extension) {
            filename = stem;
        }
    }
    let identity = format!("{path}\0{query}\0{filename}\0{extension}");
    let digest = sha2::Sha256::digest(identity.as_bytes());

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hash = String::with_capacity(64);
    for byte in digest {
        hash.push(char::from(HEX[(byte >> 4) as usize]));
        hash.push(char::from(HEX[(byte & 0x0f) as usize]));
    }
    hash
}

/// Whether a URL query parameter is an expiring or authentication signature.
fn is_ephemeral_gallery_query_parameter(part: &str) -> bool {
    let key = part
        .split_once('=')
        .map_or(part, |(key, _)| key)
        .to_ascii_lowercase();
    matches!(
        key.as_str(),
        "access_token"
            | "auth"
            | "authorization"
            | "awsaccesskeyid"
            | "exp"
            | "expire"
            | "expires"
            | "expiry"
            | "googleaccessid"
            | "hdnea"
            | "hmac"
            | "jwt"
            | "key-pair-id"
            | "policy"
            | "se"
            | "sig"
            | "sign"
            | "signature"
            | "sp"
            | "sr"
            | "st"
            | "sv"
            | "token"
            | "x-expires"
            | "x-signature"
            | "x-tt-sig"
            | "x-tt-token"
    ) || key.starts_with("x-amz-")
        || key.starts_with("x-goog-")
        || key.starts_with("x-ms-")
}

/// Whether a stored gallery identity has the expected lowercase SHA-256 shape.
pub(crate) fn valid_file_url_sha256(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Build a global gallery-dl file filter from opaque media identities.
pub(crate) fn selection_filter_config(
    filter: GalleryFilter,
    selected_file_hashes: &[String],
) -> serde_json::Value {
    let hashes = selected_file_hashes
        .iter()
        .map(|hash| format!("'{hash}'"))
        .collect::<Vec<_>>()
        .join(", ");
    serde_json::json!({
        "extractor": {
            "metadata-url": "_url"
        },
        "file-filter": [
            filter.to_filter_expr(),
            format!(
                "std.hashlib.sha256((urlsplit(_url).path + '\\0' + '&'.join(sorted(part for part in urlsplit(_url).query.split('&') if part and part.partition('=')[0].lower() not in ('access_token', 'auth', 'authorization', 'awsaccesskeyid', 'exp', 'expire', 'expires', 'expiry', 'googleaccessid', 'hdnea', 'hmac', 'jwt', 'key-pair-id', 'policy', 'se', 'sig', 'sign', 'signature', 'sp', 'sr', 'st', 'sv', 'token', 'x-expires', 'x-signature', 'x-tt-sig', 'x-tt-token') and not part.partition('=')[0].lower().startswith(('x-amz-', 'x-goog-', 'x-ms-')))) + '\\0' + filename + '\\0' + extension.lower()).encode()).hexdigest() in {{{hashes}}}"
            )
        ]
    })
}

/// Append the shared downloadable-file filter for the selected gallery mode.
pub(crate) fn push_filter(argv: &mut Vec<String>, filter: GalleryFilter) {
    argv.push("--filter".to_string());
    argv.push(filter.to_filter_expr());
}

/// Resolve the gallery-dl binary path, or the install error message.
/// Used by the card to decide between "probe" and "install prompt".
pub fn resolve_tool() -> Result<PathBuf, String> {
    crate::gallery_tools::resolve_gallerydl().map_err(|e| e.to_string())
}

/// Persisted UI state for one file handled by a gallery-dl process.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GalleryFileState {
    /// Exact output path announced by gallery-dl.
    pub path: String,
    pub status: crate::download_store::DownloadStatus,
    #[serde(default)]
    pub progress: f64,
}

/// Upper bound on gallery file rows retained per collection, applied at
/// queue restore (truncation) and live append (creation stop).
pub(crate) const MAX_GALLERY_FILE_ROWS: usize = 10_000;
/// Maximum stable file identities retained by a gallery picker job.
pub(crate) const MAX_STORED_GALLERY_SELECTED_FILES: usize = 100_000;
/// Bounds for restored selection/caption lists, mirroring the row cap.
pub(crate) const MAX_STORED_SELECTED_FILES: usize = 10_000;
pub(crate) const MAX_STORED_CAPTION_SIDECARS: usize = 1_000;

mod selected_file_hashes_serde {
    use serde::de::{self, SeqAccess, Visitor};
    use serde::{Deserialize, Deserializer};

    struct BoundedHashes(Vec<String>);

    impl<'de> Deserialize<'de> for BoundedHashes {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct BoundedHashesVisitor;

            impl<'de> Visitor<'de> for BoundedHashesVisitor {
                type Value = BoundedHashes;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    write!(
                        formatter,
                        "a sequence of at most {} selected-file hashes",
                        super::MAX_STORED_GALLERY_SELECTED_FILES
                    )
                }

                fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
                where
                    A: SeqAccess<'de>,
                {
                    let capacity = sequence
                        .size_hint()
                        .unwrap_or(0)
                        .min(super::MAX_STORED_GALLERY_SELECTED_FILES);
                    let mut hashes = Vec::with_capacity(capacity);
                    while let Some(hash) = sequence.next_element::<String>()? {
                        if hashes.len() == super::MAX_STORED_GALLERY_SELECTED_FILES {
                            return Err(de::Error::invalid_length(hashes.len() + 1, &self));
                        }
                        hashes.push(hash);
                    }
                    Ok(BoundedHashes(hashes))
                }
            }

            deserializer.deserialize_seq(BoundedHashesVisitor)
        }
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<BoundedHashes>::deserialize(deserializer)
            .map(|hashes| hashes.map(|hashes| hashes.0))
    }
}

/// Inputs for one gallery-dl process and its expandable collection UI.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GalleryJob {
    /// Manager id; skipped on serialize (restore assigns a fresh id via claim_id).
    #[serde(skip, default)]
    pub item_id: u64,
    pub page_url: String,
    /// Browser-provided source page for gallery-dl HTTP requests.
    #[serde(default)]
    pub referer: Option<String>,
    /// Display title for the queue row (from probe metadata).
    pub title: String,
    /// Exact filtered count from a complete preview/selection or completed download.
    pub file_count: Option<u32>,
    pub dest_dir: PathBuf,
    pub filter: GalleryFilter,
    /// Browser spec for cookies (e.g. "chrome", "firefox", "none").
    /// Resolved to a staged file at spawn time (not enqueue time);
    /// the staged file is ephemeral.
    pub cookies_browser: String,
    /// Session-only login credentials from the add card's sign-in rows. Skipped
    /// on serialize: queue files are plaintext and must never carry a
    /// password; a restored job retries anonymously.
    #[serde(skip, default)]
    pub login: Option<crate::download_auth::LoginCredentials>,
    /// Per-download speed cap in bytes/sec (`-r`/`--limit-rate`); `None` = unlimited.
    pub speed_limit: Option<u64>,
    /// Legacy positional selection, retained as a downgrade fallback for older Grab builds.
    #[serde(default)]
    pub range: Option<String>,
    /// SHA-256 media identities selected by the picker; signed URLs are not persisted.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "selected_file_hashes_serde::deserialize"
    )]
    pub selected_file_hashes: Option<Vec<String>>,
    /// Exact media URLs for picker-selected rows; session-only so signed URLs
    /// never reach the persisted queue file.
    #[serde(skip, default)]
    pub selected_file_urls: Option<Vec<String>>,
    /// File rows are projected into the collection UI and persist with the
    /// single gallery owner, not as independently scheduled queue entries.
    #[serde(default)]
    pub file_rows: Vec<GalleryFileState>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gallery_probe::GalleryContent;

    fn tool() -> PathBuf {
        PathBuf::from("/tmp/gallery-dl")
    }

    #[test]
    fn download_argv_carries_login_config_path_not_credentials() {
        let mut options = test_options(GalleryFilter::All);
        options.login_config = Some(Path::new("/tmp/grab-login.json"));
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dl"),
            None,
            None,
            options,
        );
        let pos = argv.iter().position(|a| a == "-c").expect("-c missing");
        assert_eq!(
            argv.get(pos + 1).map(String::as_str),
            Some("/tmp/grab-login.json")
        );
        let sep = argv.iter().position(|a| a == "--").expect("-- missing");
        assert!(pos < sep, "config must precede --: {argv:?}");
        assert!(
            !argv.iter().any(|a| a == "-p"),
            "password must not be in argv: {argv:?}"
        );
    }

    fn test_options(filter: GalleryFilter) -> GalleryDownloadOptions<'static> {
        GalleryDownloadOptions {
            filter,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            proxy: None,
            event_nonce: "test-run",
            login_config: None,
        }
    }

    #[test]
    fn source_context_argv_normalizes_referer_and_origin_headers() {
        let args = source_context_cli_args(Some(crate::referrer::RefererContext {
            source: "https://example.test/watch/private?token=secret#player",
            target: "https://media.example.test/video",
        }));
        assert_eq!(
            args,
            [
                "-o",
                "extractor.referer=https://example.test/",
                "-o",
                "extractor.headers.Origin=https://example.test",
                "-o",
                "downloader.http.headers.Origin=https://example.test",
                "-o",
                "extractor.ytdl.raw-options.http_headers.Origin=https://example.test",
                "-o",
                "downloader.ytdl.raw-options.http_headers.Origin=https://example.test",
            ]
        );
        assert!(
            !args
                .iter()
                .any(|argument| argument.contains("extractor.*."))
        );
        assert!(
            !args
                .iter()
                .any(|argument| argument.contains("token=secret") || argument.contains("/watch"))
        );
        assert!(
            source_context_cli_args(Some(crate::referrer::RefererContext {
                source: "file:///etc/passwd",
                target: "https://media.example.test/video",
            }))
            .is_empty()
        );
        assert!(source_context_cli_args(None).is_empty());
        assert!(
            source_context_cli_args(Some(crate::referrer::RefererContext {
                source: "https://example.test/watch",
                target: "http://media.example.test/video",
            }))
            .is_empty(),
            "a secure source must not be sent to an insecure target"
        );
    }

    #[test]
    fn filter_expr_matches_classification_tables() {
        // Every table entry must appear in its filter expression and classify the same way.
        let images = GalleryFilter::ImagesOnly.to_filter_expr();
        for ext in IMAGE_EXTENSIONS {
            assert!(
                images.contains(&format!("'{ext}'")),
                "image ext '{ext}' missing from filter"
            );
            assert_eq!(GalleryContent::from_extension(ext), GalleryContent::Image);
        }
        let videos = GalleryFilter::VideosOnly.to_filter_expr();
        for ext in VIDEO_EXTENSIONS {
            assert!(
                videos.contains(&format!("'{ext}'")),
                "video ext '{ext}' missing from filter"
            );
            assert_eq!(GalleryContent::from_extension(ext), GalleryContent::Video);
        }
        assert_eq!(GalleryFilter::All.to_filter_expr(), "type != 'avatar'");
    }

    #[test]
    fn download_argv_uses_exact_dir() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        // `-D`, not `-d` (exact dir, no nesting).
        let d_pos = argv.iter().position(|a| a == "-D").unwrap();
        assert_eq!(argv[d_pos + 1], "/tmp/dest");
        assert!(!argv.iter().any(|a| a == "-d"));
    }

    #[test]
    fn download_argv_original_filenames() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        let f_pos = argv.iter().position(|a| a == "-f").unwrap();
        assert_eq!(argv[f_pos + 1], "/O");
    }

    #[test]
    fn download_argv_emits_parseable_file_and_percentage_progress() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        assert!(argv.contains(&"downloader.http.progress=0.5".to_string()));
        assert!(argv.contains(&"output.shorten=false".to_string()));

        let mode = argv
            .iter()
            .find_map(|argument| argument.strip_prefix("output.mode="))
            .expect("custom output mode must be configured");
        let mode: serde_json::Value =
            serde_json::from_str(mode).expect("custom output mode must be valid JSON");
        assert_eq!(mode["start"], "@GRAB:test-run:START:{}\n");
        assert_eq!(mode["success"], "@GRAB:test-run:DONE:{}\n");
        assert_eq!(mode["skip"], "@GRAB:test-run:SKIP:{}\n");
        assert_eq!(mode["progress"], "@GRAB:test-run:PROGRESS:?\n");
        assert_eq!(mode["progress-total"], "@GRAB:test-run:PROGRESS:{3}%\n");
    }

    #[test]
    fn gallery_job_rejects_oversized_selected_hash_lists() {
        let hashes = vec!["a".repeat(64); MAX_STORED_GALLERY_SELECTED_FILES + 1];
        let payload = serde_json::json!({
            "page_url": "https://example.test/gallery",
            "referer": null,
            "title": "Gallery",
            "file_count": Some(100_001),
            "dest_dir": "/tmp/gallery",
            "filter": "All",
            "cookies_browser": "none",
            "speed_limit": null,
            "range": null,
            "selected_file_hashes": hashes,
            "file_rows": []
        });

        assert!(
            serde_json::from_value::<GalleryJob>(payload).is_err(),
            "queue deserialization must reject oversized identity lists before restore"
        );
    }

    #[test]
    fn older_gallery_job_payloads_default_to_no_file_rows() {
        let job = GalleryJob {
            item_id: 41,
            page_url: "https://example.com/gallery".to_string(),
            referer: None,
            title: "Gallery".to_string(),
            file_count: Some(2),
            dest_dir: PathBuf::from("/tmp/gallery"),
            filter: GalleryFilter::All,
            cookies_browser: "none".to_string(),
            login: None,
            speed_limit: None,
            range: None,
            selected_file_hashes: None,
            selected_file_urls: None,
            file_rows: Vec::new(),
        };
        let mut payload = serde_json::to_value(job).expect("serialize gallery job");
        payload
            .as_object_mut()
            .expect("gallery object")
            .remove("file_rows");
        let restored: GalleryJob =
            serde_json::from_value(payload).expect("old gallery job remains readable");
        assert!(restored.file_rows.is_empty());
    }

    #[test]
    fn download_argv_flat_output() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        assert!(argv.contains(&"extractor.directory=[]".to_string()));
    }

    #[test]
    fn download_argv_cookies() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            Some(Path::new("/tmp/cookies.txt")),
            None,
            test_options(GalleryFilter::All),
        );
        let c_pos = argv.iter().position(|a| a == "-C").unwrap();
        assert_eq!(argv[c_pos + 1], "/tmp/cookies.txt");
    }

    #[test]
    fn download_argv_user_agent() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            Some("Mozilla/5.0 Test"),
            test_options(GalleryFilter::All),
        );
        let ua_pos = argv.iter().position(|a| a == "--user-agent").unwrap();
        assert_eq!(argv[ua_pos + 1], "Mozilla/5.0 Test");
    }

    #[test]
    fn download_argv_no_user_agent_by_default() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        assert!(!argv.iter().any(|a| a == "--user-agent"));
    }

    #[test]
    fn is_instagram_url_matches() {
        assert!(is_instagram_url("https://www.instagram.com/p/ABC123/"));
        assert!(is_instagram_url("https://instagram.com/p/ABC123/"));
        assert!(!is_instagram_url("https://example.com/gallery"));
    }

    #[test]
    fn download_argv_filter_images() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::ImagesOnly),
        );
        let f_pos = argv.iter().position(|a| a == "--filter").unwrap();
        assert!(argv[f_pos + 1].contains("jpg"));
        assert!(!argv[f_pos + 1].contains("mp4"));
        assert!(argv[f_pos + 1].contains("type != 'avatar'"));
    }

    #[test]
    fn download_argv_filter_videos() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::VideosOnly),
        );
        let f_pos = argv.iter().position(|a| a == "--filter").unwrap();
        assert!(argv[f_pos + 1].contains("mp4"));
        assert!(!argv[f_pos + 1].contains("jpg"));
        assert!(argv[f_pos + 1].contains("type != 'avatar'"));
    }

    #[test]
    fn download_argv_all_excludes_metadata_avatar_files() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        let filter_pos = argv
            .iter()
            .position(|argument| argument == "--filter")
            .expect("all gallery downloads must exclude metadata avatar files");
        assert_eq!(argv[filter_pos + 1], "type != 'avatar'");
    }

    #[test]
    fn download_argv_filter_matches_the_picker_enumeration() {
        // The picker enumerates with `push_filter`, so `--range` indices
        // only line up while the download emits the exact same expression
        // (gallery-dl applies `--range` to the filtered list). This pins
        // the download side to that shared source of truth; the enumeration
        // side is only pinned by the integration test.
        for filter in [
            GalleryFilter::All,
            GalleryFilter::ImagesOnly,
            GalleryFilter::VideosOnly,
        ] {
            let argv = download_argv(
                &tool(),
                "https://example.com/gallery",
                Path::new("/tmp/dest"),
                None,
                None,
                test_options(filter),
            );
            let mut expected = Vec::new();
            push_filter(&mut expected, filter);
            let found: Vec<String> = argv
                .iter()
                .position(|a| a == "--filter")
                .map(|pos| argv[pos..=pos + 1].to_vec())
                .unwrap_or_default();
            assert_eq!(found, expected, "filter {filter:?}");
        }
    }

    #[test]
    fn proxy_argv_precedes_url_terminator_for_download() {
        let proxy = crate::net_types::ResolvedProxy {
            proxies: vec![reqwest::Proxy::all("http://127.0.0.1:8080").unwrap()],
            cli_url: "http://127.0.0.1:8080".into(),
            no_proxy_env: "localhost,127.0.0.1,::1".into(),
        };
        let argv = download_argv(
            &tool(),
            "https://example.com/",
            Path::new("/tmp/dest"),
            None,
            None,
            GalleryDownloadOptions {
                filter: GalleryFilter::All,
                speed_limit: None,
                range: None,
                selected_file_hashes: None,
                selected_file_urls: None,
                proxy: Some(&proxy),
                event_nonce: "test-run",
                login_config: None,
            },
        );
        let end = argv.iter().position(|x| x == "--").unwrap();
        assert_eq!(argv[end - 2], "--proxy");
        assert_eq!(argv[end - 1], "http://127.0.0.1:8080");
    }

    #[test]
    fn cookie_source_prefers_handoff_jar_then_browser_profile() {
        let jar = Path::new("/tmp/grab-handoff-cookies-test.txt");
        assert_eq!(
            cookie_source_args(Some(jar), Some("firefox")),
            vec![
                "-C".to_string(),
                "/tmp/grab-handoff-cookies-test.txt".to_string(),
            ],
            "the paired extension jar takes precedence over browser access"
        );
        assert_eq!(
            cookie_source_args(None, Some("firefox")),
            vec!["--cookies-from-browser", "firefox"]
        );
        assert!(cookie_source_args(None, None).is_empty());
        assert!(cookie_source_args(None, Some("none")).is_empty());
    }

    #[test]
    fn download_argv_instagram_gets_sleep_request() {
        let argv = download_argv(
            &tool(),
            "https://www.instagram.com/p/ABC123/",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        let pos = argv
            .iter()
            .position(|a| a == "--sleep-request")
            .expect("sleep-request flag");
        assert_eq!(argv[pos + 1], "3");
        let pos = argv
            .iter()
            .position(|a| a == "--sleep")
            .expect("sleep flag");
        assert_eq!(argv[pos + 1], "1.5");
    }

    #[test]
    fn file_selection_identity_ignores_signed_query_parameters() {
        let first = file_selection_sha256(
            "https://cdn.example.test/media/a.mp4?id=42&token=first",
            "a",
            "mp4",
        );
        let refreshed = file_selection_sha256(
            "https://cdn.example.test/media/a.mp4?token=refreshed&id=42",
            "a",
            "mp4",
        );
        assert_eq!(first, refreshed);
        assert_eq!(
            first,
            file_selection_sha256(
                "https://cdn.example.test/media/a.mp4?id=42&token=refreshed",
                "a.mp4",
                "mp4"
            ),
            "probe filenames include the extension and volatile tokens are ignored"
        );
        assert_eq!(
            first,
            file_selection_sha256(
                "https://cdn.example.test/media/a.mp4?token=another&id=42",
                "a.MP4",
                ""
            ),
            "query order and missing probe extensions do not change identity"
        );
        assert_eq!(
            first,
            file_selection_sha256(
                "https://media-cdn.example.test/media/a.mp4?id=42&token=refreshed",
                "a",
                "mp4"
            ),
            "CDN host changes must not invalidate a selected file identity"
        );
        assert_ne!(
            first,
            file_selection_sha256(
                "https://cdn.example.test/media/a.mp4?id=43&token=refreshed",
                "a",
                "mp4"
            ),
            "stable query identifiers distinguish media sharing one endpoint path"
        );
        assert!(valid_file_url_sha256(&first));
        assert!(!valid_file_url_sha256(&first.to_ascii_uppercase()));
        assert!(!valid_file_url_sha256("short"));
        assert_ne!(
            first,
            file_selection_sha256(
                "https://cdn.example.test/media/a.mp4?id=42&token=refreshed",
                "different",
                "mp4"
            )
        );
    }

    #[test]
    fn selection_filter_config_keeps_the_gallery_filter_and_only_the_hash() {
        let hash = file_selection_sha256(
            "https://cdn.example.test/private?token=secret",
            "private",
            "jpg",
        );
        let config =
            selection_filter_config(GalleryFilter::ImagesOnly, std::slice::from_ref(&hash));
        assert_eq!(
            config["extractor"]["metadata-url"], "_url",
            "the gallery-dl file URL must be available to the global identity predicate"
        );
        assert_eq!(
            config["file-filter"][0],
            GalleryFilter::ImagesOnly.to_filter_expr()
        );
        assert!(
            config["extractor"].get("file-filter").is_none(),
            "gallery-dl's global file-filter must stay at the configuration root"
        );
        let expression = config["file-filter"][1]
            .as_str()
            .expect("identity predicate");
        assert!(expression.contains(&hash));
        assert!(
            expression.contains("std.hashlib.sha256(("),
            "the complete identity string must be encoded before hashing"
        );
        assert!(
            !expression.contains("urlsplit(_url).hostname"),
            "selection identity must not depend on which CDN serves the file"
        );
        assert!(
            expression.contains(" in {"),
            "selected hashes use constant-time set membership"
        );
        assert!(!config.to_string().contains("cdn.example.test"));
        assert!(!config.to_string().contains("token=secret"));
    }

    #[test]
    fn selected_download_argv_omits_child_local_range_and_filter() {
        let hashes = vec![file_selection_sha256(
            "https://cdn.example.test/a.jpg",
            "a",
            "jpg",
        )];
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            GalleryDownloadOptions {
                filter: GalleryFilter::All,
                speed_limit: None,
                range: Some("3-4"),
                selected_file_hashes: Some(&hashes),
                selected_file_urls: None,
                proxy: None,
                event_nonce: "test-run",
                login_config: None,
            },
        );
        assert!(!argv.iter().any(|argument| argument == "--range"));
        assert!(!argv.iter().any(|argument| argument == "--filter"));
    }

    #[test]
    fn usable_gallery_item_url_accepts_only_http_urls() {
        assert!(usable_gallery_item_url("http://127.0.0.1/a.jpg"));
        assert!(usable_gallery_item_url(
            "https://127.0.0.1/a.jpg?token=preview"
        ));
        assert!(!usable_gallery_item_url(""));
        assert!(!usable_gallery_item_url("file:///tmp/a.jpg"));
        assert!(!usable_gallery_item_url("javascript:alert(1)"));
        assert!(!usable_gallery_item_url("not a url"));
    }

    #[test]
    fn selected_item_urls_fall_back_when_any_row_is_unusable() {
        let urls = vec![
            "http://127.0.0.1/a.jpg".to_string(),
            "file:///tmp/b.jpg".to_string(),
        ];
        assert!(usable_selected_item_urls(Some(&urls)).is_none());
        assert!(usable_selected_item_urls(Some(&[])).is_none());
        assert!(usable_selected_item_urls(None).is_none());
    }

    #[test]
    fn selected_item_urls_are_submitted_without_range_or_filter() {
        let urls = vec![
            "http://127.0.0.1/a.jpg?token=first".to_string(),
            "http://127.0.0.1/b.jpg?token=second".to_string(),
        ];
        let hashes = vec![file_selection_sha256(&urls[0], "a", "jpg")];
        let argv = download_argv(
            &tool(),
            "http://127.0.0.1/profile",
            Path::new("/tmp/dest"),
            None,
            None,
            GalleryDownloadOptions {
                filter: GalleryFilter::All,
                speed_limit: None,
                range: Some("1,3"),
                selected_file_hashes: Some(&hashes),
                selected_file_urls: Some(&urls),
                proxy: None,
                event_nonce: "test-run",
                login_config: None,
            },
        );
        let args: Vec<&str> = argv.iter().map(String::as_str).collect();
        let separator = args
            .iter()
            .position(|argument| *argument == "--")
            .expect("-- terminator");
        let expected: Vec<&str> = urls.iter().map(String::as_str).collect();
        assert_eq!(&args[separator + 1..], expected.as_slice());
        assert!(!args.contains(&"--range"));
        assert!(!args.contains(&"--filter"));
    }

    #[test]
    fn empty_selected_item_urls_fall_back_to_page_url_range() {
        let argv = download_argv(
            &tool(),
            "http://127.0.0.1/profile",
            Path::new("/tmp/dest"),
            None,
            None,
            GalleryDownloadOptions {
                filter: GalleryFilter::All,
                speed_limit: None,
                range: Some("2"),
                selected_file_hashes: None,
                selected_file_urls: Some(&[]),
                proxy: None,
                event_nonce: "test-run",
                login_config: None,
            },
        );
        let args: Vec<&str> = argv.iter().map(String::as_str).collect();
        let separator = args
            .iter()
            .position(|argument| *argument == "--")
            .expect("-- terminator");
        assert_eq!(&args[separator + 1..], ["http://127.0.0.1/profile"]);
        assert!(args.contains(&"--range"));
        assert!(args.contains(&"--filter"));
    }

    #[test]
    fn download_argv_range_selection() {
        // RED: a picker selection must reach gallery-dl as `--range <spec>`.
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            GalleryDownloadOptions {
                filter: GalleryFilter::All,
                speed_limit: None,
                range: Some("1,3,5-7"),
                selected_file_hashes: None,
                selected_file_urls: None,
                proxy: None,
                event_nonce: "test-run",
                login_config: None,
            },
        );
        let pos = argv
            .iter()
            .position(|a| a == "--range")
            .expect("--range flag");
        assert_eq!(argv[pos + 1], "1,3,5-7");
    }

    #[test]
    fn download_argv_no_range_by_default() {
        // No selection: no `--range` flag at all (download everything).
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        assert!(!argv.iter().any(|a| a == "--range"));
    }

    #[test]
    fn range_spec_empty_is_none() {
        assert_eq!(range_spec(&[]), None);
    }

    #[test]
    fn range_spec_single() {
        assert_eq!(range_spec(&[0]), Some("1".to_string()));
        assert_eq!(range_spec(&[4]), Some("5".to_string()));
    }

    #[test]
    fn range_spec_consecutive_compresses() {
        assert_eq!(range_spec(&[0, 1, 2]), Some("1-3".to_string()));
    }

    #[test]
    fn range_spec_mixed() {
        assert_eq!(
            range_spec(&[0, 1, 2, 4, 6, 7]),
            Some("1-3,5,7-8".to_string())
        );
    }

    #[test]
    fn range_spec_unsorted_and_dupes() {
        // Picker indices arrive ascending, but be robust.
        assert_eq!(range_spec(&[7, 6, 0, 6]), Some("1,7-8".to_string()));
    }

    #[test]
    fn download_argv_non_instagram_no_sleep_request() {
        let argv = download_argv(
            &tool(),
            "https://example.com/gallery",
            Path::new("/tmp/dest"),
            None,
            None,
            test_options(GalleryFilter::All),
        );
        assert!(!argv.iter().any(|a| a == "--sleep-request"));
    }

    #[test]
    fn instagram_throttle_args_download_includes_both() {
        let args = instagram_throttle_args("https://www.instagram.com/p/ABC/", true);
        assert_eq!(
            args,
            vec![
                "--sleep-request".to_string(),
                "3".to_string(),
                "--sleep".to_string(),
                "1.5".to_string()
            ]
        );
    }

    #[test]
    fn instagram_throttle_args_probe_excludes_download_sleep() {
        let args = instagram_throttle_args("https://www.instagram.com/p/ABC/", false);
        assert_eq!(args, vec!["--sleep-request".to_string(), "3".to_string()]);
    }

    #[test]
    fn instagram_throttle_args_non_instagram_empty() {
        assert!(instagram_throttle_args("https://example.com/gallery", true).is_empty());
        assert!(instagram_throttle_args("https://example.com/gallery", false).is_empty());
    }
}
