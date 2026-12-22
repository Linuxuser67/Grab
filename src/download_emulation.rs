//! Browser-fingerprint retry for requests a bot filter rejected.
//!
//! Only the retry uses primp; every ordinary request stays on reqwest. The
//! retry is deliberately one-shot and non-redirecting: the URL was already
//! accepted by Grab's guarded client, and the caller keeps the original error
//! when it fails.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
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

/// One attempt's browser-emulated client.
#[derive(Clone)]
pub(crate) struct EmulatedClient {
    client: primp::Client,
    /// Source-context headers (Referer) and the browser UA, as raw bytes so
    /// the request header types stay primp's.
    headers: Vec<(String, Vec<u8>)>,
    jar: Option<Arc<reqwest::cookie::Jar>>,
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
        // The impersonation profile owns the User-Agent: overriding it (for
        // example with a handoff browser's version) would contradict the
        // sec-ch-ua and TLS identity primp sends.
        let mut headers = Vec::new();
        let source_headers = crate::download_net::source_context_headers(referer_context);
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
            .dns_resolver(EmulatedResolver);
        if let Some(resolved) = proxy {
            let proxy = match primp::Proxy::all(resolved.cli_url.clone()) {
                Ok(proxy) => proxy.no_proxy(primp::NoProxy::from_string(&resolved.no_proxy_env)),
                Err(error) => {
                    tracing::warn!(error = %error, "emulated manifest retry disabled: invalid proxy");
                    return None;
                }
            };
            builder = builder.proxy(proxy);
        }
        let client = match builder.build() {
            Ok(client) => client,
            Err(error) => {
                tracing::debug!(error = %error, "emulated manifest retry unavailable");
                return None;
            }
        };
        Some(Self {
            client,
            headers,
            jar,
        })
    }

    /// Start one GET with the attempt's source headers and cookies.
    pub(crate) fn request(&self, url: &Url, include_source_headers: bool) -> primp::RequestBuilder {
        self.request_with(self.client.get(url.as_str()), url, include_source_headers)
    }

    /// Start one HEAD with the attempt's source headers and cookies.
    pub(crate) fn head_request(
        &self,
        url: &Url,
        include_source_headers: bool,
    ) -> primp::RequestBuilder {
        self.request_with(self.client.head(url.as_str()), url, include_source_headers)
    }

    fn request_with(
        &self,
        mut request: primp::RequestBuilder,
        url: &Url,
        include_source_headers: bool,
    ) -> primp::RequestBuilder {
        for (name, value) in &self.headers {
            if !include_source_headers && matches!(name.as_str(), "referer" | "origin") {
                continue;
            }
            if let (Ok(name), Ok(value)) = (
                primp::header::HeaderName::from_bytes(name.as_bytes()),
                primp::header::HeaderValue::from_bytes(value),
            ) {
                request = request.header(name, value);
            }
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
    ) -> Result<primp::Response, String> {
        // primp consults /etc/hosts before the custom resolver; re-check the
        // guarded answer here so a hosts-file shortcut cannot bypass it.
        if let Some(host) = url.host_str() {
            let public_only = !crate::download_net::is_local_or_private_host(host);
            crate::download_net::lookup_guarded_addresses(host, public_only)
                .await
                .map_err(|error| {
                    format!("The emulated retry destination is not permitted: {error}")
                })?;
        }
        // The outer timeout covers headers; the per-read timeout covers a
        // stalled body without imposing a whole-transfer deadline.
        let response = tokio::time::timeout(timeout, request.read_timeout(timeout).send())
            .await
            .map_err(|_| "The emulated retry timed out".to_string())?
            .map_err(|error| error.to_string())?;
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
    /// `include_source_headers` is false when the header-free fallback was the
    /// last request shape tried: the retry should not re-add Referer/Origin.
    pub(crate) async fn get_bytes(
        &self,
        url: &Url,
        max_bytes: usize,
        timeout: Duration,
        include_source_headers: bool,
    ) -> Result<(reqwest::StatusCode, Vec<u8>, std::time::SystemTime), String> {
        // A buffered body is small, so keep a real total deadline here.
        let request = self.request(url, include_source_headers).timeout(timeout);
        let response = self.send(request, url, timeout).await?;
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
        if response
            .content_length()
            .is_some_and(|length| length > max_bytes as u64)
        {
            return Err("The emulated response exceeds its size limit".to_string());
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| error.to_string())?;
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return Err("The emulated response exceeds its size limit".to_string());
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, body, server_now))
    }
}

/// DNS resolver for the emulated retry client. It applies the same
/// private-address filter as the guarded reqwest resolvers. The retry does not
/// share the attempt's registered-host policy, so every non-local host is held
/// to public addresses.
struct EmulatedResolver;

impl primp::dns::Resolve for EmulatedResolver {
    fn resolve(&self, name: primp::dns::Name) -> primp::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let public_only = !crate::download_net::is_local_or_private_host(&host);
            let addrs =
                match crate::download_net::lookup_guarded_addresses(&host, public_only).await {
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
            !client.headers.iter().any(|(name, _)| name == "user-agent"),
            "the impersonation profile owns the User-Agent"
        );
    }
}
