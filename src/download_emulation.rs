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
        user_agent: Option<&str>,
        referer_context: Option<crate::referrer::RefererContext<'_>>,
    ) -> Option<Self> {
        let mut headers = Vec::new();
        for (name, value) in crate::download_net::source_context_headers(referer_context) {
            headers.push((name.as_str().to_string(), value.as_bytes().to_vec()));
        }
        if let Some(user_agent) = user_agent {
            headers.push(("user-agent".to_string(), user_agent.as_bytes().to_vec()));
        }
        let mut builder = primp::Client::builder()
            .impersonate(IMPERSONATE)
            // The guarded client already followed and validated redirects;
            // a hop here would bypass that policy.
            .redirect(primp::redirect::Policy::none())
            // Grab has no automatic protocol retry; the caller owns retries.
            .retry(primp::retry::never())
            .dns_resolver(EmulatedResolver);
        if let Some(proxy) = proxy {
            let proxy = match primp::Proxy::all(proxy.cli_url.clone()) {
                Ok(proxy) => proxy.no_proxy(primp::NoProxy::from_string(&proxy.no_proxy_env)),
                Err(error) => {
                    tracing::warn!(error = %error, "emulated manifest retry disabled: invalid proxy");
                    return None;
                }
            };
            builder = builder.proxy(proxy);
        }
        let client = builder.build().ok()?;
        Some(Self {
            client,
            headers,
            jar,
        })
    }

    /// Send one GET. The body is read only for a success and never exceeds
    /// `max_bytes`. The server time comes from the response Date header.
    pub(crate) async fn get(
        &self,
        url: &Url,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<(reqwest::StatusCode, Vec<u8>, std::time::SystemTime), String> {
        let mut request = self.client.get(url.as_str()).timeout(timeout);
        for (name, value) in &self.headers {
            if let (Ok(name), Ok(value)) = (
                primp::header::HeaderName::from_bytes(name.as_bytes()),
                primp::header::HeaderValue::from_bytes(value),
            ) {
                request = request.header(name, value);
            }
        }
        if let Some(jar) = self.jar.as_ref()
            && let Some(cookie) = jar.cookies(url)
            && let Ok(cookie) = primp::header::HeaderValue::from_bytes(cookie.as_bytes())
        {
            request = request.header(primp::header::COOKIE, cookie);
        }
        let response = request.send().await.map_err(|error| error.to_string())?;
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
            let addrs = match crate::download_net::lookup_guarded_addresses(&host, public_only)
                .await
            {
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

    #[test]
    fn emulated_client_builds_with_source_headers() {
        let context = crate::referrer::RefererContext {
            source: "https://example.test/page",
            target: "https://cdn.example.test/manifest.mpd",
        };
        let client = EmulatedClient::new(None, None, Some("Grab-Test/1"), Some(context))
            .expect("the emulated client builds without a proxy");
        assert!(
            client
                .headers
                .iter()
                .any(|(name, _)| name == "user-agent")
        );
    }
}
