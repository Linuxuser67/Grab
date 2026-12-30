//! Bounded URL intake for native HLS and static DASH manifests.
//!
//! This module only fetches and parses the presentation description. Media
//! resources remain remote until the queue/fetch phase consumes the selected
//! representation.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use gettextrs::gettext;
use url::Url;

#[cfg(test)]
use crate::manifest::HlsVariant;
use crate::manifest::{HlsMasterPlan, HlsPlan, MAX_MANIFEST_BYTES};

use crate::manifest_plan::{hls_audio_rendition_key, hls_subtitle_rendition_key, hls_variant_key};

/// Each download-time manifest request is attempted once; retries are user-controlled.
const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Native preview yields to yt-dlp quickly when its transport is unsuitable.
const MANIFEST_PREVIEW_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
/// Native preview is bounded as a whole so it yields to yt-dlp quickly instead
/// of stalling the Add card.
const MANIFEST_LOOKUP_BUDGET: Duration = Duration::from_secs(10);
const MAX_PREVIEW_MANIFEST_ATTEMPTS: u32 = 2;
const MANIFEST_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);

/// First HLS media probe attempt: the small prefix that usually holds the
/// codec and resolution, so an ordinary Add-card lookup stays fast.
const HLS_PROBE_INITIAL_RESOURCE_BYTES: usize = 1024 * 1024;
/// Largest prefix the single retry may fetch per resource: high-bitrate
/// segments can push the first video frame past the initial prefix.
const HLS_PROBE_MAX_RESOURCE_BYTES: usize = 4 * 1024 * 1024;
/// Total cap across every probe fetch: init map, key and both segment prefixes.
const HLS_PROBE_MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// ffprobe limits sized for the largest prefix a retry may fetch so it can scan
/// all of it; they cap the scan, so the small attempt stays small.
const HLS_PROBE_FFPROBE_PROBESIZE: usize = HLS_PROBE_MAX_RESOURCE_BYTES;
const HLS_PROBE_FFPROBE_ANALYZEDURATION_US: u64 = 5_000_000;

// Preview metadata is short-lived: HLS/DASH source manifests can change, and
// query-bearing HLS resources may include opaque auth or content-selection
// parameters. Dynamic presentations are never cached.
const MANIFEST_PREVIEW_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// Cap for blocking-reload request budgets, so a hostile declared target
/// duration cannot park a poll forever.
const MAX_BLOCKING_REQUEST_TIMEOUT: Duration = Duration::from_secs(185);

/// Request timeout for one live playlist poll. Blocking reloads may be held
/// by the server for up to three target durations before a 503 (draft
/// Section 6.2.5.2), so their budget covers the hold plus a margin.
pub(crate) fn live_playlist_request_timeout(target_duration: u64, blocking: bool) -> Duration {
    if !blocking {
        return MANIFEST_REQUEST_TIMEOUT;
    }
    let hold = Duration::from_secs(target_duration.saturating_mul(3))
        .saturating_add(Duration::from_secs(5));
    hold.min(MAX_BLOCKING_REQUEST_TIMEOUT)
        .max(MANIFEST_REQUEST_TIMEOUT)
}
const MANIFEST_PREVIEW_CACHE_CAPACITY: usize = 32;
const MAX_MANIFEST_SIGNATURE_PREFIX_BYTES: usize = 16 * 1024;
const MAX_MANIFEST_MULTIPART_PARTS: usize = 8;
const MAX_MANIFEST_DASH_CANDIDATES: usize = 32;
const MAX_MANIFEST_MULTIPART_BOUNDARY_BYTES: usize = 200;
// Full Base64 needs 4/3 the decoded size; leave room for multipart headers.
const MAX_MANIFEST_RESPONSE_BYTES: usize = MAX_MANIFEST_BYTES.div_ceil(3) * 4 + 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ManifestPreviewCacheKey {
    url: String,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
    handoff_cookie_hash: Option<[u8; 32]>,
    handoff_user_agent_hash: Option<[u8; 32]>,
    referer_hash: Option<[u8; 32]>,
    proxy_hash: Option<[u8; 32]>,
}

/// Cookie source a manifest preview used. A cached preview may only be reused
/// for the same source, so a handoff-backed response never serves an anonymous
/// request. Previews never export browser-profile cookies, so the type has no
/// browser variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManifestClientAuth {
    Anonymous,
    Handoff,
}

impl ManifestPreviewCacheKey {
    fn matches_auth(&self, auth: ManifestClientAuth) -> bool {
        match auth {
            ManifestClientAuth::Handoff => {
                self.handoff_cookie_hash.is_some() && self.handoff_user_agent_hash.is_some()
            }
            ManifestClientAuth::Anonymous => {
                self.handoff_cookie_hash.is_none() && self.handoff_user_agent_hash.is_none()
            }
        }
    }
}

static MANIFEST_PREVIEW_CACHE: LazyLock<
    Mutex<HashMap<ManifestPreviewCacheKey, (Instant, ManifestLookup)>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn has_query_parameters(url: &Url) -> bool {
    url.query().is_some_and(|query| !query.is_empty())
}

#[cfg(test)]
fn manifest_preview_cache_key(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    handoff_identity: Option<&(PathBuf, Option<String>)>,
    referer: Option<&str>,
) -> Option<ManifestPreviewCacheKey> {
    manifest_preview_cache_key_with_hint(raw_url, proxy, handoff_identity, referer, None)
}

fn manifest_preview_cache_key_with_hint(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    handoff_identity: Option<&(PathBuf, Option<String>)>,
    referer: Option<&str>,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> Option<ManifestPreviewCacheKey> {
    let mut url = Url::parse(raw_url).ok()?;
    url.set_fragment(None);
    if crate::video_cache::has_known_rotating_auth_query(&url) {
        return None;
    }
    let referer_hash = match crate::referrer::cache_identity(referer) {
        crate::referrer::SourceIdentity::Absent => None,
        crate::referrer::SourceIdentity::Origin(hash) => Some(hash),
        crate::referrer::SourceIdentity::Invalid => return None,
    };

    let handoff_cookie_hash =
        handoff_identity.and_then(|(path, _)| crate::extension_server::handoff_cookie_hash(path));
    // Handoff cookies such as cf_clearance can be bound to the browser UA.
    // Scope the cache to the exact UA used with the staged jar, including the
    // default UA when the extension did not provide one.
    let handoff_user_agent_hash = handoff_cookie_hash.map(|_| {
        let user_agent = handoff_identity
            .and_then(|(_, user_agent)| user_agent.as_deref())
            .unwrap_or(crate::download_net::DEFAULT_USER_AGENT);
        Sha256::digest(user_agent.as_bytes()).into()
    });

    Some(ManifestPreviewCacheKey {
        url: url.to_string(),
        manifest_hint,
        handoff_cookie_hash,
        handoff_user_agent_hash,
        referer_hash,
        proxy_hash: proxy.map(|resolved| Sha256::digest(resolved.cli_url.as_bytes()).into()),
    })
}

fn manifest_preview_cache_get(key: &ManifestPreviewCacheKey) -> Option<ManifestLookup> {
    let mut cache = MANIFEST_PREVIEW_CACHE.lock().ok()?;
    let expired = cache
        .get(key)
        .is_some_and(|(cached_at, _)| cached_at.elapsed() >= MANIFEST_PREVIEW_CACHE_TTL);
    if expired {
        cache.remove(key);
        return None;
    }
    cache.get(key).map(|(_, lookup)| lookup.clone())
}

fn manifest_preview_cache_insert(key: ManifestPreviewCacheKey, lookup: &ManifestLookup) {
    if !is_cacheable_static_manifest(lookup) {
        return;
    }
    let Ok(mut cache) = MANIFEST_PREVIEW_CACHE.lock() else {
        return;
    };
    if cache.len() >= MANIFEST_PREVIEW_CACHE_CAPACITY && !cache.contains_key(&key) {
        cache.clear();
    }
    cache.insert(key, (Instant::now(), lookup.clone()));
}

fn is_cacheable_static_manifest(lookup: &ManifestLookup) -> bool {
    let Ok(source_url) = Url::parse(&lookup.source_url) else {
        return false;
    };
    let source_has_query = has_query_parameters(&source_url);

    match &lookup.manifest {
        // A master caches only short-lived track-selection metadata. The child
        // media playlist is still fetched at download time, so live windows are
        // never reused here. Any query-bearing child URL is excluded because its
        // parameter names and semantics are CDN-specific.
        crate::manifest_types::NativeManifest::HlsMaster(plan) => {
            !source_has_query
                && !plan
                    .variants
                    .iter()
                    .any(|variant| has_query_parameters(&variant.url))
                && !plan
                    .audio_renditions
                    .iter()
                    .filter_map(|rendition| rendition.url.as_ref())
                    .any(has_query_parameters)
                && !plan
                    .subtitle_renditions
                    .iter()
                    .any(|rendition| has_query_parameters(&rendition.url))
        }
        crate::manifest_types::NativeManifest::HlsMedia(plan) => {
            !source_has_query
                && !plan.is_live
                && !plan
                    .resources
                    .iter()
                    .any(|resource| has_query_parameters(&resource.url))
        }
        crate::manifest_types::NativeManifest::Dash(plan) => {
            !source_has_query
                && matches!(
                    &plan.presentation,
                    crate::manifest::dash::DashPresentation::Static
                )
                && !plan.has_query_resource_urls()
        }
    }
}

#[must_use]
#[derive(Debug)]
pub(crate) enum ManifestIntakeError {
    Unsupported(String),
    /// Non-retryable HTTP status with its code, so callers can key off the
    /// status (e.g. blocking-reload 400 resync) instead of message text.
    HttpStatus(u16, String),
    Retryable(String),
    Failed(String),
}

impl std::fmt::Display for ManifestIntakeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Unsupported(message)
            | Self::HttpStatus(_, message)
            | Self::Retryable(message)
            | Self::Failed(message) => message,
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for ManifestIntakeError {}

impl From<String> for ManifestIntakeError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManifestTransportPolicy {
    HttpsOnly,
    #[cfg(test)]
    HttpFixture,
}

impl ManifestTransportPolicy {
    pub(crate) fn accepts_url(self, url: &Url) -> bool {
        let expected_scheme = match self {
            Self::HttpsOnly => "https",
            #[cfg(test)]
            Self::HttpFixture => "http",
        };
        url.scheme() == expected_scheme
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
    }

    fn planning_url(self, url: Url) -> Result<Url, ManifestIntakeError> {
        match self {
            Self::HttpsOnly => Ok(url),
            #[cfg(test)]
            Self::HttpFixture => {
                let mut url = url;
                url.set_scheme("https").map_err(|_| {
                    ManifestIntakeError::Failed(gettext("Invalid stream manifest URL"))
                })?;
                Ok(url)
            }
        }
    }

    /// URL to fetch a planned segment over during intake probing. The
    /// fixture policy plans against https URLs while serving plain http
    /// locally, so probing must use the transport scheme.
    fn segment_fetch_url(self, url: &Url) -> Url {
        match self {
            Self::HttpsOnly => url.clone(),
            #[cfg(test)]
            Self::HttpFixture => {
                let mut url = url.clone();
                let _ = url.set_scheme("http");
                url
            }
        }
    }
}

/// Manifest URL hints accepted for native intake before the response is read.
fn native_manifest_kind(url: &Url) -> Option<crate::media_types::ManifestKind> {
    manifest_kind_for_transport(url, ManifestTransportPolicy::HttpsOnly)
}

fn manifest_kind_for_transport(
    url: &Url,
    transport_policy: ManifestTransportPolicy,
) -> Option<crate::media_types::ManifestKind> {
    if !transport_policy.accepts_url(url) {
        return None;
    }

    let extension = url
        .path()
        .rsplit('/')
        .next()
        .and_then(|segment| segment.rsplit_once('.').map(|(_, extension)| extension));
    let from_extension = match extension {
        Some(extension)
            if extension.eq_ignore_ascii_case("m3u8") || extension.eq_ignore_ascii_case("m3u") =>
        {
            Some(crate::media_types::ManifestKind::Hls)
        }
        Some(extension) if extension.eq_ignore_ascii_case("mpd") => {
            Some(crate::media_types::ManifestKind::Dash)
        }
        _ => None,
    };
    from_extension.or_else(|| manifest_kind_from_query(url))
}

fn manifest_kind_from_query(url: &Url) -> Option<crate::media_types::ManifestKind> {
    url.query_pairs().find_map(|(key, value)| {
        if !matches!(
            key.to_ascii_lowercase().as_str(),
            "format" | "type" | "ext" | "manifest"
        ) {
            return None;
        }
        if matches!(
            value.to_ascii_lowercase().as_str(),
            "m3u8" | "hls" | "application/vnd.apple.mpegurl" | "application/x-mpegurl"
        ) {
            Some(crate::media_types::ManifestKind::Hls)
        } else if matches!(
            value.to_ascii_lowercase().as_str(),
            "mpd" | "dash" | "application/dash+xml"
        ) {
            Some(crate::media_types::ManifestKind::Dash)
        } else {
            None
        }
    })
}

/// Only common manifest endpoint names are probed without a file extension.
fn has_manifest_endpoint_name(url: &Url) -> bool {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .is_some_and(|segment| {
            ["master", "playlist", "manifest"]
                .iter()
                .any(|name| segment.eq_ignore_ascii_case(name))
        })
}

fn has_text_hls_extension(url: &Url) -> bool {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .is_some_and(|segment| {
            segment
                .rsplit_once('.')
                .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("txt"))
        })
}

/// Keep `.txt` text-playlist URLs HLS-typed after their transient authenticated
/// handoff hint has been discarded from the queue.
fn effective_manifest_hint(
    url: &Url,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> Option<crate::extension_server::ManifestHint> {
    manifest_hint.or_else(|| {
        has_text_hls_extension(url).then_some(crate::extension_server::ManifestHint::Hls)
    })
}

/// URL shape for a text-HLS candidate: any HTTPS `.txt` path.
/// This only identifies a candidate; the response body is still verified.
pub(crate) fn is_text_hls_endpoint_url(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && !crate::video_tools::is_youtube_url(url.as_str())
        && has_text_hls_extension(&url)
}

fn is_native_manifest_candidate(
    url: &Url,
    transport_policy: ManifestTransportPolicy,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> bool {
    // YouTube pages stay on the yt-dlp path even when the path or query looks
    // like a manifest; never fetch them natively with staged handoff cookies.
    if crate::video_tools::is_youtube_url(url.as_str()) {
        return false;
    }
    manifest_kind_for_transport(url, transport_policy).is_some()
        || (transport_policy.accepts_url(url)
            && (has_manifest_endpoint_name(url)
                || has_text_hls_extension(url)
                || manifest_hint.is_some()))
}

/// Recognize a manifest only when its syntax signature is at the beginning
/// of the supplied bytes. This remains the final authority after any wrapper
/// or bounded-prefix normalization.
fn sniff_manifest_kind_at_start(body: &[u8]) -> Option<crate::media_types::ManifestKind> {
    let mut body = std::str::from_utf8(body).ok()?;
    if body
        .split('\n')
        .next()
        .is_some_and(|line| line.trim_ascii_end() == "#EXTM3U")
    {
        return Some(crate::media_types::ManifestKind::Hls);
    }

    // Tolerate a BOM before the DASH XML prolog only; HLS never reaches here.
    body = body.trim_start_matches('\u{feff}');
    loop {
        body = body.trim_start();
        if let Some(rest) = body.strip_prefix("<?xml") {
            body = rest.split_once("?>")?.1;
        } else if let Some(rest) = body.strip_prefix("<!--") {
            body = rest.split_once("-->")?.1;
        } else {
            break;
        }
    }
    let after_mpd = body.strip_prefix("<MPD")?;
    let next = after_mpd.as_bytes().first().copied();
    next.is_none_or(|byte| {
        byte == b'>'
            || byte == b'/'
            || byte == b' '
            || byte == b'\n'
            || byte == b'\r'
            || byte == b'\t'
    })
    .then_some(crate::media_types::ManifestKind::Dash)
}

/// Only recover signatures hidden by an actual binary prefix. Arbitrary
/// text/JSON containing an HLS marker is not evidence of a wrapped playlist.
fn has_binary_manifest_prefix(prefix: &[u8]) -> bool {
    if prefix.is_empty() {
        return false;
    }
    let Ok(text) = std::str::from_utf8(prefix) else {
        return true;
    };
    text.trim_start_matches('\u{feff}')
        .chars()
        .any(|character| character.is_control() && !character.is_whitespace())
}

/// Search only the first 16 KiB for a real HLS or DASH root signature.
/// HTML documents are rejected before looking for embedded tag-like text.
fn manifest_signature_offset(body: &[u8]) -> Option<(crate::media_types::ManifestKind, usize)> {
    let prefix = &body[..body.len().min(MAX_MANIFEST_SIGNATURE_PREFIX_BYTES)];
    let visible = String::from_utf8_lossy(prefix).to_ascii_lowercase();
    let trimmed = visible.trim_start();
    if visible.contains("<!doctype html")
        || visible.contains("<html")
        || trimmed.starts_with('{')
        || trimmed.starts_with('[')
    {
        return None;
    }

    const HLS_SIGNATURE: &[u8] = b"#EXTM3U";
    if let Some(offset) = prefix
        .windows(HLS_SIGNATURE.len())
        .position(|window| window == HLS_SIGNATURE)
    {
        let next = prefix.get(offset + HLS_SIGNATURE.len()).copied();
        let delimited =
            next.is_none_or(|byte| byte == b'\n' || byte == b'\r' || byte == b' ' || byte == b'\t');
        if delimited && has_binary_manifest_prefix(&prefix[..offset]) {
            return Some((crate::media_types::ManifestKind::Hls, offset));
        }
    }

    // Preserve a valid DASH XML prolog (BOM, declaration, or comments) when
    // removing a binary wrapper. Limit candidate starts so hostile prefixes
    // cannot turn the bounded scan into repeated unbounded parsing.
    let mut dash_candidates = Vec::new();
    for offset in 0..prefix.len() {
        let candidate = prefix[offset..].starts_with(b"\xef\xbb\xbf")
            || prefix[offset..].starts_with(b"<?xml")
            || prefix[offset..].starts_with(b"<!--")
            || prefix[offset..].starts_with(b"<MPD");
        if candidate {
            dash_candidates.push(offset);
            if dash_candidates.len() == MAX_MANIFEST_DASH_CANDIDATES {
                break;
            }
        }
    }
    for offset in dash_candidates {
        if has_binary_manifest_prefix(&prefix[..offset])
            && sniff_manifest_kind_at_start(&prefix[offset..])
                == Some(crate::media_types::ManifestKind::Dash)
        {
            return Some((crate::media_types::ManifestKind::Dash, offset));
        }
    }
    None
}

/// Return the body of each bounded MIME part in a simple multipart response.
/// Every extracted body must independently pass HLS/DASH signature validation.
fn multipart_manifest_parts(body: &[u8]) -> Vec<&[u8]> {
    let Some(first_line_end) = body.iter().position(|byte| *byte == b'\n') else {
        return Vec::new();
    };
    let mut first_line = &body[..first_line_end];
    if first_line.last() == Some(&b'\r') {
        first_line = &first_line[..first_line.len() - 1];
    }
    let Some(boundary) = first_line.strip_prefix(b"--") else {
        return Vec::new();
    };
    if boundary.is_empty()
        || boundary.len() > MAX_MANIFEST_MULTIPART_BOUNDARY_BYTES
        || boundary.ends_with(b"--")
    {
        return Vec::new();
    }
    let mut marker = Vec::with_capacity(boundary.len() + 2);
    marker.extend_from_slice(b"--");
    marker.extend_from_slice(boundary);

    let mut parts = Vec::new();
    let mut cursor = first_line_end + 1;
    while parts.len() < MAX_MANIFEST_MULTIPART_PARTS {
        let Some(header_end) = (cursor..body.len()).find(|index| {
            body.get(*index..*index + 4) == Some(&b"\r\n\r\n"[..])
                || body.get(*index..*index + 2) == Some(&b"\n\n"[..])
        }) else {
            break;
        };
        let separator_len = if body.get(header_end..header_end + 4) == Some(&b"\r\n\r\n"[..]) {
            4
        } else {
            2
        };
        let payload_start = header_end + separator_len;
        let mut next_boundary = None;
        for index in payload_start..body.len().saturating_sub(marker.len()).saturating_add(1) {
            if body.get(index..index + marker.len()) != Some(marker.as_slice())
                || (index != 0 && body[index - 1] != b'\n')
            {
                continue;
            }
            let after_marker = index + marker.len();
            let is_delimiter_line = body.get(after_marker..).is_some_and(|tail| {
                tail.is_empty()
                    || tail.starts_with(b"\r\n")
                    || tail.starts_with(b"\n")
                    || tail.starts_with(b"--")
            });
            if is_delimiter_line {
                next_boundary = Some(index);
                break;
            }
        }
        let payload_end = next_boundary.unwrap_or(body.len());
        let mut payload = &body[payload_start..payload_end];
        while payload
            .last()
            .is_some_and(|byte| *byte == b'\r' || *byte == b'\n')
        {
            payload = &payload[..payload.len() - 1];
        }
        if !payload.is_empty() {
            parts.push(payload);
        }
        let Some(next_boundary) = next_boundary else {
            break;
        };
        let mut line_end = next_boundary + marker.len();
        if body.get(line_end..line_end + 2) == Some(&b"--"[..]) {
            break;
        }
        while line_end < body.len() && body[line_end] != b'\n' {
            line_end += 1;
        }
        if line_end >= body.len() {
            break;
        }
        cursor = line_end + 1;
    }
    parts
}

fn decode_base64_manifest(body: &[u8]) -> Option<Vec<u8>> {
    if body.len() < 16 || body.len() > MAX_MANIFEST_RESPONSE_BYTES {
        return None;
    }
    let mut encoded = Vec::with_capacity(body.len());
    for byte in body.iter().copied() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_') {
            encoded.push(byte);
        } else {
            return None;
        }
    }
    if encoded.len() < 16 {
        return None;
    }
    [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD]
        .into_iter()
        .find_map(|engine| {
            engine
                .decode(&encoded)
                .ok()
                .filter(|decoded| !decoded.is_empty() && decoded.len() <= MAX_MANIFEST_BYTES)
        })
}

fn normalize_manifest_response_body<'a>(
    body: &'a [u8],
) -> Option<(crate::media_types::ManifestKind, Cow<'a, [u8]>)> {
    normalize_manifest_response_body_at_depth(body, 0)
}

fn normalize_manifest_response_body_at_depth<'a>(
    body: &'a [u8],
    depth: usize,
) -> Option<(crate::media_types::ManifestKind, Cow<'a, [u8]>)> {
    if depth > 2 || body.is_empty() || body.len() > MAX_MANIFEST_RESPONSE_BYTES {
        return None;
    }
    if let Some(kind) = sniff_manifest_kind_at_start(body) {
        return Some((kind, Cow::Borrowed(body)));
    }
    for part in multipart_manifest_parts(body) {
        if let Some(found) = normalize_manifest_response_body_at_depth(part, depth + 1) {
            return Some(found);
        }
    }
    if let Some((kind, offset)) = manifest_signature_offset(body) {
        return Some((kind, Cow::Borrowed(&body[offset..])));
    }
    let decoded = decode_base64_manifest(body)?;
    let (kind, normalized) = normalize_manifest_response_body_at_depth(&decoded, depth + 1)?;
    Some((kind, Cow::Owned(normalized.into_owned())))
}

/// Normalize a fetched manifest body and enforce the normalized size limit.
///
/// Discovery paths that parse the body directly (live HLS polls and rendition
/// refreshes) must normalize it exactly like the initial native lookup does.
fn normalized_manifest_body(body: &[u8]) -> Result<Cow<'_, [u8]>, ManifestIntakeError> {
    let Some((_, normalized)) = normalize_manifest_response_body(body) else {
        return Ok(Cow::Borrowed(body));
    };
    if normalized.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestIntakeError::Unsupported(gettext(
            "The normalized stream manifest exceeds its byte limit",
        )));
    }
    Ok(normalized)
}

/// Test helper for the normalized response-body detector.
#[cfg(test)]
fn sniff_manifest_kind(body: &[u8]) -> Option<crate::media_types::ManifestKind> {
    normalize_manifest_response_body(body).map(|(kind, _)| kind)
}

/// Choose the parser from URL hints and the bounded response signature.
/// An extension hint is a stricter contract: HLS must be proven from the body.
fn manifest_kind_for_response(
    manifest_kind_hint: Option<crate::media_types::ManifestKind>,
    body: &[u8],
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> Result<crate::media_types::ManifestKind, ManifestIntakeError> {
    let sniffed_kind = sniff_manifest_kind_at_start(body);
    match manifest_hint {
        Some(crate::extension_server::ManifestHint::Hls) => {
            if sniffed_kind != Some(crate::media_types::ManifestKind::Hls) {
                return Err(ManifestIntakeError::Unsupported(
                    "The hinted response did not contain an HLS #EXTM3U signature".to_string(),
                ));
            }
            Ok(crate::media_types::ManifestKind::Hls)
        }
        Some(crate::extension_server::ManifestHint::Dash) => {
            if sniffed_kind != Some(crate::media_types::ManifestKind::Dash) {
                return Err(ManifestIntakeError::Unsupported(
                    "The hinted response did not contain a DASH MPD signature".to_string(),
                ));
            }
            Ok(crate::media_types::ManifestKind::Dash)
        }
        Some(crate::extension_server::ManifestHint::Auto) => sniffed_kind.ok_or_else(|| {
            ManifestIntakeError::Unsupported(
                "The response is not an HLS playlist or DASH MPD".to_string(),
            )
        }),
        None => manifest_kind_hint.or(sniffed_kind).ok_or_else(|| {
            ManifestIntakeError::Unsupported(
                "The response is not an HLS playlist or DASH MPD".to_string(),
            )
        }),
    }
}

/// True for secure HTTPS manifest URLs whose path/query does not identify HLS or DASH.
pub(crate) fn is_opaque_manifest_url(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    ManifestTransportPolicy::HttpsOnly.accepts_url(&url)
        && !crate::video_tools::is_youtube_url(url.as_str())
        && manifest_kind_for_transport(&url, ManifestTransportPolicy::HttpsOnly).is_none()
        && !has_text_hls_extension(&url)
}

/// Whether a URL is eligible for the native HTTPS manifest lookup.
///
/// HTTPS manifest extensions, explicit format query hints, and common
/// manifest endpoints are eligible; ordinary pages remain on yt-dlp.
pub(crate) fn supports(raw_url: &str) -> bool {
    supports_with_hint(raw_url, None)
}

/// Whether a standard URL or an authenticated MIME-derived protocol candidate
/// can enter native intake. The response body signature remains mandatory.
pub(crate) fn supports_with_hint(
    raw_url: &str,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> bool {
    Url::parse(raw_url).ok().is_some_and(|url| {
        is_native_manifest_candidate(&url, ManifestTransportPolicy::HttpsOnly, manifest_hint)
    })
}

pub(crate) use crate::manifest_plan::preferred_choice_index;
pub(crate) use crate::manifest_types::{
    ManifestAudioChoice, ManifestChoice, ManifestLookup, NativeManifest,
};

/// Preview a candidate HLS/DASH manifest anonymously, or with a live extension
/// handoff jar when one is staged for the URL.
///
/// The response is streamed into a bounded buffer. Unsupported manifest
/// responses preserve their reason so it can be shown if yt-dlp also fails.
/// Browser-profile cookies are never exported here: the export costs seconds,
/// and an auth-gated manifest falls back to yt-dlp, which receives them.
pub(crate) async fn lookup(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> Result<Option<ManifestLookup>, String> {
    lookup_with_hint(raw_url, proxy, referer_context, None).await
}

/// Preview an authenticated protocol-hinted HLS or DASH manifest natively.
/// The hint never bypasses the matching body-signature check.
pub(crate) async fn lookup_with_hint(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
) -> Result<Option<ManifestLookup>, String> {
    let requested_url = Url::parse(raw_url).map_err(|_| gettext("Invalid stream manifest URL"))?;
    if !is_native_manifest_candidate(
        &requested_url,
        ManifestTransportPolicy::HttpsOnly,
        manifest_hint,
    ) {
        return Ok(None);
    }
    // Snapshot the staged cookie path and UA once. Cache identity and the
    // request client must use the same handoff entry if another handoff arrives
    // while the preview is being prepared.
    let handoff_identity = crate::extension_server::live_handoff_identity(raw_url);
    // The source page can affect an access-controlled manifest response.
    // Its hash is part of the key, allowing reuse only for the same context.
    let cache_key = manifest_preview_cache_key_with_hint(
        raw_url,
        proxy,
        handoff_identity.as_ref(),
        referer_context.map(|context| context.source),
        effective_manifest_hint(&requested_url, manifest_hint),
    );
    if let Some(key) = cache_key.as_ref()
        && let Some(mut cached) = manifest_preview_cache_get(key)
    {
        // Cache identity is canonical, but the card's freshness check is tied
        // to the exact text the user entered for this lookup.
        cached.source_url = raw_url.to_string();
        tracing::debug!(url_host = %requested_url.host_str().unwrap_or_default(), "native manifest preview cache hit");
        return Ok(Some(cached));
    }

    let request_url = raw_url.to_string();
    let lookup_deadline = LookupDeadline::after(MANIFEST_LOOKUP_BUDGET);
    let (auth, lookup) = tokio::time::timeout_at(lookup_deadline.0, async move {
        let (clients, auth) =
            client_for_preview(&request_url, proxy, handoff_identity, referer_context).await?;
        let lookup = lookup_preview_with_client_and_hint(
            &clients.primary,
            clients.without_source_headers.as_ref(),
            clients.emulated.as_ref(),
            clients.origin_context.as_ref(),
            &request_url,
            manifest_hint,
            lookup_deadline,
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok::<_, String>((auth, lookup))
    })
    .await
    .unwrap_or_else(|_| {
        Err(format!(
            "Native manifest lookup exceeded its {} second preview budget",
            MANIFEST_LOOKUP_BUDGET.as_secs()
        ))
    })?;

    if let (Some(key), Some(lookup)) = (cache_key, lookup.as_ref())
        && key.matches_auth(auth)
    {
        manifest_preview_cache_insert(key, lookup);
    }
    Ok(lookup)
}

/// Manual-redirect clients that recompute Origin from the source page for
/// each request URL. Redirects strip Referer but retain Origin; explicit
/// header-free retries omit both source headers.
#[derive(Clone)]
pub(crate) struct ManifestOriginContext {
    pub(crate) primary: crate::download_net::GuardedClient,
    pub(crate) without_source_headers: Option<crate::download_net::GuardedClient>,
    pub(crate) source_page: Option<String>,
}

impl ManifestOriginContext {
    /// Execute with the source page's Origin and optionally its Referer.
    /// When Referer is omitted, Origin is still recalculated on each hop.
    pub(crate) async fn execute_request(
        &self,
        request: reqwest::Request,
        include_referer: bool,
    ) -> Result<reqwest::Response, crate::download_net::GuardedRequestError> {
        if include_referer {
            self.primary
                .execute_with_source_origin_and_fallback(
                    request,
                    self.source_page.as_deref(),
                    self.without_source_headers.as_ref(),
                )
                .await
        } else {
            self.without_source_headers
                .as_ref()
                .unwrap_or(&self.primary)
                .execute_with_source_origin(request, self.source_page.as_deref())
                .await
        }
    }

    /// Execute an explicit source-header-free retry, omitting both Referer
    /// and Origin while retaining the guarded manual-redirect policy.
    pub(crate) async fn execute_without_source_headers(
        &self,
        request: reqwest::Request,
    ) -> Result<reqwest::Response, crate::download_net::GuardedRequestError> {
        self.without_source_headers
            .as_ref()
            .unwrap_or(&self.primary)
            .execute(request)
            .await
    }
}

/// Network clients and source-page identity for one manifest request attempt.
#[derive(Clone, Copy)]
struct ManifestRequestContext<'a> {
    client: &'a reqwest::Client,
    source_header_fallback: Option<&'a reqwest::Client>,
    emulated: Option<&'a crate::download_emulation::EmulatedClient>,
    origin_context: Option<&'a ManifestOriginContext>,
}

/// The attempt's ordinary manifest clients, guarded per-request Origin clients,
/// and optional browser-fingerprint retry.
pub(crate) struct ManifestAttemptClients {
    pub(crate) primary: reqwest::Client,
    pub(crate) without_source_headers: Option<reqwest::Client>,
    pub(crate) origin_context: Option<ManifestOriginContext>,
    /// One-shot browser-fingerprint retry for a rejected manifest request,
    /// shared by the manifest request and every auxiliary DASH fetch of the
    /// same attempt.
    pub(crate) emulated: Option<crate::download_emulation::EmulatedClient>,
}

/// Build the attempt's clients from one authentication context. The fallback
/// exists only when the primary client would attach source-page headers.
pub(crate) fn build_manifest_attempt_clients(
    proxy: Option<&crate::net_types::ResolvedProxy>,
    jar: Option<std::sync::Arc<reqwest::cookie::Jar>>,
    user_agent: Option<&str>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
    target_url: &str,
) -> Result<ManifestAttemptClients, String> {
    let source_headers = crate::download_net::source_referer_headers(referer_context);
    // One public-DNS cache for every client of this attempt.
    let hosts = crate::download_net::public_dns_policy();
    let (origin_primary, origin_without_source_headers) =
        crate::download_net::guarded_manifest_clients_with_shared_dns_policy(
            proxy,
            jar.clone(),
            user_agent,
            referer_context,
            target_url,
            &hosts,
        )?;
    let origin_context = ManifestOriginContext {
        primary: origin_primary,
        without_source_headers: origin_without_source_headers,
        source_page: referer_context.map(|context| context.source.to_string()),
    };
    let emulated =
        crate::download_emulation::EmulatedClient::new(proxy, jar.clone(), referer_context);
    if !source_headers.is_empty() {
        let (primary, without_source_headers) =
            crate::download_net::http_clients_with_shared_dns_policy(
                proxy,
                jar,
                user_agent,
                source_headers,
                target_url,
                &hosts,
            )?;
        return Ok(ManifestAttemptClients {
            primary,
            without_source_headers: Some(without_source_headers),
            origin_context: Some(origin_context),
            emulated,
        });
    }

    let primary = build_manifest_client(proxy, jar, user_agent, referer_context, target_url)?;
    Ok(ManifestAttemptClients {
        primary,
        without_source_headers: None,
        origin_context: Some(origin_context),
        emulated,
    })
}

fn build_manifest_client(
    proxy: Option<&crate::net_types::ResolvedProxy>,
    jar: Option<std::sync::Arc<reqwest::cookie::Jar>>,
    user_agent: Option<&str>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
    target_url: &str,
) -> Result<reqwest::Client, String> {
    match (jar, user_agent) {
        (Some(jar), Some(user_agent)) => crate::download_net::http_client_with_jar_and_user_agent(
            proxy,
            jar,
            user_agent,
            referer_context,
            target_url,
        ),
        (Some(jar), None) => {
            crate::download_net::http_client_with_jar(proxy, jar, referer_context, target_url)
        }
        (None, None) => crate::download_net::http_client_for(proxy, referer_context, target_url),
        (None, Some(_)) => {
            Err("A browser User-Agent requires its matching manifest cookie jar".to_string())
        }
    }
}

/// Build both clients for one manifest download. A staged extension handoff jar
/// remains preferred over configured browser cookies, matching the primary
/// client's existing authentication precedence.
pub(crate) async fn clients_for_manifest(
    raw_url: &str,
    cookies_browser: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> Result<ManifestAttemptClients, String> {
    validate_handoff_proxy(raw_url)?;
    if let Some(clients) = clients_with_handoff_jar(raw_url, proxy, referer_context).await? {
        return Ok(clients);
    }
    if let Some(clients) =
        client_with_browser_jar(raw_url, cookies_browser, proxy, referer_context).await?
    {
        return Ok(clients);
    }
    build_manifest_attempt_clients(proxy, None, None, referer_context, raw_url)
        .map_err(|_| gettext("The configured proxy could not be used for this manifest"))
}

/// Read a staged handoff jar once and build the matching primary/fallback pair.
/// Sharing one jar means Set-Cookie changes from manifest retrieval are visible
/// to the resource fallback too.
async fn clients_with_handoff_jar(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> Result<Option<ManifestAttemptClients>, String> {
    let Some((jar, user_agent)) = staged_handoff_jar(raw_url).await else {
        return Ok(None);
    };
    let user_agent = user_agent
        .as_deref()
        .unwrap_or(crate::download_net::DEFAULT_USER_AGENT);
    build_manifest_attempt_clients(proxy, Some(jar), Some(user_agent), referer_context, raw_url)
        .map(Some)
}

/// Load the staged handoff jar once for a caller that needs the captured UA too.
async fn staged_handoff_jar(
    raw_url: &str,
) -> Option<(std::sync::Arc<reqwest::cookie::Jar>, Option<String>)> {
    let (path, user_agent) = crate::extension_server::live_handoff_identity(raw_url)?;
    let jar = read_handoff_jar(&path).await?;
    Some((jar, user_agent))
}

/// Mirrors the extension server's MAX_BODY_BYTES cap on a staged handoff body.
const MAX_HANDOFF_JAR_BYTES: usize = 32 * 1024;

/// Explain why a staged handoff jar was skipped, without logging its contents.
fn warn_rejected_handoff_jar(path: &std::path::Path, reason: &str) {
    tracing::warn!(
        path = %path.display(),
        reason,
        "handoff cookie jar rejected; continuing without browser cookies"
    );
}

async fn open_handoff_jar_file(path: &std::path::Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path).await
}

/// Read a staged Netscape cookie jar. An absent, empty or oversized export is
/// not a handoff.
async fn read_handoff_jar(path: &std::path::Path) -> Option<std::sync::Arc<reqwest::cookie::Jar>> {
    use tokio::io::AsyncReadExt as _;

    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(_) => {
            warn_rejected_handoff_jar(path, "unreadable");
            return None;
        }
    };
    let maximum = u64::try_from(MAX_HANDOFF_JAR_BYTES).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        warn_rejected_handoff_jar(path, "unsafe");
        return None;
    }
    if metadata.len() > maximum {
        warn_rejected_handoff_jar(path, "too large");
        return None;
    }
    let file = match open_handoff_jar_file(path).await {
        Ok(file) => file,
        Err(_) => {
            warn_rejected_handoff_jar(path, "unreadable");
            return None;
        }
    };
    // Validate the opened descriptor rather than trusting the earlier pathname
    // metadata, which may describe a different inode after a same-user swap.
    let metadata = match file.metadata().await {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => {
            warn_rejected_handoff_jar(path, "unsafe");
            return None;
        }
        Err(_) => {
            warn_rejected_handoff_jar(path, "unreadable");
            return None;
        }
    };
    if metadata.len() > maximum {
        warn_rejected_handoff_jar(path, "too large");
        return None;
    }
    let mut contents = Vec::with_capacity(usize::try_from(metadata.len()).ok()?);
    // Read one extra byte so a file that grows after descriptor metadata is
    // still rejected by the length check below.
    let mut reader = file.take(maximum.saturating_add(1));
    if reader.read_to_end(&mut contents).await.is_err() {
        warn_rejected_handoff_jar(path, "unreadable");
        return None;
    }
    if contents.len() > MAX_HANDOFF_JAR_BYTES {
        warn_rejected_handoff_jar(path, "too large");
        return None;
    }
    let Ok(text) = String::from_utf8(contents) else {
        warn_rejected_handoff_jar(path, "unreadable");
        return None;
    };
    let (jar, count) = crate::cookies::jar_from_export(&text);
    (count > 0).then_some(jar)
}

/// A browser handoff is public-only. An upstream proxy resolves the target
/// remotely and would bypass the local guarded DNS resolver, so reject it
/// consistently in both preview and download attempts.
fn validate_handoff_proxy(raw_url: &str) -> Result<(), String> {
    let source_host = Url::parse(raw_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    if source_host
        .as_deref()
        .is_some_and(crate::download_net::is_untrusted_handoff_host)
    {
        crate::subprocess_proxy::validate_proxy_compatibility()?;
    }
    Ok(())
}

/// Client for caption handoff downloads, which handle redirects explicitly.
async fn client_with_handoff_jar(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) -> Result<Option<reqwest::Client>, String> {
    let Some((jar, user_agent)) = staged_handoff_jar(raw_url).await else {
        return Ok(None);
    };
    let user_agent = user_agent
        .as_deref()
        .unwrap_or(crate::download_net::DEFAULT_USER_AGENT);
    crate::download_net::http_client_with_jar_and_user_agent_manual_redirects(
        proxy, jar, user_agent, raw_url,
    )
    .map(Some)
}

/// Preview client: a live handoff jar when one is staged, otherwise anonymous.
/// It never exports browser-profile cookies, so a preview cannot stall on a
/// slow cookie export.
async fn client_for_preview(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    handoff_identity: Option<(PathBuf, Option<String>)>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> Result<(ManifestAttemptClients, ManifestClientAuth), String> {
    validate_handoff_proxy(raw_url)?;
    if let Some((path, user_agent)) = handoff_identity
        && let Some(jar) = read_handoff_jar(&path).await
    {
        let user_agent = user_agent
            .as_deref()
            .unwrap_or(crate::download_net::DEFAULT_USER_AGENT);
        let clients = build_manifest_attempt_clients(
            proxy,
            Some(jar),
            Some(user_agent),
            referer_context,
            raw_url,
        )?;
        return Ok((clients, ManifestClientAuth::Handoff));
    }
    build_manifest_attempt_clients(proxy, None, None, referer_context, raw_url)
        .map(|clients| (clients, ManifestClientAuth::Anonymous))
        .map_err(|_| gettext("The configured proxy could not be used for this manifest"))
}

/// Create a bounded preview client for a direct-resource preflight. It shares
/// the manifest preview handoff-cookie, browser-UA, Referer, proxy, and
/// guarded-redirect policy without exporting browser-profile cookies.
pub(crate) async fn client_for_direct_resource_probe(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> Result<ManifestAttemptClients, String> {
    let handoff_identity = crate::extension_server::live_handoff_identity(raw_url);
    client_for_preview(raw_url, proxy, handoff_identity, referer_context)
        .await
        .map(|(clients, _)| clients)
}

/// Client for browser-supplied caption tracks attached to a handoff.
/// Uses the same staged jar/UA, proxy policy and guarded redirect/DNS rules as media.
pub(crate) async fn client_for_caption_handoff(
    raw_url: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
) -> Result<reqwest::Client, String> {
    validate_handoff_proxy(raw_url)?;
    if let Some(client) = client_with_handoff_jar(raw_url, proxy).await? {
        return Ok(client);
    }
    crate::download_net::http_client_for_manual_redirects(proxy, raw_url)
        .map_err(|_| gettext("The configured proxy could not be used for this caption fetch"))
}

/// Client carrying the configured browser's exported cookies, when they export
/// successfully. Exporting is slow (keyring plus a full yt-dlp extraction), so
/// only downloads pay for it; previews stay anonymous or use a handoff jar.
async fn client_with_browser_jar(
    raw_url: &str,
    cookies_browser: &str,
    proxy: Option<&crate::net_types::ResolvedProxy>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> Result<Option<ManifestAttemptClients>, String> {
    if cookies_browser.is_empty() || cookies_browser == "none" {
        return Ok(None);
    }
    let Ok(youtube_bin) = crate::video_tools::resolve_ytdlp_off_thread().await else {
        return Ok(None);
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    match tokio::time::timeout_at(deadline, async {
        crate::video_tools::ensure_deno(raw_url).await?;
        Ok::<_, crate::video_tools::VideoError>(
            crate::cookies::jar_for_browser(cookies_browser, &youtube_bin, raw_url, proxy).await,
        )
    })
    .await
    {
        Ok(Ok(Some(jar))) => {
            build_manifest_attempt_clients(proxy, Some(jar), None, referer_context, raw_url)
                .map(Some)
        }
        Ok(Ok(None)) => Ok(None),
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "browser-cookie export skipped for native manifest");
            Ok(None)
        }
        Err(_) => {
            tracing::warn!(
                "browser-cookie export exceeded its 120-second native manifest deadline"
            );
            Ok(None)
        }
    }
}

pub(crate) async fn lookup_with_origin_context(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    raw_url: &str,
    manifest_hint: crate::extension_server::ManifestHint,
) -> Result<Option<ManifestLookup>, ManifestIntakeError> {
    lookup_with_client_policy(
        ManifestRequestContext {
            client,
            source_header_fallback,
            emulated,
            origin_context,
        },
        raw_url,
        ManifestTransportPolicy::HttpsOnly,
        ManifestFetchMode::Download,
        Some(manifest_hint),
        None,
    )
    .await
}

/// Resolve an Add-card preview within its shorter budget, preserving protocol hints.
async fn lookup_preview_with_client_and_hint(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    raw_url: &str,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
    lookup_deadline: LookupDeadline,
) -> Result<Option<ManifestLookup>, ManifestIntakeError> {
    lookup_with_client_policy(
        ManifestRequestContext {
            client,
            source_header_fallback,
            emulated,
            origin_context,
        },
        raw_url,
        ManifestTransportPolicy::HttpsOnly,
        ManifestFetchMode::Preview,
        manifest_hint,
        Some(lookup_deadline),
    )
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManifestFetchMode {
    Preview,
    Download,
}

#[derive(Clone, Copy)]
struct ManifestFetchOptions {
    transport_policy: ManifestTransportPolicy,
    request_timeout: Duration,
    max_attempts: u32,
    mode: ManifestFetchMode,
    max_bytes: usize,
}

/// Upper bound for the source page HTML re-read for a fresh manifest token.
const MAX_SOURCE_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// One deadline shared by every request a manifest lookup makes: retries and
/// fallback clients consume the same budget instead of each getting a fresh
/// request timeout.
#[derive(Clone, Copy)]
struct LookupDeadline(tokio::time::Instant);

impl LookupDeadline {
    fn after(budget: Duration) -> Self {
        Self(tokio::time::Instant::now() + budget)
    }

    fn remaining(self) -> Result<Duration, ManifestIntakeError> {
        let remaining = self
            .0
            .saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            Err(ManifestIntakeError::Retryable(gettext(
                "The stream manifest lookup timed out",
            )))
        } else {
            Ok(remaining)
        }
    }
}

impl ManifestFetchOptions {
    fn download(transport_policy: ManifestTransportPolicy) -> Self {
        Self {
            transport_policy,
            request_timeout: MANIFEST_REQUEST_TIMEOUT,
            max_attempts: 1,
            mode: ManifestFetchMode::Download,
            max_bytes: MAX_MANIFEST_RESPONSE_BYTES,
        }
    }

    fn preview(transport_policy: ManifestTransportPolicy) -> Self {
        Self {
            transport_policy,
            request_timeout: MANIFEST_PREVIEW_REQUEST_TIMEOUT,
            max_attempts: MAX_PREVIEW_MANIFEST_ATTEMPTS,
            mode: ManifestFetchMode::Preview,
            max_bytes: MAX_MANIFEST_RESPONSE_BYTES,
        }
    }
}

fn validate_hls_stable_track_ids(master: &HlsMasterPlan) -> Result<(), ManifestIntakeError> {
    // Every track gets a key: an Apple stable ID when the origin provides one,
    // else a derived content identity (stable across CDN and signed-URL
    // rotation). Only genuinely duplicate identities are rejected, because a
    // persisted selection could then resolve to the wrong track.
    let mut variant_keys = HashSet::with_capacity(master.variants.len());
    if !master
        .variants
        .iter()
        .all(|variant| variant_keys.insert(hls_variant_key(variant)))
    {
        return Err(ManifestIntakeError::Unsupported(gettext(
            "The HLS master playlist has duplicate stable video track identities",
        )));
    }

    let audio_groups = master
        .variants
        .iter()
        .filter_map(|variant| variant.audio_group.as_deref())
        .collect::<HashSet<_>>();
    let mut rendition_keys = HashSet::with_capacity(master.audio_renditions.len());
    if !master
        .audio_renditions
        .iter()
        .filter(|rendition| audio_groups.contains(rendition.group_id.as_str()))
        .all(|rendition| rendition_keys.insert(hls_audio_rendition_key(rendition)))
    {
        return Err(ManifestIntakeError::Unsupported(gettext(
            "The HLS master playlist has duplicate stable audio track identities",
        )));
    }

    let subtitle_groups = master
        .variants
        .iter()
        .filter_map(|variant| variant.subtitles_group.as_deref())
        .collect::<HashSet<_>>();
    let mut subtitle_keys = HashSet::with_capacity(master.subtitle_renditions.len());
    if !master
        .subtitle_renditions
        .iter()
        .filter(|rendition| subtitle_groups.contains(rendition.group_id.as_str()))
        .all(|rendition| subtitle_keys.insert(hls_subtitle_rendition_key(rendition)))
    {
        return Err(ManifestIntakeError::Unsupported(gettext(
            "The HLS master playlist has duplicate stable subtitle track identities",
        )));
    }

    Ok(())
}

/// Attach the master's signed query only to selected child URLs on the same
/// origin.
fn inherit_hls_master_query_parameters(
    master_url: &Url,
    master: &mut crate::manifest::HlsMasterPlan,
) {
    for variant in master.variants.iter_mut() {
        crate::manifest::inherit_query_parameters_same_origin(master_url, &mut variant.url);
    }
    for rendition in master.audio_renditions.iter_mut() {
        if let Some(url) = rendition.url.as_mut() {
            crate::manifest::inherit_query_parameters_same_origin(master_url, url);
        }
    }
    for rendition in master.subtitle_renditions.iter_mut() {
        crate::manifest::inherit_query_parameters_same_origin(master_url, &mut rendition.url);
    }
}

/// How long resolving a network `UTCTiming` value may take, body read included.
const UTC_TIMING_BUDGET: Duration = Duration::from_secs(3);

/// Resolve the first network `UTCTiming` entry so the live edge uses the
/// origin's clock instead of the HTTP Date header.
///
/// The manifest is only pre-parsed to read the typed timing list; the DASH
/// planner parses it again. Every failure keeps the header clock, and the
/// request is bounded by a short timeout and a one KiB body cap.
async fn resolve_network_utc_timing(
    client: &reqwest::Client,
    body: &str,
    server_now: SystemTime,
    origin_context: Option<&ManifestOriginContext>,
) -> SystemTime {
    resolve_network_utc_timing_within(client, body, server_now, origin_context, UTC_TIMING_BUDGET)
        .await
}

async fn resolve_network_utc_timing_within(
    client: &reqwest::Client,
    body: &str,
    server_now: SystemTime,
    origin_context: Option<&ManifestOriginContext>,
    budget: Duration,
) -> SystemTime {
    use broadcast_dash::utc_timing::UtcScheme;

    let Some(timing) = crate::manifest::dash::network_utc_timing(body) else {
        return server_now;
    };
    // `@value` is a whitespace-separated URL list for the network schemes.
    let Some(url) = timing.value.split_whitespace().next() else {
        return server_now;
    };
    let Ok(url) = url::Url::parse(url) else {
        return server_now;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return server_now;
    }
    let request = match timing.scheme {
        UtcScheme::HttpHead => client.head(url),
        _ => client.get(url),
    };
    let Ok(request) = request.build() else {
        return server_now;
    };
    let deadline = tokio::time::Instant::now() + budget;
    let response = match tokio::time::timeout_at(deadline, async {
        if let Some(context) = origin_context {
            context.execute_request(request, true).await.map_err(|_| ())
        } else {
            client.execute(request).await.map_err(|_| ())
        }
    })
    .await
    {
        Ok(Ok(response)) if response.status().is_success() => response,
        _ => return server_now,
    };
    if timing.scheme == UtcScheme::HttpHead {
        return response
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| httpdate::parse_http_date(value).ok())
            .unwrap_or(server_now);
    }
    let Ok(Ok(bytes)) = tokio::time::timeout_at(
        deadline,
        read_bounded_response_with_limit(response, 1024, "UTC timing"),
    )
    .await
    else {
        return server_now;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return server_now;
    };
    let text = text.trim();
    let timestamp = match timing.scheme {
        UtcScheme::HttpIso => text.parse::<jiff::Timestamp>().ok(),
        UtcScheme::HttpXsdate => broadcast_dash::xs_datetime::parse_xs_datetime(text)
            .ok()
            .map(|parsed| parsed.unix),
        _ => None,
    };
    timestamp
        .and_then(crate::manifest::dash::system_time_from_timestamp)
        .unwrap_or(server_now)
}

async fn lookup_with_client_policy(
    request: ManifestRequestContext<'_>,
    raw_url: &str,
    transport_policy: ManifestTransportPolicy,
    fetch_mode: ManifestFetchMode,
    manifest_hint: Option<crate::extension_server::ManifestHint>,
    outer_preview_deadline: Option<LookupDeadline>,
) -> Result<Option<ManifestLookup>, ManifestIntakeError> {
    let ManifestRequestContext {
        client,
        source_header_fallback,
        emulated,
        origin_context,
    } = request;
    let requested_url = Url::parse(raw_url)
        .map_err(|_| ManifestIntakeError::Failed(gettext("Invalid stream manifest URL")))?;
    if !is_native_manifest_candidate(&requested_url, transport_policy, manifest_hint) {
        return Ok(None);
    }
    let manifest_hint = effective_manifest_hint(&requested_url, manifest_hint);
    let manifest_kind_hint = manifest_kind_for_transport(&requested_url, transport_policy);
    let original_request_url = requested_url.clone();
    let lookup_deadline = match fetch_mode {
        ManifestFetchMode::Preview => Some(outer_preview_deadline.map_or_else(
            || Instant::now() + MANIFEST_LOOKUP_BUDGET,
            |deadline| deadline.0.into_std(),
        )),
        ManifestFetchMode::Download => None,
    };
    let (final_url, body, server_now) = match fetch_mode {
        ManifestFetchMode::Preview => {
            fetch_bounded_preview_manifest_with_policy(
                client,
                source_header_fallback,
                emulated,
                origin_context,
                requested_url,
                transport_policy,
            )
            .await?
        }
        ManifestFetchMode::Download => {
            fetch_bounded_manifest_with_policy(
                client,
                source_header_fallback,
                emulated,
                origin_context,
                requested_url,
                transport_policy,
            )
            .await?
        }
    };
    let playlist_received_at = Instant::now();
    let mut final_url = transport_policy.planning_url(final_url)?;
    let normalized_body = normalize_manifest_response_body(&body);
    let body = normalized_body
        .as_ref()
        .map_or(body.as_slice(), |(_, normalized)| normalized.as_ref());
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestIntakeError::Unsupported(gettext(
            "The normalized stream manifest exceeds its byte limit",
        )));
    }
    let kind = manifest_kind_for_response(manifest_kind_hint, body, manifest_hint)?;
    let manifest = match kind {
        crate::media_types::ManifestKind::Hls => {
            crate::manifest::inherit_query_parameters_same_origin_on_redirect(
                &original_request_url,
                &mut final_url,
            );
            match crate::manifest::parse_hls_master_playlist(final_url.as_str(), body) {
                Ok(mut master) => {
                    inherit_hls_master_query_parameters(&final_url, &mut master);
                    validate_hls_stable_track_ids(&master)?;
                    NativeManifest::HlsMaster(Box::new(master))
                }
                Err(crate::manifest::ManifestError::ExpectedMasterPlaylist) => {
                    let mut plan =
                        crate::manifest::plan_hls_media_playlist(final_url.as_str(), body)
                            .map_err(|error| {
                                ManifestIntakeError::Unsupported(format!(
                                    "The HLS media playlist is not supported: {error}"
                                ))
                            })?;
                    plan.requested_playlist_url = original_request_url;
                    plan.playlist_received_at = Some(playlist_received_at);
                    plan.media_probe = probe_first_hls_segment(
                        client,
                        source_header_fallback,
                        origin_context,
                        transport_policy,
                        &plan,
                        lookup_deadline,
                    )
                    .await;
                    NativeManifest::HlsMedia(Box::new(plan))
                }
                Err(error) => {
                    return Err(ManifestIntakeError::Unsupported(format!(
                        "The HLS master playlist is not supported: {error}"
                    )));
                }
            }
        }
        crate::media_types::ManifestKind::Dash => {
            let body = std::str::from_utf8(body).map_err(|error| {
                ManifestIntakeError::Unsupported(format!(
                    "The DASH manifest is not valid UTF-8: {error}"
                ))
            })?;
            // Apply an MPD patch before every other pass: the patch updates
            // the MPD itself, then XLink merges linked elements into it. The
            // header-free client keeps the source page's referer away from
            // the patch and linked hosts.
            let patch_client = source_header_fallback.unwrap_or(client);
            let body = match crate::manifest::dash::resolve_patch_locations_with_emulated(
                patch_client,
                emulated,
                transport_policy,
                origin_context,
                final_url.as_str(),
                body,
            )
            .await
            {
                Ok(Some(patched)) => patched,
                Ok(None) => body.to_string(),
                // A failed patch must not end a live capture: refresh from
                // the full MPD instead, dropping only its stale patch hint.
                // A malformed full MPD still fails when it is planned below.
                Err(error) => {
                    tracing::debug!(error = %error, "DASH MPD patch failed; using the full MPD");
                    crate::manifest::dash::strip_patch_locations(body).map_err(|error| {
                        ManifestIntakeError::Unsupported(format!(
                            "The DASH presentation is not supported: {error}"
                        ))
                    })?
                }
            };
            // Merge xlinked Period/AdaptationSet elements before every other
            // pass sees the document.
            let body = match crate::manifest::dash::resolve_xlinks_with_emulated(
                patch_client,
                emulated,
                transport_policy,
                origin_context,
                final_url.as_str(),
                &body,
            )
            .await
            {
                Ok(Some(merged)) => merged,
                Ok(None) => body,
                Err(error) => {
                    return Err(ManifestIntakeError::Unsupported(format!(
                        "The DASH presentation is not supported: {error}"
                    )));
                }
            };
            let body = body.as_str();
            let server_now =
                resolve_network_utc_timing(client, body, server_now, origin_context).await;
            let mut plan =
                crate::manifest::dash::parse_dash_manifest_at(final_url.as_str(), body, server_now)
                    .map_err(|error| {
                        ManifestIntakeError::Unsupported(format!(
                            "The DASH presentation is not supported: {error}"
                        ))
                    })?;
            plan.expand_segment_indexes_with_context(client, emulated, origin_context)
                .await
                .map_err(|error| match error {
                    crate::manifest::dash::SegmentIndexError::Fetch(message) => {
                        ManifestIntakeError::Retryable(message)
                    }
                    crate::manifest::dash::SegmentIndexError::Unsupported(message) => {
                        ManifestIntakeError::Unsupported(message)
                    }
                })?;
            NativeManifest::Dash(plan)
        }
    };
    Ok(Some(ManifestLookup {
        source_url: raw_url.to_string(),
        content_type_identified: false,
        manifest,
    }))
}

/// Parse ffprobe's JSON stream listing for the first video stream.
fn parse_ffprobe_stream_info(json: &str) -> Option<crate::manifest::MediaProbeInfo> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let streams = value.get("streams")?.as_array()?;
    let video = streams
        .iter()
        .find(|stream| stream.get("codec_type").and_then(|v| v.as_str()) == Some("video"))?;
    let width = u32::try_from(video.get("width")?.as_u64()?).ok()?;
    let height = u32::try_from(video.get("height")?.as_u64()?).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(crate::manifest::MediaProbeInfo {
        width,
        height,
        codec: video
            .get("codec_name")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        bandwidth_bps: None,
    })
}

/// Classify an ffprobe stream listing: no streams at all means the prefix is
/// probably truncated, while any listed stream makes the result final.
fn classify_ffprobe_stream_info(json: &str) -> Option<HlsProbeOutcome> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let streams = value.get("streams")?.as_array()?;
    if streams.is_empty() {
        return Some(HlsProbeOutcome::NoStreams);
    }
    Some(HlsProbeOutcome::Streams(parse_ffprobe_stream_info(json)))
}

/// What one ffprobe scan of the local probe playlist found.
enum HlsProbeOutcome {
    /// ffprobe listed no streams: the prefix is probably truncated.
    NoStreams,
    /// ffprobe listed streams; the video stream info when one has dimensions.
    Streams(Option<crate::manifest::MediaProbeInfo>),
}

/// Whether one more, larger prefix could still reveal the video stream. Only
/// a listing with no streams at all is retried: streams without video are
/// final, since an audio-only presentation cannot gain video from more bytes.
fn hls_probe_needs_larger_prefix(outcome: Option<&HlsProbeOutcome>) -> bool {
    !matches!(outcome, Some(HlsProbeOutcome::Streams(_)))
}

/// Prefix size of the one retry after an unusable first probe. It never
/// exceeds the per-resource cap or the total budget left, and a complete
/// prefix cannot grow.
fn hls_probe_retry_bytes(
    total_bytes: usize,
    fetched_bytes: usize,
    complete: bool,
) -> Option<usize> {
    if complete {
        return None;
    }
    let remaining = HLS_PROBE_MAX_TOTAL_BYTES.saturating_sub(total_bytes);
    let max_bytes = HLS_PROBE_MAX_RESOURCE_BYTES.min(remaining);
    (max_bytes > fetched_bytes).then_some(max_bytes)
}

/// Build a bounded local HLS input for the first media segment and ask the
/// managed ffprobe to inspect it. Keeping the playlist structure lets the HLS
/// demuxer apply initialization maps, byte ranges, and identity AES-128 keys
/// exactly as it will during the download. All referenced resources are fetched
/// through the guarded manifest clients; ffprobe is restricted to local files.
/// A first attempt at the small prefix keeps lookups fast; one larger retry
/// covers segments whose stream info appears later.
async fn probe_first_hls_segment(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    origin_context: Option<&ManifestOriginContext>,
    transport_policy: ManifestTransportPolicy,
    plan: &crate::manifest::HlsPlan,
    lookup_deadline: Option<Instant>,
) -> Option<crate::manifest::MediaProbeInfo> {
    const PROBE_BUDGET: Duration = Duration::from_secs(10);

    // Resolve the tool once, before any fetch: without it the probe cannot
    // run, so there is no point spending a retry's bytes.
    let ffprobe = crate::video_tools::ffmpeg_binary()?.with_file_name("ffprobe");
    let probe_deadline = Instant::now().checked_add(PROBE_BUDGET)?;
    let deadline = lookup_deadline.map_or(probe_deadline, |lookup| lookup.min(probe_deadline));
    let segment = plan.local_playlist().segments.first()?;
    let segment_keys = crate::manifest::resolved_hls_segment_keys(plan.local_playlist()).ok()?;
    let duration = segment.duration.get();
    if !duration.is_finite() || duration <= 0.0 {
        return None;
    }

    let segment_local_extension = if segment.map.is_some() { "m4s" } else { "ts" };
    let segment_local_filename = format!(
        "{}.{segment_local_extension}",
        segment.uri.strip_suffix(".bin")?
    );

    let mut filenames = Vec::with_capacity(3);
    if let Some(map) = segment.map.as_ref() {
        filenames.push(map.uri.as_str());
    }
    if let Some(key_uri) = segment_keys
        .first()
        .and_then(Option::as_ref)
        .and_then(|key| key.uri.as_deref())
    {
        filenames.push(key_uri);
    }
    filenames.push(segment.uri.as_str());

    let resources_by_name = plan
        .resources
        .iter()
        .filter(|resource| filenames.contains(&resource.filename.as_str()))
        .map(|resource| (resource.filename.as_str(), resource))
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    let temp_dir = tempfile::Builder::new()
        .prefix("grab-hls-probe-")
        .tempdir()
        .ok()?;
    let mut total_bytes = 0usize;
    let mut segment_bytes = 0usize;
    let mut segment_complete = false;

    for filename in filenames {
        if !seen.insert(filename) {
            continue;
        }
        if !crate::file_names::is_single_component(filename) || filename.contains('\\') {
            return None;
        }
        let resource = *resources_by_name.get(filename)?;
        // The first attempt stays at the fast cap for every resource; only
        // the segment may retry larger below.
        let (bytes, complete) = fetch_hls_probe_resource(
            client,
            source_header_fallback,
            origin_context,
            transport_policy,
            resource,
            deadline,
            HLS_PROBE_INITIAL_RESOURCE_BYTES,
        )
        .await?;
        if resource.kind == crate::manifest::HlsResourceKind::InitMap && !complete {
            return None;
        }
        if resource.kind == crate::manifest::HlsResourceKind::Key
            && (bytes.len() != 16 || !complete)
        {
            return None;
        }
        total_bytes = total_bytes.checked_add(bytes.len())?;
        if total_bytes > HLS_PROBE_MAX_TOTAL_BYTES {
            return None;
        }
        if resource.kind == crate::manifest::HlsResourceKind::Segment {
            segment_bytes = bytes.len();
            segment_complete = complete;
        }
        if segment_bytes == 0 && resource.kind == crate::manifest::HlsResourceKind::Segment {
            return None;
        }
        let local_filename = if resource.kind == crate::manifest::HlsResourceKind::Segment {
            &segment_local_filename
        } else {
            filename
        };
        tokio::fs::write(temp_dir.path().join(local_filename), &bytes)
            .await
            .ok()?;
    }
    if segment_bytes == 0 {
        return None;
    }

    let playlist_bytes = plan
        .first_segment_probe_playlist_bytes(&segment_local_filename)
        .ok()?;
    let playlist_path = temp_dir.path().join("probe.m3u8");
    tokio::fs::write(&playlist_path, playlist_bytes)
        .await
        .ok()?;

    let mut outcome = probe_hls_playlist(&playlist_path, &ffprobe, deadline).await;
    let retry_max_bytes = hls_probe_retry_bytes(total_bytes, segment_bytes, segment_complete);
    // A high-bitrate segment may hide its video stream past the fast prefix:
    // retry once with the larger bounded prefix before giving up. Only the
    // bytes past the first prefix are fetched and appended.
    if hls_probe_needs_larger_prefix(outcome.as_ref())
        && let Some(retry_max_bytes) = retry_max_bytes
    {
        let segment_resource = *resources_by_name.get(segment.uri.as_str())?;
        if let Some((bytes, complete)) = fetch_hls_probe_remainder(
            ManifestRequestContext {
                client,
                source_header_fallback,
                emulated: None,
                origin_context,
            },
            transport_policy,
            segment_resource,
            deadline,
            retry_max_bytes,
            segment_bytes,
        )
        .await
        {
            let grown_total = total_bytes.saturating_add(bytes.len());
            // The retry budget is clamped before fetching, but a larger
            // response must never discard the first probe result.
            if grown_total <= HLS_PROBE_MAX_TOTAL_BYTES {
                let mut file = tokio::fs::OpenOptions::new()
                    .append(true)
                    .open(temp_dir.path().join(segment_local_filename.as_str()))
                    .await
                    .ok()?;
                tokio::io::AsyncWriteExt::write_all(&mut file, &bytes)
                    .await
                    .ok()?;
                let probed = probe_hls_playlist(&playlist_path, &ffprobe, deadline).await;
                // Adopt the retry's bookkeeping only when its probe succeeds:
                // a failed second probe keeps the first result.
                if let Some(probed) = probed {
                    segment_bytes = segment_bytes.checked_add(bytes.len())?;
                    segment_complete = complete;
                    outcome = Some(probed);
                }
            }
        }
    }

    let mut info = match outcome? {
        HlsProbeOutcome::Streams(Some(info)) => info,
        HlsProbeOutcome::NoStreams | HlsProbeOutcome::Streams(None) => return None,
    };
    if segment_complete {
        info.bandwidth_bps = Some((segment_bytes as f64 * 8.0 / duration).round() as u64);
    }
    Some(info)
}

/// Ask the managed ffprobe about the local probe playlist. Reports whether any
/// stream was listed at all, so a truncated prefix can be told apart from a
/// final audio-only one. The scan limits match the largest prefix a retry may
/// fetch, so ffprobe can read all of it, and the shared probe deadline bounds
/// the run.
async fn probe_hls_playlist(
    playlist_path: &std::path::Path,
    ffprobe: &std::path::Path,
    deadline: Instant,
) -> Option<HlsProbeOutcome> {
    let probesize = HLS_PROBE_FFPROBE_PROBESIZE.to_string();
    let analyzeduration = HLS_PROBE_FFPROBE_ANALYZEDURATION_US.to_string();
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let output = tokio::time::timeout(
        remaining,
        tokio::process::Command::new(ffprobe)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file,crypto",
                "-allowed_extensions",
                "ALL",
                "-probesize",
                &probesize,
                "-analyzeduration",
                &analyzeduration,
                "-max_alloc",
                "16777216",
                "-show_entries",
                "stream=width,height,codec_name,codec_type",
                "-of",
                "json",
            ])
            .arg(playlist_path)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    classify_ffprobe_stream_info(&String::from_utf8_lossy(&output.stdout))
}

async fn fetch_hls_probe_resource(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    origin_context: Option<&ManifestOriginContext>,
    transport_policy: ManifestTransportPolicy,
    resource: &crate::manifest::HlsResource,
    deadline: Instant,
    max_bytes: usize,
) -> Option<(Vec<u8>, bool)> {
    let url = transport_policy.segment_fetch_url(&resource.url);
    // A declared range longer than the cap is fetched as its bounded prefix:
    // the first frame's header sits near the start, and a truncated segment
    // just skips the measured bitrate.
    let prefix = resource.range.map(|range| {
        let length =
            usize::try_from(range.length).map_or(max_bytes, |length| length.min(max_bytes));
        (range, length)
    });
    let range_header = match prefix {
        Some((range, length)) => {
            let end = range.inclusive_end()?;
            let prefix_end = range
                .offset
                .saturating_add(u64::try_from(length).ok()?)
                .saturating_sub(1);
            Some(format!("bytes={}-{}", range.offset, end.min(prefix_end)))
        }
        None => Some(format!("bytes=0-{}", max_bytes.saturating_sub(1))),
    };
    let range_header = range_header?;

    let mut response = send_hls_probe_request(
        client,
        origin_context,
        true,
        &url,
        Some(range_header.as_str()),
        deadline,
    )
    .await?;
    if response.status() == reqwest::StatusCode::FORBIDDEN {
        let fallback = source_header_fallback?;
        response = send_hls_probe_request(
            fallback,
            origin_context,
            false,
            &url,
            Some(range_header.as_str()),
            deadline,
        )
        .await?;
    }

    if let Some(range) = resource.range {
        let expected_length =
            usize::try_from(range.length).map_or(max_bytes, |length| length.min(max_bytes));
        let expected_end = range
            .offset
            .saturating_add(u64::try_from(expected_length).ok()?)
            .saturating_sub(1);
        if response.status() != reqwest::StatusCode::PARTIAL_CONTENT
            || !hls_probe_content_range_matches(&response, range.offset, expected_end)
        {
            return None;
        }
        let (bytes, complete) =
            read_hls_probe_response(response, max_bytes, Some(expected_length), deadline).await?;
        let resource_complete = complete
            && bytes.len() == expected_length
            && u64::try_from(expected_length).ok() == Some(range.length);
        return Some((bytes, resource_complete));
    }

    if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        let (start, end, total) = hls_probe_content_range(&response)?;
        if start != 0 || end < start || end >= u64::try_from(max_bytes).ok()? {
            return None;
        }
        if total.is_some_and(|total| end >= total) {
            return None;
        }
        let expected_length = usize::try_from(end.checked_sub(start)?.checked_add(1)?).ok()?;
        let (bytes, complete) =
            read_hls_probe_response(response, max_bytes, Some(expected_length), deadline).await?;
        if !complete || bytes.len() != expected_length {
            return None;
        }
        let resource_is_complete = total.is_some_and(|total| end.checked_add(1) == Some(total));
        return Some((bytes, resource_is_complete));
    }

    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    // Some origins ignore Range and return 200. The streaming reader still
    // stops at max_bytes and drops the response rather than buffering the
    // remainder. Such a response is complete only when it ends within the cap.
    let (bytes, complete) = read_hls_probe_response(response, max_bytes, None, deadline).await?;
    Some((bytes, complete))
}

/// Fetch only the part of a probe resource past `fetched` bytes, so the retry
/// never re-downloads the first prefix. Returns the appended bytes and whether
/// the resource is now complete; a response that restarts at byte 0 is refused
/// rather than overwriting the prefix.
async fn fetch_hls_probe_remainder(
    request: ManifestRequestContext<'_>,
    transport_policy: ManifestTransportPolicy,
    resource: &crate::manifest::HlsResource,
    deadline: Instant,
    max_bytes: usize,
    fetched: usize,
) -> Option<(Vec<u8>, bool)> {
    let ManifestRequestContext {
        client,
        source_header_fallback,
        origin_context,
        ..
    } = request;
    let url = transport_policy.segment_fetch_url(&resource.url);
    let max_bytes = u64::try_from(max_bytes).ok()?;
    let fetched = u64::try_from(fetched).ok()?;
    // The absolute window the probe may cover, matching the first attempt: a
    // declared range is probed as its bounded prefix.
    let (window_offset, window_end) = match resource.range {
        Some(range) => (
            range.offset,
            range
                .offset
                .checked_add(range.length.min(max_bytes))?
                .checked_sub(1)?,
        ),
        None => (0, max_bytes.checked_sub(1)?),
    };
    let start = window_offset.checked_add(fetched)?;
    if start > window_end {
        return None;
    }
    let range_header = format!("bytes={start}-{window_end}");
    let mut response = send_hls_probe_request(
        client,
        origin_context,
        true,
        &url,
        Some(range_header.as_str()),
        deadline,
    )
    .await?;
    if response.status() == reqwest::StatusCode::FORBIDDEN {
        let fallback = source_header_fallback?;
        response = send_hls_probe_request(
            fallback,
            origin_context,
            false,
            &url,
            Some(range_header.as_str()),
            deadline,
        )
        .await?;
    }
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let (actual_start, actual_end, total) = hls_probe_content_range(&response)?;
    if actual_start != start || actual_end < actual_start || actual_end > window_end {
        return None;
    }
    let response_length = actual_end.checked_sub(actual_start)?.checked_add(1)?;
    let expected_length = usize::try_from(response_length).ok()?;
    let capacity = usize::try_from(max_bytes.checked_sub(fetched)?).ok()?;
    let (bytes, complete) =
        read_hls_probe_response(response, capacity, Some(expected_length), deadline).await?;
    if !complete || bytes.len() != expected_length {
        return None;
    }
    let resource_complete = match resource.range {
        Some(range) => {
            let declared_end = range.offset.checked_add(range.length)?;
            actual_end.checked_add(1) == Some(declared_end)
        }
        None => total.is_some_and(|total| actual_end.checked_add(1) == Some(total)),
    };
    Some((bytes, resource_complete))
}

async fn send_hls_probe_request(
    client: &reqwest::Client,
    origin_context: Option<&ManifestOriginContext>,
    include_source_headers: bool,
    url: &Url,
    range_header: Option<&str>,
    deadline: Instant,
) -> Option<reqwest::Response> {
    let mut request = client
        .get(url.as_str())
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    if let Some(range) = range_header {
        request = request.header(reqwest::header::RANGE, range);
    }
    let request = request.build().ok()?;
    let response = async {
        if let Some(context) = origin_context {
            let response = if include_source_headers {
                context.execute_request(request, true).await
            } else {
                context.execute_without_source_headers(request).await
            };
            return response.map_err(|_| ());
        }
        client.execute(request).await.map_err(|_| ())
    };
    let remaining = deadline.checked_duration_since(Instant::now())?;
    tokio::time::timeout(remaining, response).await.ok()?.ok()
}

fn hls_probe_content_range(response: &reqwest::Response) -> Option<(u64, u64, Option<u64>)> {
    let value = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    match crate::content_range::parse_content_range(value)? {
        crate::content_range::ParsedContentRange::Satisfied {
            first_byte,
            last_byte,
            complete_length,
        } => Some((first_byte, last_byte, complete_length)),
        crate::content_range::ParsedContentRange::Unsatisfied { .. } => None,
    }
}

fn hls_probe_content_range_matches(
    response: &reqwest::Response,
    expected_start: u64,
    expected_end: u64,
) -> bool {
    hls_probe_content_range(response).is_some_and(|(start, end, total)| {
        start == expected_start && end == expected_end && total.is_none_or(|total| end < total)
    })
}

async fn read_hls_probe_response(
    mut response: reqwest::Response,
    max_bytes: usize,
    expected_length: Option<usize>,
    deadline: Instant,
) -> Option<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    let mut complete = true;
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let chunk = tokio::time::timeout(remaining, response.chunk())
            .await
            .ok()?
            .ok()?;
        let Some(chunk) = chunk else {
            break;
        };
        let remaining_capacity = max_bytes.checked_sub(bytes.len())?;
        if chunk.len() > remaining_capacity {
            if expected_length.is_some() {
                return None;
            }
            bytes.extend_from_slice(&chunk[..remaining_capacity]);
            complete = false;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() || expected_length.is_some_and(|length| bytes.len() != length) {
        return None;
    }
    Some((bytes, complete))
}

#[cfg(test)]
async fn lookup_with_http_fixture_client(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<Option<ManifestLookup>, ManifestIntakeError> {
    lookup_with_http_fixture_client_and_fallback(client, None, raw_url).await
}

#[cfg(test)]
async fn lookup_with_http_fixture_client_and_fallback(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    raw_url: &str,
) -> Result<Option<ManifestLookup>, ManifestIntakeError> {
    lookup_with_http_fixture_client_and_deadline(
        client,
        source_header_fallback,
        raw_url,
        LookupDeadline::after(MANIFEST_LOOKUP_BUDGET),
    )
    .await
}

#[cfg(test)]
async fn lookup_with_http_fixture_client_and_deadline(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    raw_url: &str,
    deadline: LookupDeadline,
) -> Result<Option<ManifestLookup>, ManifestIntakeError> {
    lookup_with_client_policy(
        ManifestRequestContext {
            client,
            source_header_fallback,
            emulated: None,
            origin_context: None,
        },
        raw_url,
        ManifestTransportPolicy::HttpFixture,
        ManifestFetchMode::Preview,
        None,
        Some(deadline),
    )
    .await
}

/// Fetch and parse an HLS child media playlist with parent variables, allowing
/// one source-header-free alternate only when the primary response is HTTP 403.
pub(crate) async fn lookup_hls_media_with_variables(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    raw_url: &str,
    inherited_variables: &[(String, String)],
    independent_segments: bool,
) -> Result<HlsPlan, ManifestIntakeError> {
    let requested_url = Url::parse(raw_url)
        .map_err(|_| ManifestIntakeError::Failed(gettext("Invalid stream manifest URL")))?;
    let (mut final_url, body, _) = fetch_bounded_manifest(
        client,
        source_header_fallback,
        emulated,
        origin_context,
        requested_url.clone(),
    )
    .await?;
    let playlist_received_at = Instant::now();
    crate::manifest::inherit_query_parameters_same_origin_on_redirect(
        &requested_url,
        &mut final_url,
    );
    let normalized_body = normalized_manifest_body(&body)?;
    let mut plan = crate::manifest::plan_hls_media_playlist_with_variables(
        final_url.as_str(),
        normalized_body.as_ref(),
        inherited_variables,
        independent_segments,
    )
    .map_err(|error| ManifestIntakeError::Unsupported(error.to_string()))?;
    plan.requested_playlist_url = requested_url;
    plan.playlist_received_at = Some(playlist_received_at);
    Ok(plan)
}

/// Poll one live HLS playlist snapshot, allowing one source-header-free
/// alternate only when the primary response is HTTP 403.
/// Delivery directives for one live playlist poll: the blocking-reload
/// target (if advertised), the target duration it is sized against, and
/// the delta-update skip boundary (if advertised).
pub(crate) struct LivePlaylistReload {
    pub(crate) blocking_reload: Option<(u64, Option<u64>)>,
    pub(crate) target_duration: u64,
    pub(crate) can_skip_until: Option<Duration>,
}

// One live reload carries every HLS directive it needs; grouping them would
// only move the same fields into a struct at each call site.
#[expect(clippy::too_many_arguments)]
pub(crate) async fn lookup_hls_live_media(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    raw_url: &str,
    reload: LivePlaylistReload,
    inherited_variables: &[(String, String)],
    independent_segments: bool,
    transport_policy: ManifestTransportPolicy,
) -> Result<HlsPlan, ManifestIntakeError> {
    let requested_url =
        hls_live_reload_url(raw_url, reload.blocking_reload, reload.can_skip_until)?;
    let authorization_url = strip_hls_blocking_reload_query(&requested_url);
    let mut fetch_options = ManifestFetchOptions::download(transport_policy);
    if reload.blocking_reload.is_some() {
        fetch_options.request_timeout = live_playlist_request_timeout(reload.target_duration, true);
    }
    let deadline = LookupDeadline::after(fetch_options.request_timeout);
    let (final_url, body, _) = fetch_manifest_once_with_options(
        client,
        source_header_fallback,
        emulated,
        origin_context,
        &requested_url,
        fetch_options,
        deadline,
    )
    .await?;
    let playlist_received_at = Instant::now();
    let mut final_url =
        transport_policy.planning_url(strip_hls_blocking_reload_query(&final_url))?;
    crate::manifest::inherit_query_parameters_same_origin_on_redirect(
        &authorization_url,
        &mut final_url,
    );
    let normalized_body = normalized_manifest_body(&body)?;
    let mut plan = crate::manifest::plan_hls_media_playlist_with_variables(
        final_url.as_str(),
        normalized_body.as_ref(),
        inherited_variables,
        independent_segments,
    )
    .map_err(|error| ManifestIntakeError::Unsupported(error.to_string()))?;
    plan.requested_playlist_url = authorization_url;
    plan.playlist_received_at = Some(playlist_received_at);
    Ok(plan)
}

fn hls_live_reload_url(
    raw_url: &str,
    blocking_reload: Option<(u64, Option<u64>)>,
    can_skip_until: Option<Duration>,
) -> Result<Url, ManifestIntakeError> {
    let mut requested_url = Url::parse(raw_url)
        .map_err(|_| ManifestIntakeError::Failed(gettext("Invalid stream manifest URL")))?;
    let mut reload_parameters = Vec::with_capacity(3);
    if let Some((media_sequence, part_index)) = blocking_reload {
        reload_parameters.push(format!("_HLS_msn={media_sequence}"));
        if let Some(part_index) = part_index {
            reload_parameters.push(format!("_HLS_part={part_index}"));
        }
    }
    if can_skip_until.is_some() {
        reload_parameters.push("_HLS_skip=YES".to_string());
    }
    if !reload_parameters.is_empty() {
        let existing_query = requested_url.query().unwrap_or_default();
        let query = if existing_query.is_empty() {
            reload_parameters.join("&")
        } else {
            format!("{existing_query}&{}", reload_parameters.join("&"))
        };
        requested_url.set_query(Some(&query));
    }
    Ok(requested_url)
}

fn strip_hls_blocking_reload_query(url: &Url) -> Url {
    let Some(query) = url.query() else {
        return url.clone();
    };
    let retained = query
        .split('&')
        .filter(|pair| {
            let name = pair.split_once('=').map_or(*pair, |(name, _)| name);
            let decoded_name = percent_encoding::percent_decode_str(name).collect::<Vec<_>>();
            !matches!(
                decoded_name.as_slice(),
                b"_HLS_msn" | b"_HLS_part" | b"_HLS_skip"
            )
        })
        .collect::<Vec<_>>();
    let retained_query = retained.join("&");
    let mut clean = url.clone();
    clean.set_query((!retained_query.is_empty()).then_some(retained_query.as_str()));
    clean
}

async fn fetch_bounded_manifest(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    requested_url: Url,
) -> Result<(Url, Vec<u8>, SystemTime), ManifestIntakeError> {
    fetch_manifest_with_options(
        client,
        source_header_fallback,
        emulated,
        origin_context,
        requested_url,
        ManifestFetchOptions::download(ManifestTransportPolicy::HttpsOnly),
    )
    .await
}

async fn fetch_bounded_manifest_with_policy(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    requested_url: Url,
    transport_policy: ManifestTransportPolicy,
) -> Result<(Url, Vec<u8>, SystemTime), ManifestIntakeError> {
    fetch_manifest_with_options(
        client,
        source_header_fallback,
        emulated,
        origin_context,
        requested_url,
        ManifestFetchOptions::download(transport_policy),
    )
    .await
}

async fn fetch_bounded_preview_manifest_with_policy(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    requested_url: Url,
    transport_policy: ManifestTransportPolicy,
) -> Result<(Url, Vec<u8>, SystemTime), ManifestIntakeError> {
    fetch_bounded_preview_manifest_with_options(
        client,
        source_header_fallback,
        emulated,
        origin_context,
        requested_url,
        MANIFEST_LOOKUP_BUDGET,
        ManifestFetchOptions::preview(transport_policy),
    )
    .await
}

async fn fetch_bounded_preview_manifest_with_options(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    requested_url: Url,
    preview_budget: Duration,
    options: ManifestFetchOptions,
) -> Result<(Url, Vec<u8>, SystemTime), ManifestIntakeError> {
    tokio::time::timeout(
        preview_budget,
        fetch_manifest_with_options(
            client,
            source_header_fallback,
            emulated,
            origin_context,
            requested_url,
            options,
        ),
    )
    .await
    .unwrap_or_else(|_| {
        Err(ManifestIntakeError::Unsupported(format!(
            "Native manifest lookup exceeded its {} ms preview budget",
            preview_budget.as_millis()
        )))
    })
}

async fn fetch_manifest_with_options(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    requested_url: Url,
    options: ManifestFetchOptions,
) -> Result<(Url, Vec<u8>, SystemTime), ManifestIntakeError> {
    if !options.transport_policy.accepts_url(&requested_url) {
        return Err(ManifestIntakeError::Failed(gettext(
            "Invalid stream manifest URL",
        )));
    }

    let deadline = LookupDeadline::after(options.request_timeout);
    let mut attempt = 0_u32;
    loop {
        attempt += 1;
        match fetch_manifest_once_with_options(
            client,
            source_header_fallback,
            emulated,
            origin_context,
            &requested_url,
            options,
            deadline,
        )
        .await
        {
            Err(ManifestIntakeError::Retryable(error)) if attempt < options.max_attempts => {
                let delay = MANIFEST_RETRY_BASE_DELAY * attempt;
                tracing::debug!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    error = %error,
                    "retrying transient native manifest request"
                );
                tokio::time::sleep(delay).await;
            }
            result => return result,
        }
    }
}

/// io kinds that come from transient transport conditions (a dropped or
/// restarting peer, a routing/DNS hiccup) rather than deterministic
/// configuration: one retry recovers the common cases.
fn io_kind_is_transient(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind;
    matches!(
        kind,
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::TimedOut
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::AddrNotAvailable
    )
}

fn has_transient_transport_cause(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(cause) = current {
        if cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| io_kind_is_transient(error.kind()))
        {
            return true;
        }
        current = std::error::Error::source(cause);
    }
    false
}

/// Whether a request error is worth retrying: timeouts and transient
/// transport failures (resets, refusals, unreachable networks). DNS
/// failures stay deterministic here — a permanent NXDOMAIN must fall back
/// rather than dead-end in a manual retry loop — as do TLS, redirect
/// policy, and cert failures (handshake resets/timeouts still retry via
/// the transient walk).
pub(super) fn manifest_request_error_is_retryable(error: &reqwest::Error) -> bool {
    error.is_timeout() || has_transient_transport_cause(error)
}

/// Only timeouts and transient transport failures are worth retrying. TLS,
/// redirect-policy and other deterministic failures fall back immediately.
fn manifest_request_error(context: &str, error: reqwest::Error) -> ManifestIntakeError {
    let timed_out = error.is_timeout();
    let connection_reset = has_connection_reset_cause(&error);
    let retryable = manifest_request_error_is_retryable(&error);
    let detail = if timed_out {
        "the request timed out".to_string()
    } else if connection_reset {
        "the connection was reset".to_string()
    } else if error.is_dns() {
        "DNS resolution failed".to_string()
    } else {
        // Reqwest errors may carry the full signed manifest URL. Strip it
        // before using the transport's detailed diagnostic.
        error.without_url().to_string()
    };
    let message = format!("{context}: {detail}");
    if retryable {
        ManifestIntakeError::Retryable(message)
    } else {
        ManifestIntakeError::Unsupported(message)
    }
}

fn has_connection_reset_cause(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(cause) = current {
        if cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset)
        {
            return true;
        }
        current = std::error::Error::source(cause);
    }
    false
}

fn manifest_status_error(
    status: reqwest::StatusCode,
    fetch_mode: ManifestFetchMode,
) -> ManifestIntakeError {
    let message = format!("The stream server returned HTTP {}", status.as_u16());
    let retryable = fetch_mode == ManifestFetchMode::Download
        && (status == reqwest::StatusCode::REQUEST_TIMEOUT
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error());
    if retryable {
        ManifestIntakeError::Retryable(message)
    } else {
        ManifestIntakeError::HttpStatus(status.as_u16(), message)
    }
}

async fn send_manifest_request_once(
    client: &reqwest::Client,
    origin_context: Option<&ManifestOriginContext>,
    include_source_headers: bool,
    requested_url: &Url,
    request_timeout: Duration,
) -> Result<reqwest::Response, ManifestIntakeError> {
    let request = client
        .get(requested_url.clone())
        .timeout(request_timeout)
        .build()
        .map_err(|error| manifest_request_error("Could not retrieve the stream manifest", error))?;
    if let Some(origin_context) = origin_context {
        let response = if include_source_headers {
            origin_context.execute_request(request, true).await
        } else {
            origin_context.execute_without_source_headers(request).await
        };
        return response.map_err(|error| match error {
            crate::download_net::GuardedRequestError::Transport(error) => {
                manifest_request_error("Could not retrieve the stream manifest", error)
            }
            crate::download_net::GuardedRequestError::Policy(message) => {
                ManifestIntakeError::Failed(message)
            }
        });
    }
    client
        .execute(request)
        .await
        .map_err(|error| manifest_request_error("Could not retrieve the stream manifest", error))
}

/// Whether the media edge refused the manifest *token* rather than the shape
/// of the request. The edge states the reason in `x-reason`: `claims_denied`
/// when the token's claims are not satisfied (the session cookies are missing)
/// and `session_duplicated` while the page's own player still holds it.
fn manifest_token_refused(response: &reqwest::Response) -> bool {
    if response.status() != reqwest::StatusCode::FORBIDDEN {
        return false;
    }
    response
        .headers()
        .get("x-reason")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|reason| {
            reason.contains("claims_denied") || reason.contains("session_duplicated")
        })
}

/// Fresh manifest URL re-read from the source page after a token refusal.
///
/// The page mints a new token on every load, so the manifest URL it embeds
/// replaces the one the edge just refused. Only a manifest on the refused
/// URL's host and path is accepted: nothing else in the page may steer the
/// download to a different resource.
fn fresh_manifest_url_from_page(html: &str, stale: &Url) -> Option<Url> {
    let host = stale.host_str()?;
    // The page carries its manifest URL inside a JSON payload, which escapes
    // the separators (`\u002D`, `\u003D`, `\/`).
    let unescaped = html
        .replace("\\u002D", "-")
        .replace("\\u003D", "=")
        .replace("\\/", "/");
    for (index, _) in unescaped.match_indices("http") {
        let candidate = &unescaped[index..];
        let end = candidate
            .find(|character: char| {
                character.is_whitespace()
                    || matches!(character, '"' | '\'' | ',' | '>' | '<' | '\\')
            })
            .unwrap_or(candidate.len());
        let raw = candidate[..end].trim_end_matches([',', ';', ')']);
        let Ok(url) = Url::parse(raw) else {
            continue;
        };
        if url.scheme() != "https" || url.host_str() != Some(host) || &url == stale {
            continue;
        }
        if url.path() != stale.path() {
            continue;
        }
        return Some(url);
    }
    None
}

/// Re-fetch the source page and retry the manifest once with the token it
/// carries. Returns `None` when there is no source page, no fresh URL, or the
/// retry is refused too.
async fn refreshed_manifest_response(
    client: &reqwest::Client,
    origin_context: Option<&ManifestOriginContext>,
    stale: &Url,
    deadline: LookupDeadline,
) -> Option<reqwest::Response> {
    let page_url = Url::parse(origin_context?.source_page.as_deref()?).ok()?;
    let page_response = client
        .get(page_url)
        .timeout(deadline.remaining().ok()?)
        .send()
        .await
        .ok()?;
    if !page_response.status().is_success() {
        return None;
    }
    let page =
        read_bounded_response_with_limit(page_response, MAX_SOURCE_PAGE_BYTES, "source page")
            .await
            .ok()?;
    let html = String::from_utf8_lossy(&page);
    let fresh = fresh_manifest_url_from_page(&html, stale)?;
    tracing::debug!(
        host = %fresh.host_str().unwrap_or_default(),
        "retrying the manifest with the token re-read from the source page"
    );
    send_manifest_request_once(
        client,
        origin_context,
        true,
        &fresh,
        deadline.remaining().ok()?,
    )
    .await
    .ok()
}

async fn fetch_manifest_once_with_options(
    client: &reqwest::Client,
    source_header_fallback: Option<&reqwest::Client>,
    emulated: Option<&crate::download_emulation::EmulatedClient>,
    origin_context: Option<&ManifestOriginContext>,
    requested_url: &Url,
    options: ManifestFetchOptions,
    deadline: LookupDeadline,
) -> Result<(Url, Vec<u8>, SystemTime), ManifestIntakeError> {
    let response = send_manifest_request_once(
        client,
        origin_context,
        true,
        requested_url,
        deadline.remaining()?,
    )
    .await?;
    let mut used_source_header_fallback = false;
    let response = if response.status() == reqwest::StatusCode::FORBIDDEN {
        if let Some(fallback_client) = source_header_fallback {
            // Retry the URL that rejected us: the guarded client may have
            // followed redirects, and the fallback client follows them too,
            // but a resent original URL may already be spent.
            let retry_url = response.url().clone();
            drop(response);
            tracing::debug!(
                host = %retry_url.host_str().unwrap_or_default(),
                "retrying forbidden manifest request without source-page headers"
            );
            used_source_header_fallback = true;
            send_manifest_request_once(
                fallback_client,
                origin_context,
                false,
                &retry_url,
                deadline.remaining()?,
            )
            .await?
        } else {
            response
        }
    } else {
        response
    };
    // The edge can refuse a token the source page minted while it is still
    // well formed (see `manifest_token_refused`). The page issues a fresh one
    // on every load, so re-read it once before giving up on the response.
    let response = if manifest_token_refused(&response) {
        refreshed_manifest_response(client, origin_context, requested_url, deadline)
            .await
            .unwrap_or(response)
    } else {
        response
    };
    let status = response.status();
    if let Some(emulated) = emulated {
        let plan = crate::download_emulation::plan_emulated_retry(
            status,
            requested_url,
            response.url(),
            deadline.0,
            used_source_header_fallback,
            crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
        );

        if let Some(plan) = plan
            && emulated.try_claim_retry()
        {
            tracing::debug!(
                host = %plan.url.host_str().unwrap_or_default(),
                status = status.as_u16(),
                "retrying rejected manifest request with a browser fingerprint"
            );
            drop(response);
            let retry_result = tokio::time::timeout_at(
                plan.deadline,
                emulated.get_bytes(
                    &plan.url,
                    options.max_bytes,
                    plan.remaining,
                    crate::download_emulation::SourceHeaders {
                        referer: plan.include_referer,
                        origin: plan.include_origin,
                    },
                ),
            )
            .await
            .map_err(|_| "The emulated retry timed out".to_string())
            .and_then(|result| result);
            match retry_result {
                Ok((emulated_status, body, server_now)) if emulated_status.is_success() => {
                    // No redirect is followed by the emulated client.
                    return Ok((plan.url, body, server_now));
                }
                Ok((emulated_status, _, _)) => {
                    tracing::debug!(
                        status = emulated_status.as_u16(),
                        "browser-fingerprint retry was rejected too"
                    );
                    return Err(manifest_status_error(status, options.mode));
                }
                Err(error) => {
                    tracing::debug!(error = %error, "browser-fingerprint retry failed");
                    return Err(manifest_status_error(status, options.mode));
                }
            }
        }
    }
    if !status.is_success() {
        return Err(manifest_status_error(status, options.mode));
    }
    let final_url = response.url().clone();
    if !options.transport_policy.accepts_url(&final_url) {
        return Err(ManifestIntakeError::Failed(gettext(
            "The stream manifest redirected to an unsafe URL",
        )));
    }
    // DASH availability is defined against the server's wall clock. Using its
    // Date header avoids local clock skew turning future segments into misses
    // or not-yet-complete segments into premature fetches.
    let server_now = response
        .headers()
        .get(reqwest::header::DATE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok())
        .unwrap_or_else(SystemTime::now);
    let body =
        read_bounded_response_with_limit(response, options.max_bytes, "stream manifest").await?;
    Ok((final_url, body, server_now))
}

fn has_hex_fingerprint(value: &str, prefix: &str, length: usize) -> bool {
    value.strip_prefix(prefix).is_some_and(|fingerprint| {
        fingerprint.len() == length && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// Check persisted source metadata before restoring a native queue row.
pub(crate) fn valid_source(source: &crate::media_types::ManifestSource) -> bool {
    let Ok(url) = Url::parse(&source.url) else {
        return false;
    };
    // Opaque HTTPS endpoints are valid only when preview preserved a
    // protocol identity from an authenticated browser hint or server MIME.
    // Both paths still revalidate the response body signature on restore.
    let expected_hint = (source.authenticated_manifest_hint || source.content_type_identified)
        .then_some(match source.kind {
            crate::media_types::ManifestKind::Hls => crate::extension_server::ManifestHint::Hls,
            crate::media_types::ManifestKind::Dash => crate::extension_server::ManifestHint::Dash,
        });
    if !is_native_manifest_candidate(&url, ManifestTransportPolicy::HttpsOnly, expected_hint)
        || native_manifest_kind(&url).is_some_and(|kind| kind != source.kind)
        || source.representation_key.is_empty()
    {
        return false;
    }
    let video_key_is_valid = match source.kind {
        crate::media_types::ManifestKind::Hls => {
            (source.representation_key.as_str() == "hls-media"
                && source.audio_key.is_none()
                && source.subtitle_key.is_none())
                || has_hex_fingerprint(&source.representation_key, "hls-variant-", 32)
                || has_hex_fingerprint(&source.representation_key, "hls-variant-", 64)
        }
        crate::media_types::ManifestKind::Dash => {
            has_hex_fingerprint(&source.representation_key, "dash-", 32)
                || has_hex_fingerprint(&source.representation_key, "dash-live-", 32)
        }
    };
    let audio_key_is_valid = source
        .audio_key
        .as_deref()
        .is_none_or(|key| match source.kind {
            crate::media_types::ManifestKind::Hls => has_hex_fingerprint(key, "hls-audio-", 32),
            crate::media_types::ManifestKind::Dash => {
                has_hex_fingerprint(key, "dash-", 32) || has_hex_fingerprint(key, "dash-live-", 32)
            }
        });
    let subtitle_key_is_valid =
        source
            .subtitle_key
            .as_deref()
            .is_none_or(|key| match source.kind {
                crate::media_types::ManifestKind::Hls => {
                    has_hex_fingerprint(key, "hls-subtitle-", 32)
                }
                crate::media_types::ManifestKind::Dash => {
                    has_hex_fingerprint(key, "dash-", 32)
                        || has_hex_fingerprint(key, "dash-live-", 32)
                }
            });
    video_key_is_valid && audio_key_is_valid && subtitle_key_is_valid
}

pub(crate) async fn read_bounded_response_with_limit(
    response: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, ManifestIntakeError> {
    use crate::response_body::BoundedBodyError;

    let content_length = response.content_length();
    let stream = response.bytes_stream();
    // Every caller bounds the whole request with its own deadline, so the shared
    // reader's per-chunk deadline is not this read's limiter: a day out is
    // unreachable for a bounded body.
    crate::response_body::read_bounded_stream(
        stream,
        content_length,
        u64::try_from(max_bytes).unwrap_or(u64::MAX),
        tokio::time::Instant::now() + std::time::Duration::from_secs(24 * 60 * 60),
    )
    .await
    .map_err(|error| match error {
        BoundedBodyError::TooLarge => {
            ManifestIntakeError::Unsupported(format!("The {context} exceeds its byte limit"))
        }
        BoundedBodyError::DeadlineExceeded => ManifestIntakeError::Retryable(format!(
            "Could not read the {context}: the request timed out"
        )),
        BoundedBodyError::Stream(error) => {
            manifest_request_error(&format!("Could not read the {context}"), error)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_server::handoff_cookie_hash;
    use crate::manifest_plan::{
        hls_audio_rendition_key, hls_audio_rendition_keys, hls_variant_key, hls_variant_keys,
    };

    /// A token refused by the media edge is replaced by re-reading the page
    /// that minted it. Its JSON escapes the separators, so the scan has to
    /// unescape before matching, and it must only accept the same manifest.
    #[test]
    fn a_refused_token_is_replaced_by_the_one_the_source_page_embeds() {
        // The page mints a fresh token for the same manifest: same edge host,
        // same path, only the token differs.
        let stale = Url::parse(
            "https://edge7-sof.live.mmcdn.com/v1/edge/streams/origin.room.01ABC/llhls.m3u8?token=OLD",
        )
        .expect("stale manifest URL");
        let page = r#"<script>window.__config = {"hls_source": "https://edge7\u002Dsof.live.mmcdn.com/v1/edge/streams/origin.room.01ABC/llhls.m3u8?token\u003DNEW", "poster": "https://edge7-sof.live.mmcdn.com/img.jpg"}</script>"#;
        assert_eq!(
            fresh_manifest_url_from_page(page, &stale).map(|url| url.to_string()),
            Some(
                "https://edge7-sof.live.mmcdn.com/v1/edge/streams/origin.room.01ABC/llhls.m3u8?token=NEW"
                    .to_string()
            ),
            "the page's own manifest URL replaces the refused one"
        );
    }

    #[test]
    fn a_page_link_to_another_resource_or_host_is_not_a_refresh() {
        let stale = Url::parse(
            "https://edge3-sof.live.mmcdn.com/v1/edge/streams/origin.room.01ABC/llhls.m3u8?token=OLD",
        )
        .expect("stale manifest URL");
        let other_host =
            r#""https://other.example.com/v1/edge/streams/origin.room.01ABC/llhls.m3u8?token=NEW""#;
        assert_eq!(fresh_manifest_url_from_page(other_host, &stale), None);
        let other_path = r#""https://edge3-sof.live.mmcdn.com/other/room/llhls.m3u8?token=NEW""#;
        assert_eq!(fresh_manifest_url_from_page(other_path, &stale), None);
        let same_url = r#""https://edge3-sof.live.mmcdn.com/v1/edge/streams/origin.room.01ABC/llhls.m3u8?token=OLD""#;
        assert_eq!(fresh_manifest_url_from_page(same_url, &stale), None);
        let image_only =
            r#""https://edge3-sof.live.mmcdn.com/v1/edge/streams/origin.room.01ABC/poster.jpg""#;
        assert_eq!(fresh_manifest_url_from_page(image_only, &stale), None);
    }

    #[tokio::test]
    async fn hls_probe_cross_origin_redirect_uses_header_free_fallback() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let first_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind first probe listener");
        let first_address = first_listener.local_addr().expect("first probe address");
        let second_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind second probe listener");
        let second_address = second_listener.local_addr().expect("second probe address");

        let first_url = format!("http://{first_address}/master.m3u8");
        let source_page = format!("http://{first_address}/watch");
        let location = format!("http://{second_address}/segment.ts");
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

        let first_server = tokio::spawn(async move {
            let (socket, _) = first_listener.accept().await.expect("accept first probe");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let count = socket
                    .read_line(&mut line)
                    .await
                    .expect("read first request");
                assert_ne!(count, 0, "first request ended before headers");
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(redirect.as_bytes())
                .await
                .expect("write probe redirect");
            request
        });
        let second_server = tokio::spawn(async move {
            let (socket, _) = second_listener.accept().await.expect("accept second probe");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let count = socket
                    .read_line(&mut line)
                    .await
                    .expect("read redirected request");
                assert_ne!(count, 0, "redirected request ended before headers");
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(response)
                .await
                .expect("write redirected response");
            request
        });

        let referer = crate::referrer::RefererContext {
            source: &source_page,
            target: &first_url,
        };
        let clients = build_manifest_attempt_clients(None, None, None, Some(referer), &first_url)
            .expect("build guarded manifest attempt clients");
        let url = Url::parse(&first_url).expect("parse HLS media URL");
        let response = send_hls_probe_request(
            &clients.primary,
            clients.origin_context.as_ref(),
            true,
            &url,
            Some("bytes=0-0"),
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .expect("follow guarded probe redirect");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let first_request = first_server.await.expect("first probe server task");
        let second_request = second_server.await.expect("second probe server task");
        assert!(
            first_request
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&format!(
                    "referer: http://{first_address}/"
                ))),
            "same-origin probe request should retain its Referer: {first_request}"
        );
        assert!(
            !second_request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("referer:")),
            "cross-origin probe redirect must use the header-free client: {second_request}"
        );
        assert!(
            second_request
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&format!("origin: http://{first_address}"))),
            "cross-origin probe redirect must recalculate Origin: {second_request}"
        );
    }

    #[test]
    fn signed_master_query_is_inherited_only_by_same_origin_renditions() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",DEFAULT=YES,AUTOSELECT=YES,URI="audio.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",URI="https://other.example.test/subs.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="aud",SUBTITLES="subs"
video.m3u8
"#;
        let mut master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8?t=token&s=signature&e=86400",
            body,
        )
        .expect("HLS master");
        inherit_hls_master_query_parameters(
            &Url::parse("https://cdn.example.test/master.m3u8?t=token&s=signature&e=86400")
                .expect("signed master URL"),
            &mut master,
        );
        assert!(master.variants[0].url.query().is_some_and(|query| {
            query.contains("t=token") && query.contains("s=signature") && query.contains("e=86400")
        }));
        assert!(
            master.audio_renditions[0]
                .url
                .as_ref()
                .is_some_and(|url| { url.query().is_some_and(|query| query.contains("t=token")) })
        );
        assert_eq!(master.subtitle_renditions[0].url.query(), None);
    }

    #[test]
    fn persisted_source_requires_endpoint_evidence_or_verified_opaque_handoff() {
        let mut source = crate::media_types::ManifestSource {
            url: "https://cdn.example.test/api/playback?id=opaque".to_string(),
            kind: crate::media_types::ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };

        assert!(
            !valid_source(&source),
            "an arbitrary HTTPS path must not be accepted as a durable manifest source"
        );

        source.authenticated_manifest_hint = true;
        assert!(
            valid_source(&source),
            "an opaque URL is retained only when preview recorded the authenticated hint"
        );

        source.authenticated_manifest_hint = false;
        source.content_type_identified = true;
        assert!(
            valid_source(&source),
            "an opaque URL is restorable when preview verified its response MIME and body signature"
        );

        source.content_type_identified = false;
        source.url = "https://cdn.example.test/hls/playlist.txt?token=x".to_string();
        assert!(
            valid_source(&source),
            "a text-HLS endpoint remains valid without a transient hint"
        );

        source.url = "https://cdn.example.test/media.m3u8?token=x".to_string();
        assert!(
            valid_source(&source),
            "a conventional HLS endpoint remains valid without a transient hint"
        );

        source.url = "https://cdn.example.test/media.m3u?token=x".to_string();
        assert!(
            valid_source(&source),
            "a conventional .m3u HLS endpoint remains valid without a transient hint"
        );
    }

    #[test]
    fn native_manifest_gate_accepts_m3u_and_m3u8_playlist_paths() {
        assert!(supports("https://cdn.example.test/playlist.m3u"));
        assert!(supports("https://cdn.example.test/PLAYLIST.M3U"));
        assert!(supports("https://cdn.example.test/playlist.m3u8"));
        assert!(!supports("http://cdn.example.test/playlist.m3u"));
    }

    #[test]
    fn native_manifest_gate_does_not_treat_m3u_query_hints_as_hls() {
        for key in ["format", "type", "ext", "manifest"] {
            assert!(
                !supports(&format!("https://cdn.example.test/api/channels?{key}=m3u")),
                "type=m3u-style channel-list hints must remain on the yt-dlp path ({key})"
            );
        }

        assert!(
            supports("https://cdn.example.test/api/channels.m3u?type=m3u"),
            "the .m3u path suffix remains a native HLS candidate"
        );
    }

    #[test]
    fn youtube_urls_never_enter_native_intake_with_manifest_shapes() {
        // RED before the fix: these URLs match the manifest extension/query arms.
        assert!(!supports("https://www.youtube.com/watch?v=x&format=m3u8"));
        assert!(!supports("https://www.youtube.com/playlist.m3u8"));
        assert!(!supports("https://youtu.be/x.mpd"));
        assert!(
            supports("https://cdn.example.test/watch?v=x&format=m3u8"),
            "the format query still admits non-YouTube hosts"
        );
    }

    #[test]
    fn native_manifest_gate_accepts_explicit_format_query_hints() {
        assert!(!supports("https://cdn.example.test/stream?format=m3u"));
        assert!(supports("https://cdn.example.test/stream?format=m3u8"));
        assert!(supports(
            "https://cdn.example.test/stream?type=application/dash%2Bxml"
        ));
        assert!(!supports("https://cdn.example.test/watch?v=video"));
        assert!(!supports("http://cdn.example.test/stream?format=m3u8"));
    }

    #[test]
    fn authenticated_protocol_hint_accepts_secure_opaque_manifest_urls() {
        use crate::extension_server::ManifestHint;

        assert!(supports_with_hint(
            "https://cdn.example.test/hls/playlist.txt?token=x",
            Some(ManifestHint::Hls),
        ));
        assert!(supports_with_hint(
            "https://cdn.example.test/api/watch?id=123",
            Some(ManifestHint::Hls),
        ));
        assert!(supports_with_hint(
            "https://cdn.example.test/api/manifest?id=123",
            Some(ManifestHint::Dash),
        ));
        assert!(supports(
            "https://cdn.example.test/hls/playlist.txt?token=x"
        ));
        assert!(!supports_with_hint(
            "http://cdn.example.test/api/watch?id=123",
            Some(ManifestHint::Hls),
        ));
        assert!(!supports_with_hint(
            "https://www.youtube.com/api/watch?id=123",
            Some(ManifestHint::Dash),
        ));
        assert!(!supports_with_hint(
            "https://user:pass@cdn.example.test/api/watch?id=123",
            Some(ManifestHint::Dash),
        ));
    }

    #[test]
    fn txt_hls_endpoint_rejects_url_userinfo_without_a_hint() {
        let credentialed = "https://u:p@cdn.example.test/hls/playlist.txt?token=x";

        assert!(
            !supports(credentialed),
            "the implicit named-text endpoint path must reject URL credentials"
        );
        assert!(
            !is_text_hls_endpoint_url(credentialed),
            "the durable text-HLS endpoint predicate must reject URL credentials"
        );
    }

    #[test]
    fn txt_endpoint_keeps_hls_expectation_without_transient_hint() {
        let playlist =
            Url::parse("https://cdn.example.test/hls/playlist.txt?token=x").expect("playlist URL");
        let ordinary =
            Url::parse("https://cdn.example.test/hls/playlist.mpd").expect("ordinary manifest URL");

        assert_eq!(
            effective_manifest_hint(&playlist, None),
            Some(crate::extension_server::ManifestHint::Hls),
        );
        assert_eq!(effective_manifest_hint(&ordinary, None), None);
    }

    #[test]
    fn transient_transport_kinds_are_retryable() {
        // Brief network drops surface as these io kinds from the transport;
        // classifying them Unsupported ends the native path (and its
        // staged progress) where one retry would have recovered.
        use std::io::ErrorKind;
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
            ErrorKind::TimedOut,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkUnreachable,
            ErrorKind::AddrNotAvailable,
        ] {
            assert!(io_kind_is_transient(kind), "{kind:?} must retry");
        }
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidInput,
            ErrorKind::InvalidData,
            ErrorKind::NotFound,
        ] {
            assert!(!io_kind_is_transient(kind), "{kind:?} must fall back");
        }
    }

    #[test]
    fn blocking_reload_requests_get_a_hold_sized_timeout() {
        // Draft Section 6.2.5.2 lets servers hold a blocking request for
        // three target durations before answering 503; the client request
        // timeout must cover that hold instead of aborting it at 20 s.
        assert_eq!(
            live_playlist_request_timeout(6, true),
            Duration::from_secs(23)
        );
        assert_eq!(
            live_playlist_request_timeout(2, true),
            Duration::from_secs(20),
            "short holds keep the base manifest timeout"
        );
        assert_eq!(
            live_playlist_request_timeout(6, false),
            Duration::from_secs(20),
            "non-blocking polls keep the base manifest timeout"
        );
        assert_eq!(
            live_playlist_request_timeout(u64::MAX, true),
            Duration::from_secs(185),
            "a hostile target duration stays capped"
        );
    }

    #[test]
    fn manifest_status_error_carries_the_status_code() {
        // Poll resync logic keys off a typed 400 (blocking-reload advance
        // limit), not formatted message text.
        assert!(matches!(
            manifest_status_error(
                reqwest::StatusCode::BAD_REQUEST,
                ManifestFetchMode::Download
            ),
            ManifestIntakeError::HttpStatus(400, _)
        ));
        assert!(matches!(
            manifest_status_error(reqwest::StatusCode::NOT_FOUND, ManifestFetchMode::Download),
            ManifestIntakeError::HttpStatus(404, _)
        ));
        assert!(matches!(
            manifest_status_error(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                ManifestFetchMode::Download
            ),
            ManifestIntakeError::Retryable(_)
        ));
    }

    #[test]
    fn typed_protocol_hints_require_the_matching_manifest_signature() {
        use crate::extension_server::ManifestHint;
        let hls = crate::media_types::ManifestKind::Hls;
        let dash = crate::media_types::ManifestKind::Dash;
        let mpd = br#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011"/>"#;
        let playlist = b"#EXTM3U\n#EXT-X-ENDLIST";

        assert_eq!(
            manifest_kind_for_response(None, playlist, Some(ManifestHint::Hls))
                .expect("HLS body should satisfy the HLS hint"),
            hls,
        );
        assert_eq!(
            manifest_kind_for_response(None, mpd, Some(ManifestHint::Dash))
                .expect("MPD body should satisfy the DASH hint"),
            dash,
        );
        assert_eq!(
            manifest_kind_for_response(None, playlist, Some(ManifestHint::Auto))
                .expect("auto hint should identify HLS from the body"),
            hls,
        );
        assert_eq!(
            manifest_kind_for_response(None, mpd, Some(ManifestHint::Auto))
                .expect("auto hint should identify DASH from the body"),
            dash,
        );
        assert!(
            manifest_kind_for_response(
                None,
                b"\xef\xbb\xbf#EXTM3U\n#EXT-X-ENDLIST",
                Some(ManifestHint::Hls),
            )
            .is_err(),
            "a BOM-prefixed body must not satisfy the HLS hint (RFC 8216 Section 4.1)"
        );
        assert!(
            manifest_kind_for_response(
                None,
                b"  #EXTM3U\n#EXT-X-ENDLIST",
                Some(ManifestHint::Auto)
            )
            .is_err(),
            "leading whitespace before EXTM3U must not classify as HLS"
        );
        assert!(manifest_kind_for_response(None, mpd, Some(ManifestHint::Hls)).is_err());
        assert!(manifest_kind_for_response(None, playlist, Some(ManifestHint::Dash)).is_err());
        assert!(
            manifest_kind_for_response(
                None,
                b"<!doctype html><html></html>",
                Some(ManifestHint::Dash),
            )
            .is_err(),
            "HTML must yield to yt-dlp",
        );
        assert!(
            manifest_kind_for_response(
                None,
                b"<!doctype html><html></html>",
                Some(ManifestHint::Auto),
            )
            .is_err(),
            "the auto hint must not accept HTML",
        );
    }

    #[test]
    fn persisted_native_hls_source_restores_with_its_verified_protocol_hint() {
        use crate::media_types::{ManifestKind, ManifestSource};

        let source = ManifestSource {
            url: "https://cdn.example.test/hls/playlist.txt?token=x".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };
        assert!(valid_source(&source));

        // Old queue payloads predate the explicit retry-fallback permission and
        // must default to native resume rather than backend switching.
        let mut legacy = serde_json::to_value(&source).expect("serialize manifest source");
        legacy
            .as_object_mut()
            .expect("manifest source object")
            .remove("authenticated_manifest_hint");
        let restored: ManifestSource =
            serde_json::from_value(legacy).expect("restore legacy manifest source");
        assert!(!restored.authenticated_manifest_hint);

        let mut opted_in = source.clone();
        opted_in.authenticated_manifest_hint = true;
        let encoded = serde_json::to_value(&opted_in).expect("serialize opted-in source");
        let restored: ManifestSource =
            serde_json::from_value(encoded).expect("restore opted-in source");
        assert!(restored.authenticated_manifest_hint);

        // Old queues serialized the evidence under the fallback behavior name.
        let mut legacy_alias = serde_json::to_value(&source).expect("serialize manifest source");
        let object = legacy_alias
            .as_object_mut()
            .expect("manifest source object");
        object.remove("authenticated_manifest_hint");
        object.insert(
            "fallback_on_retryable_failure".to_string(),
            serde_json::Value::Bool(true),
        );
        let restored_alias: ManifestSource =
            serde_json::from_value(legacy_alias).expect("read legacy evidence field alias");
        assert!(restored_alias.authenticated_manifest_hint);

        // An ordinary page URL is not an unhinted native candidate. A persisted
        // source retains its previously verified protocol hint, but the response
        // signature is checked again before the body is parsed during download.
        let mut ordinary_page = source;
        ordinary_page.url = "https://cdn.example.test/notes.html".to_string();
        ordinary_page.authenticated_manifest_hint = true;
        assert!(!supports(&ordinary_page.url));
        assert!(
            valid_source(&ordinary_page),
            "a previously verified opaque response keeps its typed handoff hint on restore"
        );
    }

    #[test]
    fn persisted_manifest_kind_restores_opaque_hls_and_dash_urls() {
        use crate::media_types::{ManifestKind, ManifestSource};

        let mut source = ManifestSource {
            url: "https://cdn.example.test/api/live?id=opaque-hls".to_string(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: true,
            content_type_identified: false,
            representation_key: "hls-media".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };
        assert!(valid_source(&source));

        source.url = "https://cdn.example.test/api/live?id=opaque-dash".to_string();
        source.kind = ManifestKind::Dash;
        source.representation_key = format!("dash-{}", "a".repeat(32)).into();
        assert!(valid_source(&source));

        source.url = "http://cdn.example.test/api/live?id=opaque-dash".to_string();
        assert!(
            !valid_source(&source),
            "persisted typed manifests remain HTTPS-only"
        );
        source.url = "https://user:pass@cdn.example.test/api/live?id=opaque-dash".to_string();
        assert!(
            !valid_source(&source),
            "persisted typed manifests reject URL userinfo"
        );
    }

    #[test]
    fn opaque_manifest_urls_are_distinguished_from_durable_manifest_endpoints() {
        assert!(is_opaque_manifest_url(
            "https://cdn.example.test/api/live?id=1"
        ));
        assert!(is_opaque_manifest_url("https://cdn.example.test/manifest"));
        assert!(is_opaque_manifest_url("https://cdn.example.test/master"));
        assert!(!is_opaque_manifest_url(
            "https://cdn.example.test/master.m3u8"
        ));
        assert!(!is_opaque_manifest_url(
            "https://cdn.example.test/stream?format=m3u8"
        ));
        assert!(!is_opaque_manifest_url(
            "http://cdn.example.test/api/live?id=1"
        ));
    }

    #[test]
    fn native_manifest_gate_accepts_only_named_extensionless_endpoints() {
        assert!(supports("https://cdn.example.test/master"));
        assert!(supports("https://cdn.example.test/live/playlist?token=x"));
        assert!(supports("https://cdn.example.test/manifest"));
        assert!(!supports("https://cdn.example.test/watch"));
        assert!(!supports("https://cdn.example.test/index"));
    }

    #[test]
    fn text_hls_candidates_use_the_txt_extension_only() {
        assert!(supports("https://cdn.example.test/hls/index.txt"));
        assert!(supports(
            "https://cdn.example.test/hls/playlist.txt?token=x"
        ));
        assert!(is_text_hls_endpoint_url(
            "https://cdn.example.test/hls/index.txt"
        ));
        assert!(!supports("https://cdn.example.test/hls/index.json"));
        assert!(!supports("https://cdn.example.test/hls/index"));
        assert!(!supports("http://cdn.example.test/hls/index.txt"));
        assert!(!supports("https://www.youtube.com/hls/index.txt"));
        assert!(!is_text_hls_endpoint_url(
            "https://www.youtube.com/hls/index.txt"
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn text_plain_playlist_txt_is_parsed_as_native_hls() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind text playlist fixture");
        let address = listener.local_addr().expect("fixture address");
        let response_body = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:3\n",
            "#EXT-X-TARGETDURATION:4\n",
            "#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXTINF:4.0,\n",
            "segment0.ts\n",
            "#EXT-X-ENDLIST\n"
        )
        .to_string();
        let server_body = response_body.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept manifest request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read manifest request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                assert!(request.len() < 16 * 1024, "request headers stay bounded");
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                server_body.len(),
                server_body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write text playlist response");
        });

        let url = format!("http://{address}/hls/playlist.txt?token=1");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("text/plain HLS lookup")
            .expect("text playlist should enter native intake");
        server.await.expect("fixture server task");

        let NativeManifest::HlsMedia(plan) = lookup.manifest else {
            panic!("text/plain HLS body should produce a native media playlist");
        };
        assert_eq!(lookup.source_url, url);
        assert!(
            plan.playlist_received_at.is_some(),
            "the direct HLS media response receive time must be retained"
        );
        assert_eq!(plan.resources.len(), 1);
        assert_eq!(
            plan.resources[0].url.as_str(),
            format!("https://{address}/hls/segment0.ts?token=1")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dash_patch_failure_keeps_the_full_mpd_capture() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind patch fallback fixture");
        let address = listener.local_addr().expect("fixture address");
        let mpd = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <PatchLocation ttl="60">http://{address}/patch.xml</PatchLocation>
  <Period duration="PT2S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="1" media="s-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        );
        let server = tokio::spawn(async move {
            let responses = [
                format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Type: application/dash+xml\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\r\n{mpd}",
                    mpd.len()
                ),
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
            ];
            for response in responses {
                let (mut socket, _) = listener.accept().await.expect("accept fixture request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.expect("read fixture request");
                    assert_ne!(read, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write fixture response");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local patch fallback client");
        let url = format!("http://{address}/manifest.mpd");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("a failed patch falls back to the full MPD")
            .expect("the full MPD is a native DASH presentation");
        server.await.expect("patch fallback fixture task");

        let NativeManifest::Dash(plan) = lookup.manifest else {
            panic!("the full MPD should plan as native DASH");
        };
        assert_eq!(plan.video_representations.len(), 1);
        assert_eq!(
            plan.video_representations[0].representation_id.as_deref(),
            Some("v1")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lookup_retries_share_one_deadline() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind stalled lookup fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            // Hold the first connection open without a response; later retry
            // connections queue behind it and are never served either.
            let (_socket, _) = listener.accept().await.expect("accept lookup request");
            std::future::pending::<()>().await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local lookup client");
        let url =
            Url::parse(&format!("http://{address}/manifest.mpd")).expect("lookup fixture URL");
        let options = ManifestFetchOptions {
            transport_policy: ManifestTransportPolicy::HttpFixture,
            request_timeout: Duration::from_millis(300),
            max_attempts: 3,
            mode: ManifestFetchMode::Preview,
            max_bytes: MAX_MANIFEST_BYTES,
        };
        let started = std::time::Instant::now();
        let result = fetch_manifest_with_options(&client, None, None, None, url, options).await;
        let elapsed = started.elapsed();

        assert!(result.is_err(), "a stalled lookup must fail");
        assert!(
            elapsed < Duration::from_millis(1200),
            "retries must consume the lookup budget instead of extending it: {elapsed:?}"
        );
        server.abort();
    }

    #[test]
    fn manifest_retry_plan_keeps_referer_only_on_the_requested_origin() {
        let requested = Url::parse("https://media.example.test/start.m3u8").expect("requested URL");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let same_origin =
            Url::parse("https://media.example.test/final.m3u8").expect("same-origin URL");
        let other_host = Url::parse("https://cdn.example.test/final.m3u8").expect("other-host URL");
        let other_port =
            Url::parse("https://media.example.test:8443/final.m3u8").expect("other-port URL");

        let same = crate::download_emulation::plan_emulated_retry(
            reqwest::StatusCode::FORBIDDEN,
            &requested,
            &same_origin,
            deadline,
            false,
            crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
        )
        .expect("same-origin retry plan");
        assert!(same.include_referer);
        assert!(same.include_origin);

        for rejected in [&other_host, &other_port] {
            let cross = crate::download_emulation::plan_emulated_retry(
                reqwest::StatusCode::FORBIDDEN,
                &requested,
                rejected,
                deadline,
                false,
                crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
            )
            .expect("cross-origin retry plan");
            assert!(!cross.include_referer);
            assert!(cross.include_origin);
        }

        let fallback = crate::download_emulation::plan_emulated_retry(
            reqwest::StatusCode::FORBIDDEN,
            &requested,
            &same_origin,
            deadline,
            true,
            crate::download_emulation::RetryHeaderPolicy::MediaSubresource,
        )
        .expect("header-free retry plan");
        assert!(!fallback.include_referer);
        assert!(!fallback.include_origin);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn redirect_then_rejection_retries_the_final_url() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind redirect fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let expected_paths = ["/start.m3u8", "/final.m3u8", "/final.m3u8"];
            for (attempt, expected_path) in expected_paths.iter().enumerate() {
                let (mut socket, _) = listener.accept().await.expect("accept redirect request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket
                        .read(&mut chunk)
                        .await
                        .expect("read redirect request");
                    assert_ne!(read, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("request path");
                assert_eq!(
                    path, *expected_path,
                    "attempt {attempt} must target the expected URL"
                );
                let response: Vec<u8> = match attempt {
                    0 => b"HTTP/1.1 302 Found\r\nLocation: /final.m3u8\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    1 => b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    _ => {
                        let body = "#EXTM3U\n#EXT-X-ENDLIST\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .into_bytes()
                    }
                };
                socket
                    .write_all(&response)
                    .await
                    .expect("write redirect response");
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build redirect fixture client");
        let emulated = crate::download_emulation::EmulatedClient::new(None, None, None)
            .expect("build the emulated retry client");
        let url = Url::parse(&format!("http://{address}/start.m3u8")).expect("redirect URL");
        let options = ManifestFetchOptions {
            transport_policy: ManifestTransportPolicy::HttpFixture,
            request_timeout: Duration::from_secs(5),
            max_attempts: 1,
            mode: ManifestFetchMode::Download,
            max_bytes: MAX_MANIFEST_BYTES,
        };
        let (final_url, body, _) =
            fetch_manifest_with_options(&client, None, Some(&emulated), None, url, options)
                .await
                .expect("the retry fetches the redirected URL");
        server.await.expect("redirect fixture task");

        assert_eq!(
            final_url.as_str(),
            format!("http://{address}/final.m3u8").as_str()
        );
        assert_eq!(body.as_slice(), b"#EXTM3U\n#EXT-X-ENDLIST\n".as_slice());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hls_probe_requests_only_its_capped_prefix() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind probe fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept probe request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read probe request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let expected = format!("range: bytes=0-{}", HLS_PROBE_MAX_RESOURCE_BYTES - 1);
            assert!(
                request.contains(&expected),
                "the probe must request only its capped prefix: {request}"
            );
            socket
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-99/10000000\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write probe headers");
            socket
                .write_all(&[7_u8; 100])
                .await
                .expect("write probe body");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local probe client");
        let resource = crate::manifest::HlsResource {
            url: Url::parse(&format!("http://{address}/segment.ts")).expect("probe URL"),
            range: None,
            filename: "segment.ts".to_string(),
            kind: crate::manifest::HlsResourceKind::Segment,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let probed = fetch_hls_probe_resource(
            &client,
            None,
            None,
            ManifestTransportPolicy::HttpFixture,
            &resource,
            deadline,
            HLS_PROBE_MAX_RESOURCE_BYTES,
        )
        .await;

        server.await.expect("probe fixture task");
        let (bytes, complete) = probed.expect("capped probe prefix is accepted");
        assert_eq!(bytes, vec![7_u8; 100]);
        assert!(
            !complete,
            "a truncated segment must not report a measured bitrate"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hls_probe_caps_a_declared_range_larger_than_its_limit() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind ranged probe fixture");
        let address = listener.local_addr().expect("fixture address");
        let cap = u64::try_from(HLS_PROBE_MAX_RESOURCE_BYTES).expect("probe cap fits u64");
        let offset = 1412_u64;
        let declared_length = 2 * cap;
        let capped_end = offset + cap - 1;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept ranged probe request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read ranged probe request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let expected = format!("range: bytes={offset}-{capped_end}");
            assert!(
                request.contains(&expected),
                "the probe must request only the capped prefix of a larger range: {request}"
            );
            let body = vec![7_u8; HLS_PROBE_MAX_RESOURCE_BYTES];
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {offset}-{capped_end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                offset + declared_length,
                body.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write ranged probe headers");
            socket
                .write_all(&body)
                .await
                .expect("write ranged probe body");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local ranged probe client");
        let resource = crate::manifest::HlsResource {
            url: Url::parse(&format!("http://{address}/segment.m4s")).expect("ranged probe URL"),
            range: Some(crate::manifest::ManifestByteRange {
                offset,
                length: declared_length,
            }),
            filename: "segment.m4s".to_string(),
            kind: crate::manifest::HlsResourceKind::Segment,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let probed = fetch_hls_probe_resource(
            &client,
            None,
            None,
            ManifestTransportPolicy::HttpFixture,
            &resource,
            deadline,
            HLS_PROBE_MAX_RESOURCE_BYTES,
        )
        .await;

        let (bytes, complete) =
            probed.expect("a declared range larger than the cap is probed by prefix");
        server.await.expect("ranged probe fixture task");
        assert_eq!(bytes.len(), HLS_PROBE_MAX_RESOURCE_BYTES);
        assert!(
            !complete,
            "a capped prefix must not report a measured bitrate"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn network_utc_timing_bounds_the_body_read() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind UTC timing fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept UTC timing request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read UTC timing request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            // Headers arrive, the body never does: the read must hit the deadline.
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 64\r\n\r\n2026-",
                )
                .await
                .expect("write partial UTC timing response");
            std::future::pending::<()>().await;
        });

        let body = format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="2020-01-01T00:00:00Z"
     minimumUpdatePeriod="PT2S"
     timeShiftBufferDepth="PT10S">
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:http-iso:2014" value="http://{address}/clock"/>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local UTC timing client");
        let server_now = SystemTime::UNIX_EPOCH + Duration::from_secs(42);
        let resolved = resolve_network_utc_timing_within(
            &client,
            &body,
            server_now,
            None,
            Duration::from_millis(100),
        )
        .await;

        assert_eq!(
            resolved, server_now,
            "a stalled body keeps the header clock"
        );
        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn non_hls_m3u_channel_list_is_unsupported_for_native_intake() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind IPTV playlist fixture");
        let address = listener.local_addr().expect("fixture address");
        let body = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"channel-1\",Example Channel\n",
            "https://cdn.example.test/channel-1.ts\n"
        );
        let response_body = body.to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept playlist request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read playlist request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                assert!(request.len() < 16 * 1024, "request headers stay bounded");
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/x-mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write IPTV playlist response");
        });

        let url = format!("http://{address}/channels.m3u?type=m3u");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let result = lookup_with_http_fixture_client(&client, &url).await;
        server.await.expect("IPTV playlist fixture task");

        assert!(
            matches!(result, Err(ManifestIntakeError::Unsupported(_))),
            "a channel-list body must not become a native HLS plan; it should yield the yt-dlp fallback outcome"
        );
    }

    #[tokio::test]
    async fn youtube_playlist_page_skips_native_preview_before_any_request() {
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            lookup("https://www.youtube.com/playlist?list=PL_test", None, None),
        )
        .await
        .expect("YouTube playlist URLs must be rejected before any manifest request");

        assert!(
            result
                .expect("ordinary YouTube playlist pages do not enter native intake")
                .is_none(),
            "the endpoint-name heuristic must not route YouTube pages to native intake"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn extensionless_master_endpoint_is_sniffed_as_hls() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind extensionless manifest fixture");
        let address = listener.local_addr().expect("fixture address");
        let body = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:3\n",
            "#EXT-X-TARGETDURATION:4\n",
            "#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXTINF:4.0,\n",
            "segment0.ts\n",
            "#EXT-X-ENDLIST\n"
        );
        let response_body = body.to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept manifest request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read manifest request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                assert!(request.len() < 16 * 1024, "request headers stay bounded");
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write manifest response");
        });

        let url = format!("http://{address}/master");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("extensionless manifest lookup")
            .expect("HLS signature should select native parsing");
        server.await.expect("fixture server task");

        let NativeManifest::HlsMedia(plan) = lookup.manifest else {
            panic!("extensionless HLS body should produce a media playlist");
        };
        assert_eq!(plan.resources.len(), 1);
        assert_eq!(
            plan.resources[0].url.as_str(),
            format!("https://{address}/segment0.ts")
        );
    }

    #[test]
    fn dash_preview_cache_rejects_query_bearing_source_and_child_resources() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="static"
     mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="5"
                       initialization="init.mp4"
                       media="seg-$Number$.m4s?sig=secret"/>
      <Representation id="v1" bandwidth="1000000"
                      width="1280" height="720" codecs="avc1.64001f"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let plan = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            body,
        )
        .expect("parse static DASH fixture");
        let child_query_lookup = ManifestLookup {
            source_url: "https://cdn.example.test/manifest.mpd".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(plan.clone()),
        };
        assert!(
            !is_cacheable_static_manifest(&child_query_lookup),
            "a signed segment URL must prevent caching the DASH selection plan"
        );

        let signed_source_lookup = ManifestLookup {
            source_url: "https://cdn.example.test/manifest.mpd?token=secret".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(plan),
        };
        assert!(
            !is_cacheable_static_manifest(&signed_source_lookup),
            "a query-bearing source MPD must not be cached"
        );
    }

    #[test]
    fn parse_ffprobe_stream_info_reads_first_video_stream() {
        let json = r#"{"streams":[{"codec_type":"audio","codec_name":"aac"},{"codec_type":"video","codec_name":"h264","width":1280,"height":720}],"format":{"bit_rate":"4200000"}}"#;
        let info = parse_ffprobe_stream_info(json).expect("video stream info");
        assert_eq!((info.width, info.height), (1280, 720));
        assert_eq!(info.codec.as_deref(), Some("h264"));
        assert!(parse_ffprobe_stream_info("{}").is_none());
        assert!(parse_ffprobe_stream_info("not json").is_none());
        assert!(
            parse_ffprobe_stream_info(r#"{"streams":[{"codec_type":"audio"}]}"#).is_none(),
            "audio-only listings yield no video info"
        );
    }

    #[test]
    fn classify_ffprobe_stream_info_distinguishes_truncation_from_audio_only() {
        let empty = classify_ffprobe_stream_info(r#"{"streams":[]}"#);
        assert!(
            matches!(empty, Some(HlsProbeOutcome::NoStreams)),
            "an empty listing is retryable truncation"
        );
        let audio_only = classify_ffprobe_stream_info(r#"{"streams":[{"codec_type":"audio"}]}"#);
        assert!(
            matches!(audio_only, Some(HlsProbeOutcome::Streams(None))),
            "an audio-only listing is final"
        );
        assert!(
            classify_ffprobe_stream_info("{}").is_none(),
            "an unreadable listing keeps the previous retry behavior"
        );
        assert!(classify_ffprobe_stream_info("not json").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_playlist_lookup_probes_first_segment_for_choice_label() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
            eprintln!("skipping media probe test without an FFmpeg toolchain");
            return;
        };
        let fixture = tempfile::tempdir().expect("create media probe fixture directory");
        let segment_path = fixture.path().join("seg0.ts");
        let generated = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=1280x720:rate=30",
                "-t",
                "2",
                "-an",
                "-c:v",
                "mpeg2video",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "mpegts",
            ])
            .arg(&segment_path)
            .output()
            .await
            .expect("run FFmpeg segment generator");
        assert!(
            generated.status.success(),
            "FFmpeg segment generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let segment = tokio::fs::read(&segment_path)
            .await
            .expect("read generated segment");

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind media probe fixture");
        let address = listener.local_addr().expect("fixture address");
        let playlist =
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\nseg0.ts\n#EXT-X-ENDLIST\n"
                .to_string();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let accepted =
                    tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                        .await;
                let Ok(Ok((mut socket, _))) = accepted else {
                    break;
                };
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        socket.read(&mut chunk),
                    )
                    .await
                    .expect("fixture request timed out")
                    .expect("read fixture request");
                    assert_ne!(read, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let is_segment = request
                    .lines()
                    .next()
                    .is_some_and(|line| line.contains("seg0.ts"));
                if is_segment {
                    assert!(
                        request.lines().any(|line| {
                            line.eq_ignore_ascii_case(&format!(
                                "range: bytes=0-{}",
                                HLS_PROBE_INITIAL_RESOURCE_BYTES - 1
                            ))
                        }),
                        "un-ranged probe resources must use a bounded Range request: {request}"
                    );
                }
                let (status, content_type, payload, content_range): (&str, &str, Vec<u8>, String) =
                    if is_segment {
                        let end = (HLS_PROBE_INITIAL_RESOURCE_BYTES - 1).min(segment.len() - 1);
                        (
                            "206 Partial Content",
                            "video/mp2t",
                            segment[..=end].to_vec(),
                            format!("Content-Range: bytes 0-{end}/{}\r\n", segment.len()),
                        )
                    } else {
                        (
                            "200 OK",
                            "application/vnd.apple.mpegurl",
                            playlist.as_bytes().to_vec(),
                            String::new(),
                        )
                    };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{content_range}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write fixture header");
                socket
                    .write_all(&payload)
                    .await
                    .expect("write fixture body");
            }
        });

        let url = format!("http://{address}/playlist.m3u8");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("media playlist lookup")
            .expect("media playlist should produce a lookup");
        server.await.expect("media probe fixture task");

        let choices = lookup.choices();
        assert_eq!(choices.len(), 1);
        assert_eq!(
            choices[0].height,
            Some(720),
            "first-segment probe should supply the choice height: {}",
            choices[0].label
        );
        assert!(choices[0].label.contains("720p"), "{}", choices[0].label);
    }

    /// Generate a small MPEG-TS segment with one video stream for probe tests.
    async fn generate_probe_segment(ffmpeg: &std::path::Path) -> Vec<u8> {
        let fixture = tempfile::tempdir().expect("create probe fixture directory");
        let segment_path = fixture.path().join("seg0.ts");
        let generated = tokio::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=12",
                "-t",
                "2",
                "-an",
                "-c:v",
                "mpeg2video",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "mpegts",
            ])
            .arg(&segment_path)
            .output()
            .await
            .expect("run FFmpeg segment generator");
        assert!(
            generated.status.success(),
            "FFmpeg segment generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        tokio::fs::read(segment_path)
            .await
            .expect("read generated segment")
    }

    /// Generate a small MPEG-TS segment with only an audio stream for probe tests.
    async fn generate_audio_probe_segment(ffmpeg: &std::path::Path) -> Vec<u8> {
        let fixture = tempfile::tempdir().expect("create audio probe fixture directory");
        let segment_path = fixture.path().join("audio0.ts");
        let generated = tokio::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-c:a",
                "aac",
                "-f",
                "mpegts",
            ])
            .arg(&segment_path)
            .output()
            .await
            .expect("run FFmpeg audio segment generator");
        assert!(
            generated.status.success(),
            "FFmpeg audio segment generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        tokio::fs::read(segment_path)
            .await
            .expect("read generated audio segment")
    }

    /// Serve one HLS media playlist and ranged media responses until aborted.
    /// Returns the playlist URL and every media Range header served.
    async fn serve_hls_probe_fixture(
        playlist: &str,
        media: Vec<u8>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        assert!(!media.is_empty(), "the fixture needs media bytes");
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind probe fixture");
        let address = listener.local_addr().expect("fixture address");
        let ranges = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_ranges = ranges.clone();
        let playlist = playlist.to_string();
        let server = tokio::spawn(async move {
            loop {
                let accepted =
                    tokio::time::timeout(Duration::from_secs(10), listener.accept()).await;
                let Ok(Ok((mut socket, _))) = accepted else {
                    break;
                };
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read = socket.read(&mut chunk).await.expect("read fixture request");
                    assert_ne!(read, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("fixture request path");
                let (content_type, content_range, payload) = if path == "/media.m3u8" {
                    (
                        "application/vnd.apple.mpegurl",
                        String::new(),
                        playlist.as_bytes().to_vec(),
                    )
                } else {
                    let range = request
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("range")
                                .then(|| value.trim().to_string())
                        })
                        .expect("media request carries a byte range");
                    server_ranges.lock().expect("range log").push(range.clone());
                    let (start, end) = range
                        .strip_prefix("bytes=")
                        .and_then(|range| range.split_once('-'))
                        .expect("valid byte range");
                    let start = start.parse::<usize>().expect("range start");
                    let end = end.parse::<usize>().expect("range end");
                    let end = end.min(media.len() - 1);
                    (
                        "video/mp2t",
                        format!("Content-Range: bytes {start}-{end}/{}\r\n", media.len()),
                        media[start..=end].to_vec(),
                    )
                };
                let status = if content_range.is_empty() {
                    "200 OK"
                } else {
                    "206 Partial Content"
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{content_range}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write fixture header");
                socket
                    .write_all(&payload)
                    .await
                    .expect("write fixture body");
            }
        });
        (format!("http://{address}/media.m3u8"), ranges, server)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_playlist_probe_uses_one_request_for_a_small_segment() {
        let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
            eprintln!("skipping media probe test without an FFmpeg toolchain");
            return;
        };
        let segment = generate_probe_segment(&ffmpeg).await;
        let playlist =
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\nseg0.ts\n#EXT-X-ENDLIST\n";
        let (url, ranges, server) = serve_hls_probe_fixture(playlist, segment).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("media playlist lookup")
            .expect("media playlist should produce a lookup");
        server.abort();

        assert_eq!(
            ranges.lock().expect("range log").len(),
            1,
            "a segment that probes small must not be fetched again"
        );
        assert_eq!(lookup.choices()[0].height, Some(64));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_playlist_probe_retries_once_with_a_larger_prefix() {
        let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
            eprintln!("skipping media probe retry test without an FFmpeg toolchain");
            return;
        };
        let video = generate_probe_segment(&ffmpeg).await;
        // Valid MPEG-TS null packets fill the fast prefix: ffprobe finds no
        // video stream until the real segment starts past it.
        let mut segment = Vec::new();
        while segment.len() <= HLS_PROBE_INITIAL_RESOURCE_BYTES {
            segment.extend_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
            segment.extend_from_slice(&[0xFF; 184]);
        }
        segment.extend_from_slice(&video);
        assert!(segment.len() < HLS_PROBE_MAX_RESOURCE_BYTES);

        let playlist =
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\nseg0.ts\n#EXT-X-ENDLIST\n";
        let (url, ranges, server) = serve_hls_probe_fixture(playlist, segment).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("media playlist lookup")
            .expect("media playlist should produce a lookup");
        server.abort();

        let ranges = ranges.lock().expect("range log");
        assert_eq!(
            ranges.len(),
            2,
            "the probe must retry exactly once: {ranges:?}"
        );
        let first_end = HLS_PROBE_INITIAL_RESOURCE_BYTES - 1;
        let retry_end = HLS_PROBE_MAX_RESOURCE_BYTES - 1;
        assert_eq!(
            ranges[0],
            format!("bytes=0-{first_end}"),
            "the first attempt stays small: {ranges:?}"
        );
        assert_eq!(
            ranges[1],
            format!("bytes={}-{retry_end}", HLS_PROBE_INITIAL_RESOURCE_BYTES),
            "the retry appends only the remainder: {ranges:?}"
        );
        let fetched: usize = ranges
            .iter()
            .map(|range| {
                let (start, end) = range
                    .strip_prefix("bytes=")
                    .and_then(|range| range.split_once('-'))
                    .expect("fixture range header");
                let start = start.parse::<usize>().expect("range start");
                let end = end.parse::<usize>().expect("range end");
                end - start + 1
            })
            .sum();
        assert!(
            fetched <= HLS_PROBE_MAX_RESOURCE_BYTES,
            "the two attempts together stay within the cap: {fetched}"
        );
        drop(ranges);
        let choices = lookup.choices();
        assert_eq!(
            choices[0].height,
            Some(64),
            "the retry must recover the video stream: {}",
            choices[0].label
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_playlist_probe_retries_a_declared_byte_range_from_its_offset() {
        let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
            eprintln!("skipping media probe test without an FFmpeg toolchain");
            return;
        };
        let video = generate_probe_segment(&ffmpeg).await;
        // The declared range starts mid-object and its fast prefix is only
        // filler: the retry must resume at the declared offset, never at 0.
        let offset = 188;
        let mut segment = vec![0xAA_u8; offset];
        while segment.len() <= offset + HLS_PROBE_INITIAL_RESOURCE_BYTES {
            segment.extend_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
            segment.extend_from_slice(&[0xFF; 184]);
        }
        segment.extend_from_slice(&video);
        let segment_length = segment.len();
        let declared_length = segment_length - offset;
        assert!(declared_length < HLS_PROBE_MAX_RESOURCE_BYTES);

        let playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\n#EXT-X-BYTERANGE:{declared_length}@{offset}\nseg0.ts\n#EXT-X-ENDLIST\n"
        );
        let (url, ranges, server) = serve_hls_probe_fixture(&playlist, segment).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("media playlist lookup")
            .expect("media playlist should produce a lookup");
        server.abort();

        let ranges = ranges.lock().expect("range log");
        assert_eq!(
            ranges.len(),
            2,
            "the probe must retry exactly once: {ranges:?}"
        );
        let first_end = offset + HLS_PROBE_INITIAL_RESOURCE_BYTES - 1;
        let retry_start = first_end + 1;
        assert_eq!(
            ranges[0],
            format!("bytes={offset}-{first_end}"),
            "the first attempt stays inside the declared offset: {ranges:?}"
        );
        assert_eq!(
            ranges[1],
            format!("bytes={retry_start}-{}", segment_length - 1),
            "the retry resumes at the declared offset: {ranges:?}"
        );
        drop(ranges);
        let choices = lookup.choices();
        assert_eq!(
            choices[0].height,
            Some(64),
            "the retry must recover the video stream: {}",
            choices[0].label
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_playlist_probe_does_not_retry_an_audio_only_segment() {
        let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
            eprintln!("skipping media probe test without an FFmpeg toolchain");
            return;
        };
        let audio = generate_audio_probe_segment(&ffmpeg).await;
        // Repeat the audio past the fast prefix so the first attempt is
        // incomplete: streams, not truncation, must stop the retry.
        let mut segment = Vec::new();
        while segment.len() <= HLS_PROBE_INITIAL_RESOURCE_BYTES {
            segment.extend_from_slice(&audio);
        }
        let playlist =
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\nseg0.ts\n#EXT-X-ENDLIST\n";
        let (url, ranges, server) = serve_hls_probe_fixture(playlist, segment).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("media playlist lookup")
            .expect("media playlist should produce a lookup");
        server.abort();

        assert_eq!(
            ranges.lock().expect("range log").len(),
            1,
            "an audio-only listing is final and must not be retried"
        );
        assert_eq!(
            lookup.choices()[0].height,
            None,
            "an audio-only segment yields no video height"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_playlist_probe_gives_up_after_the_retry_on_unparseable_media() {
        if crate::video_tools::ffmpeg_binary().is_none() {
            eprintln!("skipping media probe test without an FFmpeg toolchain");
            return;
        }
        let media = vec![0_u8; HLS_PROBE_INITIAL_RESOURCE_BYTES + 4096];
        let playlist =
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\nseg0.ts\n#EXT-X-ENDLIST\n";
        let (url, ranges, server) = serve_hls_probe_fixture(playlist, media).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("media playlist lookup")
            .expect("media playlist should produce a lookup");
        server.abort();

        assert_eq!(
            ranges.lock().expect("range log").len(),
            2,
            "unparseable media is retried once, then given up"
        );
        assert_eq!(
            lookup.choices()[0].height,
            None,
            "a still-unparseable segment yields no probe info"
        );
    }

    #[test]
    fn hls_probe_retry_stays_inside_the_total_cap() {
        assert_eq!(
            hls_probe_retry_bytes(2 * 1024 * 1024, HLS_PROBE_INITIAL_RESOURCE_BYTES, false),
            Some(HLS_PROBE_MAX_RESOURCE_BYTES),
            "a normal retry gets the full larger prefix"
        );
        assert_eq!(
            hls_probe_retry_bytes(2 * 1024 * 1024, HLS_PROBE_INITIAL_RESOURCE_BYTES, true),
            None,
            "a complete prefix cannot grow"
        );
        assert_eq!(
            hls_probe_retry_bytes(
                HLS_PROBE_MAX_TOTAL_BYTES - 1024,
                HLS_PROBE_INITIAL_RESOURCE_BYTES,
                false,
            ),
            None,
            "an exhausted total budget must not start another request"
        );
        assert_eq!(
            hls_probe_retry_bytes(6 * 1024 * 1024, HLS_PROBE_INITIAL_RESOURCE_BYTES, false),
            Some(2 * 1024 * 1024),
            "the retry is clamped to the remaining total budget"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hls_probe_stops_when_the_shared_deadline_is_spent() {
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local probe client");
        let resource = crate::manifest::HlsResource {
            url: Url::parse("http://127.0.0.1:9/segment.ts").expect("probe URL"),
            range: None,
            filename: "segment.ts".to_string(),
            kind: crate::manifest::HlsResourceKind::Segment,
        };
        let expired = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("expired instant");
        let probed = fetch_hls_probe_resource(
            &client,
            None,
            None,
            ManifestTransportPolicy::HttpFixture,
            &resource,
            expired,
            HLS_PROBE_MAX_RESOURCE_BYTES,
        )
        .await;
        assert!(
            probed.is_none(),
            "an expired shared deadline must stop even the larger prefix"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_playlist_probe_includes_fmp4_init_and_byte_range_resources() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
            eprintln!("skipping media probe test without an FFmpeg toolchain");
            return;
        };
        let fixture = tempfile::tempdir().expect("create fMP4 probe fixture directory");
        let playlist_path = fixture.path().join("generated.m3u8");
        let generated = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=12",
                "-t",
                "2",
                "-c:v",
                "mpeg4",
                "-q:v",
                "5",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_playlist_type",
                "vod",
                "-hls_segment_type",
                "fmp4",
                "-hls_fmp4_init_filename",
                "generated-init.mp4",
                "-hls_segment_filename",
            ])
            .arg(fixture.path().join("generated-%03d.m4s"))
            .arg(&playlist_path)
            .output()
            .await
            .expect("generate fMP4 media fixture");
        assert!(
            generated.status.success(),
            "FFmpeg fMP4 fixture generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );

        let init = tokio::fs::read(fixture.path().join("generated-init.mp4"))
            .await
            .expect("read generated fMP4 initialization section");
        let segment = tokio::fs::read(fixture.path().join("generated-000.m4s"))
            .await
            .expect("read generated fMP4 media fragment");
        assert!(!init.is_empty());
        assert!(!segment.is_empty());

        // Model a single-file byte-range presentation: both the initialization
        // section and the media fragment are independent ranges of one object.
        let init_length = init.len();
        let segment_offset = init_length;
        let mut bundle = init;
        bundle.extend_from_slice(&segment);
        let playlist = format!(
            concat!(
                "#EXTM3U\n",
                "#EXT-X-VERSION:7\n",
                "#EXT-X-TARGETDURATION:2\n",
                "#EXT-X-MAP:URI=\"bundle.mp4\",BYTERANGE=\"{init_length}@0\"\n",
                "#EXTINF:2.0,\n",
                "#EXT-X-BYTERANGE:{segment_length}@{segment_offset}\n",
                "bundle.mp4\n",
                "#EXT-X-ENDLIST\n",
            ),
            init_length = init_length,
            segment_length = segment.len(),
            segment_offset = segment_offset
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind byte-range fMP4 fixture");
        let address = listener.local_addr().expect("fixture address");
        let range_requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_range_requests = range_requests.clone();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let accepted =
                    tokio::time::timeout(Duration::from_secs(10), listener.accept()).await;
                let Ok(Ok((mut socket, _))) = accepted else {
                    break;
                };
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read =
                        tokio::time::timeout(Duration::from_secs(10), socket.read(&mut chunk))
                            .await
                            .expect("fixture request timed out")
                            .expect("read fixture request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("fixture request path");
                let (status, extra_headers, payload) = if path == "/media.m3u8" {
                    ("200 OK", String::new(), playlist.as_bytes().to_vec())
                } else {
                    let range = request
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("range").then_some(value.trim())
                        })
                        .and_then(|value| value.strip_prefix("bytes="))
                        .expect("resource request must carry a byte range");
                    let (start, end) = range.split_once('-').expect("valid byte range");
                    let start = start.parse::<usize>().expect("range start");
                    let end = end.parse::<usize>().expect("range end");
                    let payload = bundle
                        .get(start..=end)
                        .expect("requested range is within the bundled media")
                        .to_vec();
                    server_range_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    (
                        "206 Partial Content",
                        format!("Content-Range: bytes {start}-{end}/{}\r\n", bundle.len()),
                        payload,
                    )
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write fixture response header");
                socket
                    .write_all(&payload)
                    .await
                    .expect("write fixture response body");
            }
        });

        let url = format!("http://{address}/media.m3u8");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("media playlist lookup")
            .expect("media playlist should produce a lookup");
        server.abort();

        let choices = lookup.choices();
        assert_eq!(choices.len(), 1);
        assert_eq!(
            choices[0].height,
            Some(64),
            "the probe must include the fMP4 init section and requested media range: {}",
            choices[0].label
        );
        assert_eq!(
            range_requests.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "the initialization section and media fragment must both be fetched by range"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_playlist_probe_fetches_and_uses_the_aes128_key() {
        use aws_lc_rs::cipher::{
            AES_128, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
        };
        use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
            eprintln!("skipping encrypted media probe test without an FFmpeg toolchain");
            return;
        };
        let fixture = tempfile::tempdir().expect("create encrypted probe fixture directory");
        let segment_path = fixture.path().join("generated.ts");
        let generated = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=12",
                "-t",
                "2",
                "-an",
                "-c:v",
                "mpeg2video",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "mpegts",
            ])
            .arg(&segment_path)
            .output()
            .await
            .expect("generate encrypted probe media segment");
        assert!(
            generated.status.success(),
            "FFmpeg TS fixture generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let plaintext = tokio::fs::read(&segment_path)
            .await
            .expect("read generated TS segment");

        const KEY: [u8; 16] = [
            0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xa9, 0xba, 0xcb, 0xdc, 0xed,
            0xfe, 0x0f,
        ];
        const MEDIA_SEQUENCE: u8 = 42;
        let mut iv = [0_u8; 16];
        iv[15] = MEDIA_SEQUENCE;
        let unbound = UnboundCipherKey::new(&AES_128, &KEY).expect("test AES-128 key");
        let encrypting =
            PaddedBlockEncryptingKey::cbc_pkcs7(unbound).expect("test AES-128 encryptor");
        let mut ciphertext = plaintext;
        encrypting
            .less_safe_encrypt(
                &mut ciphertext,
                EncryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(iv)),
            )
            .expect("encrypt complete HLS media segment");

        let playlist = format!(
            concat!(
                "#EXTM3U\n",
                "#EXT-X-VERSION:3\n",
                "#EXT-X-TARGETDURATION:2\n",
                "#EXT-X-MEDIA-SEQUENCE:{MEDIA_SEQUENCE}\n",
                "#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n",
                "#EXTINF:2.0,\n",
                "segment.ts\n",
                "#EXT-X-ENDLIST\n",
            ),
            MEDIA_SEQUENCE = MEDIA_SEQUENCE
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind encrypted media probe fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let accepted =
                    tokio::time::timeout(Duration::from_secs(2), listener.accept()).await;
                let Ok(Ok((mut socket, _))) = accepted else {
                    break;
                };
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read =
                        tokio::time::timeout(Duration::from_secs(2), socket.read(&mut chunk))
                            .await
                            .expect("encrypted probe fixture request timed out")
                            .expect("read encrypted probe fixture request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let path = String::from_utf8_lossy(&request)
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("fixture request path")
                    .to_string();
                let (content_type, payload): (&str, Vec<u8>) = match path.as_str() {
                    "/media.m3u8" => (
                        "application/vnd.apple.mpegurl",
                        playlist.as_bytes().to_vec(),
                    ),
                    "/key.bin" => ("application/octet-stream", KEY.to_vec()),
                    "/segment.ts" => ("video/mp2t", ciphertext.clone()),
                    _ => panic!("unexpected encrypted probe fixture resource: {path}"),
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(header.as_bytes())
                    .await
                    .expect("write encrypted probe response header");
                socket
                    .write_all(&payload)
                    .await
                    .expect("write encrypted probe response body");
            }
        });

        let url = format!("http://{address}/media.m3u8");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local encrypted manifest client");
        let lookup = lookup_with_http_fixture_client(&client, &url)
            .await
            .expect("encrypted media playlist lookup")
            .expect("encrypted media playlist should produce a lookup");
        server.await.expect("encrypted media probe fixture task");

        let choices = lookup.choices();
        assert_eq!(choices.len(), 1);
        assert_eq!(
            choices[0].height,
            Some(64),
            "the probe must fetch the AES-128 key and let ffprobe use the implicit source-MSN IV: {}",
            choices[0].label
        );
    }

    #[test]
    fn manifest_body_sniffing_recovers_manifest_signatures_from_binary_prefixes() {
        let mut hls = b"\x89PNG\r\n\x1a\n".to_vec();
        hls.extend_from_slice(b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n");
        assert_eq!(
            sniff_manifest_kind(&hls),
            Some(crate::media_types::ManifestKind::Hls),
            "a bounded binary prefix must not hide an otherwise valid HLS playlist"
        );

        let mut dash = b"GIF89a\0\0".to_vec();
        dash.extend_from_slice(
            br#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011"/>"#,
        );
        let (hls_kind, normalized_hls) =
            normalize_manifest_response_body(&hls).expect("prefixed HLS should normalize");
        assert_eq!(hls_kind, crate::media_types::ManifestKind::Hls);
        assert_eq!(
            normalized_hls.as_ref(),
            b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n",
            "the downloader must receive the manifest bytes without the fake PNG header"
        );

        assert_eq!(
            sniff_manifest_kind(&dash),
            Some(crate::media_types::ManifestKind::Dash),
            "a bounded binary prefix must not hide an otherwise valid DASH MPD"
        );
        let (dash_kind, normalized_dash) =
            normalize_manifest_response_body(&dash).expect("prefixed DASH should normalize");
        assert_eq!(dash_kind, crate::media_types::ManifestKind::Dash);
        assert_eq!(
            normalized_dash.as_ref(),
            br#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011"/>"#,
            "the downloader must receive the MPD without the fake GIF header"
        );
    }

    #[test]
    fn manifest_body_sniffing_recovers_entire_base64_encoded_manifests() {
        use base64::Engine as _;

        let hls = b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n";
        let encoded_hls = base64::engine::general_purpose::STANDARD.encode(hls);
        assert_eq!(
            sniff_manifest_kind(encoded_hls.as_bytes()),
            Some(crate::media_types::ManifestKind::Hls)
        );

        let dash = br#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011"/>"#;
        let encoded_dash = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(dash);
        assert_eq!(
            sniff_manifest_kind(encoded_dash.as_bytes()),
            Some(crate::media_types::ManifestKind::Dash)
        );
        let (dash_kind, normalized_dash) =
            normalize_manifest_response_body(encoded_dash.as_bytes())
                .expect("Base64 DASH should normalize");
        assert_eq!(dash_kind, crate::media_types::ManifestKind::Dash);
        assert_eq!(normalized_dash.as_ref(), dash);
        let (kind, normalized) = normalize_manifest_response_body(encoded_hls.as_bytes())
            .expect("Base64 HLS should normalize");
        assert_eq!(kind, crate::media_types::ManifestKind::Hls);
        assert_eq!(normalized.as_ref(), hls);
    }

    #[test]
    fn manifest_body_sniffing_recovers_manifest_parts_from_multipart_responses() {
        let body = b"--grab-boundary\r\nContent-Type: image/png\r\n\r\nnot an image\r\n--grab-boundary\r\nContent-Type: application/octet-stream\r\n\r\n#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\n--grab-boundary-extra.ts\n\r\n--grab-boundary--\r\n";
        assert_eq!(
            sniff_manifest_kind(body),
            Some(crate::media_types::ManifestKind::Hls),
            "multipart parts should be signature-checked independently"
        );
        let (kind, normalized) =
            normalize_manifest_response_body(body).expect("multipart HLS part should be extracted");
        assert_eq!(kind, crate::media_types::ManifestKind::Hls);
        assert_eq!(
            normalized.as_ref(),
            b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\n--grab-boundary-extra.ts",
            "the downloader must receive only the HLS part, not MIME boundaries"
        );
    }

    #[test]
    fn disguised_live_hls_bodies_are_normalized_before_planning() {
        let playlist =
            b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:6,\nsegment1.ts\n";
        let mut disguised = b"\x89PNG\r\n\x1a\n".to_vec();
        disguised.extend_from_slice(playlist);

        let normalized = normalized_manifest_body(&disguised).expect("disguised body normalizes");
        assert_eq!(normalized.as_ref(), playlist);
        let plan = crate::manifest::plan_hls_media_playlist_with_variables(
            "https://origin.example.test/live.m3u8",
            normalized.as_ref(),
            &[],
            false,
        )
        .expect("a normalized live playlist plans");
        assert_eq!(plan.resources.len(), 1);

        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(playlist);
        let normalized =
            normalized_manifest_body(encoded.as_bytes()).expect("base64 body normalizes");
        assert_eq!(normalized.as_ref(), playlist);
    }

    #[test]
    fn manifest_body_sniffing_requires_a_manifest_signature() {
        assert_eq!(
            sniff_manifest_kind(b"\xef\xbb\xbf#EXTM3U\n#EXT-X-ENDLIST"),
            None,
            "RFC 8216 forbids a BOM in playlists"
        );
        assert_eq!(sniff_manifest_kind(b"  #EXTM3U\n#EXT-X-ENDLIST"), None);
        assert_eq!(
            sniff_manifest_kind(b"ordinary text #EXTM3U\n#EXT-X-ENDLIST"),
            None,
            "a printable text prefix is not a binary wrapper"
        );
        assert_eq!(
            sniff_manifest_kind(br##"{"data":"#EXTM3U\n#EXT-X-ENDLIST"}"##),
            None,
            "a manifest marker embedded in JSON is not a playlist"
        );
        assert_eq!(
            sniff_manifest_kind(br##"{"data":"<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\"/>"}"##),
            None,
            "an MPD-looking XML value embedded in JSON is not a DASH document"
        );
        assert_eq!(
            sniff_manifest_kind(b"#EXTM3Ugarbage\n#EXT-X-ENDLIST"),
            None,
            "EXTM3U must be the exact first line, not a prefix"
        );
        assert_eq!(
            sniff_manifest_kind(b"#EXTM3U \n#EXT-X-ENDLIST"),
            Some(crate::media_types::ManifestKind::Hls),
            "trailing whitespace after EXTM3U is tolerated"
        );
        assert_eq!(
            sniff_manifest_kind(
                b"\xef\xbb\xbf<?xml version=\"1.0\"?><MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\"/>"
            ),
            Some(crate::media_types::ManifestKind::Dash),
            "a BOM before the DASH prolog remains classifiable"
        );
        assert_eq!(
            sniff_manifest_kind(
                br#"<?xml version="1.0" encoding="UTF-8"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011"/>"#
            ),
            Some(crate::media_types::ManifestKind::Dash)
        );
        assert_eq!(
            sniff_manifest_kind(
                br#"<!-- generated MPD --><!-- another comment --><?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011"/>"#
            ),
            Some(crate::media_types::ManifestKind::Dash)
        );
        assert_eq!(
            sniff_manifest_kind(b"<!doctype html><html><body>video</body></html>"),
            None
        );
        assert_eq!(sniff_manifest_kind(b"not a manifest"), None);
    }

    #[test]
    fn manifest_preview_http_statuses_fall_back_without_retry() {
        for status in [
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::FORBIDDEN,
        ] {
            assert!(
                matches!(
                    manifest_status_error(status, ManifestFetchMode::Preview),
                    ManifestIntakeError::HttpStatus(_, _)
                ),
                "preview HTTP {status} should yield immediately to yt-dlp"
            );
        }
    }

    #[test]
    fn manifest_download_classifies_only_transient_http_statuses_as_retryable() {
        for status in [
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(
                matches!(
                    manifest_status_error(status, ManifestFetchMode::Download),
                    ManifestIntakeError::Retryable(_)
                ),
                "download HTTP {status} should retain transient retries"
            );
        }
        for status in [
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::FORBIDDEN,
        ] {
            assert!(matches!(
                manifest_status_error(status, ManifestFetchMode::Download),
                ManifestIntakeError::HttpStatus(_, _)
            ));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn download_manifest_request_does_not_retry_a_transient_status() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind manifest retry fixture");
        let port = listener.local_addr().expect("read fixture address").port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept first manifest request");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let count = socket
                    .read(&mut chunk)
                    .await
                    .expect("read manifest request");
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("send transient status");
            tokio::time::timeout(Duration::from_millis(700), listener.accept())
                .await
                .is_ok()
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/master.m3u8"))
            .expect("fixture manifest URL");
        let client = reqwest::Client::new();
        let result = fetch_manifest_with_options(
            &client,
            Some(&client),
            None,
            None,
            url,
            ManifestFetchOptions::download(ManifestTransportPolicy::HttpFixture),
        )
        .await;
        assert!(matches!(result, Err(ManifestIntakeError::Retryable(_))));
        assert!(
            !server.await.expect("manifest fixture task"),
            "a download-time transient status must return after one request"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn manifest_request_retries_access_denial_without_source_headers_once() {
        use reqwest::header::{HeaderMap, HeaderValue, ORIGIN, REFERER};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn read_request_headers(socket: &mut tokio::net::TcpStream) -> String {
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let count = socket.read(&mut chunk).await.expect("read HTTP request");
                assert_ne!(count, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    return String::from_utf8(request).expect("HTTP headers are UTF-8");
                }
                assert!(request.len() <= 16 * 1024, "request headers stay bounded");
            }
        }

        fn request_header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
            request.lines().find_map(|line| {
                let (header, value) = line.split_once(':')?;
                header.eq_ignore_ascii_case(name).then_some(value.trim())
            })
        }

        const HLS_BODY: &str =
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind source-header fallback fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let server = tokio::spawn(async move {
            let (mut primary, _) = listener.accept().await.expect("accept primary request");
            let primary_request = read_request_headers(&mut primary).await;
            primary
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("deny source-header request");
            drop(primary);

            let Ok(Ok((mut fallback, _))) =
                tokio::time::timeout(Duration::from_millis(800), listener.accept()).await
            else {
                return vec![primary_request];
            };
            let fallback_request = read_request_headers(&mut fallback).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                HLS_BODY.len(),
                HLS_BODY
            );
            fallback
                .write_all(response.as_bytes())
                .await
                .expect("serve HLS manifest without source headers");
            vec![primary_request, fallback_request]
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/master.m3u8"))
            .expect("fixture manifest URL");
        let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
        jar.add_cookie_str("sid=shared; Path=/", &url);
        let mut source_headers = HeaderMap::new();
        source_headers.insert(ORIGIN, HeaderValue::from_static("https://source.example"));
        source_headers.insert(
            REFERER,
            HeaderValue::from_static("https://source.example/watch"),
        );
        let primary = reqwest::Client::builder()
            .no_proxy()
            .cookie_provider(std::sync::Arc::clone(&jar))
            .user_agent("Grab-Manifest-Test/1.0")
            .default_headers(source_headers)
            .build()
            .expect("build source-context client");
        let fallback = reqwest::Client::builder()
            .no_proxy()
            .cookie_provider(jar)
            .user_agent("Grab-Manifest-Test/1.0")
            .build()
            .expect("build source-header-free client");

        let result =
            lookup_with_http_fixture_client_and_fallback(&primary, Some(&fallback), url.as_str())
                .await;
        let requests = server.await.expect("source-header fixture task");

        let lookup = result
            .expect("manifest lookup with source-header fallback")
            .expect("header-free response should parse as native HLS");
        assert_eq!(lookup.kind(), crate::media_types::ManifestKind::Hls);
        assert_eq!(requests.len(), 2, "only one fallback request is allowed");
        assert_eq!(
            request_header(&requests[0], "origin"),
            Some("https://source.example"),
            "the primary attempt keeps source Origin"
        );
        assert_eq!(
            request_header(&requests[0], "referer"),
            Some("https://source.example/watch"),
            "the primary attempt keeps source Referer"
        );
        assert_eq!(
            request_header(&requests[1], "origin"),
            None,
            "the fallback omits Origin"
        );
        assert_eq!(
            request_header(&requests[1], "referer"),
            None,
            "the fallback omits Referer"
        );
        for request in &requests {
            assert_eq!(
                request_header(request, "cookie"),
                Some("sid=shared"),
                "both attempts retain the same cookie jar"
            );
            assert_eq!(
                request_header(request, "user-agent"),
                Some("Grab-Manifest-Test/1.0"),
                "both attempts retain the browser User-Agent"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn manifest_request_retries_bot_rejection_with_a_browser_fingerprint_once() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn read_request_headers(socket: &mut tokio::net::TcpStream) -> String {
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let count = socket.read(&mut chunk).await.expect("read HTTP request");
                assert_ne!(count, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    return String::from_utf8(request).expect("HTTP headers are UTF-8");
                }
                assert!(request.len() <= 16 * 1024, "request headers stay bounded");
            }
        }

        fn request_header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
            request.lines().find_map(|line| {
                let (header, value) = line.split_once(':')?;
                header.eq_ignore_ascii_case(name).then_some(value.trim())
            })
        }

        const HLS_BODY: &str =
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nsegment.ts\n#EXT-X-ENDLIST\n";

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind emulated retry fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.expect("accept first request");
            let first_request = read_request_headers(&mut first).await;
            first
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("deny the first request");
            drop(first);

            let (mut retry, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .expect("the emulated retry arrives")
                .expect("accept emulated retry");
            let retry_request = read_request_headers(&mut retry).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                HLS_BODY.len(),
                HLS_BODY
            );
            retry
                .write_all(response.as_bytes())
                .await
                .expect("serve HLS manifest to the retry");
            vec![first_request, retry_request]
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/master.m3u8"))
            .expect("fixture manifest URL");
        let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
        jar.add_cookie_str("sid=retry; Path=/", &url);
        let primary = reqwest::Client::builder()
            .no_proxy()
            .cookie_provider(std::sync::Arc::clone(&jar))
            .user_agent("Grab-Manifest-Test/1.0")
            .build()
            .expect("build primary client");
        let emulated = crate::download_emulation::EmulatedClient::new(None, Some(jar), None)
            .expect("build the emulated client");

        let result = fetch_manifest_once_with_options(
            &primary,
            None,
            Some(&emulated),
            None,
            &url,
            ManifestFetchOptions {
                transport_policy: ManifestTransportPolicy::HttpFixture,
                request_timeout: Duration::from_secs(2),
                max_attempts: 1,
                mode: ManifestFetchMode::Preview,
                max_bytes: MAX_MANIFEST_BYTES,
            },
            LookupDeadline::after(Duration::from_secs(2)),
        )
        .await;
        let requests = server.await.expect("emulated retry fixture task");

        let (final_url, body, _) = result.expect("the emulated retry should succeed");
        assert_eq!(final_url, url);
        assert_eq!(body, HLS_BODY.as_bytes());
        assert_eq!(requests.len(), 2, "one ordinary request and one retry");
        assert_eq!(
            request_header(&requests[0], "user-agent"),
            Some("Grab-Manifest-Test/1.0")
        );
        assert!(
            request_header(&requests[1], "cookie")
                .is_some_and(|cookie| cookie.contains("sid=retry")),
            "the retry keeps the attempt's cookies"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn manifest_bot_rejection_retries_at_most_once_and_keeps_the_original_error() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn read_request_headers(socket: &mut tokio::net::TcpStream) -> String {
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let count = socket.read(&mut chunk).await.expect("read HTTP request");
                assert_ne!(count, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    return String::from_utf8(request).expect("HTTP headers are UTF-8");
                }
                assert!(request.len() <= 16 * 1024, "request headers stay bounded");
            }
        }

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind rejected retry fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept request");
                requests.push(read_request_headers(&mut socket).await);
                socket
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("deny request");
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(300), listener.accept())
                    .await
                    .is_err(),
                "the retry is one-shot"
            );
            requests
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/master.m3u8"))
            .expect("fixture manifest URL");
        let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
        jar.add_cookie_str("sid=retry; Path=/", &url);
        let primary = reqwest::Client::builder()
            .no_proxy()
            .cookie_provider(std::sync::Arc::clone(&jar))
            .user_agent("Grab-Manifest-Test/1.0")
            .build()
            .expect("build primary client");
        let emulated = crate::download_emulation::EmulatedClient::new(None, Some(jar), None)
            .expect("build the emulated client");

        let result = fetch_manifest_once_with_options(
            &primary,
            None,
            Some(&emulated),
            None,
            &url,
            ManifestFetchOptions {
                transport_policy: ManifestTransportPolicy::HttpFixture,
                request_timeout: Duration::from_secs(2),
                max_attempts: 1,
                mode: ManifestFetchMode::Preview,
                max_bytes: MAX_MANIFEST_BYTES,
            },
            LookupDeadline::after(Duration::from_secs(2)),
        )
        .await;
        let requests = server.await.expect("rejected retry fixture task");

        assert!(matches!(
            result,
            Err(ManifestIntakeError::HttpStatus(403, _))
        ));
        assert_eq!(requests.len(), 2, "one ordinary request and one retry");
        assert!(
            requests[1].to_ascii_lowercase().contains("sid=retry"),
            "the retry keeps the attempt's cookies"
        );
    }

    #[test]
    fn manifest_transport_classifies_reset_and_refused_causes() {
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert!(has_connection_reset_cause(&reset));
        assert!(!has_connection_reset_cause(&refused));
        assert!(has_transient_transport_cause(&reset));
        assert!(has_transient_transport_cause(&refused));
        assert!(!has_transient_transport_cause(&std::io::Error::other(
            "DNS resolution was refused by the guarded resolver"
        )));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn manifest_preview_budget_cancels_a_slow_server_request() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind slow manifest fixture");
        let port = listener
            .local_addr()
            .expect("read slow manifest fixture address")
            .port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept manifest request");
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(socket);
        });
        let url = Url::parse(&format!("http://127.0.0.1:{port}/master.m3u8"))
            .expect("fixture manifest URL");
        let started = tokio::time::Instant::now();

        let result = fetch_bounded_preview_manifest_with_options(
            &reqwest::Client::new(),
            None,
            None,
            None,
            url,
            Duration::from_millis(20),
            ManifestFetchOptions {
                transport_policy: ManifestTransportPolicy::HttpFixture,
                request_timeout: Duration::from_secs(1),
                max_attempts: 1,
                mode: ManifestFetchMode::Preview,
                max_bytes: MAX_MANIFEST_BYTES,
            },
        )
        .await;

        assert!(
            matches!(
                &result,
                Err(ManifestIntakeError::Unsupported(message))
                    if message.contains("20 ms preview budget")
            ),
            "slow preview should yield to the extractor fallback: {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "preview should stop at its deadline instead of waiting for the request timeout"
        );
        server.await.expect("slow manifest fixture task");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn guarded_manifest_transport_failure_remains_retryable() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve a local port");
        let port = listener.local_addr().expect("read reserved port").port();
        drop(listener);
        let url = Url::parse(&format!(
            "http://127.0.0.1:{port}/master.m3u8?sig=secret-token"
        ))
        .expect("manifest fixture URL");
        let referer_context = crate::referrer::RefererContext {
            source: "http://player.example.test/watch",
            target: url.as_str(),
        };
        let clients =
            build_manifest_attempt_clients(None, None, None, Some(referer_context), url.as_str())
                .expect("build guarded manifest clients");
        let result = fetch_manifest_with_options(
            &clients.primary,
            clients.without_source_headers.as_ref(),
            clients.emulated.as_ref(),
            clients.origin_context.as_ref(),
            url,
            ManifestFetchOptions {
                transport_policy: ManifestTransportPolicy::HttpFixture,
                request_timeout: Duration::from_secs(1),
                max_attempts: 1,
                mode: ManifestFetchMode::Download,
                max_bytes: MAX_MANIFEST_BYTES,
            },
        )
        .await;

        let Err(ManifestIntakeError::Retryable(message)) = result else {
            panic!("guarded connection refusal must remain retryable: {result:?}");
        };
        assert!(
            message.contains("Could not retrieve the stream manifest"),
            "the retryable error retains its user-facing context: {message}"
        );
        assert!(
            !message.contains("secret-token"),
            "the retryable error must not disclose the signed manifest URL: {message}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn manifest_transport_failure_does_not_disclose_signed_url() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve a local port");
        let port = listener.local_addr().expect("read reserved port").port();
        drop(listener);
        let url = format!("http://127.0.0.1:{port}/master.m3u8?sig=secret-token");
        let error = reqwest::Client::new()
            .get(&url)
            .timeout(Duration::from_secs(1))
            .send()
            .await
            .expect_err("the reserved port is no longer listening");

        let classified = manifest_request_error("Could not retrieve the stream manifest", error);
        let message = classified.to_string();
        assert!(
            matches!(classified, ManifestIntakeError::Retryable(_)),
            "a refused connection is transient and must retry natively"
        );
        assert!(message.contains("Could not retrieve the stream manifest"));
        assert!(!message.contains("secret-token"));
    }

    #[test]
    fn preferred_source_selects_the_configured_hls_representation() {
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=1280x720,STABLE-VARIANT-ID="fixture-variant-1"
low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=1920x1080,STABLE-VARIANT-ID="fixture-variant-2"
high.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3500000,RESOLUTION=2560x1440,STABLE-VARIANT-ID="fixture-variant-3"
highest.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };

        let preferred = lookup
            .preferred_source("1080p", None)
            .expect("1080p HLS representation");
        let best = lookup
            .preferred_source("best", None)
            .expect("best HLS representation");

        let choices = lookup.choices();
        let preferred_choice = choices
            .iter()
            .find(|choice| choice.key == preferred.representation_key)
            .expect("preferred choice exists");
        let best_choice = choices
            .iter()
            .find(|choice| choice.key == best.representation_key)
            .expect("best choice exists");
        assert_eq!(preferred_choice.height, Some(1080));
        assert_eq!(best_choice.height, Some(1440));
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.height)
                .collect::<Vec<_>>(),
            vec![Some(1440), Some(1080), Some(720)]
        );
    }

    #[test]
    fn choices_sort_by_height_then_bandwidth_and_keep_ties_stable() {
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=1920x1080,STABLE-VARIANT-ID="fixture-variant-4"
first.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=1280x720,STABLE-VARIANT-ID="fixture-variant-5"
low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1920x1080,STABLE-VARIANT-ID="fixture-variant-6"
higher-bandwidth.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=1920x1080,STABLE-VARIANT-ID="fixture-variant-7"
second.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");
        let original_keys = hls_variant_keys(&master.variants);
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };

        let choices = lookup.choices();
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.height)
                .collect::<Vec<_>>(),
            vec![Some(1080), Some(1080), Some(1080), Some(720)],
            "choices should be ordered by descending height"
        );
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.key.as_str())
                .collect::<Vec<_>>(),
            vec![
                original_keys[2].as_deref().expect("stable variant key"),
                original_keys[0].as_deref().expect("stable variant key"),
                original_keys[3].as_deref().expect("stable variant key"),
                original_keys[1].as_deref().expect("stable variant key"),
            ],
            "bandwidth should break height ties, and equal ties should keep manifest order"
        );
    }

    #[test]
    fn preferred_choice_index_matches_configured_height_and_best_uses_highest() {
        let choices = [
            ManifestChoice {
                key: "720".into(),
                label: "720p".to_string(),
                height: Some(720),
                bandwidth: Some(1_000_000),
            },
            ManifestChoice {
                key: "1080".into(),
                label: "1080p".to_string(),
                height: Some(1080),
                bandwidth: Some(2_500_000),
            },
            ManifestChoice {
                key: "1440".into(),
                label: "1440p".to_string(),
                height: Some(1440),
                bandwidth: Some(4_000_000),
            },
        ];

        assert_eq!(preferred_choice_index(&choices, "1080p"), 1);
        assert_eq!(preferred_choice_index(&choices, "best"), 2);
        assert_eq!(preferred_choice_index(&choices, "720p"), 0);
    }

    #[test]
    fn hls_audio_choices_are_scoped_to_variant_and_preselect_default() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-en",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,STABLE-RENDITION-ID="fixture-rendition-1",URI="audio/en.m3u8?sig=old"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-en",NAME="French",LANGUAGE="fr",DEFAULT=NO,AUTOSELECT=YES,STABLE-RENDITION-ID="fixture-rendition-2",URI="audio/fr.m3u8?sig=old"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-es",NAME="Spanish",LANGUAGE="es",DEFAULT=YES,AUTOSELECT=YES,STABLE-RENDITION-ID="fixture-rendition-3",URI="audio/es.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=1920x1080,AUDIO="audio-en",STABLE-VARIANT-ID="fixture-variant-8"
video/en.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=1280x720,AUDIO="audio-es",STABLE-VARIANT-ID="fixture-variant-9"
video/es.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");
        let video_keys = hls_variant_keys(&master.variants);
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };

        let english_video_key = crate::media_types::ManifestRepresentationKey::from(
            video_keys[0].as_deref().expect("stable English video key"),
        );
        let spanish_video_key = crate::media_types::ManifestRepresentationKey::from(
            video_keys[1].as_deref().expect("stable Spanish video key"),
        );
        let english_choices = lookup.audio_choices(&english_video_key);
        assert_eq!(english_choices.len(), 2);
        assert!(english_choices[0].is_default);
        assert!(
            english_choices
                .iter()
                .any(|choice| choice.label.contains("French"))
        );
        assert_eq!(lookup.audio_choices(&spanish_video_key).len(), 1);

        let default_source = lookup
            .preferred_source("1080p", None)
            .expect("preferred HLS video and default audio");
        assert_eq!(default_source.representation_key, english_video_key);
        assert_eq!(
            default_source.audio_key.as_deref(),
            Some(english_choices[0].key.as_str())
        );

        let selected = lookup
            .selected_source(&english_video_key, Some(&english_choices[1].key), None)
            .expect("selected alternate audio rendition");
        assert_eq!(
            selected.audio_key.as_deref(),
            Some(english_choices[1].key.as_str())
        );
        assert!(
            lookup
                .selected_source(&spanish_video_key, Some(&english_choices[1].key), None)
                .is_none(),
            "an audio rendition must not be selectable from another variant's group"
        );
    }

    #[test]
    fn hls_audio_key_uses_stable_rendition_id_across_url_rotation() {
        let rendition = |url: &str| crate::manifest::HlsAudioRendition {
            url: Some(Url::parse(url).expect("valid audio rendition URL")),
            group_id: "audio-main".to_string(),
            name: "English".to_string(),
            language: Some("en".to_string()),
            assoc_language: None,
            is_default: true,
            is_autoselect: true,
            characteristics: None,
            channels: None,
            stable_rendition_id: Some("rendition-en".to_string()),
        };
        let original = rendition("https://cdn.example.test/audio/en.m3u8?sig=old");
        let refreshed = rendition("https://cdn.example.test/audio/en-new.m3u8?sig=new");
        let mut missing_id = rendition("https://cdn.example.test/audio/no-id.m3u8");
        missing_id.stable_rendition_id = None;

        assert_eq!(
            hls_audio_rendition_key(&original),
            hls_audio_rendition_key(&refreshed)
        );
        assert!(
            hls_audio_rendition_key(&missing_id).is_some(),
            "renditions without Apple stable IDs derive a content key"
        );
    }

    #[test]
    fn hls_stable_rendition_key_survives_url_rotation() {
        let rendition = |url: &str| crate::manifest::HlsAudioRendition {
            url: Some(Url::parse(url).expect("valid audio rendition URL")),
            group_id: "audio-main".to_string(),
            name: "English".to_string(),
            language: Some("en".to_string()),
            assoc_language: None,
            is_default: true,
            is_autoselect: true,
            characteristics: None,
            channels: None,
            stable_rendition_id: Some("rendition-en".to_string()),
        };
        let original = rendition("https://cdn.example.test/audio/en-old.m3u8?sig=old");
        let refreshed = rendition("https://cdn.example.test/audio/en-new.m3u8?sig=new");

        assert_eq!(
            hls_audio_rendition_key(&original),
            hls_audio_rendition_key(&refreshed),
            "stable rendition IDs survive URL and signature rotation"
        );
    }

    #[test]
    fn dash_audio_choices_include_every_track_and_pin_the_main_role() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="5" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720" codecs="avc1.64001f"/>
    </AdaptationSet>
    <AdaptationSet id="20" contentType="audio" mimeType="audio/mp4" lang="en">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      <SegmentTemplate duration="5" media="audio-en-$Number$.m4s"/>
      <Representation id="a-en" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
    <AdaptationSet id="21" contentType="audio" mimeType="audio/mp4" lang="fr">
      <SegmentTemplate duration="5" media="audio-fr-$Number$.m4s"/>
      <Representation id="a-fr" bandwidth="192000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let dash = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            body,
        )
        .expect("valid static DASH presentation");
        let video_key = crate::media_types::ManifestRepresentationKey::from(
            dash.video_representations[0].key.clone(),
        );
        let main_audio_key = crate::media_types::ManifestAudioKey::from(
            dash.default_audio()
                .expect("DASH main audio representation")
                .key
                .clone(),
        );
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/manifest.mpd".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(dash),
        };

        let choices = lookup.audio_choices(&video_key);
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].key, main_audio_key);
        assert!(choices[0].is_default);
        assert!(choices.iter().any(|choice| choice.label.contains("fr")));

        let selected = lookup
            .selected_source(&video_key, Some(&choices[1].key), None)
            .expect("select the alternate DASH audio representation");
        assert_eq!(selected.audio_key.as_deref(), Some(choices[1].key.as_str()));
        let preferred = lookup
            .preferred_source("720p", None)
            .expect("default DASH audio is selected automatically");
        assert_eq!(
            preferred.audio_key.as_deref(),
            Some(main_audio_key.as_str())
        );
    }

    #[test]
    fn manifest_source_audio_key_is_optional_and_validated() {
        let legacy: crate::media_types::ManifestSource =
            serde_json::from_value(serde_json::json!({
                "url": "https://cdn.example.test/master.m3u8",
                "kind": "Hls",
                "representation_key": "hls-media"
            }))
            .expect("legacy manifest source without an audio key remains compatible");
        assert_eq!(legacy.audio_key, None);
        assert_eq!(legacy.subtitle_key, None);
        assert_eq!(legacy.subtitle_language, None);

        // Existing queue files store these identities as plain JSON strings.
        let legacy_with_tracks: crate::media_types::ManifestSource =
            serde_json::from_value(serde_json::json!({
                "url": "https://cdn.example.test/master.m3u8",
                "kind": "Hls",
                "representation_key": "hls-variant-0123456789abcdef0123456789abcdef",
                "audio_key": "hls-audio-0123456789abcdef0123456789abcdef",
                "subtitle_key": "hls-subtitle-0123456789abcdef0123456789abcdef",
                "subtitle_language": "en"
            }))
            .expect("legacy string keys remain compatible with typed identities");
        assert_eq!(
            legacy_with_tracks.representation_key.as_str(),
            "hls-variant-0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            legacy_with_tracks.audio_key.as_deref(),
            Some("hls-audio-0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            legacy_with_tracks.subtitle_key.as_deref(),
            Some("hls-subtitle-0123456789abcdef0123456789abcdef")
        );
        let encoded =
            serde_json::to_value(&legacy_with_tracks).expect("serialize typed manifest identities");
        assert_eq!(
            encoded["representation_key"],
            "hls-variant-0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            encoded["audio_key"],
            "hls-audio-0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            encoded["subtitle_key"],
            "hls-subtitle-0123456789abcdef0123456789abcdef"
        );

        let mut preview_source = legacy_with_tracks.clone();
        preview_source.output_container = Some(crate::media_types::ManifestContainer::Ts);
        let preview_encoded =
            serde_json::to_value(&preview_source).expect("serialize preview metadata");
        assert!(
            preview_encoded.get("output_container").is_none(),
            "preview-only format hints must not become stale persisted metadata"
        );
        let restored_preview: crate::media_types::ManifestSource =
            serde_json::from_value(preview_encoded).expect("restore persisted source");
        assert_eq!(restored_preview.output_container, None);

        let mut source = crate::media_types::ManifestSource {
            url: "https://cdn.example.test/master.m3u8".to_string(),
            kind: crate::media_types::ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-variant-0123456789abcdef0123456789abcdef".into(),
            output_container: None,
            audio_key: Some("hls-audio-0123456789abcdef0123456789abcdef".into()),
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };
        assert!(valid_source(&source));
        source.output_container = Some(crate::media_types::ManifestContainer::Ts);
        assert!(valid_source(&source));
        source.output_container = Some(crate::media_types::ManifestContainer::Mp4);
        assert!(valid_source(&source));
        source.output_container = Some(crate::media_types::ManifestContainer::Mkv);
        assert!(valid_source(&source));
        source.output_container = None;
        source.url = "https://cdn.example.test/master".to_string();
        assert!(
            valid_source(&source),
            "extensionless endpoint kind is carried by the persisted source"
        );
        source.url = "https://cdn.example.test/master.m3u8".to_string();
        source.audio_key = Some("not-a-stable-audio-key".into());
        assert!(!valid_source(&source));
        source.audio_key = None;
        source.subtitle_key = Some("hls-audio-0123456789abcdef0123456789abcdef".into());
        assert!(!valid_source(&source));
        source.subtitle_key = Some("hls-subtitle-0123456789abcdef0123456789abcdef".into());
        assert!(valid_source(&source));
        source.subtitle_key = None;
        source.representation_key = format!("hls-variant-{}", "0".repeat(64)).into();
        assert!(
            valid_source(&source),
            "legacy queue keys remain restorable so the runner can fall back to yt-dlp"
        );
        source.representation_key = "hls-media".into();
        source.audio_key = None;
        assert!(valid_source(&source));
        source.subtitle_key = Some("hls-subtitle-0123456789abcdef0123456789abcdef".into());
        assert!(!valid_source(&source));
    }

    #[test]
    fn accepts_only_https_hls_and_dash_manifest_paths() {
        assert!(supports("https://cdn.example.test/master.m3u8?token=abc"));
        assert!(supports("https://cdn.example.test/path/manifest.MPD"));
        assert!(!supports("http://cdn.example.test/master.m3u8"));
        assert!(!supports("https://cdn.example.test/video.mp4"));
        assert!(supports("https://cdn.example.test/manifest.m3u"));
        assert!(!supports("https://cdn.example.test/manifest.pls"));
        assert!(!supports("https://cdn.example.test/manifest.m3u8/"));
        assert!(!supports(
            "https://user:secret@cdn.example.test/manifest.mpd"
        ));
        assert!(!supports("https://cdn.example.test/path/master.m3u8.exe"));
    }

    #[test]
    fn hls_variant_keys_prefer_stable_ids_over_content_identities() {
        let variant = |url: &str, stable_id: &str| HlsVariant {
            url: Url::parse(url).expect("valid variant URL"),
            bandwidth: 2_000_000,
            average_bandwidth: Some(1_800_000),
            width: Some(1920),
            height: Some(1080),
            codecs: Some("avc1.640028".to_string()),
            video_range: None,
            frame_rate: Some(30.0),
            audio_group: None,
            subtitles_group: None,
            video_rendition_group: None,
            video_variant_path: None,
            video_rendition_name: None,
            stable_video_rendition_id: None,
            stable_variant_id: Some(stable_id.to_string()),
        };
        let original = variant(
            "https://cdn.example.test/video/old.m3u8?sig=old",
            "variant-1080",
        );
        let refreshed = variant(
            "https://cdn.example.test/video/new.m3u8?sig=new",
            "variant-1080",
        );
        let different = variant(
            "https://cdn.example.test/video/720.m3u8?sig=new",
            "variant-720",
        );
        let mut missing_id = original.clone();
        missing_id.stable_variant_id = None;
        let mut rotated_host = missing_id.clone();
        rotated_host.url =
            Url::parse("https://mirror.example.test/video/old.m3u8?sig=new").expect("valid URL");

        let derived = hls_variant_key(&missing_id)
            .expect("variants without Apple stable IDs keep a content-derived key");
        assert_eq!(hls_variant_key(&rotated_host), Some(derived));
        assert_eq!(hls_variant_key(&original), hls_variant_key(&refreshed));
        assert_ne!(hls_variant_key(&original), hls_variant_key(&different));
        assert_eq!(hls_variant_keys(&[original, refreshed, different]).len(), 3);
    }

    #[test]
    fn hls_variant_content_keys_survive_host_and_signature_rotation() {
        // Twitter/X amplify-style master: no STABLE-VARIANT-ID at all.
        let variant = |url: &str, height: u64, width: u64, bandwidth: u64| HlsVariant {
            url: Url::parse(url).expect("valid variant URL"),
            bandwidth,
            average_bandwidth: Some(bandwidth * 2 / 3),
            width: Some(width),
            height: Some(height),
            codecs: Some("mp4a.40.2,avc1.4D401F".to_string()),
            video_range: None,
            frame_rate: Some(30.0),
            audio_group: Some(format!("audio-{bandwidth}")),
            subtitles_group: None,
            video_rendition_group: None,
            video_variant_path: None,
            video_rendition_name: None,
            stable_video_rendition_id: None,
            stable_variant_id: None,
        };
        let original = variant(
            "https://video.twimg.com/amplify_video/6/pl/avc1/854x480/abc.m3u8",
            480,
            854,
            1_630_685,
        );
        let refreshed = variant(
            "https://video10.twimg.com/amplify_video/6/pl/avc1/854x480/abc.m3u8?sig=rotated",
            480,
            854,
            1_630_685,
        );
        let other = variant(
            "https://video.twimg.com/amplify_video/6/pl/avc1/640x360/xyz.m3u8",
            360,
            640,
            817_916,
        );

        assert_eq!(
            hls_variant_key(&original),
            hls_variant_key(&refreshed),
            "host and signed-query rotation must not change the identity"
        );
        assert_ne!(
            hls_variant_key(&original),
            hls_variant_key(&other),
            "different tracks must not share a content identity"
        );
    }

    #[test]
    fn hls_video_rendition_keys_combine_stable_variant_and_rendition_ids() {
        let make_master = |base: &str, variant_uri: &str, main_uri: &str, camera_uri: &str| {
            let body = format!(
                "#EXTM3U\n#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"angles\",NAME=\"Main\",URI=\"{main_uri}\",STABLE-RENDITION-ID=\"main\"\n#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"angles\",NAME=\"Camera B\",URI=\"{camera_uri}\",STABLE-RENDITION-ID=\"camera-b\"\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1920x1080,VIDEO=\"angles\",STABLE-VARIANT-ID=\"variant-1080\"\n{variant_uri}\n"
            );
            crate::manifest::parse_hls_master_playlist(base, body.as_bytes())
                .expect("valid video rendition master")
        };
        let original = make_master(
            "https://cdn.example.test/master.m3u8",
            "video/combined.m3u8",
            "video/main.m3u8",
            "video/camera-b.m3u8",
        );
        let refreshed = make_master(
            "https://mirror.example.test/master.m3u8",
            "rotated/combined.m3u8",
            "rotated/main.m3u8",
            "rotated/camera-b.m3u8",
        );
        let original_keys = hls_variant_keys(&original.variants);
        let refreshed_keys = hls_variant_keys(&refreshed.variants);
        assert_eq!(original_keys, refreshed_keys);
        assert_ne!(original_keys[0], original_keys[1]);
    }

    #[test]
    fn hls_video_rendition_content_keys_include_parent_variant_and_audio_group() {
        let variant = |parent_path: &str, audio_group: &str| HlsVariant {
            url: Url::parse("https://cdn.example.test/angles/main.m3u8").expect("valid angle URL"),
            bandwidth: 2_000_000,
            average_bandwidth: Some(1_800_000),
            width: Some(1920),
            height: Some(1080),
            codecs: Some("avc1.640028".to_string()),
            video_range: None,
            frame_rate: Some(30.0),
            audio_group: Some(audio_group.to_string()),
            subtitles_group: None,
            video_rendition_group: Some("angles".to_string()),
            video_variant_path: Some(parent_path.to_string()),
            video_rendition_name: Some("Main".to_string()),
            stable_video_rendition_id: None,
            stable_variant_id: None,
        };
        let first = variant("/video/first.m3u8", "audio-en");
        let other_variant = variant("/video/second.m3u8", "audio-en");
        let other_audio = variant("/video/first.m3u8", "audio-fr");
        assert_ne!(hls_variant_key(&first), hls_variant_key(&other_variant));
        assert_ne!(hls_variant_key(&first), hls_variant_key(&other_audio));
    }

    #[test]
    fn hls_stable_variant_key_survives_resource_rotation() {
        let variant = |url: &str| HlsVariant {
            url: Url::parse(url).expect("valid variant URL"),
            bandwidth: 2_000_000,
            average_bandwidth: Some(1_800_000),
            width: Some(1920),
            height: Some(1080),
            codecs: Some("avc1.640028".to_string()),
            video_range: None,
            frame_rate: Some(30.0),
            audio_group: Some("audio-main".to_string()),
            subtitles_group: None,
            video_rendition_group: None,
            video_variant_path: None,
            video_rendition_name: None,
            stable_video_rendition_id: None,
            stable_variant_id: Some("variant-1080".to_string()),
        };
        let original = variant("https://cdn.example.test/video/old.m3u8?sig=old");
        let refreshed = variant("https://cdn.example.test/video/new.m3u8?sig=new");

        assert_eq!(
            hls_variant_key(&original),
            hls_variant_key(&refreshed),
            "stable variant IDs survive resource and signature rotation"
        );
    }

    #[test]
    fn selected_source_rejects_url_derived_hls_keys() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",STABLE-RENDITION-ID="rendition-en",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,AUDIO="audio",STABLE-VARIANT-ID="variant-720"
video/720.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");
        let current_video_key = hls_variant_keys(&master.variants)[0]
            .as_deref()
            .expect("stable video key")
            .to_string();
        let current_audio_key = hls_audio_rendition_keys(&master.audio_renditions)[0]
            .as_deref()
            .expect("stable audio key")
            .to_string();
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };

        assert!(
            lookup
                .selected_source(
                    &crate::media_types::ManifestRepresentationKey::from(
                        "hls-variant-00000000000000000000000000000000",
                    ),
                    Some(&crate::media_types::ManifestAudioKey::from(
                        current_audio_key.as_str(),
                    )),
                    None,
                )
                .is_none()
        );
        assert!(
            lookup
                .selected_source(
                    &crate::media_types::ManifestRepresentationKey::from(
                        current_video_key.as_str()
                    ),
                    Some(&crate::media_types::ManifestAudioKey::from(
                        "hls-audio-00000000000000000000000000000000",
                    )),
                    None,
                )
                .is_none()
        );
    }

    #[test]
    fn hls_master_rejects_duplicate_track_identities() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",STABLE-RENDITION-ID="rendition-en",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio",STABLE-VARIANT-ID="variant-720"
video/720.m3u8
"#;
        let mut master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");
        assert!(validate_hls_stable_track_ids(&master).is_ok());

        let duplicate = master.variants[0].clone();
        master.variants = vec![duplicate.clone(), duplicate].into_boxed_slice();
        assert!(matches!(
            validate_hls_stable_track_ids(&master),
            Err(ManifestIntakeError::Unsupported(_))
        ));
        master.variants = vec![master.variants[0].clone()].into_boxed_slice();

        // Attribute-less tracks must collide through their content identities
        // too; this is the dominant path for ordinary non-Apple masters.
        let mut attribute_less = master.variants[0].clone();
        attribute_less.stable_variant_id = None;
        master.variants = vec![attribute_less.clone(), attribute_less].into_boxed_slice();
        assert!(validate_hls_stable_track_ids(&master).is_err());
        master.variants = vec![master.variants[0].clone()].into_boxed_slice();

        let duplicate_rendition = master.audio_renditions[0].clone();
        master.audio_renditions =
            vec![duplicate_rendition.clone(), duplicate_rendition].into_boxed_slice();
        assert!(validate_hls_stable_track_ids(&master).is_err());
        master.audio_renditions = vec![master.audio_renditions[0].clone()].into_boxed_slice();

        let mut attribute_less_rendition = master.audio_renditions[0].clone();
        attribute_less_rendition.stable_rendition_id = None;
        master.audio_renditions =
            vec![attribute_less_rendition.clone(), attribute_less_rendition].into_boxed_slice();
        assert!(validate_hls_stable_track_ids(&master).is_err());
    }

    #[test]
    fn hls_master_supports_tracks_without_stable_ids() {
        // Twitter/X amplify-style master: attribute-less audio and variants.
        let body = br#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MEDIA:NAME="Audio",TYPE=AUDIO,GROUP-ID="audio-32000",AUTOSELECT=YES,URI="/pl/mp4a/32000/a.m3u8"
#EXT-X-MEDIA:NAME="Audio",TYPE=AUDIO,GROUP-ID="audio-128000",AUTOSELECT=YES,URI="/pl/mp4a/128000/b.m3u8"

#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=146321,BANDWIDTH=241630,RESOLUTION=480x270,CODECS="mp4a.40.2,avc1.4D4015",AUDIO="audio-32000"
/pl/avc1/480x270/v1.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=792011,BANDWIDTH=1630685,RESOLUTION=854x480,CODECS="mp4a.40.2,avc1.64001F",AUDIO="audio-128000"
/pl/avc1/854x480/v3.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://video.twimg.com/amplify_video/6/pl/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");

        validate_hls_stable_track_ids(&master)
            .expect("attribute-less masters stay on the native path");
        let keys = hls_variant_keys(&master.variants);
        assert!(
            keys.iter().all(Option::is_some),
            "every variant gets a durable content-derived key"
        );
        assert_ne!(keys[0], keys[1], "distinct tracks get distinct keys");
        let lookup = ManifestLookup {
            source_url: "https://video.twimg.com/amplify_video/6/pl/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };
        assert_eq!(
            lookup.choices().len(),
            2,
            "attribute-less masters offer selectable variants"
        );
    }

    #[test]
    fn hls_master_supports_subtitle_renditions_without_stable_ids() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,SUBTITLES="subs",STABLE-VARIANT-ID="variant-720"
video/720.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("HLS parser retains subtitle metadata");
        assert!(
            validate_hls_stable_track_ids(&master).is_ok(),
            "subtitle renditions without Apple stable IDs fall back to content identities"
        );
    }

    #[test]
    fn supports_manifest_urls_with_query_strings() {
        assert!(supports(
            "https://cdn.example.test/master.m3u8?expires=1&signature=x"
        ));
        assert!(supports("https://cdn.example.test/manifest.mpd#fragment"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn staged_handoff_manifest_client_follows_guarded_redirect_with_referer() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind staged handoff manifest fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let mut requests = Vec::with_capacity(2);
            for request_index in 0..2 {
                let (mut socket, _) = listener
                    .accept()
                    .await
                    .expect("accept manifest redirect request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket
                        .read(&mut chunk)
                        .await
                        .expect("read manifest redirect request");
                    assert_ne!(read, 0, "request ended before its headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                    assert!(
                        request.len() <= 16 * 1024,
                        "manifest request headers stay bounded"
                    );
                }
                requests.push(String::from_utf8_lossy(&request).into_owned());
                let response = if request_index == 0 {
                    "HTTP/1.1 302 Found\r\nLocation: /resolved.m3u8?sig=rotated\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    let body = "#EXTM3U\nredirected";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write manifest redirect response");
            }
            requests
        });

        let jar_directory = tempfile::tempdir().expect("create staged cookie directory");
        let jar_path = jar_directory.path().join("handoff.cookies");
        std::fs::write(
            &jar_path,
            "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t0\tsid\tmanifest-fixture\n",
        )
        .expect("write staged cookie jar");
        let url = format!("http://{address}/master.m3u8?sig=initial");
        let referer = crate::referrer::RefererContext {
            source: "http://player.example.test/watch?token=private",
            target: &url,
        };
        let _store_guard = crate::extension_server::exclusive_test_state().await;
        let _cleanup = crate::extension_server::HandoffCookieCleanup::new(&url);
        crate::extension_server::store_handoff_cookies(
            &url,
            jar_path.clone(),
            Some("Grab-Manifest-Test".to_string()),
        );
        assert_eq!(
            crate::extension_server::live_handoff_identity(&url),
            Some((jar_path.clone(), Some("Grab-Manifest-Test".to_string()))),
            "the fixture must be visible through the same staged-handoff lookup as production"
        );
        let client = clients_for_manifest(&url, "none", None, Some(referer))
            .await
            .expect("construct clients through the manifest download entry point")
            .primary;

        let response =
            match tokio::time::timeout(Duration::from_secs(3), client.get(&url).send()).await {
                Ok(Ok(response)) => response,
                result => {
                    server.abort();
                    panic!("staged-jar manifest client did not follow its redirect: {result:?}");
                }
            };
        assert!(response.status().is_success());
        assert_eq!(
            response
                .text()
                .await
                .expect("read redirected manifest body"),
            "#EXTM3U\nredirected"
        );
        let requests = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("both manifest redirect requests should be received")
            .expect("manifest fixture task should succeed");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("GET /master.m3u8?sig=initial "));
        assert!(requests[1].starts_with("GET /resolved.m3u8?sig=rotated "));
        for request in requests {
            assert!(
                request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("referer: http://player.example.test/")),
                "source Referer must be present on the manifest request: {request}"
            );
            assert!(
                request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("cookie: sid=manifest-fixture")),
                "the staged cookie provider must apply cookies to each redirect hop: {request}"
            );
            assert!(
                request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("user-agent: Grab-Manifest-Test")),
                "the browser-bound User-Agent must be retained on each redirect hop: {request}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn manifest_lookup_follows_signed_redirect_with_proxy_and_cookie_scope() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind manifest proxy fixture");
        let proxy_port = listener
            .local_addr()
            .expect("read manifest proxy address")
            .port();
        let seen_requests = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::clone(&seen_requests);
        let manifest_body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=1280x720,STABLE-VARIANT-ID=\"preview-variant\"\nvideo/720.m3u8?sig=child\n";
        let response_body = manifest_body.to_string();

        let mut proxy_server = tokio::spawn(async move {
            for request_index in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept proxy request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.expect("read proxy request");
                    assert_ne!(read, 0, "proxy request ended before its headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                    assert!(
                        request.len() <= 16 * 1024,
                        "proxy request headers exceeded test limit"
                    );
                }
                requests
                    .lock()
                    .expect("lock captured proxy requests")
                    .push(String::from_utf8_lossy(&request).into_owned());

                let response = if request_index == 0 {
                    "HTTP/1.1 302 Found\r\nLocation: /signed/master.m3u8?sig=rotated\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        response_body.len(),
                        response_body
                    )
                };
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write proxy response");
            }
        });

        let proxy_url = format!("http://127.0.0.1:{proxy_port}");
        let proxy = crate::net_types::ResolvedProxy {
            proxies: vec![reqwest::Proxy::http(&proxy_url).expect("valid test proxy")],
            cli_url: proxy_url,
            no_proxy_env: String::new(),
        };
        let cookie_url = Url::parse("http://manifest.example.test/").expect("cookie origin URL");
        let jar = Arc::new(reqwest::cookie::Jar::default());
        jar.add_cookie_str("sid=manifest-fixture", &cookie_url);
        let client =
            crate::download_net::http_client_with_jar(Some(&proxy), jar, None, cookie_url.as_str())
                .expect("build manifest client with proxy and cookie provider");

        let lookup_result = tokio::time::timeout(
            Duration::from_secs(5),
            lookup_with_http_fixture_client(
                &client,
                "http://manifest.example.test/master.m3u8?sig=initial",
            ),
        )
        .await;

        let server_result = tokio::time::timeout(Duration::from_secs(5), &mut proxy_server).await;
        if server_result.is_err() {
            proxy_server.abort();
        }
        server_result
            .expect("proxy fixture server timed out")
            .expect("proxy fixture server task failed");

        let lookup = lookup_result
            .expect("manifest lookup timed out")
            .expect("manifest lookup request")
            .expect("fixture manifest should be supported");

        let NativeManifest::HlsMaster(master) = lookup.manifest else {
            panic!("fixture should parse as an HLS master playlist");
        };
        let variant = master
            .variants
            .first()
            .expect("fixture master contains a variant");
        assert_eq!(
            variant.url.as_str(),
            "https://manifest.example.test/signed/video/720.m3u8?sig=child",
            "relative child resources must resolve from the redirected, signed manifest URL"
        );

        let requests = seen_requests.lock().expect("lock captured proxy requests");
        assert_eq!(
            requests.len(),
            2,
            "the proxy should receive both redirect hops"
        );
        assert!(
            requests[0].starts_with("GET http://manifest.example.test/master.m3u8?sig=initial "),
            "first request should retain the original signed URL: {}",
            requests[0]
                .lines()
                .next()
                .unwrap_or("<missing request line>")
        );
        assert!(
            requests[1]
                .starts_with("GET http://manifest.example.test/signed/master.m3u8?sig=rotated "),
            "redirect request should use the refreshed signed URL: {}",
            requests[1]
                .lines()
                .next()
                .unwrap_or("<missing request line>")
        );
        for request in requests.iter() {
            assert!(
                request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("cookie: sid=manifest-fixture")),
                "the cookie provider must apply the in-scope cookie on every redirect hop: {request}"
            );
        }
    }

    #[test]
    fn preview_cache_accepts_static_hls_and_returns_a_clone() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:10
#EXTINF:10,
segment.ts
#EXT-X-ENDLIST
"#;
        let plan = crate::manifest::plan_hls_media_playlist(
            "https://cache-preview.example.test/media.m3u8",
            body,
        )
        .expect("valid static HLS media playlist");
        let lookup = ManifestLookup {
            source_url: "https://cache-preview.example.test/media.m3u8".to_string(),
            content_type_identified: false,
            manifest: crate::manifest_types::NativeManifest::HlsMedia(Box::new(plan)),
        };
        assert!(is_cacheable_static_manifest(&lookup));

        let key = ManifestPreviewCacheKey {
            url: lookup.source_url.clone(),
            manifest_hint: None,
            handoff_cookie_hash: None,
            handoff_user_agent_hash: None,
            referer_hash: None,
            proxy_hash: None,
        };
        manifest_preview_cache_insert(key.clone(), &lookup);
        let cached = manifest_preview_cache_get(&key).expect("cache hit");
        assert_eq!(cached.source_url, lookup.source_url);
        assert_eq!(cached.choices(), lookup.choices());
    }

    #[test]
    fn preview_cache_accepts_master_selection_metadata_without_signed_children() {
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720
video/720.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cache-preview.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master");
        let lookup = ManifestLookup {
            source_url: "https://cache-preview.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: crate::manifest_types::NativeManifest::HlsMaster(Box::new(master)),
        };
        assert!(is_cacheable_static_manifest(&lookup));
    }

    #[test]
    fn preview_cache_rejects_live_hls_media_playlists() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:10
#EXTINF:10,
segment.ts
"#;
        let plan = crate::manifest::plan_hls_media_playlist(
            "https://cache-preview.example.test/live.m3u8",
            body,
        )
        .expect("valid live HLS media playlist");
        let lookup = ManifestLookup {
            source_url: "https://cache-preview.example.test/live.m3u8".to_string(),
            content_type_identified: false,
            manifest: crate::manifest_types::NativeManifest::HlsMedia(Box::new(plan)),
        };
        assert!(!is_cacheable_static_manifest(&lookup));
    }

    #[test]
    fn preview_cache_expires_entries_after_the_ttl() {
        let key = ManifestPreviewCacheKey {
            url: "https://cache-expiry.example.test/media.m3u8".to_string(),
            manifest_hint: None,
            handoff_cookie_hash: None,
            handoff_user_agent_hash: None,
            referer_hash: None,
            proxy_hash: None,
        };
        MANIFEST_PREVIEW_CACHE.lock().expect("cache lock").insert(
            key.clone(),
            (
                Instant::now() - MANIFEST_PREVIEW_CACHE_TTL - Duration::from_secs(1),
                ManifestLookup {
                    source_url: key.url.clone(),
                    content_type_identified: false,
                    manifest: crate::manifest_types::NativeManifest::HlsMedia(Box::new(
                        crate::manifest::plan_hls_media_playlist(
                            &key.url,
                            br#"#EXTM3U
#EXT-X-TARGETDURATION:10
#EXTINF:10,
segment.ts
#EXT-X-ENDLIST
"#,
                        )
                        .expect("valid static HLS media playlist"),
                    )),
                },
            ),
        );
        assert!(manifest_preview_cache_get(&key).is_none());
    }

    #[test]
    fn preview_cache_rejects_any_query_bearing_hls_source_and_child_resources() {
        assert!(
            manifest_preview_cache_key(
                "https://cache-preview.example.test/master.m3u8?X-Amz-Signature=secret",
                None,
                None,
                None
            )
            .is_none(),
            "known signed source URLs must not be cached"
        );
        assert!(
            manifest_preview_cache_key(
                "https://cache-preview.example.test/master.m3u8?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934",
                None,
                None,
                None
            )
            .is_some(),
            "unknown query fields are not classified as signatures at URL-key creation"
        );

        let source_signed_master = crate::manifest::parse_hls_master_playlist(
            "https://cache-preview.example.test/master.m3u8?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934",
            br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720
video/720.m3u8
"#,
        )
        .expect("valid HLS master with query-bearing source");
        let source_master_lookup = ManifestLookup {
            source_url: "https://cache-preview.example.test/master.m3u8?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934".to_string(),
            content_type_identified: false,
            manifest: crate::manifest_types::NativeManifest::HlsMaster(Box::new(source_signed_master)),
        };
        assert!(
            !is_cacheable_static_manifest(&source_master_lookup),
            "a query-bearing HLS source must not be reused even when parameter names are unknown"
        );

        let source_signed_media = crate::manifest::plan_hls_media_playlist(
            "https://cache-preview.example.test/media.m3u8?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:10
#EXTINF:10,
segment.ts
#EXT-X-ENDLIST
"#,
        )
        .expect("valid static HLS media playlist with query-bearing source");
        let source_media_lookup = ManifestLookup {
            source_url: "https://cache-preview.example.test/media.m3u8?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934".to_string(),
            content_type_identified: false,
            manifest: crate::manifest_types::NativeManifest::HlsMedia(Box::new(source_signed_media)),
        };
        assert!(
            !is_cacheable_static_manifest(&source_media_lookup),
            "a query-bearing HLS media source must not be reused"
        );

        let signed_master = crate::manifest::parse_hls_master_playlist(
            "https://cache-preview.example.test/master.m3u8",
            br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720
video/720.m3u8?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934
"#,
        )
        .expect("valid HLS master");
        let master_lookup = ManifestLookup {
            source_url: "https://cache-preview.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: crate::manifest_types::NativeManifest::HlsMaster(Box::new(signed_master)),
        };
        assert!(
            !is_cacheable_static_manifest(&master_lookup),
            "a query-bearing variant URL must prevent caching the master selection"
        );

        let signed_media = crate::manifest::plan_hls_media_playlist(
            "https://cache-preview.example.test/media.m3u8",
            br#"#EXTM3U
#EXT-X-TARGETDURATION:10
#EXTINF:10,
segment.ts?f=418899&srv=server&i=0.4&sp=500&p1=one&p2=two&asn=327934
#EXT-X-ENDLIST
"#,
        )
        .expect("valid static HLS media playlist");
        let media_lookup = ManifestLookup {
            source_url: "https://cache-preview.example.test/media.m3u8".to_string(),
            content_type_identified: false,
            manifest: crate::manifest_types::NativeManifest::HlsMedia(Box::new(signed_media)),
        };
        assert!(
            !is_cacheable_static_manifest(&media_lookup),
            "a query-bearing segment URL must prevent caching the media playlist"
        );
    }

    #[test]
    fn preview_cache_identity_includes_the_source_page() {
        let url = "https://cache-preview.example.test/master.m3u8";
        let source = "https://origin.example.test/watch?id=one#player";
        let same_source = "https://origin.example.test/other/path?token=two#other";
        let different_source = "https://other.example.test/watch?id=one";

        let anonymous = manifest_preview_cache_key(url, None, None, None).expect("anonymous key");
        let first =
            manifest_preview_cache_key(url, None, None, Some(source)).expect("source-page key");
        let same = manifest_preview_cache_key(url, None, None, Some(same_source))
            .expect("equivalent source-page key");
        let different = manifest_preview_cache_key(url, None, None, Some(different_source))
            .expect("different source-page key");

        assert_ne!(
            anonymous, first,
            "anonymous and Referer-bound previews differ"
        );
        assert_eq!(first, same, "URL fragments do not affect Referer identity");
        assert_ne!(
            first, different,
            "different source origins must not share a preview"
        );
    }

    #[test]
    fn invalid_source_referrer_disables_manifest_preview_cache() {
        let url = "https://cache-preview.example.test/master.m3u8";
        assert!(manifest_preview_cache_key(url, None, None, Some("file:///etc/passwd")).is_none());
    }

    #[test]
    fn preview_cache_hashes_handoff_cookie_contents_not_paths() {
        let directory = tempfile::tempdir().expect("temporary cookie directory");
        let first = directory.path().join("first.jar");
        let second = directory.path().join("second.jar");
        let contents = b"# Netscape HTTP Cookie File\n.example.test\tTRUE\t/\tFALSE\t0\tsid\tv\n";
        std::fs::write(&first, contents).expect("first jar");
        std::fs::write(&second, contents).expect("second jar");

        assert_eq!(
            handoff_cookie_hash(&first),
            handoff_cookie_hash(&second),
            "a new staged path with the same cookies must reuse the preview"
        );

        std::fs::write(&second, b"# Netscape HTTP Cookie File\n").expect("changed jar");
        assert_ne!(handoff_cookie_hash(&first), handoff_cookie_hash(&second));
        assert!(handoff_cookie_hash(&directory.path().join("missing.jar")).is_none());
    }

    #[tokio::test]
    async fn handoff_jar_reads_are_bounded_like_extension_handoffs() {
        let directory = tempfile::tempdir().expect("temporary cookie directory");
        let line = ".example.test\tTRUE\t/\tFALSE\t0\tsid\tv\n";
        let valid = directory.path().join("valid.jar");
        std::fs::write(&valid, format!("# Netscape HTTP Cookie File\n{line}")).expect("valid jar");
        assert!(read_handoff_jar(&valid).await.is_some());

        #[cfg(unix)]
        {
            let link = directory.path().join("link.jar");
            std::os::unix::fs::symlink(&valid, &link).expect("jar symlink");
            assert!(
                read_handoff_jar(&link).await.is_none(),
                "a symlinked jar is rejected like the handoff hash path"
            );
        }

        let oversized = directory.path().join("oversized.jar");
        let mut contents = String::from("# Netscape HTTP Cookie File\n");
        while contents.len() <= MAX_HANDOFF_JAR_BYTES {
            contents.push_str(line);
        }
        std::fs::write(&oversized, contents).expect("oversized jar");
        assert!(
            read_handoff_jar(&oversized).await.is_none(),
            "a jar beyond the extension body cap must not be read unbounded"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handoff_jar_final_open_does_not_follow_a_swapped_symlink() {
        let directory = tempfile::tempdir().expect("temporary cookie directory");
        let target = directory.path().join("external.jar");
        std::fs::write(
            &target,
            b"# Netscape HTTP Cookie File\\n.example.test\\tTRUE\\t/\\tFALSE\\t0\\tsid\\tvalue\\n",
        )
        .expect("external jar");
        let link = directory.path().join("handoff.jar");
        std::os::unix::fs::symlink(&target, &link).expect("handoff jar symlink");

        let opened = open_handoff_jar_file(&link).await;
        assert!(
            opened.is_err(),
            "the final descriptor open must reject a symlink even if the path was checked earlier"
        );
    }

    #[derive(Clone)]
    struct SharedLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedLogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let mut output = self
                .0
                .lock()
                .map_err(|_| std::io::Error::other("handoff diagnostic buffer is poisoned"))?;
            output.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[tokio::test]
    async fn rejected_handoff_jars_warn_with_a_reason_and_never_cookie_contents() {
        let directory = tempfile::tempdir().expect("temporary cookie directory");
        let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(SharedLogWriter(std::sync::Arc::clone(&output)))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let missing = directory.path().join("missing.jar");
        assert!(read_handoff_jar(&missing).await.is_none());

        let oversized = directory.path().join("oversized.jar");
        let cookie = ".example.test\tTRUE\t/\tFALSE\t0\tsid\tsecret-cookie-value\n";
        let mut contents = String::from("# Netscape HTTP Cookie File\n");
        while contents.len() <= MAX_HANDOFF_JAR_BYTES {
            contents.push_str(cookie);
        }
        std::fs::write(&oversized, contents).expect("oversized jar");
        assert!(read_handoff_jar(&oversized).await.is_none());

        #[cfg(unix)]
        {
            let link = directory.path().join("link.jar");
            std::os::unix::fs::symlink(&oversized, &link).expect("jar symlink");
            assert!(read_handoff_jar(&link).await.is_none());
        }

        let logs = String::from_utf8(output.lock().expect("handoff diagnostic lock").clone())
            .expect("handoff diagnostics are UTF-8");
        for reason in ["too large", "unreadable"] {
            assert!(logs.contains(reason), "missing {reason} warning in: {logs}");
        }
        #[cfg(unix)]
        assert!(logs.contains("unsafe"), "missing unsafe warning in: {logs}");
        assert!(
            logs.contains(&missing.display().to_string()),
            "missing path in: {logs}"
        );
        assert!(
            !logs.contains("secret-cookie-value"),
            "cookie contents must never be logged: {logs}"
        );
    }

    #[tokio::test]
    async fn preview_client_builds_a_headerless_alternate_for_source_context() {
        let source = "https://source.example/watch";
        let target = "https://manifest.example/master.m3u8";
        let (clients, auth) = client_for_preview(
            target,
            None,
            None,
            Some(crate::referrer::RefererContext { source, target }),
        )
        .await
        .expect("source-context preview clients");

        assert_eq!(auth, ManifestClientAuth::Anonymous);
        assert!(
            clients.without_source_headers.is_some(),
            "source Origin/Referer require a headerless alternate"
        );

        let (anonymous, auth) = client_for_preview(target, None, None, None)
            .await
            .expect("anonymous preview client");
        assert_eq!(auth, ManifestClientAuth::Anonymous);
        assert!(
            anonymous.without_source_headers.is_none(),
            "no alternate is needed when source headers are absent"
        );
    }

    #[tokio::test]
    async fn preview_client_is_anonymous_without_a_staged_handoff() {
        let (_, auth) =
            client_for_preview("https://preview.example.test/master.m3u8", None, None, None)
                .await
                .expect("anonymous preview client");
        assert_eq!(
            auth,
            ManifestClientAuth::Anonymous,
            "a preview without a handoff jar must not export browser cookies"
        );
    }

    #[tokio::test]
    async fn preview_client_uses_a_staged_handoff_jar() {
        let directory = tempfile::tempdir().expect("temporary cookie directory");
        let path = directory.path().join("handoff.jar");
        let contents = concat!(
            "# Netscape HTTP Cookie File\n",
            "preview-handoff.example.test\tTRUE\t/\tFALSE\t0\tsid\tabc\n"
        );
        std::fs::write(&path, contents).expect("write handoff jar");

        let identity = (path, Some("Grab-Test-UA".to_string()));
        let (clients, auth) = client_for_preview(
            "https://preview-handoff.example.test/master.m3u8",
            None,
            Some(identity),
            None,
        )
        .await
        .expect("handoff preview clients");
        assert_eq!(
            auth,
            ManifestClientAuth::Handoff,
            "a staged handoff jar must authenticate the preview"
        );
        assert!(
            clients.without_source_headers.is_none(),
            "without source-page headers, a second client is unnecessary"
        );
    }

    #[test]
    fn preview_cache_identity_includes_handoff_user_agent() {
        let directory = tempfile::tempdir().expect("temporary cookie directory");
        let jar = directory.path().join("handoff.jar");
        std::fs::write(
            &jar,
            b"# Netscape HTTP Cookie File\n.example.test\tTRUE\t/\tFALSE\t0\tsid\tv\n",
        )
        .expect("write handoff jar");

        let url = "https://cache-preview.example.test/master.m3u8";
        let first_identity = (jar.clone(), Some("Grab-UA-One".to_string()));
        let second_identity = (jar.clone(), Some("Grab-UA-Two".to_string()));
        let first = manifest_preview_cache_key(url, None, Some(&first_identity), None)
            .expect("first handoff cache key");
        let second = manifest_preview_cache_key(url, None, Some(&second_identity), None)
            .expect("second handoff cache key");

        assert_eq!(
            first.handoff_cookie_hash, second.handoff_cookie_hash,
            "the staged cookie contents are identical"
        );
        assert_ne!(
            first.handoff_user_agent_hash, second.handoff_user_agent_hash,
            "a changed browser UA changes the authenticated preview identity"
        );
        assert_ne!(
            first, second,
            "previews fetched with different User-Agent headers must not share a cache entry"
        );

        let default_identity = (jar.clone(), None);
        let explicit_default_identity = (
            jar,
            Some(crate::download_net::DEFAULT_USER_AGENT.to_string()),
        );
        assert_eq!(
            manifest_preview_cache_key(url, None, Some(&default_identity), None),
            manifest_preview_cache_key(url, None, Some(&explicit_default_identity), None),
            "an omitted handoff UA and an explicit default UA produce the same request identity"
        );
    }

    #[test]
    fn preview_cache_identity_includes_the_expected_manifest_protocol() {
        use crate::extension_server::ManifestHint;

        let url = "https://cache-preview.example.test/opaque?id=one";
        let hls =
            manifest_preview_cache_key_with_hint(url, None, None, None, Some(ManifestHint::Hls))
                .expect("HLS cache key");
        let dash =
            manifest_preview_cache_key_with_hint(url, None, None, None, Some(ManifestHint::Dash))
                .expect("DASH cache key");
        let unhinted =
            manifest_preview_cache_key(url, None, None, None).expect("unhinted cache key");
        let auto =
            manifest_preview_cache_key_with_hint(url, None, None, None, Some(ManifestHint::Auto))
                .expect("auto cache key");

        assert_ne!(
            hls, dash,
            "different protocol hints must not share a cached parse"
        );
        assert_ne!(
            hls, unhinted,
            "hinted and unhinted previews must remain separate"
        );
        assert_ne!(auto, hls, "auto and typed HLS hints must remain separate");
        assert_ne!(auto, dash, "auto and typed DASH hints must remain separate");
    }

    #[test]
    fn preview_cache_key_only_matches_the_source_that_served_it() {
        let url = "https://cache-preview.example.test/master.m3u8";
        let anonymous = manifest_preview_cache_key(url, None, None, None).expect("anonymous key");
        let handoff = ManifestPreviewCacheKey {
            handoff_cookie_hash: Some([7_u8; 32]),
            handoff_user_agent_hash: Some([8_u8; 32]),
            ..anonymous.clone()
        };

        assert!(anonymous.matches_auth(ManifestClientAuth::Anonymous));
        assert!(!anonymous.matches_auth(ManifestClientAuth::Handoff));

        assert!(handoff.matches_auth(ManifestClientAuth::Handoff));
        assert!(!handoff.matches_auth(ManifestClientAuth::Anonymous));
    }
}

#[cfg(test)]
mod hls_live_reload_url_tests {
    use super::*;

    #[test]
    fn blocking_reload_without_an_open_part_omits_hls_part() {
        let url = hls_live_reload_url(
            "https://cdn.example.test/live.m3u8?token=secret",
            Some((314, None)),
            None,
        )
        .expect("build blocking reload URL");
        let query = url.query_pairs().collect::<Vec<_>>();
        assert!(
            query
                .iter()
                .any(|(name, value)| name == "_HLS_msn" && value == "314")
        );
        assert!(!query.iter().any(|(name, _)| name == "_HLS_part"));
        assert!(!query.iter().any(|(name, _)| name == "_HLS_skip"));
        assert!(
            query
                .iter()
                .any(|(name, value)| name == "token" && value == "secret")
        );
    }

    #[test]
    fn delta_reload_adds_skip_and_optional_part_parameters() {
        let url = hls_live_reload_url(
            "https://cdn.example.test/live.m3u8",
            Some((315, Some(2))),
            Some(Duration::from_secs(24)),
        )
        .expect("build delta blocking reload URL");
        let query = url.query_pairs().collect::<Vec<_>>();
        assert!(
            query
                .iter()
                .any(|(name, value)| name == "_HLS_msn" && value == "315")
        );
        assert!(
            query
                .iter()
                .any(|(name, value)| name == "_HLS_part" && value == "2")
        );
        assert!(
            query
                .iter()
                .any(|(name, value)| name == "_HLS_skip" && value == "YES")
        );
    }

    #[test]
    fn complete_playlist_reconciliation_keeps_blocking_position_without_skip() {
        let url = hls_live_reload_url(
            "https://cdn.example.test/live.m3u8?token=secret",
            Some((315, Some(2))),
            None,
        )
        .expect("build complete blocking-reload URL");
        let query = url.query_pairs().collect::<Vec<_>>();
        assert!(
            query
                .iter()
                .any(|(name, value)| name == "_HLS_msn" && value == "315")
        );
        assert!(
            query
                .iter()
                .any(|(name, value)| name == "_HLS_part" && value == "2")
        );
        assert!(!query.iter().any(|(name, _)| name == "_HLS_skip"));
        assert!(
            query
                .iter()
                .any(|(name, value)| name == "token" && value == "secret")
        );
    }

    #[test]
    fn stripping_reload_parameters_preserves_signed_origin_query() {
        let url = Url::parse(
            "https://cdn.example.test/live.m3u8?token=secret&_HLS_msn=10&_HLS_part=1&_HLS_skip=YES",
        )
        .expect("fixture URL");
        let clean = strip_hls_blocking_reload_query(&url);
        assert_eq!(clean.query(), Some("token=secret"));
    }
}

#[cfg(test)]
mod shared_manifest_url_fixture_tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Fixture {
        version: u32,
        cases: Vec<Case>,
    }

    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        url: String,
        hint: Option<String>,
        grab_native: bool,
        extension_page_candidate: bool,
    }

    #[test]
    fn native_intake_matches_the_shared_extension_url_fixture() {
        let fixture: Fixture = serde_json::from_str(include_str!(
            "../tests/fixtures/manifest-url-candidates.json"
        ))
        .expect("shared URL fixture parses");
        assert_eq!(fixture.version, 1);

        let mut extension_only_candidate = false;
        let mut native_only_candidate = false;

        for case in fixture.cases {
            let hint = case.hint.as_deref().map(|value| match value {
                "auto" => crate::extension_server::ManifestHint::Auto,
                "hls" => crate::extension_server::ManifestHint::Hls,
                "dash" => crate::extension_server::ManifestHint::Dash,
                other => panic!("unknown manifest hint in fixture: {other}"),
            });
            assert_eq!(
                supports_with_hint(&case.url, hint),
                case.grab_native,
                "{}: {}",
                case.name,
                case.url,
            );
            extension_only_candidate |= case.extension_page_candidate && !case.grab_native;
            native_only_candidate |= case.grab_native && !case.extension_page_candidate;
        }

        assert!(
            extension_only_candidate,
            "the fixture must retain an extension-only candidate"
        );
        assert!(
            native_only_candidate,
            "the fixture must retain a native-only candidate"
        );
    }

    #[test]
    fn auto_hint_accepts_opaque_https_candidate_urls() {
        let url = "https://cdn.example.test/api/playback?id=auto";
        assert!(supports_with_hint(
            url,
            Some(crate::extension_server::ManifestHint::Auto),
        ));
    }

    #[test]
    fn mismatched_hint_does_not_override_text_hls_body_signature() {
        let url = "https://cdn.example.test/hls/playlist.txt?token=x";
        assert!(supports_with_hint(
            url,
            Some(crate::extension_server::ManifestHint::Dash),
        ));

        assert!(matches!(
            manifest_kind_for_response(
                None,
                b"#EXTM3U\n#EXTINF:2,\none.ts\n",
                Some(crate::extension_server::ManifestHint::Dash),
            ),
            Err(ManifestIntakeError::Unsupported(_))
        ));
    }
}

#[cfg(test)]
mod manifest_attempt_client_tests {
    use super::{ManifestAttemptClients, build_manifest_attempt_clients};

    fn context<'a>(source: &'a str, target: &'a str) -> crate::referrer::RefererContext<'a> {
        crate::referrer::RefererContext { source, target }
    }

    #[test]
    fn creates_resource_fallback_only_when_source_headers_are_attached() {
        let clients: ManifestAttemptClients = build_manifest_attempt_clients(
            None,
            None,
            None,
            Some(context(
                "https://player.example.test/watch",
                "https://cdn.example.test/master.m3u8",
            )),
            "https://cdn.example.test/master.m3u8",
        )
        .expect("build manifest client pair");
        assert!(
            clients.without_source_headers.is_some(),
            "source headers require a headerless resource fallback"
        );

        let without_source = build_manifest_attempt_clients(
            None,
            None,
            None,
            None,
            "https://cdn.example.test/master.m3u8",
        )
        .expect("build anonymous manifest client");
        assert!(without_source.without_source_headers.is_none());

        let downgraded_source = build_manifest_attempt_clients(
            None,
            None,
            None,
            Some(context(
                "https://player.example.test/watch",
                "http://cdn.example.test/master.m3u8",
            )),
            "http://cdn.example.test/master.m3u8",
        )
        .expect("build client for a target where source headers are suppressed");
        assert!(
            downgraded_source.without_source_headers.is_none(),
            "a suppressed HTTPS-to-HTTP source header must not enable fallback"
        );
    }
}

#[cfg(test)]
mod hls_preview_probe_deadline_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn hls_preview_probe_shares_the_manifest_lookup_deadline() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let Some(ffmpeg) = crate::video_tools::ffmpeg_binary() else {
            if std::env::var("GRAB_REQUIRE_FFMPEG_MANIFEST").is_ok_and(|value| value == "1") {
                panic!("CI requires FFmpeg for HLS preview probe tests");
            }
            eprintln!("skipping HLS preview deadline test without an FFmpeg toolchain");
            return;
        };
        let fixture = tempfile::tempdir().expect("create HLS preview fixture");
        let segment_path = fixture.path().join("segment.ts");
        let generated = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x64:rate=12",
                "-t",
                "2",
                "-an",
                "-c:v",
                "mpeg2video",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "mpegts",
            ])
            .arg(&segment_path)
            .output()
            .await
            .expect("generate HLS preview segment");
        assert!(
            generated.status.success(),
            "FFmpeg segment generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let segment = tokio::fs::read(&segment_path)
            .await
            .expect("read generated HLS segment");
        assert!(!segment.is_empty());

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind delayed HLS preview fixture");
        let address = listener.local_addr().expect("fixture address");
        let playlist =
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\nsegment.ts\n#EXT-X-ENDLIST\n";
        let server_segment = segment.clone();
        let server = tokio::spawn(async move {
            for request_index in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept HLS request");
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read = socket.read(&mut chunk).await.expect("read HLS request");
                    assert_ne!(read, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }

                if request_index == 0 {
                    // Spend part of the preview budget fetching the playlist.
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        playlist.len(),
                        playlist
                    );
                    socket
                        .write_all(response.as_bytes())
                        .await
                        .expect("write delayed HLS playlist");
                } else {
                    // This fits the old independent 10-second probe budget,
                    // but not the remaining time in the overall preview lookup.
                    tokio::time::sleep(Duration::from_millis(7_800)).await;
                    let end = server_segment.len() - 1;
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp2t\r\nContent-Range: bytes 0-{end}/{total}\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n",
                        total = server_segment.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&server_segment).await;
                }
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build local HLS client");
        // Model time spent constructing the authenticated preview clients
        // before the manifest request starts. The probe must inherit the
        // deadline established before this setup work begins.
        let outer_deadline = LookupDeadline::after(MANIFEST_LOOKUP_BUDGET);
        let started = Instant::now();
        let lookup = tokio::time::timeout_at(outer_deadline.0, async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            lookup_with_http_fixture_client_and_deadline(
                &client,
                None,
                &format!("http://{address}/media.m3u8"),
                outer_deadline,
            )
            .await
        })
        .await
        .expect("preview lookup should finish before the outer deadline")
        .expect("preview lookup should fall back cleanly after its deadline");
        let elapsed = started.elapsed();
        server.abort();

        assert!(
            lookup.is_some(),
            "the media playlist remains a valid lookup"
        );
        assert!(
            elapsed < Duration::from_millis(10_500),
            "manifest fetch and media probe must share the 10-second preview budget; elapsed {elapsed:?}"
        );
    }
}

#[cfg(test)]
mod manifest_preview_proxy_secret_tests {
    use super::*;

    #[test]
    fn preview_cache_key_hashes_proxy_credentials_without_losing_identity() {
        let first_proxy = crate::net_types::ResolvedProxy {
            proxies: Vec::new(),
            cli_url: "http://preview-user:synthetic-proxy-secret@proxy.example.test:8080"
                .to_string(),
            no_proxy_env: String::new(),
        };
        let second_proxy = crate::net_types::ResolvedProxy {
            proxies: Vec::new(),
            cli_url: "http://preview-user:other-proxy-secret@proxy.example.test:8080".to_string(),
            no_proxy_env: String::new(),
        };
        let first = manifest_preview_cache_key(
            "https://preview-cache.example.test/master.m3u8",
            Some(&first_proxy),
            None,
            None,
        )
        .expect("build first proxy cache key");
        let second = manifest_preview_cache_key(
            "https://preview-cache.example.test/master.m3u8",
            Some(&second_proxy),
            None,
            None,
        )
        .expect("build second proxy cache key");

        let debug = format!("{first:?}");
        assert!(
            !debug.contains("synthetic-proxy-secret"),
            "preview cache key debug output must not retain proxy credentials: {debug}"
        );
        assert_ne!(
            first, second,
            "distinct proxy credentials must keep preview cache entries isolated"
        );
    }
}
