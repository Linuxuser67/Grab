//! Browser-fingerprint retry for requests a bot filter rejected.
//!
//! Only browser-emulated retries use primp; ordinary requests stay on reqwest.
//! Emulated sends are non-redirecting because Grab's guarded client already
//! accepted the URL. A shared per-attempt budget bounds rejected or failed
//! handshakes across all cloned clients.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::cookie::CookieStore as _;
use url::Url;

/// Browser profile sent by the retry. Profiles are TLS/H2 presets; the media
/// itself is unchanged. Fixed rather than random so a failure is reproducible.
const IMPERSONATE: primp::Impersonate = primp::Impersonate::ChromeV158;

/// primp always has a total request deadline (30 s by default) and offers no
/// way to unset it, but the retry streams media bodies that legitimately
/// outlive any short budget. Raise it out of reach; per-read timeouts and the
/// callers' own deadlines still bound stalls and totals.
const STREAM_TOTAL_TIMEOUT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Maximum consecutive rejected or failed browser-emulated handshakes per attempt.
const MAX_CONSECUTIVE_EMULATED_FAILURES: u32 = 3;

/// Source-header policy for one browser-emulated retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryHeaderPolicy {
    /// Media/manifest subresources use CORS fetch metadata and may carry Origin.
    MediaSubresource,
    /// Top-level file/torrent fetches may retain Referer but never synthesize Origin.
    RefererOnly,
    /// Direct-file retries deliberately omit both source-page headers.
    Headerless,
}

/// One retry decision, tied to the original request deadline and final rejected URL.
#[derive(Clone, Debug)]
pub(crate) struct EmulatedRetryPlan {
    pub(crate) url: Url,
    pub(crate) deadline: tokio::time::Instant,
    pub(crate) remaining: Duration,
    pub(crate) include_referer: bool,
    pub(crate) include_origin: bool,
}

/// Decide whether a rejected request gets one browser-emulated retry.
///
/// The final rejected URL is used because the guarded client may already have
/// followed redirects. Referer is retained only for a same-origin final target
/// and only before a header-free fallback. Media Origin is recalculated by the
/// request builder for the final target; navigation and headerless retries omit it.
pub(crate) fn plan_emulated_retry(
    status: reqwest::StatusCode,
    requested_url: &Url,
    rejected_url: &Url,
    deadline: tokio::time::Instant,
    used_source_header_fallback: bool,
    header_policy: RetryHeaderPolicy,
) -> Option<EmulatedRetryPlan> {
    if !matches!(
        status,
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS
    ) {
        return None;
    }

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        // No budget left for a retry: keep the response already in hand
        // instead of turning a 403/429 into a timeout error.
        return None;
    }

    let same_origin = requested_url.origin() == rejected_url.origin();
    let (include_referer, include_origin) = match header_policy {
        RetryHeaderPolicy::MediaSubresource => (
            !used_source_header_fallback && same_origin,
            !used_source_header_fallback,
        ),
        RetryHeaderPolicy::RefererOnly => (!used_source_header_fallback && same_origin, false),
        RetryHeaderPolicy::Headerless => (false, false),
    };

    Some(EmulatedRetryPlan {
        url: rejected_url.clone(),
        deadline,
        remaining,
        include_referer,
        include_origin,
    })
}

/// Fetch metadata differs between media subresources and top-level downloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmulatedRequestKind {
    Subresource,
    Navigation,
}

/// Which source-page headers a single emulated request carries.
///
/// Referer and Origin follow independent policies (a cross-origin hop drops
/// Referer but still sends Origin), and two adjacent `bool` parameters of the
/// same type are easy to swap, so the pair is named.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SourceHeaders {
    pub(crate) referer: bool,
    pub(crate) origin: bool,
}

/// Failure while sending a browser-emulated retry.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EmulatedSendError {
    #[error("The emulated retry timed out")]
    TimedOut,
    /// The attempt already spent its budget for browser-emulated retries.
    #[error("The browser-emulated retry budget is spent")]
    BudgetExhausted,
    /// The retry could not be sent. `message` is the user-facing text; the
    /// transport cause stays reachable through `source()`.
    #[error("{message}")]
    Failed {
        message: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
}

/// Completed failed/rejected sends shared across all cloned clients in one
/// manifest attempt. Concurrent requests are not failures until they finish.
#[derive(Default)]
struct EmulatedRetryBudget {
    failures: u32,
}

struct EmulatedSendReservation {
    budget: Arc<Mutex<EmulatedRetryBudget>>,
    finished: bool,
}

impl EmulatedSendReservation {
    fn complete(mut self, failed: bool) {
        self.finish(failed);
    }

    fn finish(&mut self, failed: bool) {
        // A poisoned budget makes future reservations fail closed; Drop must
        // not panic while cleaning up a cancelled request.
        if let Ok(mut budget) = self.budget.lock() {
            if failed {
                budget.failures = budget.failures.saturating_add(1);
            } else {
                budget.failures = 0;
            }
        }
        self.finished = true;
    }
}

impl Drop for EmulatedSendReservation {
    fn drop(&mut self) {
        // Cancellation while waiting for response headers also consumes a
        // failed-handshake slot.
        if !self.finished {
            self.finish(true);
        }
    }
}

/// One attempt's browser-emulated client.
#[derive(Clone)]
pub(crate) struct EmulatedClient {
    client: primp::Client,
    /// Source-context headers (Referer) and the browser UA, as raw bytes so
    /// the request header types stay primp's.
    headers: Vec<(String, Vec<u8>)>,
    /// Fetch metadata profile for requests made by this client.
    request_kind: EmulatedRequestKind,
    /// Whether this client models CORS subresource Origin on each request.
    include_origin: bool,
    jar: Option<Arc<reqwest::cookie::Jar>>,
    /// The attempt proxy's no-proxy list when a proxy is configured. Matching
    /// URLs bypass it and must keep the local guarded lookup.
    proxy_no_proxy: Option<String>,
    /// Whether this attempt already spent its single browser-emulated retry.
    ///
    /// Shared through `Arc` so every clone of the attempt's client competes
    /// for the same one-shot budget.
    retry_spent: Arc<AtomicBool>,
    /// Consecutive completed failed/rejected sends, shared across every clone
    /// used by manifest resources. Concurrent in-flight sends are not counted.
    retry_budget: Arc<Mutex<EmulatedRetryBudget>>,
}

impl EmulatedClient {
    /// Build the emulated client for one attempt.
    ///
    /// Returns `None` when the client cannot be configured: the retry is
    /// optional and the caller keeps the original response.
    pub(crate) fn new(
        proxy: Option<&crate::net_types::ResolvedProxy>,
        jar: Option<Arc<reqwest::cookie::Jar>>,
        referer_context: Option<crate::referrer::RefererContext<'_>>,
    ) -> Option<Self> {
        Self::new_with_origin(
            proxy,
            jar,
            referer_context,
            true,
            EmulatedRequestKind::Subresource,
        )
    }

    /// Build an emulated client for a top-level file/torrent request.
    ///
    /// Navigation fetch metadata is retained, while page-context headers
    /// remain independently controlled by the caller and Origin stays absent.
    pub(crate) fn new_navigation(
        proxy: Option<&crate::net_types::ResolvedProxy>,
        jar: Option<Arc<reqwest::cookie::Jar>>,
        referer_context: Option<crate::referrer::RefererContext<'_>>,
    ) -> Option<Self> {
        Self::new_with_origin(
            proxy,
            jar,
            referer_context,
            false,
            EmulatedRequestKind::Navigation,
        )
    }

    fn new_with_origin(
        proxy: Option<&crate::net_types::ResolvedProxy>,
        jar: Option<Arc<reqwest::cookie::Jar>>,
        referer_context: Option<crate::referrer::RefererContext<'_>>,
        include_origin: bool,
        request_kind: EmulatedRequestKind,
    ) -> Option<Self> {
        Self::new_with_origin_and_resolver(
            proxy,
            jar,
            referer_context,
            include_origin,
            request_kind,
            EmulatedResolver::default(),
        )
    }

    fn new_with_origin_and_resolver(
        proxy: Option<&crate::net_types::ResolvedProxy>,
        jar: Option<Arc<reqwest::cookie::Jar>>,
        referer_context: Option<crate::referrer::RefererContext<'_>>,
        include_origin: bool,
        request_kind: EmulatedRequestKind,
        resolver: EmulatedResolver,
    ) -> Option<Self> {
        let resolver = resolver.with_proxy(proxy);
        // The impersonation profile owns the User-Agent: overriding it (for
        // example with a handoff browser's version) would contradict the
        // sec-ch-ua and TLS identity primp sends.
        let mut headers = Vec::new();
        // Store only the sanitized Referer. Origin is derived for the actual
        // request URL in request_with(), not fixed to the initial URL.
        let source_headers = crate::download_net::source_referer_headers(referer_context);
        for (name, value) in source_headers.iter() {
            headers.push((name.as_str().to_string(), value.as_bytes().to_vec()));
        }
        let mut builder = primp::Client::builder()
            .impersonate(IMPERSONATE)
            // Match the platform Grab runs on instead of primp's random OS.
            .impersonate_os(primp::ImpersonateOS::Linux)
            // The guarded client already followed and validated redirects;
            // a hop here would bypass that policy.
            .redirect(primp::redirect::Policy::none())
            // Grab has no automatic protocol retry; the caller owns retries.
            .retry(primp::retry::never())
            // Streamed media must not inherit primp's 30 s whole-body default.
            .timeout(STREAM_TOTAL_TIMEOUT)
            // Never pick up ambient HTTP(S)_PROXY/ALL_PROXY: every other
            // Grab client deliberately ignores them, and a proxy would
            // resolve the destination itself, bypassing the resolver below.
            .no_proxy()
            .dns_resolver(resolver);
        let mut proxy_no_proxy = None;
        if let Some(resolved) = proxy.filter(|resolved| !resolved.proxies.is_empty()) {
            let proxy = match primp::Proxy::all(resolved.cli_url.clone()) {
                Ok(proxy) => proxy.no_proxy(primp::NoProxy::from_string(&resolved.no_proxy_env)),
                Err(error) => {
                    tracing::warn!(error = %error, "emulated manifest retry disabled: invalid proxy");
                    return None;
                }
            };
            builder = builder.proxy(proxy);
            proxy_no_proxy = Some(resolved.no_proxy_env.clone());
        }
        let mut client = match builder.build() {
            Ok(client) => client,
            Err(error) => {
                tracing::debug!(error = %error, "emulated manifest retry unavailable");
                return None;
            }
        };
        // Fetch Metadata is computed per request from its initiator and
        // target. Do not retain the impersonation profile's generic value.
        client
            .headers_mut()
            .remove(primp::header::HeaderName::from_static("sec-fetch-site"));
        // Media clients model fetch() subresources. Navigation clients
        // retain the impersonation profile's other top-level request metadata.
        if request_kind == EmulatedRequestKind::Subresource {
            for name in ["upgrade-insecure-requests", "sec-fetch-user", "priority"] {
                client
                    .headers_mut()
                    .remove(primp::header::HeaderName::from_static(name));
            }
        }
        Some(Self {
            client,
            headers,
            request_kind,
            include_origin,
            jar,
            proxy_no_proxy,
            retry_spent: Arc::new(AtomicBool::new(false)),
            retry_budget: Arc::new(Mutex::new(EmulatedRetryBudget::default())),
        })
    }

    /// Build an emulated client with a deterministic test-only DNS resolver.
    #[cfg(test)]
    fn new_with_test_resolver(
        proxy: Option<&crate::net_types::ResolvedProxy>,
        resolver: EmulatedResolver,
    ) -> Option<Self> {
        Self::new_with_origin_and_resolver(
            proxy,
            None,
            None,
            false,
            EmulatedRequestKind::Subresource,
            resolver,
        )
    }

    fn reserve_emulated_send(&self) -> Result<EmulatedSendReservation, EmulatedSendError> {
        let budget = self
            .retry_budget
            .lock()
            .map_err(|_| EmulatedSendError::Failed {
                message: "The browser-emulated retry budget is unavailable".to_string(),
                source: None,
            })?;
        if budget.failures >= MAX_CONSECUTIVE_EMULATED_FAILURES {
            return Err(EmulatedSendError::BudgetExhausted);
        }
        Ok(EmulatedSendReservation {
            budget: Arc::clone(&self.retry_budget),
            finished: false,
        })
    }

    /// Claim the attempt's single browser-emulated retry.
    ///
    /// Returns `false` when the retry was already spent, so one attempt cannot
    /// stack browser-impersonation handshakes for every auxiliary resource a
    /// hostile manifest links.
    pub(crate) fn try_claim_retry(&self) -> bool {
        !self.retry_spent.swap(true, Ordering::AcqRel)
    }

    /// Whether the attempt's proxy handles this URL. A proxy resolves the
    /// destination itself (socks5h at the proxy), so a local lookup would
    /// leak the hostname.
    fn proxy_applies(&self, url: &Url) -> bool {
        self.proxy_no_proxy
            .as_deref()
            .is_some_and(|no_proxy| !crate::download_net::no_proxy_matches(no_proxy, url))
    }

    /// Start one GET with the attempt's source headers and cookies.
    pub(crate) fn request(&self, url: &Url, include_referer: bool) -> primp::RequestBuilder {
        self.request_with(self.client.get(url.as_str()), url, include_referer, false)
    }

    /// Start a manifest/media GET with independent Referer and Origin policies.
    /// Plain file requests use `request` and remain Origin-free.
    pub(crate) fn request_with_origin(
        &self,
        url: &Url,
        headers: SourceHeaders,
    ) -> primp::RequestBuilder {
        self.request_with(
            self.client.get(url.as_str()),
            url,
            headers.referer,
            headers.origin,
        )
    }

    /// Start one HEAD with the attempt's source headers and cookies.
    pub(crate) fn head_request(&self, url: &Url, include_referer: bool) -> primp::RequestBuilder {
        self.request_with(self.client.head(url.as_str()), url, include_referer, false)
    }

    /// Start a media HEAD with independent Referer and Origin policies.
    pub(crate) fn head_request_with_origin(
        &self,
        url: &Url,
        headers: SourceHeaders,
    ) -> primp::RequestBuilder {
        self.request_with(
            self.client.head(url.as_str()),
            url,
            headers.referer,
            headers.origin,
        )
    }

    fn request_with(
        &self,
        mut request: primp::RequestBuilder,
        url: &Url,
        include_referer: bool,
        include_request_origin: bool,
    ) -> primp::RequestBuilder {
        let mut referer = None;
        for (name, value) in &self.headers {
            if name == "referer" {
                referer = std::str::from_utf8(value).ok();
                if !include_referer {
                    continue;
                }
            }
            if let (Ok(name), Ok(value)) = (
                primp::header::HeaderName::from_bytes(name.as_bytes()),
                primp::header::HeaderValue::from_bytes(value),
            ) {
                request = request.header(name, value);
            }
        }
        match self.request_kind {
            EmulatedRequestKind::Subresource => {
                // Replace the profile's navigation metadata with fetch() metadata.
                request = request.headers(subresource_fetch_headers(url, referer));
            }
            EmulatedRequestKind::Navigation => {
                // Fetch Metadata describes the navigation's initiator, not
                // whether the privacy policy allowed the Referer header.
                let site = navigation_fetch_site(url, referer);
                request = request.header(
                    primp::header::HeaderName::from_static("sec-fetch-site"),
                    primp::header::HeaderValue::from_static(site),
                );
            }
        }
        if self.include_origin
            && include_request_origin
            && let Some(referer) = referer
            && let Some(origin) =
                crate::referrer::http_origin_for_target(Some(crate::referrer::RefererContext {
                    source: referer,
                    target: url.as_str(),
                }))
            && let Ok(mut value) = primp::header::HeaderValue::from_str(&origin)
        {
            value.set_sensitive(true);
            request = request.header(primp::header::ORIGIN, value);
        }
        if let Some(jar) = self.jar.as_ref()
            && let Some(cookie) = jar.cookies(url)
        {
            request = request.header(primp::header::COOKIE, cookie);
        }
        request
    }

    /// Send a prepared request after the guarded destination check, bounded by
    /// `timeout`, and keep any rotated cookies in the attempt jar.
    pub(crate) async fn send(
        &self,
        request: primp::RequestBuilder,
        url: &Url,
        timeout: Duration,
    ) -> Result<primp::Response, EmulatedSendError> {
        // primp consults /etc/hosts before the custom resolver; re-check the
        // guarded answer here so a hosts-file shortcut cannot bypass it. A
        // proxy resolves the destination itself, so only direct requests may
        // be looked up here.
        if !self.proxy_applies(url)
            && let Some(host) = url.host_str()
        {
            let public_only = !crate::download_net::is_local_or_private_host(host);
            crate::download_net::lookup_guarded_addresses(host, public_only)
                .await
                .map_err(|error| EmulatedSendError::Failed {
                    message: format!("The emulated retry destination is not permitted: {error}"),
                    source: None,
                })?;
        }
        let reservation = self.reserve_emulated_send()?;

        // The outer timeout covers headers; the per-read timeout covers a
        // stalled body without imposing a whole-transfer deadline.
        let response =
            match tokio::time::timeout(timeout, request.read_timeout(timeout).send()).await {
                Err(_) => {
                    reservation.complete(true);
                    return Err(EmulatedSendError::TimedOut);
                }
                Ok(Err(error)) => {
                    reservation.complete(true);
                    let safe_error = error.without_url();
                    return Err(EmulatedSendError::Failed {
                        message: safe_error.to_string(),
                        source: Some(Box::new(safe_error)),
                    });
                }
                Ok(Ok(response)) => response,
            };
        reservation.complete(matches!(
            response.status(),
            reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
        // reqwest's clients update the attempt jar automatically; the retry
        // must not lose a rotated session cookie.
        if let Some(jar) = self.jar.as_ref() {
            for cookie in response.headers().get_all(primp::header::SET_COOKIE) {
                if let Ok(cookie) = cookie.to_str() {
                    jar.add_cookie_str(cookie, url);
                }
            }
        }
        Ok(response)
    }

    /// Send one GET and buffer the body. The body is read only for a success
    /// and never exceeds `max_bytes`. The server time comes from the response
    /// Date header.
    ///
    /// Referer and Origin have separate retry policies. A cross-origin
    /// redirect suppresses Referer but still recalculates Origin for the target;
    /// an explicit header-free fallback suppresses both.
    pub(crate) async fn get_bytes(
        &self,
        url: &Url,
        max_bytes: usize,
        timeout: Duration,
        headers: SourceHeaders,
    ) -> Result<(reqwest::StatusCode, Vec<u8>, std::time::SystemTime), String> {
        // A buffered body is small, so keep a real total deadline here.
        let deadline = tokio::time::Instant::now() + timeout;
        let request = self.request_with_origin(url, headers).timeout(timeout);
        let response = self
            .send(request, url, timeout)
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        let server_now = response
            .headers()
            .get(primp::header::DATE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| httpdate::parse_http_date(value).ok())
            .unwrap_or_else(std::time::SystemTime::now);
        if !status.is_success() {
            return Ok((status, Vec::new(), server_now));
        }
        let content_length = response.content_length();
        let stream = response.bytes_stream();
        let body = crate::response_body::read_bounded_stream(
            stream,
            content_length,
            u64::try_from(max_bytes).unwrap_or(u64::MAX),
            deadline,
        )
        .await
        .map_err(|error| match error {
            crate::response_body::BoundedBodyError::TooLarge => {
                "The emulated response exceeds its size limit".to_string()
            }
            crate::response_body::BoundedBodyError::DeadlineExceeded => {
                "The emulated retry timed out".to_string()
            }
            crate::response_body::BoundedBodyError::Stream(error) => error.to_string(),
        })?;
        Ok((status, body, server_now))
    }
}

/// Fetch-metadata headers for a subresource request, replacing the
/// navigation defaults the impersonation profile sends.
fn subresource_fetch_headers(url: &Url, referer: Option<&str>) -> primp::header::HeaderMap {
    let mut headers = primp::header::HeaderMap::new();
    headers.insert(
        primp::header::ACCEPT,
        primp::header::HeaderValue::from_static("*/*"),
    );
    // A media fetch remains a CORS subresource without a page initiator.
    let referer = referer.filter(|value| Url::parse(value).is_ok());
    headers.insert(
        primp::header::HeaderName::from_static("sec-fetch-mode"),
        primp::header::HeaderValue::from_static("cors"),
    );
    headers.insert(
        primp::header::HeaderName::from_static("sec-fetch-dest"),
        primp::header::HeaderValue::from_static("empty"),
    );
    headers.insert(
        primp::header::HeaderName::from_static("sec-fetch-site"),
        primp::header::HeaderValue::from_static(sec_fetch_site(url, referer)),
    );
    headers
}

/// `sec-fetch-site` for a top-level navigation. Without an initiator,
/// Chrome uses `none`; otherwise the initiator relationship is preserved
/// even when the Referer header itself is suppressed.
fn navigation_fetch_site(url: &Url, referer: Option<&str>) -> &'static str {
    match referer.filter(|value| Url::parse(value).is_ok()) {
        Some(referer) => sec_fetch_site(url, Some(referer)),
        None => "none",
    }
}

/// `sec-fetch-site` for a subresource fetch: the initiator (the Referer's
/// origin) against the request URL, using schemeful same-site.
fn sec_fetch_site(url: &Url, referer: Option<&str>) -> &'static str {
    let Some(referer) = referer.and_then(|referer| Url::parse(referer).ok()) else {
        return "cross-site";
    };
    if referer.origin() == url.origin() {
        return "same-origin";
    }
    let same_site = referer.scheme() == url.scheme()
        && match (referer.host_str(), url.host_str()) {
            (Some(referer_host), Some(url_host)) if referer_host.eq_ignore_ascii_case(url_host) => {
                true
            }
            (Some(referer_host), Some(url_host))
                if referer_host.parse::<std::net::IpAddr>().is_err()
                    && url_host.parse::<std::net::IpAddr>().is_err() =>
            {
                site_of(referer_host) == site_of(url_host)
            }
            _ => false,
        };
    if same_site { "same-site" } else { "cross-site" }
}

/// Registrable site for a host, falling back to the host itself when the PSL
/// has no entry (single-label hosts such as `localhost`). A trailing dot is
/// registry noise.
fn site_of(host: &str) -> &str {
    let host = host.strip_suffix('.').unwrap_or(host);
    psl::domain_str(host).unwrap_or(host)
}

/// Normalize host spellings used by configured proxy URLs and DNS lookups.
fn normalize_proxy_hostname(host: &str) -> String {
    host.trim_matches(|character| character == '[' || character == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// DNS resolver for emulated retries. Only the exact configured proxy hostname
/// may resolve to a private address; media destinations retain public filtering.
#[derive(Clone, Default)]
struct EmulatedResolver {
    proxy_hosts: Arc<std::collections::HashSet<String>>,
    #[cfg(test)]
    dns_overrides: Arc<std::collections::HashMap<String, Vec<std::net::SocketAddr>>>,
    #[cfg(test)]
    resolution_hits: Arc<std::sync::Mutex<Vec<String>>>,
}

impl EmulatedResolver {
    fn with_proxy(mut self, proxy: Option<&crate::net_types::ResolvedProxy>) -> Self {
        if let Some(host) = proxy
            .filter(|resolved| !resolved.proxies.is_empty())
            .and_then(|resolved| Url::parse(&resolved.cli_url).ok())
            .and_then(|url| url.host_str().map(normalize_proxy_hostname))
        {
            Arc::make_mut(&mut self.proxy_hosts).insert(host);
        }
        self
    }

    #[cfg(test)]
    fn with_dns_override(
        host: &str,
        addresses: Vec<std::net::SocketAddr>,
    ) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        let resolution_hits = Arc::new(std::sync::Mutex::new(Vec::new()));
        let resolver = Self {
            dns_overrides: Arc::new(std::collections::HashMap::from([(
                normalize_proxy_hostname(host),
                addresses,
            )])),
            resolution_hits: Arc::clone(&resolution_hits),
            ..Self::default()
        };
        (resolver, resolution_hits)
    }
}

impl primp::dns::Resolve for EmulatedResolver {
    fn resolve(&self, name: primp::dns::Name) -> primp::dns::Resolving {
        let host = name.as_str().to_owned();
        #[cfg(test)]
        let override_addrs = {
            let addrs = self
                .dns_overrides
                .get(&normalize_proxy_hostname(&host))
                .cloned();
            if addrs.is_some()
                && let Ok(mut hits) = self.resolution_hits.lock()
            {
                hits.push(host.clone());
            }
            addrs
        };
        #[cfg(not(test))]
        let override_addrs: Option<Vec<std::net::SocketAddr>> = None;

        let proxy_hosts = Arc::clone(&self.proxy_hosts);
        Box::pin(async move {
            let is_configured_proxy = proxy_hosts.contains(&normalize_proxy_hostname(&host));
            let public_only =
                !is_configured_proxy && !crate::download_net::is_local_or_private_host(&host);
            let addrs = match override_addrs {
                Some(addresses) => {
                    crate::download_net::filter_public_addresses(&host, public_only, addresses)
                }
                None => crate::download_net::lookup_guarded_addresses(&host, public_only).await,
            };
            let addrs = match addrs {
                Ok(addrs) => addrs,
                Err(error) => {
                    return Err(Box::new(std::io::Error::other(error))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            };
            Ok(Box::new(addrs.into_iter()) as primp::dns::Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn consecutive_rejected_emulation_retries_are_bounded_and_success_resets_them() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind emulated rejection proxy");
        let address = listener
            .local_addr()
            .expect("emulated rejection proxy address");
        let proxy_host = "retry-proxy.example.test";
        let proxy_url = format!("http://{proxy_host}:{}", address.port());
        let proxy = test_proxy(&proxy_url, "");
        let (resolver, resolution_hits) =
            EmulatedResolver::with_dns_override(proxy_host, vec![address]);
        let server = tokio::spawn(async move {
            let mut served = 0;
            for index in 0..7 {
                let accepted = tokio::time::timeout(
                    if index == 6 {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_secs(5)
                    },
                    listener.accept(),
                )
                .await;
                let Ok(Ok((mut socket, _))) = accepted else {
                    break;
                };
                served += 1;
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let count = socket
                        .read(&mut chunk)
                        .await
                        .expect("read emulated proxy request");
                    assert_ne!(count, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let status = if index == 2 {
                    "200 OK"
                } else {
                    "403 Forbidden"
                };
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write emulated proxy response");
            }
            served
        });

        let client = EmulatedClient::new_with_test_resolver(Some(&proxy), resolver)
            .expect("build emulated client through test proxy");
        let cloned_client = client.clone();
        let target = Url::parse("http://media.example.test/segment.ts").expect("target URL");
        for (index, expected) in [
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::OK,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::FORBIDDEN,
        ]
        .into_iter()
        .enumerate()
        {
            let request_client = if index % 2 == 0 {
                &client
            } else {
                &cloned_client
            };
            let response = request_client
                .send(
                    request_client.request(&target, false),
                    &target,
                    Duration::from_secs(5),
                )
                .await
                .expect("retry budget should allow the next response");
            assert_eq!(response.status(), expected);
        }

        let error = cloned_client
            .send(
                cloned_client.request(&target, false),
                &target,
                Duration::from_secs(5),
            )
            .await
            .expect_err("the fourth consecutive rejection must not start another handshake");
        assert!(
            matches!(&error, EmulatedSendError::BudgetExhausted),
            "the spent retry budget must retain its policy-specific error variant"
        );
        assert_eq!(
            error.to_string(),
            "The browser-emulated retry budget is spent"
        );
        assert!(
            !resolution_hits
                .lock()
                .expect("resolver call tracker")
                .is_empty(),
            "the emulated client must resolve the configured test proxy"
        );
        assert_eq!(
            server.await.expect("emulated rejection proxy task"),
            6,
            "the retry budget should stop the seventh handshake before it reaches the proxy"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_emulated_sends_share_the_failure_budget() {
        use futures_util::future::join_all;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind concurrent emulation proxy");
        let address = listener
            .local_addr()
            .expect("concurrent emulation proxy address");
        let proxy_host = "concurrent-retry-proxy.example.test";
        let proxy_url = format!("http://{proxy_host}:{}", address.port());
        let proxy = test_proxy(&proxy_url, "");
        let (resolver, _) = EmulatedResolver::with_dns_override(proxy_host, vec![address]);

        let server = tokio::spawn(async move {
            let mut sockets = Vec::new();
            for _ in 0..4 {
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept())
                        .await
                        .expect("four healthy concurrent requests must connect")
                        .expect("accept emulated proxy request");
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let count = socket
                        .read(&mut chunk)
                        .await
                        .expect("read concurrent emulated request");
                    assert_ne!(count, 0, "request ended before HTTP headers");
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                sockets.push(socket);
            }

            for mut socket in sockets {
                socket
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("reject concurrent emulated request");
            }

            let extra_request = tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .is_ok_and(|accepted| accepted.is_ok());
            if extra_request { 5 } else { 4 }
        });

        let client = EmulatedClient::new_with_test_resolver(Some(&proxy), resolver)
            .expect("build concurrent emulated client through test proxy");
        let target = Url::parse("http://media.example.test/segment.ts").expect("target URL");
        let results = join_all((0..4).map(|_| {
            let client = client.clone();
            let target = target.clone();
            async move {
                let request = client.request(&target, false);
                client.send(request, &target, Duration::from_secs(5)).await
            }
        }))
        .await;

        assert_eq!(
            results.iter().filter(|result| result.is_ok()).count(),
            4,
            "all four healthy requests must be allowed before failures are observed"
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| {
                    result
                        .as_ref()
                        .err()
                        .is_some_and(|error| error.to_string().contains("budget"))
                })
                .count(),
            0,
            "no healthy request may be rejected because other requests are in flight"
        );
        let next_request = client
            .send(
                client.request(&target, false),
                &target,
                Duration::from_secs(5),
            )
            .await
            .expect_err("the observed failures must spend the shared retry budget");
        assert!(
            next_request.to_string().contains("budget"),
            "the next request must be refused after failures are recorded: {next_request}"
        );
        assert_eq!(
            server.await.expect("concurrent emulation proxy task"),
            4,
            "the failure budget must not count healthy in-flight requests as failures"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn streamed_emulated_body_outlives_the_header_timeout() {
        use futures_util::StreamExt as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind stream fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept stream request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read stream request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n")
                .await
                .expect("write stream headers");
            // Ten chunks 50 ms apart: the body takes ~500 ms, longer than the
            // 200 ms header timeout, while no single read gap reaches it.
            for index in 0..10_u8 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                socket
                    .write_all(&[index])
                    .await
                    .expect("write stream chunk");
            }
        });

        let client = EmulatedClient::new(None, None, None)
            .expect("the emulated client builds without a proxy");
        let url = Url::parse(&format!("http://{address}/stream")).expect("stream URL");
        let response = client
            .send(client.request(&url, true), &url, Duration::from_millis(200))
            .await
            .expect("headers arrive inside the timeout");
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            body.extend_from_slice(&chunk.expect("each read stays inside the read timeout"));
        }
        server.await.expect("stream fixture task");
        assert_eq!(body, (0..10_u8).collect::<Vec<_>>());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ordinary_emulated_request_omits_origin() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind ordinary request fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept ordinary request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read request");
                assert_ne!(read, 0, "request ended before headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(
                !request.lines().any(|line| line.starts_with("origin:")),
                "ordinary emulated requests must not send Origin: {request}"
            );
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write response");
        });
        let url = Url::parse(&format!("http://{address}/file.bin")).expect("file URL");
        let source = crate::referrer::RefererContext {
            source: "http://source.example.test/page",
            target: url.as_str(),
        };
        let client = EmulatedClient::new(None, None, Some(source)).expect("emulated client");
        client
            .send(client.request(&url, true), &url, Duration::from_secs(5))
            .await
            .expect("ordinary request");
        server.await.expect("ordinary request fixture task");
    }

    #[test]
    fn emulated_client_builds_with_source_headers() {
        let context = crate::referrer::RefererContext {
            source: "https://example.test/page",
            target: "https://cdn.example.test/manifest.mpd",
        };
        let client = EmulatedClient::new(None, None, Some(context))
            .expect("the emulated client builds without a proxy");
        assert!(client.headers.iter().any(|(name, _)| name == "referer"));
        assert!(
            !client.headers.iter().any(|(name, _)| name == "origin"),
            "Origin is derived per request rather than stored at construction"
        );
        let same_origin = crate::referrer::RefererContext {
            source: "https://cdn.example.test/page",
            target: "https://cdn.example.test/manifest.mpd",
        };
        let client = EmulatedClient::new(None, None, Some(same_origin))
            .expect("the emulated client builds without a proxy");
        assert!(
            !client.headers.iter().any(|(name, _)| name == "origin"),
            "a same-origin emulated fetch sends no Origin"
        );
        assert!(
            !client.headers.iter().any(|(name, _)| name == "user-agent"),
            "the impersonation profile owns the User-Agent"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn configured_proxy_hostname_is_resolved_by_emulated_resolver() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind local proxy fixture");
        let address = listener.local_addr().expect("proxy fixture address");
        let proxy_host = "proxy-private.example.test";
        let proxy_url = format!("http://{proxy_host}:{}", address.port());
        let proxy = test_proxy(&proxy_url, "");
        let (resolver, resolution_hits) =
            EmulatedResolver::with_dns_override(proxy_host, vec![address]);
        let client = EmulatedClient::new_with_test_resolver(Some(&proxy), resolver)
            .expect("build emulated client with proxy");

        let proxy_server = tokio::spawn(async move {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .expect("proxy request arrives")
                .expect("accept proxy request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let count = socket.read(&mut chunk).await.expect("read proxy request");
                assert_ne!(count, 0, "proxy request ended before HTTP headers");
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .expect("write proxy response");
        });

        let target = Url::parse("http://media.example.test/media.bin").expect("target URL");
        let result = client
            .send(
                client.request(&target, false),
                &target,
                Duration::from_secs(5),
            )
            .await;

        let hits = resolution_hits
            .lock()
            .expect("resolver call tracker")
            .clone();
        assert!(
            hits.iter().any(|host| host == proxy_host),
            "the configured proxy hostname must use the emulated DNS resolver: {hits:?}"
        );
        let response = result.unwrap_or_else(|error| {
            proxy_server.abort();
            panic!("configured private proxy hostname must be connectable: {error}");
        });
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        proxy_server.await.expect("proxy fixture task");
    }

    #[test]
    fn private_resolution_exception_is_scoped_to_configured_proxy_hostname() {
        let proxy = test_proxy("http://Proxy-Private.Example.Test.:8080", "");
        let resolver = EmulatedResolver::default().with_proxy(Some(&proxy));

        assert!(
            resolver
                .proxy_hosts
                .contains(&normalize_proxy_hostname("proxy-private.example.test")),
            "the configured proxy hostname is trusted"
        );
        assert!(
            !resolver
                .proxy_hosts
                .contains(&normalize_proxy_hostname("media.example.test")),
            "an unrelated media hostname retains public-only DNS filtering"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn emulated_retry_refuses_a_media_host_that_resolves_to_loopback() {
        let (resolver, _hits) = EmulatedResolver::with_dns_override(
            "media.example.test",
            vec![std::net::SocketAddr::from(([127, 0, 0, 1], 8080))],
        );
        let client = EmulatedClient::new_with_test_resolver(None, resolver)
            .expect("build emulated client without a proxy");

        let target = Url::parse("http://media.example.test/media.bin").expect("target URL");
        let error = client
            .send(
                client.request(&target, false),
                &target,
                Duration::from_secs(5),
            )
            .await
            .expect_err("a public media host resolving to loopback must be refused");

        assert!(
            error.to_string().contains("not permitted"),
            "the guarded lookup must refuse the private answer: {error}"
        );
    }

    fn test_proxy(proxy_url: &str, no_proxy: &str) -> crate::net_types::ResolvedProxy {
        crate::net_types::ResolvedProxy {
            proxies: vec![reqwest::Proxy::all(proxy_url).expect("valid test proxy")],
            cli_url: proxy_url.to_string(),
            no_proxy_env: no_proxy.to_string(),
        }
    }

    #[test]
    fn proxy_applies_respects_no_proxy_entries() {
        let proxy = test_proxy(
            "socks5h://127.0.0.1:9",
            "localhost,127.0.0.1,::1,.example.com,10.0.0.0/8",
        );
        let client =
            EmulatedClient::new(Some(&proxy), None, None).expect("emulated client with proxy");
        for bypassed in [
            "http://127.0.0.1:8080/media",
            "http://localhost/media",
            "http://[::1]:8080/media",
            "https://cdn.example.com/media",
            "http://10.1.2.3/media",
        ] {
            let url = Url::parse(bypassed).expect("bypassed URL");
            assert!(
                !client.proxy_applies(&url),
                "{bypassed} must bypass the proxy"
            );
        }
        for proxied in [
            "https://example.test/media",
            "https://notexample.com/media",
            "http://192.168.1.1/media",
        ] {
            let url = Url::parse(proxied).expect("proxied URL");
            assert!(client.proxy_applies(&url), "{proxied} must use the proxy");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn proxied_retry_does_not_resolve_the_destination_locally() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        const DESTINATION: &str = "primp-audit.invalid";
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fake SOCKS proxy");
        let address = listener.local_addr().expect("proxy address");
        let server = tokio::spawn(async move {
            let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .expect("the emulated client must contact the proxy")
                .expect("accept proxy connection");
            let (mut socket, _) = accepted;
            let mut greeting = [0_u8; 3];
            socket
                .read_exact(&mut greeting)
                .await
                .expect("read SOCKS greeting");
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            socket
                .write_all(&[0x05, 0x00])
                .await
                .expect("accept no-auth method");

            let mut head = [0_u8; 4];
            socket
                .read_exact(&mut head)
                .await
                .expect("read SOCKS request head");
            assert_eq!(head[0], 0x05);
            assert_eq!(head[1], 0x01);
            assert_eq!(head[2], 0x00);
            assert_eq!(
                head[3], 0x03,
                "the destination must be sent as a domain name"
            );
            let mut length = [0_u8; 1];
            socket
                .read_exact(&mut length)
                .await
                .expect("read domain length");
            let mut host = vec![0_u8; usize::from(length[0])];
            socket.read_exact(&mut host).await.expect("read domain");
            assert_eq!(
                host,
                DESTINATION.as_bytes(),
                "the proxy must receive the unresolved name"
            );
            let mut port = [0_u8; 2];
            socket
                .read_exact(&mut port)
                .await
                .expect("read destination port");
            assert_eq!(&port, b"\x00\x50", "the URL defaults to HTTP port 80");
            socket
                .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .await
                .expect("accept SOCKS request");

            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read tunneled request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .expect("write tunneled response");
        });

        let proxy = test_proxy(&format!("socks5h://{address}"), "localhost,127.0.0.1,::1");
        let client =
            EmulatedClient::new(Some(&proxy), None, None).expect("emulated client with proxy");
        let url = Url::parse(&format!("http://{DESTINATION}/media.m3u8"))
            .expect("unresolvable destination URL");
        let response = client
            .send(client.request(&url, true), &url, Duration::from_secs(5))
            .await
            .expect("the proxy resolves the destination");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        server.await.expect("fake SOCKS proxy task");
    }

    #[test]
    fn sec_fetch_site_names_the_initiator_relationship() {
        let target = Url::parse("https://cdn.example.test/media.m3u8").expect("target URL");
        assert_eq!(sec_fetch_site(&target, None), "cross-site");
        assert_eq!(
            sec_fetch_site(&target, Some("https://cdn.example.test/page")),
            "same-origin"
        );
        assert_eq!(
            sec_fetch_site(&target, Some("https://www.example.test/page")),
            "same-site"
        );
        assert_eq!(
            sec_fetch_site(&target, Some("https://other.test/page")),
            "cross-site"
        );
        assert_eq!(
            sec_fetch_site(&target, Some("http://cdn.example.test/page")),
            "cross-site",
            "a scheme change is cross-site under schemeful same-site"
        );
    }

    #[test]
    fn subresource_fetch_headers_use_cross_site_metadata_without_a_referer() {
        let target = Url::parse("https://cdn.example.test/media.m3u8").expect("target URL");
        for referer in [None, Some("not a url")] {
            let headers = subresource_fetch_headers(&target, referer);
            assert_eq!(
                headers
                    .get(primp::header::ACCEPT)
                    .and_then(|value| value.to_str().ok()),
                Some("*/*")
            );
            for (name, expected) in [
                ("sec-fetch-mode", "cors"),
                ("sec-fetch-dest", "empty"),
                ("sec-fetch-site", "cross-site"),
            ] {
                assert_eq!(
                    headers
                        .get(primp::header::HeaderName::from_static(name))
                        .and_then(|value| value.to_str().ok()),
                    Some(expected),
                    "a source-less media subresource uses {name}: {expected}"
                );
            }
        }
    }

    #[test]
    fn sec_fetch_site_treats_single_label_hosts_as_their_own_site() {
        assert_eq!(site_of("localhost."), site_of("localhost"));
        assert_eq!(site_of("localhost"), "localhost");
        let target = Url::parse("http://localhost:8000/media.m3u8").expect("target URL");
        assert_eq!(
            sec_fetch_site(&target, Some("http://localhost:8000/page")),
            "same-origin"
        );
        assert_eq!(
            sec_fetch_site(&target, Some("http://localhost:9000/page")),
            "same-site",
            "a port change stays same-site"
        );
        assert_eq!(
            sec_fetch_site(&target, Some("http://localhost.:9000/page")),
            "same-site",
            "a trailing dot is registry noise"
        );
        assert_eq!(
            sec_fetch_site(&target, Some("http://other:9000/page")),
            "cross-site"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn emulated_retry_keeps_origin_when_referer_is_suppressed() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind emulated retry fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept retry request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read retry request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write retry response");
            request
        });

        let url = Url::parse(&format!("http://{address}/final.m3u8")).expect("retry URL");
        let context = crate::referrer::RefererContext {
            source: "http://source.example.test/watch",
            target: "http://cdn.example.test/initial.m3u8",
        };
        let client = EmulatedClient::new(None, None, Some(context)).expect("emulated client");
        client
            .send(
                client.request_with_origin(
                    &url,
                    SourceHeaders {
                        referer: false,
                        origin: true,
                    },
                ),
                &url,
                Duration::from_secs(5),
            )
            .await
            .expect("emulated cross-origin retry");
        let request = server.await.expect("emulated retry fixture task");
        assert!(
            !request.lines().any(|line| line.starts_with("referer:")),
            "a cross-origin retry must not re-add Referer: {request}"
        );
        assert!(
            request
                .lines()
                .any(|line| line.trim() == "origin: http://source.example.test"),
            "Origin must still be recalculated from the source page and concrete target: {request}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn emulated_headerless_retry_omits_referer_and_origin() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind headerless retry fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept headerless retry");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read headerless retry");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write headerless retry response");
            String::from_utf8_lossy(&request).to_ascii_lowercase()
        });

        let url = Url::parse(&format!("http://{address}/final.m3u8")).expect("retry URL");
        let context = crate::referrer::RefererContext {
            source: "http://source.example.test/watch",
            target: "http://cdn.example.test/initial.m3u8",
        };
        let client = EmulatedClient::new(None, None, Some(context)).expect("emulated client");
        client
            .send(
                client.request_with_origin(
                    &url,
                    SourceHeaders {
                        referer: false,
                        origin: false,
                    },
                ),
                &url,
                Duration::from_secs(5),
            )
            .await
            .expect("headerless emulated retry");
        let request = server.await.expect("headerless retry fixture task");
        assert!(
            !request.lines().any(|line| line.starts_with("referer:")),
            "headerless retry must omit Referer: {request}"
        );
        assert!(
            !request.lines().any(|line| line.starts_with("origin:")),
            "headerless retry must omit Origin: {request}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn subresource_retry_sends_fetch_metadata_not_navigation_headers() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind header fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept header request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read header request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            for expected in [
                "accept: */*",
                "sec-fetch-mode: cors",
                "sec-fetch-dest: empty",
                "sec-fetch-site: cross-site",
                "referer: http://source.example.test/",
                "origin: http://source.example.test",
            ] {
                assert!(
                    request.lines().any(|line| line.trim() == expected),
                    "missing {expected}: {request}"
                );
            }
            for unexpected in [
                "upgrade-insecure-requests",
                "sec-fetch-user",
                "sec-fetch-mode: navigate",
                "sec-fetch-dest: document",
                "priority:",
            ] {
                assert!(
                    !request.contains(unexpected),
                    "navigation header {unexpected} leaked: {request}"
                );
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write header response");
        });

        let url = Url::parse(&format!("http://{address}/media.m3u8")).expect("fixture URL");
        let context = crate::referrer::RefererContext {
            source: "http://source.example.test/page",
            target: url.as_str(),
        };
        let client = EmulatedClient::new(None, None, Some(context)).expect("emulated client");
        client
            .send(
                client.request_with_origin(
                    &url,
                    SourceHeaders {
                        referer: true,
                        origin: true,
                    },
                ),
                &url,
                Duration::from_secs(5),
            )
            .await
            .expect("header request");
        server.await.expect("header fixture task");
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn navigation_retry_keeps_navigation_fetch_metadata() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind navigation fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept navigation request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read navigation request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            for expected in [
                "sec-fetch-mode: navigate",
                "sec-fetch-dest: document",
                "sec-fetch-site: none",
            ] {
                assert!(
                    request.lines().any(|line| line.trim() == expected),
                    "missing {expected}: {request}"
                );
            }
            for unexpected in [
                "sec-fetch-mode: cors",
                "sec-fetch-dest: empty",
                "referer:",
                "origin:",
            ] {
                assert!(
                    !request
                        .lines()
                        .any(|line| line.trim().starts_with(unexpected)),
                    "file navigation carried a subresource or source header: {request}"
                );
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write navigation response");
        });

        let url = Url::parse(&format!("http://{address}/download.bin")).expect("fixture URL");
        let client = EmulatedClient::new_navigation(None, None, None)
            .expect("build source-less navigation retry client");
        client
            .send(client.request(&url, false), &url, Duration::from_secs(5))
            .await
            .expect("navigation request");
        server.await.expect("navigation fixture task");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn navigation_retry_derives_fetch_site_from_referer() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind source-aware navigation fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept source-aware navigation request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read navigation request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            for expected in [
                "sec-fetch-mode: navigate",
                "sec-fetch-dest: document",
                "sec-fetch-site: cross-site",
                "referer: http://source.example.test/",
            ] {
                assert!(
                    request.lines().any(|line| line.trim() == expected),
                    "missing {expected}: {request}"
                );
            }
            assert!(
                !request
                    .lines()
                    .any(|line| line.trim() == "sec-fetch-site: none"),
                "stale profile Sec-Fetch-Site value was retained: {request}"
            );
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write source-aware navigation response");
        });

        let url = Url::parse(&format!("http://{address}/download.bin")).expect("fixture URL");
        let context = crate::referrer::RefererContext {
            source: "http://source.example.test/watch",
            target: url.as_str(),
        };
        let client = EmulatedClient::new_navigation(None, None, Some(context))
            .expect("build source-aware navigation retry client");
        client
            .send(client.request(&url, true), &url, Duration::from_secs(5))
            .await
            .expect("source-aware navigation request");
        server.await.expect("source-aware navigation fixture task");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn navigation_retry_keeps_initiator_site_when_referer_is_suppressed() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind suppressed-referer navigation fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept suppressed-referer navigation request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("read navigation request");
                assert_ne!(read, 0, "request ended before HTTP headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(
                request
                    .lines()
                    .any(|line| line.trim() == "sec-fetch-site: cross-site"),
                "the initiator relationship must survive Referer suppression: {request}"
            );
            for unexpected in ["referer:", "origin:", "sec-fetch-site: none"] {
                assert!(
                    !request
                        .lines()
                        .any(|line| line.trim().starts_with(unexpected)),
                    "unexpected source/profile header {unexpected}: {request}"
                );
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write suppressed-referer navigation response");
        });

        let url = Url::parse(&format!("http://{address}/download.bin")).expect("fixture URL");
        let context = crate::referrer::RefererContext {
            source: "http://source.example.test/watch",
            target: url.as_str(),
        };
        let client = EmulatedClient::new_navigation(None, None, Some(context))
            .expect("build navigation client");
        client
            .send(client.request(&url, false), &url, Duration::from_secs(5))
            .await
            .expect("source-aware navigation without Referer");
        server
            .await
            .expect("suppressed-referer navigation fixture task");
    }

    #[test]
    fn navigation_emulated_client_does_not_store_origin() {
        let context = crate::referrer::RefererContext {
            source: "https://source.example.test/watch",
            target: "https://cdn.example.test/media.mpd",
        };
        let client = EmulatedClient::new_navigation(None, None, Some(context))
            .expect("build navigation client");
        assert!(client.headers.iter().any(|(name, _)| name == "referer"));
        assert!(
            !client.include_origin,
            "navigation clients must not synthesize Origin"
        );
    }
}

#[cfg(test)]
mod retry_plan_tests {
    use super::*;

    fn urls() -> (Url, Url, Url) {
        (
            Url::parse("https://media.example.test/start.m3u8").expect("requested URL"),
            Url::parse("https://media.example.test/final.m3u8").expect("same-origin URL"),
            Url::parse("https://cdn.example.test/final.m3u8").expect("cross-origin URL"),
        )
    }

    #[test]
    fn retry_plan_only_accepts_forbidden_and_rate_limited_statuses() {
        let (requested, rejected, _) = urls();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for status in [
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        ] {
            assert!(
                plan_emulated_retry(
                    status,
                    &requested,
                    &rejected,
                    deadline,
                    false,
                    RetryHeaderPolicy::MediaSubresource,
                )
                .is_some(),
                "status {status} should allow one browser retry"
            );
        }
        for status in [
            reqwest::StatusCode::OK,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert!(
                plan_emulated_retry(
                    status,
                    &requested,
                    &rejected,
                    deadline,
                    false,
                    RetryHeaderPolicy::MediaSubresource,
                )
                .is_none(),
                "status {status} must not create a browser retry plan"
            );
        }
    }

    #[test]
    fn media_retry_plan_recalculates_origin_for_the_final_target() {
        let (requested, same_origin, cross_origin) = urls();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        let same = plan_emulated_retry(
            reqwest::StatusCode::FORBIDDEN,
            &requested,
            &same_origin,
            deadline,
            false,
            RetryHeaderPolicy::MediaSubresource,
        )
        .expect("same-origin retry plan");
        assert_eq!(same.url, same_origin);
        assert!(same.include_referer);
        assert!(same.include_origin);
        assert!(!same.remaining.is_zero());

        let cross = plan_emulated_retry(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &requested,
            &cross_origin,
            deadline,
            false,
            RetryHeaderPolicy::MediaSubresource,
        )
        .expect("cross-origin retry plan");
        assert_eq!(cross.url, cross_origin);
        assert!(!cross.include_referer);
        assert!(cross.include_origin);
        assert!(!cross.remaining.is_zero());
    }

    #[test]
    fn media_retry_plan_does_not_restore_headers_after_header_free_fallback() {
        let (requested, same_origin, _) = urls();
        let plan = plan_emulated_retry(
            reqwest::StatusCode::FORBIDDEN,
            &requested,
            &same_origin,
            tokio::time::Instant::now() + Duration::from_secs(5),
            true,
            RetryHeaderPolicy::MediaSubresource,
        )
        .expect("header-free retry plan");
        assert!(!plan.include_referer);
        assert!(!plan.include_origin);
    }

    #[test]
    fn referer_only_retry_plan_never_adds_origin() {
        let (requested, same_origin, cross_origin) = urls();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let same = plan_emulated_retry(
            reqwest::StatusCode::FORBIDDEN,
            &requested,
            &same_origin,
            deadline,
            false,
            RetryHeaderPolicy::RefererOnly,
        )
        .expect("same-origin referer-only plan");
        assert!(same.include_referer);
        assert!(!same.include_origin);

        let cross = plan_emulated_retry(
            reqwest::StatusCode::FORBIDDEN,
            &requested,
            &cross_origin,
            deadline,
            false,
            RetryHeaderPolicy::RefererOnly,
        )
        .expect("cross-origin referer-only plan");
        assert!(!cross.include_referer);
        assert!(!cross.include_origin);

        let fallback = plan_emulated_retry(
            reqwest::StatusCode::FORBIDDEN,
            &requested,
            &same_origin,
            deadline,
            true,
            RetryHeaderPolicy::RefererOnly,
        )
        .expect("referer-only fallback retry plan");
        assert!(!fallback.include_referer);
        assert!(!fallback.include_origin);
    }

    #[test]
    fn headerless_retry_plan_never_replays_source_headers() {
        let (requested, same_origin, _) = urls();
        let plan = plan_emulated_retry(
            reqwest::StatusCode::FORBIDDEN,
            &requested,
            &same_origin,
            tokio::time::Instant::now() + Duration::from_secs(5),
            false,
            RetryHeaderPolicy::Headerless,
        )
        .expect("headerless retry plan");
        assert!(!plan.include_referer);
        assert!(!plan.include_origin);
    }

    #[test]
    fn retry_plan_rejects_an_expired_deadline() {
        let (requested, rejected, _) = urls();
        assert!(
            plan_emulated_retry(
                reqwest::StatusCode::FORBIDDEN,
                &requested,
                &rejected,
                tokio::time::Instant::now(),
                false,
                RetryHeaderPolicy::MediaSubresource,
            )
            .is_none(),
            "no retry may start after its original deadline"
        );
    }
}

#[cfg(test)]
mod transport_error_redaction_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn emulated_transport_error_does_not_disclose_signed_url() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("reserve local connection-refused port");
        let address = listener.local_addr().expect("read local port");
        drop(listener);

        let url = Url::parse(&format!(
            "http://{address}/segment.ts?token=synthetic-secret"
        ))
        .expect("signed fixture URL");
        let client = EmulatedClient::new(None, None, None).expect("build browser-emulated client");
        let error = client
            .send(
                client.request_with_origin(&url, SourceHeaders::default()),
                &url,
                Duration::from_secs(2),
            )
            .await
            .expect_err("the reserved local port has no listener");

        let EmulatedSendError::Failed { message, source } = error else {
            panic!("connection refusal should preserve its transport cause");
        };
        assert!(source.is_some(), "the transport source remains available");
        assert!(
            !message.contains("synthetic-secret"),
            "user-facing transport diagnostics must not disclose signed URL queries: {message}"
        );
    }
}


#[cfg(test)]
mod browser_profile_tests {
    #[test]
    fn browser_emulation_uses_chrome_159_profile() {
        assert!(matches!(
            super::IMPERSONATE,
            primp::Impersonate::ChromeV159
        ));
    }
}
