//! Network options + proxy/client plumbing: `DownloadOptions`, proxy resolution, per-attempt reqwest clients.

use crate::net_types::ResolvedProxy;
use crate::runtime::lock_recover;
use gettextrs::gettext;
use gtk4::gio;
use gtk4::gio::prelude::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct DownloadOptions {
    pub limit_rate: String,
    /// Parallel range connections for large downloads (1 = single stream).
    pub connections: i32,
    pub proxy_mode: String,
    pub proxy_type: String,
    pub proxy_host: String,
    pub proxy_port: i32,
    /// Raw browser-auth setting (`none` when off); exported to a jar once per attempt.
    pub cookies_browser: String,
}

/// Default UA for native HTTP requests and plain downloads (fixed; some hosts refuse bot-like UAs).
pub(crate) const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";

pub const PROXY_MODE_SYSTEM: &str = "system";
pub const PROXY_MODE_MANUAL: &str = "manual";
pub const PROXY_MODE_DIRECT: &str = "direct";

pub const PROXY_MODE_VALUES: &[&str] = &[PROXY_MODE_SYSTEM, PROXY_MODE_MANUAL, PROXY_MODE_DIRECT];

/// Translated combo labels, index-aligned with [`PROXY_MODE_VALUES`].
pub fn proxy_mode_labels() -> Vec<String> {
    vec![gettext("System"), gettext("Manual"), gettext("Off")]
}

/// Combo index for stored mode; unknown falls back to system.
pub fn proxy_mode_index(value: &str) -> usize {
    crate::media_types::combo_index(PROXY_MODE_VALUES, value, 0)
}

/// Stored value for combo index; out-of-range falls back to system.
pub fn proxy_mode_value(index: usize) -> &'static str {
    crate::media_types::combo_value(PROXY_MODE_VALUES, index, PROXY_MODE_SYSTEM)
}

pub const PROXY_TYPE_VALUES: &[&str] = &["http", "https", "socks5"];

/// Protocol names are left untranslated, like codec labels.
pub fn proxy_type_labels() -> Vec<String> {
    ["HTTP", "HTTPS", "SOCKS5"].map(String::from).to_vec()
}

/// Combo index for stored type; unknown falls back to SOCKS5.
pub fn proxy_type_index(value: &str) -> usize {
    crate::media_types::combo_index(PROXY_TYPE_VALUES, value, 2)
}

/// Stored value for combo index; out-of-range falls back to SOCKS5.
pub fn proxy_type_value(index: usize) -> &'static str {
    crate::media_types::combo_value(PROXY_TYPE_VALUES, index, "socks5")
}

/// Loopback is always bypassed: proxying localhost only breaks local services.
const LOOPBACK_BYPASS: &str = "localhost,127.0.0.1,::1";

/// One ignore entry: exact or subdomain suffix; ports and CIDR out of scope.
fn ignore_entry_normalized(pattern: &str) -> Option<String> {
    let p = pattern.trim().trim_end_matches('.').to_lowercase();
    let p = p.strip_prefix("*.").unwrap_or(&p);
    let p = p.strip_prefix('.').unwrap_or(p);
    // Strip a trailing :port (hyper-util matches NoProxy entries against
    // Uri::host(), which excludes the port — a port-suffixed entry would
    // never match and the bypass would silently fail). IPv6 literals in
    // brackets are left intact; bare IPv6 without brackets is ambiguous
    // and dropped.
    let p = if let Some(bracketed) = p.strip_prefix('[') {
        // [::1] or [::1]:8080 → keep the bracketed host, drop the port.
        let end = bracketed.find(']')?;
        &p[..end + 2] // include the closing bracket
    } else if p.matches(':').count() == 1 {
        // hostname:port or IPv4:port → strip the port.
        match p.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
            _ => p,
        }
    } else if p.contains(':') {
        return None; // bare IPv6 or malformed — out of scope
    } else {
        p
    };
    if p.is_empty() {
        return None;
    }
    Some(p.to_string())
}

/// Normalize a GNOME ignore-hosts list for reqwest NoProxy; unparseable entries dropped.
pub(crate) fn normalize_no_proxy(patterns: &[String]) -> String {
    patterns
        .iter()
        .filter_map(|p| ignore_entry_normalized(p))
        .collect::<Vec<_>>()
        .join(",")
}

/// Whether a `NO_PROXY`-style list bypasses the proxy for `url`.
///
/// Entries use the same shape as [`normalize_no_proxy`] output: `*`, a host
/// or domain suffix, or an IP literal with an optional CIDR prefix. Ports are
/// ignored because the proxy matcher compares only the URI host.
pub(crate) fn no_proxy_matches(no_proxy: &str, url: &url::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let host_ip = host.parse::<IpAddr>().ok();
    no_proxy.split(',').any(|raw| {
        if raw.trim() == "*" {
            return true;
        }
        // Normalize the domain form Grab writes (prefix dots, ports). IP
        // literals the normalizer treats as ambiguous stay as written.
        let Some(entry) = ignore_entry_normalized(raw).or_else(|| {
            let raw = raw.trim().to_ascii_lowercase();
            (!raw.is_empty()).then_some(raw)
        }) else {
            return false;
        };
        let entry = entry.trim_matches(|c| c == '[' || c == ']');
        if let Some((network, prefix)) = entry.split_once('/') {
            let (Ok(network), Ok(prefix)) = (network.parse::<IpAddr>(), prefix.parse::<u8>())
            else {
                return false;
            };
            return host_ip.is_some_and(|host| ip_in_network(host, network, prefix));
        }
        if let Ok(entry_ip) = entry.parse::<IpAddr>() {
            return host_ip == Some(entry_ip);
        }
        host.eq_ignore_ascii_case(entry) || host.ends_with(&format!(".{entry}"))
    })
}

/// Compare an address against a CIDR network of the same family.
fn ip_in_network(host: IpAddr, network: IpAddr, prefix: u8) -> bool {
    match (host, network) {
        (IpAddr::V4(host), IpAddr::V4(network)) if prefix <= 32 => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            u32::from(host) & mask == u32::from(network) & mask
        }
        (IpAddr::V6(host), IpAddr::V6(network)) if prefix <= 128 => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            u128::from(host) & mask == u128::from(network) & mask
        }
        _ => false,
    }
}

/// Desktop ignore entries extend the loopback bypass instead of replacing it:
/// local requests must never go through the proxy, matching manual mode.
fn merge_loopback_bypass(bypassed: &str) -> String {
    let mut entries: Vec<&str> = LOOPBACK_BYPASS.split(',').collect();
    for entry in bypassed.split(',').filter(|entry| !entry.is_empty()) {
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.join(",")
}

fn system_proxy_settings() -> Option<gio::Settings> {
    let source = gio::SettingsSchemaSource::default()?;
    // Probe first: Settings::new panics on missing schema, so degrade to direct there.
    source.lookup("org.gnome.system.proxy", true)?;
    Some(gio::Settings::new("org.gnome.system.proxy"))
}

/// http + https proxies for one URL with bypass applied; callers differ only on failure surface.
fn http_proxies(url: &str, no_proxy_env: &str) -> Result<Vec<reqwest::Proxy>, reqwest::Error> {
    [reqwest::Proxy::http(url), reqwest::Proxy::https(url)]
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map(|proxies| {
            proxies
                .into_iter()
                .map(|p| p.no_proxy(reqwest::NoProxy::from_string(no_proxy_env)))
                .collect()
        })
}

/// Proxy from desktop settings (manual mode); PAC auto unsupported by design, missing schema degrades.
fn system_proxy() -> Option<ResolvedProxy> {
    use gtk4::gio::prelude::SettingsExt as _;
    let s = system_proxy_settings()?;
    if s.string("mode").as_str() != "manual" {
        return None;
    }
    let ignore: Vec<String> = s
        .strv("ignore-hosts")
        .iter()
        .map(|v| v.to_string())
        .collect();
    let bypassed = normalize_no_proxy(&ignore);
    let no_proxy_env = merge_loopback_bypass(&bypassed);
    let no_proxy = reqwest::NoProxy::from_string(&no_proxy_env);
    // Per-protocol keys live in child schemas (/system/proxy/http, ...); the parent
    // schema only holds mode, ignore-hosts and use-same-proxy.
    let http_settings = s.child("http");
    let https_settings = s.child("https");
    let socks_settings = s.child("socks");
    let host = |settings: &gio::Settings, key: &str| settings.string(key).trim().to_string();
    let port = |settings: &gio::Settings, key: &str| settings.int(key);
    // Host-safe rule as in manual_proxy: dconf free text feeds URL construction, so reject outside host chars.
    let valid = |h: &str, p: i32| {
        !h.is_empty()
            && (1..=65535).contains(&p)
            && h.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']')
            })
    };
    // Legs that were configured but failed to parse: falling through to
    // the next leg (and ultimately to direct) must not be silent.
    let mut malformed = false;
    // SOCKS first: one remote-resolving tunnel covers every scheme (also the Tor shape).
    let socks = host(&socks_settings, "host");
    if valid(&socks, port(&socks_settings, "port")) {
        let url = proxy_url("socks5h", &socks, port(&socks_settings, "port"));
        match reqwest::Proxy::all(url.clone()) {
            Ok(proxy) => {
                return Some(ResolvedProxy {
                    proxies: vec![proxy.no_proxy(no_proxy)],
                    cli_url: url,
                    no_proxy_env,
                });
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "configured SOCKS proxy is malformed; falling through to HTTP proxies"
                );
                malformed = true;
            }
        }
    }
    let http = host(&http_settings, "host");
    let https = host(&https_settings, "host");
    if s.boolean("use-same-proxy") && valid(&http, port(&http_settings, "port")) {
        let url = proxy_url("http", &http, port(&http_settings, "port"));
        match http_proxies(&url, &no_proxy_env) {
            Ok(proxies) => {
                return Some(ResolvedProxy {
                    proxies,
                    cli_url: url,
                    no_proxy_env,
                });
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "configured proxy is malformed; falling through to per-scheme proxies"
                );
                malformed = true;
            }
        }
    }
    // Split proxies: cover each scheme present; CLI gets the secure leg.
    let mut proxies = Vec::new();
    if valid(&http, port(&http_settings, "port")) {
        let url = proxy_url("http", &http, port(&http_settings, "port"));
        match reqwest::Proxy::http(url) {
            Ok(proxy) => {
                proxies.push(proxy.no_proxy(reqwest::NoProxy::from_string(&no_proxy_env)));
            }
            Err(error) => {
                tracing::warn!(%error, "configured HTTP proxy is malformed; skipping it");
                malformed = true;
            }
        }
    }
    if valid(&https, port(&https_settings, "port")) {
        let url = proxy_url("https", &https, port(&https_settings, "port"));
        match reqwest::Proxy::https(url) {
            Ok(proxy) => {
                proxies.push(proxy.no_proxy(reqwest::NoProxy::from_string(&no_proxy_env)));
            }
            Err(error) => {
                tracing::warn!(%error, "configured HTTPS proxy is malformed; skipping it");
                malformed = true;
            }
        }
    }
    if proxies.is_empty() {
        if malformed {
            tracing::warn!("configured system proxy could not be parsed; traffic will go direct");
        }
        return None;
    }
    let cli_url = if valid(&https, port(&https_settings, "port")) {
        proxy_url("https", &https, port(&https_settings, "port"))
    } else {
        proxy_url("http", &http, port(&http_settings, "port"))
    };
    Some(ResolvedProxy {
        proxies,
        cli_url,
        no_proxy_env,
    })
}

/// Manual proxy: explicit demand fails loudly (never leaks direct); unauthenticated (password would travel in cleartext argv).
fn manual_proxy(o: &DownloadOptions) -> Result<Option<ResolvedProxy>, String> {
    let host = o.proxy_host.trim();
    if host.is_empty() {
        return Err(gettext("Proxy host is empty"));
    }
    if !(1..=65535).contains(&o.proxy_port) {
        return Err(gettext("Proxy port is out of range (1–65535)"));
    }
    // Free-text host feeds URL construction: reject anything outside host-safe chars to block userinfo/path smuggling.
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'))
    {
        return Err(gettext("Proxy host contains invalid characters"));
    }
    let no_proxy_env = LOOPBACK_BYPASS.to_string();
    let apply_bypass = |p: reqwest::Proxy| p.no_proxy(reqwest::NoProxy::from_string(&no_proxy_env));
    let (proxies, cli_url) = match o.proxy_type.as_str() {
        "http" => {
            let url = proxy_url("http", host, o.proxy_port);
            let proxies = http_proxies(&url, &no_proxy_env).map_err(|e| e.to_string())?;
            (proxies, url)
        }
        // HTTPS proxy: TLS to the proxy itself.
        "https" => {
            let url = proxy_url("https", host, o.proxy_port);
            let proxies = http_proxies(&url, &no_proxy_env).map_err(|e| e.to_string())?;
            (proxies, url)
        }
        // SOCKS5 always remote-resolving so local DNS doesn't leak hostnames.
        "socks5" => {
            let url = proxy_url("socks5h", host, o.proxy_port);
            let proxy = apply_bypass(reqwest::Proxy::all(url.clone()).map_err(|e| e.to_string())?);
            (vec![proxy], url)
        }
        other => {
            return Err(gettext("Unknown proxy type: {t}").replace("{t}", other));
        }
    };
    Ok(Some(ResolvedProxy {
        proxies,
        cli_url,
        no_proxy_env,
    }))
}

impl DownloadOptions {
    /// Snapshot the network-related GSettings keys.
    pub fn from_settings(s: &crate::settings::AppSettings) -> Self {
        Self {
            limit_rate: s.speed_limit(),
            connections: s.connections(),
            proxy_mode: s.proxy_mode(),
            proxy_type: s.proxy_type(),
            proxy_host: s.proxy_host(),
            proxy_port: s.proxy_port(),
            cookies_browser: s.cookies_browser(),
        }
    }

    /// Proxy for this attempt: manual fails loudly, system degrades to direct.
    pub fn proxy_config(&self) -> Result<Option<ResolvedProxy>, String> {
        match self.proxy_mode.as_str() {
            PROXY_MODE_DIRECT => Ok(None),
            PROXY_MODE_MANUAL => manual_proxy(self),
            // System default and unknown values resolve opportunistically.
            _ => Ok(system_proxy()),
        }
    }
}

#[cfg(test)]
pub(crate) fn http_client() -> Result<reqwest::Client, String> {
    client_builder(None).build().map_err(|e| e.to_string())
}

/// User-facing proxy refusal for the destination being constructed, not
/// unrelated hosts that happen to have active guarded downloads.
fn guarded_proxy_refusal_message(target_host: &str) -> String {
    format!(
        "{}: {target_host}",
        gettext(
            "Refusing this guarded download while a proxy is configured: the proxy would resolve the destination itself, bypassing public-only DNS filtering"
        )
    )
}

/// Fail closed when a proxy would bypass public-only DNS filtering: with a
/// proxy installed, reqwest resolves only the proxy host, so
/// `GuardedResolver` never sees (and cannot filter) the target answers.
/// While any extension handoff host is registered, proxied guarded clients
/// are refused because the proxy cannot enforce Grab's public-only DNS policy.
fn guarded_proxy_refusal(proxy: Option<&ResolvedProxy>, target_url: &str) -> Result<(), String> {
    if !proxy.is_some_and(|proxy| !proxy.proxies.is_empty()) {
        return Ok(());
    }
    let target_host = url::Url::parse(target_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| gettext("unknown destination"));
    maybe_prune_unreferenced_handoff_hosts();
    let hosts = lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default));
    if hosts.is_empty() {
        return Ok(());
    }
    Err(guarded_proxy_refusal_message(&target_host))
}

/// Apply the resolved proxy chain consistently to every attempt-scoped client.
fn apply_proxies(
    mut builder: reqwest::ClientBuilder,
    proxy: Option<&ResolvedProxy>,
) -> reqwest::ClientBuilder {
    if let Some(proxy) = proxy {
        for resolved in &proxy.proxies {
            builder = builder.proxy(resolved.clone());
        }
    }
    builder
}

/// Build one guarded client per download attempt. Connection pooling stays shared
/// within its requests and range workers, but DNS policy does not leak to other rows.
/// An optional source page is reduced to its origin before it becomes a request header.
pub(crate) fn http_client_for(
    proxy: Option<&ResolvedProxy>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
    target_url: &str,
) -> Result<reqwest::Client, String> {
    guarded_proxy_refusal(proxy, target_url)?;
    apply_proxies(client_builder(referer_context), proxy)
        .build()
        .map_err(|error| error.to_string())
}

/// Client for callers that validate and follow redirects themselves.
/// DNS filtering remains guarded; automatic redirects are disabled so request
/// headers can be stripped before a cross-origin hop.
pub(crate) fn http_client_for_manual_redirects(
    proxy: Option<&ResolvedProxy>,
    target_url: &str,
) -> Result<reqwest::Client, String> {
    guarded_proxy_refusal(proxy, target_url)?;
    let (_, resolver) = guarded_network_policy();
    let builder = client_builder_with_policy(reqwest::redirect::Policy::none(), resolver);
    apply_proxies(builder, proxy)
        .build()
        .map_err(|error| error.to_string())
}

/// Manual-redirect client paired with the public-DNS policy set its
/// resolver shares, for callers that follow redirects themselves via
/// [`execute_following_redirects`] (which needs the policy to register
/// changed public hosts hop by hop).
pub(crate) fn http_client_and_policy_for_manual_redirects(
    proxy: Option<&ResolvedProxy>,
    target_url: &str,
) -> Result<GuardedClient, String> {
    guarded_proxy_refusal(proxy, target_url)?;
    let hosts = public_dns_policy();
    let (_, resolver) = guarded_network_policy_with_hosts(Arc::clone(&hosts));
    let builder = client_builder_with_policy(reqwest::redirect::Policy::none(), resolver);
    let client = apply_proxies(builder, proxy)
        .build()
        .map_err(|error| error.to_string())?;
    Ok(GuardedClient {
        client,
        hosts,
        default_source_headers: false,
    })
}

/// Jar-backed manual-redirect client paired with its public-DNS policy.
pub(crate) fn http_client_and_policy_with_jar(
    proxy: Option<&ResolvedProxy>,
    jar: std::sync::Arc<reqwest::cookie::Jar>,
    target_url: &str,
) -> Result<GuardedClient, String> {
    guarded_proxy_refusal(proxy, target_url)?;
    let hosts = public_dns_policy();
    let (_, resolver) = guarded_network_policy_with_hosts(Arc::clone(&hosts));
    let builder = client_builder_with_policy(reqwest::redirect::Policy::none(), resolver)
        .cookie_provider(jar);
    let client = apply_proxies(builder, proxy)
        .build()
        .map_err(|error| error.to_string())?;
    Ok(GuardedClient {
        client,
        hosts,
        default_source_headers: false,
    })
}

fn same_origin(left: &url::Url, right: &url::Url) -> bool {
    // `origin()` normalizes the host and the scheme's default port, which is
    // exactly the comparison this policy needs.
    left.origin() == right.origin()
}

/// Reason a manually followed redirect was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirectRefusal {
    Downgrade,
    PrivateBounce,
    UnregisteredHost,
}

impl RedirectRefusal {
    fn message(self) -> String {
        match self {
            Self::Downgrade => gettext("redirect refused: HTTPS downgrade to HTTP"),
            Self::PrivateBounce => {
                gettext("redirect refused: destination is a private or loopback address")
            }
            Self::UnregisteredHost => gettext(
                "redirect refused: redirect host is not registered for public DNS filtering",
            ),
        }
    }
}

/// Execute a request on a manual-redirect (`Policy::none`) client,
/// following at most five redirects with the same refusals as the
/// guarded redirect policy (downgrade, public-to-private/loopback
/// bounce, unregistered changed public host).
///
/// `Origin` is recomputed from the source page on every hop (and omitted
/// when the hop is same-origin or downgraded), while `Referer` is dropped
/// once the chain leaves the source origin and the request continues on
/// the header-free `fallback_client`. reqwest's sensitive marking alone
/// only strips on host changes, so the hop-by-hop recomputation is what
/// keeps the policy correct.
async fn execute_following_redirects(
    client: &reqwest::Client,
    fallback_client: Option<&reqwest::Client>,
    mut request: reqwest::Request,
    hosts: &PublicDnsPolicy,
    source_page: Option<&str>,
) -> Result<reqwest::Response, GuardedRequestError> {
    let mut active_client = client;
    for hop in 0..=5 {
        request.headers_mut().remove(reqwest::header::ORIGIN);
        if let Some(source_page) = source_page {
            let context = crate::referrer::RefererContext {
                source: source_page,
                target: request.url().as_str(),
            };
            if let Some(mut value) = crate::referrer::http_origin_for_target(Some(context))
                .and_then(|origin| reqwest::header::HeaderValue::from_str(&origin).ok())
            {
                value.set_sensitive(true);
                request.headers_mut().insert(reqwest::header::ORIGIN, value);
            }
        }
        let response = active_client
            .execute(request.try_clone().ok_or_else(|| {
                GuardedRequestError::Policy(
                    "download request cannot be replayed across a redirect".to_string(),
                )
            })?)
            .await
            .map_err(GuardedRequestError::Transport)?;
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        if hop == 5 {
            return Err(GuardedRequestError::Policy(
                "Too many redirects".to_string(),
            ));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                GuardedRequestError::Policy("redirect had no valid Location header".to_string())
            })?;
        let next_url = request
            .url()
            .join(location)
            .map_err(|_| GuardedRequestError::Policy("redirect URL was invalid".to_string()))?;
        let downgrade = request.url().scheme() == "https" && next_url.scheme() == "http";
        let to_private = next_url.host_str().is_some_and(is_local_or_private_host);
        let from_private = request
            .url()
            .host_str()
            .is_some_and(is_local_or_private_host);
        let to_loopback = next_url.host_str().is_some_and(is_loopback_host);
        let from_loopback = request.url().host_str().is_some_and(is_loopback_host);
        let private_bounce = (to_private && !from_private) || (to_loopback && !from_loopback);
        if downgrade {
            return Err(GuardedRequestError::Policy(
                RedirectRefusal::Downgrade.message(),
            ));
        }
        if private_bounce {
            return Err(GuardedRequestError::Policy(
                RedirectRefusal::PrivateBounce.message(),
            ));
        }
        if let Some(target) = next_url.host_str()
            && redirect_needs_dns_filter(to_private)
            && !require_public_dns_filter(hosts, target)
        {
            return Err(GuardedRequestError::Policy(
                RedirectRefusal::UnregisteredHost.message(),
            ));
        }
        if !same_origin(request.url(), &next_url) {
            for header in [
                reqwest::header::AUTHORIZATION,
                // Origin is recomputed from the new URL on the next hop.
                reqwest::header::ORIGIN,
                reqwest::header::REFERER,
            ] {
                request.headers_mut().remove(header);
            }
            if let Some(fallback_client) = fallback_client {
                active_client = fallback_client;
            }
        }
        *request.url_mut() = next_url;
    }
    Err(GuardedRequestError::Policy(
        "Too many redirects".to_string(),
    ))
}

#[cfg(test)]
mod browser_referer_tests {
    use super::{
        DEFAULT_USER_AGENT, guarded_manifest_clients_with_shared_dns_policy, http_client_for,
        public_dns_policy, source_referer_headers,
    };
    use crate::referrer::{RefererContext, origin_for_target};

    #[tokio::test]
    async fn native_http_client_uses_default_browser_user_agent() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind HTTP fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                    .await
                    .expect("accept request timed out")
                    .expect("accept request");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    socket.read_line(&mut line),
                )
                .await
                .expect("request read timed out")
                .expect("read request");
                assert_ne!(read, 0, "request ended before headers completed");
                request.push_str(&line);
                assert!(request.len() <= 16 * 1024, "request headers exceeded limit");
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write fixture response");
            request
        });

        let client = http_client_for(None, None, &format!("http://{address}/manifest.m3u8"))
            .expect("build native HTTP client");
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.get(format!("http://{address}/manifest.m3u8")).send(),
        )
        .await
        .expect("native manifest request timed out")
        .expect("send native manifest request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let request = server.await.expect("HTTP fixture task");
        let user_agent = request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("user-agent")
                .then_some(value.trim())
        });
        assert_eq!(user_agent, Some(DEFAULT_USER_AGENT));
        assert!(
            DEFAULT_USER_AGENT.contains("Chrome/159.0.0.0"),
            "the native browser user agent must match the primp Chrome 159 profile"
        );
    }

    #[tokio::test]
    async fn native_http_client_keeps_origin_out_of_default_headers() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind HTTP fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                    .await
                    .expect("accept request timed out")
                    .expect("accept request");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    socket.read_line(&mut line),
                )
                .await
                .expect("request read timed out")
                .expect("read request");
                assert_ne!(read, 0, "request ended before headers completed");
                request.push_str(&line);
                assert!(request.len() <= 16 * 1024, "request headers exceeded limit");
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write fixture response");
            request
        });

        let target = format!("http://{address}/media.m3u8");
        let client = http_client_for(
            None,
            Some(RefererContext {
                source: "http://source.example.test/watch?token=secret",
                target: &target,
            }),
            &target,
        )
        .expect("build native HTTP client");
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.get(&target).send(),
        )
        .await
        .expect("native request timed out")
        .expect("send native request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let request = server.await.expect("HTTP fixture task");
        let header = |name: &str| {
            request.lines().find_map(|line| {
                let (header, value) = line.split_once(':')?;
                header.eq_ignore_ascii_case(name).then_some(value.trim())
            })
        };
        assert_eq!(header("referer"), Some("http://source.example.test/"));
        assert_eq!(
            header("origin"),
            None,
            "Origin must be selected for the concrete request, not installed as a client default"
        );
    }

    #[test]
    fn secure_source_referer_is_omitted_for_insecure_target() {
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "https://www.example.test/watch?token=secret",
                target: "http://media.example.test/video",
            })),
            None
        );
    }

    #[test]
    fn source_referer_requires_a_known_http_target() {
        let source = "https://www.example.test/watch";
        assert_eq!(origin_for_target(None), None);
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source,
                target: "file:///tmp/video",
            })),
            None
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source,
                target: "ftp://media.example.test/video",
            })),
            None
        );
    }

    #[tokio::test]
    async fn source_origin_request_without_fallback_recomputes_origin_and_omits_referer() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind auxiliary origin listener");
        let addr = listener.local_addr().expect("auxiliary origin address");
        let target_url = format!("http://{addr}/patch.mpd");
        // Cross-origin from the target, so the Origin header is emitted.
        let source_page = "http://source.example.test/watch".to_string();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept auxiliary request");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let count = socket
                    .read_line(&mut line)
                    .await
                    .expect("read auxiliary request");
                assert_ne!(count, 0, "auxiliary request ended before headers");
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write auxiliary response");
            request
        });

        let (primary, fallback) = guarded_manifest_clients_with_shared_dns_policy(
            None,
            None,
            None,
            None,
            &target_url,
            &public_dns_policy(),
        )
        .expect("build guarded manifest clients");
        assert!(
            fallback.is_none(),
            "a request without source headers has no header-free fallback client"
        );
        let request = primary
            .get(&target_url)
            .build()
            .expect("build auxiliary request");
        let response = primary
            .execute_with_source_origin(request, Some(&source_page))
            .await
            .expect("send auxiliary request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let sent = server.await.expect("auxiliary fixture task");
        assert!(
            sent.lines()
                .any(|line| line.eq_ignore_ascii_case("origin: http://source.example.test")),
            "the auxiliary request must recompute Origin from the source page: {sent}"
        );
        assert!(
            !sent
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("referer:")),
            "the auxiliary request must not carry Referer: {sent}"
        );
    }

    #[tokio::test]
    async fn source_header_redirect_without_fallback_is_refused_before_request() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind first redirect listener");
        let first_addr = first_listener.local_addr().expect("first listener address");
        let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind second redirect listener");
        let second_addr = second_listener
            .local_addr()
            .expect("second listener address");
        let first_url = format!("http://{first_addr}/master.m3u8");
        let source_page = format!("http://{first_addr}/watch");
        let location = format!("http://{second_addr}/segment.ts");
        let redirect_response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let final_response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

        let first = tokio::spawn(async move {
            match tokio::time::timeout(
                std::time::Duration::from_millis(500),
                first_listener.accept(),
            )
            .await
            {
                Ok(Ok((mut socket, _))) => {
                    socket
                        .write_all(redirect_response.as_bytes())
                        .await
                        .expect("write redirect response");
                    true
                }
                _ => false,
            }
        });
        let second = tokio::spawn(async move {
            let Ok(Ok((socket, _))) = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                second_listener.accept(),
            )
            .await
            else {
                return false;
            };
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let count = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    socket.read_line(&mut line),
                )
                .await
                .expect("redirected request read timed out")
                .expect("read redirected request");
                assert_ne!(count, 0, "redirected request ended before headers");
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(final_response)
                .await
                .expect("write final response");
            request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("referer:"))
        });

        let referer_context = RefererContext {
            source: &source_page,
            target: &first_url,
        };
        let (primary, fallback) = guarded_manifest_clients_with_shared_dns_policy(
            None,
            None,
            None,
            Some(referer_context),
            &first_url,
            &public_dns_policy(),
        )
        .expect("build guarded manifest clients");
        assert!(
            fallback.is_some(),
            "a source-header client has a paired header-free fallback available"
        );
        let request = primary
            .get(&first_url)
            .build()
            .expect("build initial manifest request");

        let result = primary
            .execute_with_source_origin_and_fallback(request, Some(&source_page), None)
            .await;
        let first_request_seen = first.await.expect("first listener task");
        let redirected_request_had_referer = second.await.expect("second listener task");

        assert!(
            matches!(result, Err(super::GuardedRequestError::Policy(_))),
            "a source-header primary must refuse redirects when its fallback is omitted"
        );
        assert!(
            !first_request_seen,
            "the request must be refused before the source-header client sends anything"
        );
        assert!(
            !redirected_request_had_referer,
            "the request must not reach a redirected origin with the stale default Referer"
        );
    }

    #[tokio::test]
    async fn guarded_manifest_redirect_uses_header_free_client_and_recomputes_origin() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind first redirect listener");
        let first_addr = first_listener.local_addr().expect("first listener address");
        let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind second redirect listener");
        let second_addr = second_listener
            .local_addr()
            .expect("second listener address");
        let first_url = format!("http://{first_addr}/master.m3u8");
        let source_page = format!("http://{first_addr}/watch");
        let location = format!("http://{second_addr}/segment.ts");
        let first_response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let second_response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let first = tokio::spawn(async move {
            let (socket, _) = first_listener.accept().await.expect("accept first request");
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
                .write_all(first_response.as_bytes())
                .await
                .expect("write redirect");
            request
        });
        let second = tokio::spawn(async move {
            let (socket, _) = second_listener
                .accept()
                .await
                .expect("accept second request");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let count = socket
                    .read_line(&mut line)
                    .await
                    .expect("read second request");
                assert_ne!(count, 0, "second request ended before headers");
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(second_response)
                .await
                .expect("write final response");
            request
        });

        let referer_context = RefererContext {
            source: &source_page,
            target: &first_url,
        };
        let (primary, fallback) = guarded_manifest_clients_with_shared_dns_policy(
            None,
            None,
            None,
            Some(referer_context),
            &first_url,
            &public_dns_policy(),
        )
        .expect("build guarded manifest clients");
        let request = primary
            .get(&first_url)
            .build()
            .expect("build initial manifest request");
        let response = primary
            .execute_with_source_origin_and_fallback(request, Some(&source_page), fallback.as_ref())
            .await
            .expect("follow guarded manifest redirect");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let first_request = first.await.expect("first fixture task");
        let second_request = second.await.expect("second fixture task");
        assert!(
            first_request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("referer:")),
            "same-origin first request retains Referer: {first_request}"
        );
        assert!(
            !first_request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("origin:")),
            "same-origin first request omits Origin: {first_request}"
        );
        assert!(
            !second_request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("referer:")),
            "cross-origin redirect must not reapply default Referer: {second_request}"
        );
        assert!(
            second_request
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&format!("origin: http://{first_addr}"))),
            "cross-origin redirect recalculates Origin from source page: {second_request}"
        );
    }

    #[tokio::test]
    async fn guarded_manifest_redirect_omits_origin_when_final_target_matches_source_origin() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let source_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind source-origin listener");
        let source_addr = source_listener.local_addr().expect("source address");
        let playlist_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind playlist listener");
        let playlist_addr = playlist_listener.local_addr().expect("playlist address");
        let source_page = format!("http://{source_addr}/watch");
        let playlist_url = format!("http://{playlist_addr}/master.m3u8");
        let location = format!("http://{source_addr}/segment.ts");
        let redirect_response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let final_response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

        let playlist_server = tokio::spawn(async move {
            let (socket, _) = playlist_listener
                .accept()
                .await
                .expect("accept playlist request");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let count = socket
                    .read_line(&mut line)
                    .await
                    .expect("read playlist request");
                assert_ne!(count, 0, "playlist request ended before headers");
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(redirect_response.as_bytes())
                .await
                .expect("write playlist redirect");
            request
        });
        let source_server = tokio::spawn(async move {
            let (socket, _) = source_listener
                .accept()
                .await
                .expect("accept final segment request");
            let mut socket = tokio::io::BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let count = socket
                    .read_line(&mut line)
                    .await
                    .expect("read final segment request");
                assert_ne!(count, 0, "segment request ended before headers");
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(final_response)
                .await
                .expect("write final segment response");
            request
        });

        let referer_context = RefererContext {
            source: &source_page,
            target: &playlist_url,
        };
        let (primary, fallback) = guarded_manifest_clients_with_shared_dns_policy(
            None,
            None,
            None,
            Some(referer_context),
            &playlist_url,
            &public_dns_policy(),
        )
        .expect("build guarded manifest clients");
        let request = primary
            .get(&playlist_url)
            .build()
            .expect("build initial playlist request");
        let response = primary
            .execute_with_source_origin_and_fallback(request, Some(&source_page), fallback.as_ref())
            .await
            .expect("follow playlist redirect to source-origin segment");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let playlist_request = playlist_server.await.expect("playlist fixture task");
        let segment_request = source_server.await.expect("source fixture task");
        assert!(
            playlist_request
                .lines()
                .any(|line| line.to_ascii_lowercase() == format!("origin: http://{source_addr}")),
            "cross-origin playlist request sends source Origin: {playlist_request}"
        );
        assert!(
            !segment_request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("origin:")),
            "redirected same-origin segment request must drop Origin: {segment_request}"
        );
        assert!(
            !segment_request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("referer:")),
            "cross-origin redirect must also keep Referer stripped: {segment_request}"
        );
    }

    #[test]
    fn native_client_source_headers_include_only_referer() {
        let headers = source_referer_headers(Some(RefererContext {
            source: "https://example.test:443/watch/private?token=secret#player",
            target: "https://media.example.test/master.m3u8",
        }));

        assert!(
            !headers.contains_key(reqwest::header::ORIGIN),
            "Origin must not be installed as a client default"
        );
        assert_eq!(
            headers
                .get(reqwest::header::REFERER)
                .and_then(|value| value.to_str().ok()),
            Some("https://example.test/")
        );
        assert!(
            !headers
                .get(reqwest::header::REFERER)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .contains("token=secret")
        );
        // Referer is marked sensitive so redirect handling cannot leak it.
        assert!(
            headers
                .get(reqwest::header::REFERER)
                .is_some_and(|value| value.is_sensitive()),
            "REFERER must be sensitive so redirects cannot forward it"
        );
    }

    #[test]
    fn native_client_source_referer_is_independent_of_target_origin() {
        let headers = source_referer_headers(Some(RefererContext {
            source: "https://example.test/watch/private?token=secret#player",
            target: "https://example.test/master.m3u8",
        }));

        assert!(
            !headers.contains_key(reqwest::header::ORIGIN),
            "a same-origin fetch sends no Origin"
        );
        assert_eq!(
            headers
                .get(reqwest::header::REFERER)
                .and_then(|value| value.to_str().ok()),
            Some("https://example.test/")
        );
    }

    #[test]
    fn native_client_omits_referer_for_missing_or_unsafe_source_context() {
        assert!(source_referer_headers(None).is_empty());
        let headers = source_referer_headers(Some(RefererContext {
            source: "https://example.test/watch",
            target: "http://media.example.test/master.m3u8",
        }));
        assert!(!headers.contains_key(reqwest::header::ORIGIN));
        assert!(!headers.contains_key(reqwest::header::REFERER));
    }

    #[test]
    fn native_client_referer_is_reduced_to_source_origin() {
        let context = RefererContext {
            source: "https://example.test/watch?id=private#player",
            target: "https://media.example.test/video",
        };
        assert_eq!(
            origin_for_target(Some(context)),
            Some("https://example.test/".to_string())
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "file:///etc/passwd",
                target: context.target,
            })),
            None
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "https://user:pass@example.test/watch",
                target: context.target,
            })),
            None
        );
    }
}

/// Read-only view of a cookie jar for reqwest's cookie provider: staged
/// Client applying staged cookies via a provider: reqwest re-applies
/// in-scope cookies on every redirect hop, while a manually-stamped `Cookie`
/// header is stripped when a redirect changes host, port or scheme.
/// Unpooled (one per attempt): cookie-bearing downloads don't share the
/// global client's connection pool. The jar is fresh per attempt (built from
/// the cached export text), so Set-Cookie during the download is accepted —
/// like a browser — without carrying into the next download.
pub(crate) fn http_client_with_jar(
    proxy: Option<&ResolvedProxy>,
    jar: std::sync::Arc<reqwest::cookie::Jar>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
    target_url: &str,
) -> Result<reqwest::Client, String> {
    guarded_proxy_refusal(proxy, target_url)?;
    apply_proxies(client_builder(referer_context).cookie_provider(jar), proxy)
        .build()
        .map_err(|error| error.to_string())
}

/// Build an attempt-scoped client with browser-bound cookies and the matching user agent.
pub(crate) fn http_client_with_jar_and_user_agent(
    proxy: Option<&ResolvedProxy>,
    jar: std::sync::Arc<reqwest::cookie::Jar>,
    user_agent: &str,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
    target_url: &str,
) -> Result<reqwest::Client, String> {
    guarded_proxy_refusal(proxy, target_url)?;
    apply_proxies(
        client_builder(referer_context)
            .cookie_provider(jar)
            .user_agent(user_agent),
        proxy,
    )
    .build()
    .map_err(|error| error.to_string())
}

/// Build two guarded clients for one attempt while sharing redirect/DNS decisions.
///
/// Shared argument gate for the guarded client-pair constructors: a proxy the
/// guard cannot police is refused, and a browser User-Agent needs its jar.
fn validate_client_pair_arguments(
    proxy: Option<&ResolvedProxy>,
    jar: &Option<Arc<reqwest::cookie::Jar>>,
    user_agent: Option<&str>,
    target_url: &str,
) -> Result<(), String> {
    guarded_proxy_refusal(proxy, target_url)?;
    if user_agent.is_some() && jar.is_none() {
        return Err("A browser User-Agent requires its matching manifest cookie jar".to_string());
    }
    Ok(())
}

/// Give both clients of a pair the attempt's cookie jar and browser User-Agent.
fn apply_cookie_and_user_agent(
    mut primary: reqwest::ClientBuilder,
    mut fallback: reqwest::ClientBuilder,
    jar: &Option<Arc<reqwest::cookie::Jar>>,
    user_agent: Option<&str>,
) -> (reqwest::ClientBuilder, reqwest::ClientBuilder) {
    if let Some(jar) = jar {
        primary = primary.cookie_provider(Arc::clone(jar));
        fallback = fallback.cookie_provider(Arc::clone(jar));
    }
    if let Some(user_agent) = user_agent {
        primary = primary.user_agent(user_agent);
        fallback = fallback.user_agent(user_agent);
    }
    (primary, fallback)
}

/// The primary client receives the supplied default headers. The second client
/// receives the same cookies, User-Agent, and proxy, but no source-page headers.
pub(crate) fn http_clients_with_shared_dns_policy(
    proxy: Option<&ResolvedProxy>,
    jar: Option<std::sync::Arc<reqwest::cookie::Jar>>,
    user_agent: Option<&str>,
    primary_headers: reqwest::header::HeaderMap,
    target_url: &str,
    hosts: &PublicDnsPolicy,
) -> Result<(reqwest::Client, reqwest::Client), String> {
    validate_client_pair_arguments(proxy, &jar, user_agent, target_url)?;

    let (primary_redirect, primary_resolver) = guarded_network_policy_with_hosts(Arc::clone(hosts));
    let (fallback_redirect, fallback_resolver) =
        guarded_network_policy_with_hosts(Arc::clone(hosts));
    let primary_builder = client_builder_with_policy(primary_redirect, primary_resolver)
        .default_headers(primary_headers);
    let fallback_builder = client_builder_with_policy(fallback_redirect, fallback_resolver);
    let (primary_builder, fallback_builder) =
        apply_cookie_and_user_agent(primary_builder, fallback_builder, &jar, user_agent);

    let primary = apply_proxies(primary_builder, proxy)
        .build()
        .map_err(|error| format!("Could not build the primary manifest client: {error}"))?;
    let fallback = apply_proxies(fallback_builder, proxy)
        .build()
        .map_err(|error| format!("Could not build the headerless resource client: {error}"))?;
    Ok((primary, fallback))
}

/// Build primary and optional header-free guarded clients for a manifest attempt.
/// Both clients share one attempt-scoped public-DNS cache. Only Referer is a
/// client default; Origin is recomputed for each request and redirect hop.
pub(crate) fn guarded_manifest_clients_with_shared_dns_policy(
    proxy: Option<&ResolvedProxy>,
    jar: Option<Arc<reqwest::cookie::Jar>>,
    user_agent: Option<&str>,
    referer_context: Option<crate::referrer::RefererContext<'_>>,
    target_url: &str,
    hosts: &PublicDnsPolicy,
) -> Result<(GuardedClient, Option<GuardedClient>), String> {
    validate_client_pair_arguments(proxy, &jar, user_agent, target_url)?;

    let hosts = Arc::clone(hosts);
    let (_, primary_resolver) = guarded_network_policy_with_hosts(Arc::clone(&hosts));
    let (_, fallback_resolver) = guarded_network_policy_with_hosts(Arc::clone(&hosts));
    let primary_headers = source_referer_headers(referer_context);
    let mut primary_builder =
        client_builder_with_policy(reqwest::redirect::Policy::none(), primary_resolver);
    if !primary_headers.is_empty() {
        primary_builder = primary_builder.default_headers(primary_headers.clone());
    }
    let fallback_builder =
        client_builder_with_policy(reqwest::redirect::Policy::none(), fallback_resolver);
    let (primary_builder, fallback_builder) =
        apply_cookie_and_user_agent(primary_builder, fallback_builder, &jar, user_agent);

    let primary = apply_proxies(primary_builder, proxy)
        .build()
        .map_err(|error| format!("Could not build guarded manifest client: {error}"))?;
    let fallback = if primary_headers.is_empty() {
        None
    } else {
        Some(
            apply_proxies(fallback_builder, proxy)
                .build()
                .map_err(|error| {
                    format!("Could not build guarded header-free manifest client: {error}")
                })?,
        )
    };
    let carries_source_headers = !primary_headers.is_empty();
    Ok((
        GuardedClient {
            client: primary,
            hosts: Arc::clone(&hosts),
            default_source_headers: carries_source_headers,
        },
        fallback.map(|client| GuardedClient {
            client,
            hosts,
            default_source_headers: false,
        }),
    ))
}

/// Cookie-bearing client for manual redirect handling. Each redirect request
/// still uses the provider jar, but this client never follows a Location itself.
pub(crate) fn http_client_with_jar_and_user_agent_manual_redirects(
    proxy: Option<&ResolvedProxy>,
    jar: std::sync::Arc<reqwest::cookie::Jar>,
    user_agent: &str,
    target_url: &str,
) -> Result<reqwest::Client, String> {
    guarded_proxy_refusal(proxy, target_url)?;
    let (_, resolver) = guarded_network_policy();
    let builder = client_builder_with_policy(reqwest::redirect::Policy::none(), resolver)
        .cookie_provider(jar)
        .user_agent(user_agent);
    apply_proxies(builder, proxy)
        .build()
        .map_err(|error| error.to_string())
}

fn private_v4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    a.is_loopback()
        || a.is_private()
        || a.is_link_local()
        || a.is_unspecified()
        || o[0] == 0 // 0.0.0.0/8
        || (o[0] == 100 && (o[1] & 0xC0) == 64) // CGNAT 100.64/10
        || (o[0] == 198 && (o[1] & 0xFE) == 18) // benchmarking 198.18/15
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || (o[0] == 192 && o[1] == 0 && o[2] == 2) // TEST-NET-1
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // deprecated 6to4 relay anycast
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // TEST-NET-2
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // TEST-NET-3
        || o[0] >= 224 // multicast and reserved
}

/// IPv4 tucked into an IPv6 literal: NAT64 `64:ff9b::/96` and the deprecated IPv4-compatible `::a.b.c.d`.
fn embedded_v4(a: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = a.segments();
    let tail = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
    (s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] || s[..6] == [0; 6]).then_some(tail)
}

fn private_v6(a: Ipv6Addr) -> bool {
    let s = a.segments();
    // NAT64 may carry a global IPv4 address. Apply the IPv4 policy to that
    // embedded destination; deprecated IPv4-compatible ::/96 is never global.
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return embedded_v4(a).is_none_or(private_v4);
    }
    if s[..6] == [0; 6] {
        return true;
    }
    a.is_loopback()
        || a.is_unspecified()
        || a.is_multicast()
        // Global unicast space is 2000::/3. Everything outside it is
        // non-global (ULA, link/site-local, unique-use and reserved space).
        || (s[0] & 0xE000) != 0x2000
        || (s[0] == 0x2001 && (s[1] & 0xFE00) == 0x0000) // IETF protocol assignments 2001::/23
        || (s[0] == 0x2001 && s[1] == 0x0DB8) // documentation 2001:db8::/32
        || s[0] == 0x2002 // deprecated 6to4 2002::/16
        || (s[0] == 0x3FFF && (s[1] & 0xF000) == 0x0000) // documentation 3fff::/20
}

/// Whether an address is loopback, private, link-local, CGNAT, reserved or
/// ULA, including IPv4 carried inside IPv6 (mapped, NAT64, IPv4-compatible).
pub(crate) fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => private_v4(a),
        IpAddr::V6(a) => a.to_ipv4_mapped().map_or_else(|| private_v6(a), private_v4),
    }
}

/// Whether a hostname targets this computer or a private network: literal IPs
/// (v4/v6) and `localhost`/`.local`/`.internal` names only. No DNS is
/// consulted here: a public name resolving to a private address is caught at
/// connect time by [`GuardedResolver`] instead (see [`require_public_resolution`]).
fn normalized_redirect_host(host: &str) -> String {
    let mut h = host
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    // An IPv6 zone id ("fe80::1%eth0") is not part of the syntax Rust parses.
    if let Some((addr, _zone)) = h.split_once('%') {
        h = addr.to_string();
    }
    h
}

pub(crate) fn is_local_or_private_host(host: &str) -> bool {
    let h = normalized_redirect_host(host);
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
    {
        return true;
    }
    match h.parse::<IpAddr>() {
        Ok(ip) => is_private_ip(ip),
        // A dotless name ("router", "nas") resolves through the local search domain or hosts file, never the public DNS.
        Err(_) => !h.is_empty() && !h.contains('.') && !h.contains(':'),
    }
}

/// Whether a hostname targets this computer itself: localhost names,
/// 127/8, ::1, unspecified 0.0.0.0/8 and :: (both connect locally on
/// Linux), and IPv4-mapped/embedded loopback forms. LAN-private
/// hosts are not loopback: a LAN server may not bounce a download here.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let h = normalized_redirect_host(host);
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    // Unspecified addresses (0.0.0.0/8, ::) connect to the local host on
    // Linux, so they classify as loopback here too.
    let v4_is_loopback = |a: std::net::Ipv4Addr| a.is_loopback() || a.octets()[0] == 0;
    match h.parse::<IpAddr>() {
        Ok(IpAddr::V4(a)) => v4_is_loopback(a),
        Ok(IpAddr::V6(a)) => {
            a.is_loopback()
                || a.is_unspecified()
                || a.to_ipv4_mapped().is_some_and(v4_is_loopback)
                || embedded_v4(a).is_some_and(v4_is_loopback)
        }
        Err(_) => false,
    }
}

/// Exact hosts originating from untrusted browser handoffs. Queue rows and
/// active cards, manifests, and transfers hold explicit references; only
/// unreferenced provisional registrations expire. Redirects use a separate
/// per-client resolver-only set.
#[derive(Debug, Clone, Copy)]
struct HandoffHostEntry {
    references: usize,
    last_seen: Instant,
}

static UNTRUSTED_HANDOFF_HOSTS: OnceLock<
    Mutex<std::collections::BTreeMap<String, HandoffHostEntry>>,
> = OnceLock::new();
const UNTRUSTED_HANDOFF_HOSTS_CAP: usize = 4096;
const UNREFERENCED_HANDOFF_HOST_TTL: Duration = Duration::from_secs(15 * 60);
const HANDOFF_HOST_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
static UNTRUSTED_HANDOFF_HOSTS_LAST_PRUNED: OnceLock<Mutex<Instant>> = OnceLock::new();

/// A public-only host registration held for one active owner.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PublicResolutionLease {
    host: String,
}

impl PublicResolutionLease {
    pub(crate) fn host(&self) -> &str {
        &self.host
    }
}

impl Drop for PublicResolutionLease {
    fn drop(&mut self) {
        release_public_resolution(&self.host);
    }
}

/// Per-operation child hosts; leases are released with the operation state.
#[derive(Default)]
pub(crate) struct PublicResolutionSet {
    hosts: std::collections::HashSet<String>,
    leases: Vec<Arc<PublicResolutionLease>>,
}

impl PublicResolutionSet {
    pub(crate) fn len(&self) -> usize {
        self.hosts.len()
    }

    /// Inherit public-only DNS policy from an untrusted parent onto one child.
    /// Collection-local and process-wide caps remain distinct for reporting.
    pub(crate) fn inherit(
        &mut self,
        parent_url: &str,
        child_url: &str,
    ) -> Result<(), CollectionHostError> {
        let parent_host = url::Url::parse(parent_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string));
        // Loopback is not LAN-private: a server-supplied child URL may only
        // point at this machine when the parent the user opened is itself
        // loopback. This applies to ordinary (non-handoff) parents too,
        // whose children otherwise skip every destination check below.
        let child_host = url::Url::parse(child_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string));
        if !parent_host.as_deref().is_some_and(is_loopback_host)
            && child_host.as_deref().is_some_and(is_loopback_host)
        {
            return Err(CollectionHostError::UnsafeDestination);
        }
        let Some(parent_host) = parent_host else {
            return Ok(());
        };
        if !is_untrusted_handoff_host(&parent_host) {
            return Ok(());
        }
        let Some(child_host) = child_host else {
            return Err(CollectionHostError::UnsafeDestination);
        };
        let key = host_key(&child_host);
        if self.hosts.contains(&key) {
            return Ok(());
        }
        if self.len() >= MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION {
            return Err(CollectionHostError::TooManyDistinctHosts);
        }
        if !is_public_destination_host(&child_host) {
            return Err(CollectionHostError::UnsafeDestination);
        }
        let lease =
            acquire_public_resolution(&child_host).ok_or(CollectionHostError::PolicyCapReached)?;
        self.insert(key, lease);
        Ok(())
    }

    pub(crate) fn contains(&self, host: &str) -> bool {
        self.hosts.contains(&host_key(host))
    }
}

/// Own cloned public-host leases for an asynchronous request.
///
/// This guard expresses the lifetime boundary: its leases remain registered
/// until the guarded request completes or is cancelled.
#[derive(Debug, Default)]
#[must_use = "keep this guard alive for the full lifetime of the guarded request"]
pub(crate) struct PublicResolutionLeaseGuard {
    _leases: Vec<Arc<PublicResolutionLease>>,
}

impl PublicResolutionLeaseGuard {
    /// Hold these registrations until the supplied future finishes or drops.
    pub(crate) async fn hold<F>(self, future: F) -> F::Output
    where
        F: std::future::Future,
    {
        let output = future.await;
        drop(self);
        output
    }
}

impl PublicResolutionSet {
    /// Create a typed lifetime guard for requests that may outlive the owning set.
    pub(crate) fn lease_guard(&self) -> PublicResolutionLeaseGuard {
        PublicResolutionLeaseGuard {
            _leases: self.leases.clone(),
        }
    }

    pub(crate) fn insert(&mut self, host: String, lease: Arc<PublicResolutionLease>) {
        if self.hosts.insert(host) {
            self.leases.push(lease);
        }
    }
}

/// Maximum number of distinct child hosts one untrusted collection may add.
/// Keep this in the shared network-policy layer so the automatic and picker
/// expansion paths apply the same cap.
pub(crate) const MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION: usize = 64;

#[cfg(test)]
static UNTRUSTED_HANDOFF_POLICY_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Serialize tests that temporarily replace the process-global handoff policy.
#[cfg(test)]
pub(crate) fn lock_untrusted_handoff_policy_for_test() -> std::sync::MutexGuard<'static, ()> {
    lock_recover(&UNTRUSTED_HANDOFF_POLICY_TEST_LOCK)
}

/// Restore the process-global handoff policy when a test finishes.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct IsolatedUntrustedHandoffPolicy {
    _lock: std::sync::MutexGuard<'static, ()>,
    previous: std::collections::BTreeMap<String, HandoffHostEntry>,
}

#[cfg(test)]
impl Drop for IsolatedUntrustedHandoffPolicy {
    fn drop(&mut self) {
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        *lock_recover(cache) = std::mem::take(&mut self.previous);
    }
}

/// Lock and temporarily clear the global handoff policy for a test.
#[cfg(test)]
#[must_use]
pub(crate) fn isolate_untrusted_handoff_policy_for_test() -> IsolatedUntrustedHandoffPolicy {
    let lock = lock_untrusted_handoff_policy_for_test();
    let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
    let previous = std::mem::take(&mut *lock_recover(cache));
    IsolatedUntrustedHandoffPolicy {
        _lock: lock,
        previous,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollectionHostError {
    TooManyDistinctHosts,
    PolicyCapReached,
    UnsafeDestination,
}

fn host_key(host: &str) -> String {
    host.trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn prune_unreferenced_handoff_hosts(
    hosts: &mut std::collections::BTreeMap<String, HandoffHostEntry>,
) {
    hosts.retain(|_, entry| {
        entry.references > 0 || entry.last_seen.elapsed() < UNREFERENCED_HANDOFF_HOST_TTL
    });
}

/// Prune provisional hosts at most once per interval rather than scanning the
/// full process-wide map on every per-resource policy read.
fn maybe_prune_unreferenced_handoff_hosts() {
    let now = Instant::now();
    let should_prune = {
        let mut last_pruned =
            lock_recover(UNTRUSTED_HANDOFF_HOSTS_LAST_PRUNED.get_or_init(|| Mutex::new(now)));
        if now.duration_since(*last_pruned) < HANDOFF_HOST_PRUNE_INTERVAL {
            false
        } else {
            *last_pruned = now;
            true
        }
    };
    if should_prune {
        let mut hosts = lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default));
        prune_unreferenced_handoff_hosts(&mut hosts);
    }
}

/// Add one retained or active reference. Returns false only when a new entry
/// would exceed the global process-wide host cap.
fn add_reference(
    hosts: &mut std::collections::BTreeMap<String, HandoffHostEntry>,
    key: String,
) -> bool {
    if let Some(entry) = hosts.get_mut(&key) {
        entry.references = entry.references.saturating_add(1);
        entry.last_seen = Instant::now();
        return true;
    }
    if hosts.len() >= UNTRUSTED_HANDOFF_HOSTS_CAP {
        return false;
    }
    hosts.insert(
        key,
        HandoffHostEntry {
            references: 1,
            last_seen: Instant::now(),
        },
    );
    true
}

/// Whether a hostname or IP literal is eligible for public-only resolution,
/// without mutating the process-wide resolver policy.
pub(crate) fn is_public_destination_host(host: &str) -> bool {
    let key = host_key(host);
    if key.is_empty() {
        return false;
    }
    match key.parse::<IpAddr>() {
        Ok(ip) => !is_private_ip(ip),
        Err(_) => !is_local_or_private_host(&key),
    }
}

/// Register a short-lived provisional policy entry. Production owners should
/// acquire a lease or a queue-row reference; abandoned provisional entries
/// age out rather than exhausting the process-wide cap.
pub(crate) fn require_public_resolution(host: &str) -> bool {
    let key = host_key(host);
    if !is_public_destination_host(host) {
        return false;
    }
    let mut hosts = lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default));
    prune_unreferenced_handoff_hosts(&mut hosts);
    if let Some(entry) = hosts.get_mut(&key) {
        entry.last_seen = Instant::now();
        return true;
    }
    if hosts.len() >= UNTRUSTED_HANDOFF_HOSTS_CAP {
        return false;
    }
    hosts.insert(
        key,
        HandoffHostEntry {
            references: 0,
            last_seen: Instant::now(),
        },
    );
    true
}

/// Acquire a lease for an untrusted public hostname. The caller retains the
/// returned Arc for as long as requests may still use this host.
pub(crate) fn acquire_public_resolution(host: &str) -> Option<Arc<PublicResolutionLease>> {
    let key = host_key(host);
    if !is_public_destination_host(host) {
        return None;
    }
    let mut hosts = lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default));
    prune_unreferenced_handoff_hosts(&mut hosts);
    if !add_reference(&mut hosts, key.clone()) {
        return None;
    }
    Some(Arc::new(PublicResolutionLease { host: key }))
}

/// Associate one queued row with a host's public-only policy.
pub(crate) fn retain_public_resolution(host: &str) -> bool {
    let key = host_key(host);
    if key.is_empty() || !is_public_destination_host(&key) {
        return false;
    }
    let mut hosts = lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default));
    prune_unreferenced_handoff_hosts(&mut hosts);
    add_reference(&mut hosts, key)
}

/// Release a row or lease reference. Zero-reference owned entries are removed
/// immediately; unclaimed provisional entries are reclaimed by the TTL.
pub(crate) fn release_public_resolution(host: &str) {
    let key = host_key(host);
    if key.is_empty() {
        return;
    }
    let mut hosts = lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default));
    if let Some(entry) = hosts.get_mut(&key) {
        entry.references = entry.references.saturating_sub(1);
        if entry.references == 0 {
            hosts.remove(&key);
        }
    }
}

fn policy_matches(
    hosts: &std::collections::BTreeMap<String, HandoffHostEntry>,
    host: &str,
) -> bool {
    hosts.contains_key(host)
}

pub(crate) fn is_untrusted_handoff_host(host: &str) -> bool {
    maybe_prune_unreferenced_handoff_hosts();
    let hosts = lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default));
    policy_matches(&hosts, &host_key(host))
}

/// Resolver-only decisions for cross-host redirects live on one reqwest client.
#[derive(Default)]
pub(crate) struct PublicDnsHosts {
    hosts: std::collections::HashSet<String>,
}

pub(crate) type PublicDnsPolicy = Arc<Mutex<PublicDnsHosts>>;

/// Error returned by a guarded HTTP request: retryable transport failure or policy refusal.
#[derive(Debug)]
pub(crate) enum GuardedRequestError {
    Transport(reqwest::Error),
    Policy(String),
}

impl std::fmt::Display for GuardedRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => std::fmt::Display::fmt(error, formatter),
            Self::Policy(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for GuardedRequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::Policy(_) => None,
        }
    }
}

/// A manual-redirect HTTP client paired with the DNS policy used by its resolver.
/// Keeping both values together prevents callers from executing requests with
/// a policy belonging to another download attempt.
#[derive(Clone)]
pub(crate) struct GuardedClient {
    client: reqwest::Client,
    hosts: PublicDnsPolicy,
    /// Whether this client attaches the source page's Referer as a default
    /// header. Such a client must never be used for a source-origin-only
    /// request: after a redirect reqwest would re-apply the stale Referer.
    default_source_headers: bool,
}

impl GuardedClient {
    pub(crate) fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.client.get(url)
    }

    pub(crate) fn head(&self, url: &str) -> reqwest::RequestBuilder {
        self.client.head(url)
    }

    pub(crate) async fn execute(
        &self,
        request: reqwest::Request,
    ) -> Result<reqwest::Response, GuardedRequestError> {
        execute_following_redirects(&self.client, None, request, &self.hosts, None).await
    }

    pub(crate) async fn execute_with_source_origin(
        &self,
        request: reqwest::Request,
        source_page: Option<&str>,
    ) -> Result<reqwest::Response, GuardedRequestError> {
        if self.default_source_headers {
            // reqwest re-applies the client's default headers on every execute,
            // so a redirected hop would carry the stale Referer the caller
            // asked to omit. Refuse instead of trusting the caller.
            return Err(GuardedRequestError::Policy(
                "the source-header client cannot be used without its header-free fallback"
                    .to_string(),
            ));
        }
        execute_following_redirects(&self.client, None, request, &self.hosts, source_page).await
    }

    pub(crate) async fn execute_with_source_origin_and_fallback(
        &self,
        request: reqwest::Request,
        source_page: Option<&str>,
        fallback: Option<&GuardedClient>,
    ) -> Result<reqwest::Response, GuardedRequestError> {
        if self.default_source_headers
            && fallback.is_none_or(|client| client.default_source_headers)
        {
            // reqwest re-applies default headers on every execute. Without the
            // header-free fallback, a cross-origin redirect can leak the
            // original source Referer even after the request header is removed.
            return Err(GuardedRequestError::Policy(
                "the source-header client cannot be used without its header-free fallback"
                    .to_string(),
            ));
        }
        execute_following_redirects(
            &self.client,
            fallback.map(|client| &client.client),
            request,
            &self.hosts,
            source_page,
        )
        .await
    }
}
const PUBLIC_DNS_HOSTS_CAP: usize = 4096;

pub(crate) fn public_dns_policy() -> PublicDnsPolicy {
    Arc::new(Mutex::new(PublicDnsHosts::default()))
}

/// Build a proxy URL, bracketing bare IPv6 hosts: validators accept
/// `:`/`[`/`]` in hosts (the natural way to type `::1`), and raw
/// interpolation would produce an invalid authority.
fn proxy_url(scheme: &str, host: &str, port: i32) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

/// Whether a redirect hop must be registered for public-only DNS
/// filtering. Every hop to a non-private-literal target registers:
/// same-host hops re-resolve after `Connection: close`, and a public
/// name from a private-literal origin can still rebind to loopback.
/// Private-literal targets keep the LAN allowance.
fn redirect_needs_dns_filter(to_private: bool) -> bool {
    !to_private
}

fn require_public_dns_filter(cache: &PublicDnsPolicy, host: &str) -> bool {
    let key = host_key(host);
    if key.is_empty() {
        return false;
    }
    match key.parse::<IpAddr>() {
        Ok(ip) => return !is_private_ip(ip),
        Err(_) if is_local_or_private_host(&key) => return false,
        Err(_) => {}
    }
    let mut cache = lock_recover(cache.as_ref());
    if cache.hosts.contains(&key) {
        return true;
    }
    // Preserve accepted decisions for this download attempt so filtering cannot
    // be lost between redirect approval and DNS lookup. Its paired clients share
    // one policy; separate attempts keep cap exhaustion isolated between rows.
    if cache.hosts.len() >= PUBLIC_DNS_HOSTS_CAP {
        tracing::warn!(host = %key, "refusing redirect host: per-attempt DNS policy is full");
        return false;
    }
    cache.hosts.insert(key);
    true
}

fn requires_public_dns_filter(host: &str, cache: &PublicDnsPolicy) -> bool {
    let key = host_key(host);
    is_untrusted_handoff_host(&key) || lock_recover(cache.as_ref()).hosts.contains(&key)
}

/// Drop private addresses from a DNS answer; a mixed answer keeps its public part.
fn retain_public(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addrs
        .into_iter()
        .filter(|a| !is_private_ip(a.ip()))
        .collect()
}

pub(crate) fn filter_public_addresses(
    host: &str,
    public_only: bool,
    addrs: Vec<SocketAddr>,
) -> Result<Vec<SocketAddr>, String> {
    if !public_only || addrs.is_empty() {
        return Ok(addrs);
    }
    let kept = retain_public(addrs);
    if kept.is_empty() {
        return Err(format!(
            "{host} resolves to a local or private address; refusing to connect"
        ));
    }
    Ok(kept)
}

async fn lookup_filtered(host: &str, public_only: bool) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|error| error.to_string())?
        .collect();
    filter_public_addresses(host, public_only, addrs)
}

/// Resolve one host under the guarded public-address policy for callers that
/// bring their own transport.
pub(crate) async fn lookup_guarded_addresses(
    host: &str,
    public_only: bool,
) -> Result<Vec<SocketAddr>, String> {
    lookup_filtered(host, public_only).await
}

/// DNS resolver used by each client. Filtering the answer that the socket
/// then connects to leaves no check/connect gap for DNS rebinding.
struct GuardedResolver {
    public_dns_hosts: PublicDnsPolicy,
    #[cfg(test)]
    dns_overrides: Arc<std::collections::HashMap<String, Vec<SocketAddr>>>,
    #[cfg(test)]
    dns_override_hits: Arc<AtomicBool>,
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let public_dns_hosts = Arc::clone(&self.public_dns_hosts);
        #[cfg(test)]
        let override_addrs = {
            let addresses = self.dns_overrides.get(&host_key(&host)).cloned();
            if addresses.is_some() {
                self.dns_override_hits.store(true, Ordering::Relaxed);
            }
            addresses
        };
        #[cfg(not(test))]
        let override_addrs: Option<Vec<SocketAddr>> = None;

        Box::pin(async move {
            let public_only = requires_public_dns_filter(&host, &public_dns_hosts);
            let addrs = match override_addrs {
                Some(addrs) => filter_public_addresses(&host, public_only, addrs)?,
                None => lookup_filtered(&host, public_only).await?,
            };
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

type GuardedNetworkPolicy = (reqwest::redirect::Policy, GuardedResolver);

fn guarded_network_policy_with_hosts(public_dns_hosts: PublicDnsPolicy) -> GuardedNetworkPolicy {
    (
        redirect_policy(Arc::clone(&public_dns_hosts)),
        GuardedResolver {
            public_dns_hosts,
            #[cfg(test)]
            dns_overrides: Arc::new(std::collections::HashMap::new()),
            #[cfg(test)]
            dns_override_hits: Arc::new(AtomicBool::new(false)),
        },
    )
}

fn guarded_network_policy() -> GuardedNetworkPolicy {
    guarded_network_policy_with_hosts(public_dns_policy())
}

/// Build two guarded policies for one attempt; redirects and DNS filtering share one cache.
#[cfg(test)]
fn guarded_network_policy_pair() -> (GuardedNetworkPolicy, GuardedNetworkPolicy) {
    let public_dns_hosts = public_dns_policy();
    (
        guarded_network_policy_with_hosts(Arc::clone(&public_dns_hosts)),
        guarded_network_policy_with_hosts(public_dns_hosts),
    )
}

#[cfg(test)]
fn guarded_network_policy_with_dns_overrides(
    overrides: std::collections::HashMap<String, Vec<SocketAddr>>,
) -> (reqwest::redirect::Policy, GuardedResolver) {
    let public_dns_hosts = public_dns_policy();
    let overrides = overrides
        .into_iter()
        .map(|(host, addrs)| (host_key(&host), addrs))
        .collect();
    (
        redirect_policy(Arc::clone(&public_dns_hosts)),
        GuardedResolver {
            public_dns_hosts,
            dns_overrides: Arc::new(overrides),
            dns_override_hits: Arc::new(AtomicBool::new(false)),
        },
    )
}

fn client_builder_with_policy(
    redirect: reqwest::redirect::Policy,
    resolver: GuardedResolver,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(DEFAULT_USER_AGENT)
        .no_proxy()
        .referer(false)
        .redirect(redirect)
        .dns_resolver(Arc::new(resolver))
}

/// Shared redirect policy: bounded hops, no https->http downgrades.
/// `previous` includes the initial URL, so `> 5` follows exactly 5 redirects
/// (matches reqwest's `Policy::limited(5)` semantics).
fn redirect_policy(public_dns_hosts: PublicDnsPolicy) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let downgrade = attempt
            .previous()
            .last()
            .is_some_and(|u| u.scheme() == "https")
            && attempt.url().scheme() == "http";
        // A hostile page must not bounce a download into the LAN: refuse a
        // hop from a public host to a local/private one. Private-to-private
        // (LAN CDN) and private-to-public hops stay allowed.
        let to_private = attempt
            .url()
            .host_str()
            .is_some_and(is_local_or_private_host);
        let from_private = attempt
            .previous()
            .last()
            .and_then(|u| u.host_str())
            .is_some_and(is_local_or_private_host);
        // Loopback is not LAN-private: only a loopback origin may bounce
        // a download to loopback, never a LAN server (or public host).
        let to_loopback = attempt.url().host_str().is_some_and(is_loopback_host);
        let from_loopback = attempt
            .previous()
            .last()
            .and_then(|u| u.host_str())
            .is_some_and(is_loopback_host);
        if attempt.previous().len() > 5
            || downgrade
            || (to_private && !from_private)
            || (to_loopback && !from_loopback)
        {
            attempt.stop()
        } else {
            // A server-chosen hop must not resolve into local space
            // either — including same-host hops: `Connection: close`
            // forces a fresh resolution that could rebind.
            if let Some(target) = attempt.url().host_str()
                && redirect_needs_dns_filter(to_private)
                && !require_public_dns_filter(&public_dns_hosts, target)
            {
                // A changed public-host redirect is untrusted. Stop rather
                // than exceeding this client's bounded policy set; private-to-
                // private LAN redirects remain permitted after an explicit start.
                attempt.stop()
            } else {
                attempt.follow()
            }
        }
    })
}

/// Build only the sanitized Referer used by plain file and .torrent fetches.
pub(crate) fn source_referer_headers(
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(mut value) = crate::referrer::origin_for_target(referer_context)
        .and_then(|value| reqwest::header::HeaderValue::from_str(&value).ok())
    {
        value.set_sensitive(true);
        headers.insert(reqwest::header::REFERER, value);
    }
    headers
}

/// Shared guarded builder: bounded hops, no downgrades, and no automatic source URL leakage.
pub(crate) fn client_builder(
    referer_context: Option<crate::referrer::RefererContext<'_>>,
) -> reqwest::ClientBuilder {
    // Bounded hops; refuse https->http downgrades; no ambient proxy (explicit settings or nothing).
    let (redirect, resolver) = guarded_network_policy();
    let builder = client_builder_with_policy(redirect, resolver);
    let headers = source_referer_headers(referer_context);
    if headers.is_empty() {
        builder
    } else {
        builder.default_headers(headers)
    }
}

#[cfg(test)]
pub(crate) fn http_client_for_with_dns_overrides_for_test(
    proxy: Option<&ResolvedProxy>,
    overrides: std::collections::HashMap<String, Vec<SocketAddr>>,
) -> Result<(reqwest::Client, Arc<AtomicBool>), String> {
    let (redirect, resolver) = guarded_network_policy_with_dns_overrides(overrides);
    let dns_override_hits = Arc::clone(&resolver.dns_override_hits);
    let client = apply_proxies(client_builder_with_policy(redirect, resolver), proxy)
        .build()
        .map_err(|error| error.to_string())?;
    Ok((client, dns_override_hits))
}

/// Current Unix UID (filesystem ownership checks).
#[cfg(unix)]
pub(crate) fn current_uid() -> libc::uid_t {
    rustix::process::getuid().as_raw()
}

#[cfg(not(unix))]
pub(crate) fn current_uid() -> u32 {
    0
}

/// Validate a directory is safe for sensitive use: not a symlink, owned by us,
/// not group/world-writable. Shared by cookie staging and tool exec dirs.
#[cfg(unix)]
pub(crate) fn validate_secure_dir(dir: &std::path::Path) -> bool {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let Ok(md) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if md.file_type().is_symlink() {
        tracing::warn!("secure dir is a symlink; refusing");
        return false;
    }
    let uid = current_uid();
    if md.uid() != uid {
        tracing::warn!("secure dir owned by another user; refusing");
        return false;
    }
    if md.permissions().mode() & 0o022 != 0 {
        tracing::warn!("secure dir is group/world-writable; refusing");
        return false;
    }
    true
}

#[cfg(not(unix))]
pub(crate) fn validate_secure_dir(_dir: &std::path::Path) -> bool {
    true
}

/// Private 0700 staging dir for cookie files: `$XDG_RUNTIME_DIR/grab-cookies`,
/// or `$XDG_CACHE_HOME`/`~/.cache` when unavailable. Shared by the handoff
/// receiver and cookie exports; tightens an existing merely-readable dir so a
/// 0755 leftover cannot expose staged file names.
pub(crate) fn cookie_staging_dir() -> Option<PathBuf> {
    let base = match std::env::var("XDG_RUNTIME_DIR") {
        Ok(s) if !s.is_empty() => PathBuf::from(s),
        _ => match std::env::var("XDG_CACHE_HOME") {
            Ok(s) if !s.is_empty() => PathBuf::from(s),
            _ => PathBuf::from(std::env::var_os("HOME")?).join(".cache"),
        },
    };
    let dir = base.join("grab-cookies");
    // Ensure the parent exists (e.g., ~/.cache may not exist yet).
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Create 0700 atomically: DirBuilder::mode sets permissions at creation,
    // avoiding a chmod race window.
    use std::os::unix::fs::DirBuilderExt as _;
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            tracing::debug!(error = %e, "cookie staging dir create failed");
            return None;
        }
    }
    if !validate_secure_dir(&dir) {
        return None;
    }
    // Group/world-writable dirs were refused above; this tightens a dir that is
    // merely readable by others (e.g. 0755) down to 0700.
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(md) = std::fs::metadata(&dir) {
        let mut perms = md.permissions();
        if perms.mode() & 0o077 != 0 {
            perms.set_mode(0o700);
            if let Err(e) = std::fs::set_permissions(&dir, perms) {
                tracing::debug!(error = %e, "cookie staging dir chmod failed");
                return None;
            }
        }
    }
    Some(dir)
}

/// Client builder for tool installs (ffmpeg, Deno, yt-dlp): honors env
/// proxies via reqwest's default. See `tool_client_builder_proxied` for the
/// variant that also honors Grab's app proxy (Preferences → Network).
pub(crate) fn tool_client_builder() -> reqwest::ClientBuilder {
    let (redirect, resolver) = guarded_network_policy();
    reqwest::Client::builder()
        .referer(false)
        .redirect(redirect)
        .dns_resolver(Arc::new(resolver))
        // A stalled server must not hang the install indefinitely.
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
}

/// Tool-install client builder honoring Grab's app proxy, not just env
/// proxies. A proxy-configured user's manual install must not go out direct
/// and reveal the machine's address to GitHub. Invalid manual proxy fails
/// loudly (Err) — never silently route direct around an explicit user
/// demand, mirroring the download path's discipline.
pub(crate) fn tool_client_builder_proxied() -> Result<reqwest::ClientBuilder, String> {
    let opts = DownloadOptions::from_settings(&crate::settings::AppSettings::new());
    let proxy = opts.proxy_config()?;
    let mut builder = tool_client_builder();
    if let Some(p) = proxy {
        for pr in &p.proxies {
            builder = builder.proxy(pr.clone());
        }
    }
    Ok(builder)
}

#[cfg(test)]
pub(crate) fn clear_public_resolution_for_tests() {
    lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default)).clear();
}

#[cfg(test)]
pub(crate) fn public_resolution_refs(host: &str) -> Option<usize> {
    lock_recover(UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default))
        .get(&host_key(host))
        .map(|entry| entry.references)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[tokio::test]
    async fn guarded_transport_lookup_filters_private_addresses() {
        let local = lookup_guarded_addresses("localhost", false)
            .await
            .expect("local lookup");
        assert!(local.iter().any(|address| address.ip().is_loopback()));
        assert!(
            lookup_guarded_addresses("localhost", true).await.is_err(),
            "a public-only lookup must refuse a loopback answer"
        );
    }

    #[test]
    fn redirect_refusal_reasons_are_explicit_variants() {
        assert!(
            RedirectRefusal::Downgrade
                .message()
                .contains("HTTPS downgrade")
        );
        assert!(RedirectRefusal::PrivateBounce.message().contains("private"));
        assert!(
            RedirectRefusal::UnregisteredHost
                .message()
                .contains("not registered")
        );
    }

    #[test]
    fn proxy_refusal_message_names_the_download_target() {
        let message = guarded_proxy_refusal_message("download.example");
        assert!(message.contains("download.example"), "{message}");
        assert!(!message.contains("another-download.example"), "{message}");
    }

    #[test]
    fn loopback_bypass_is_kept_when_gnome_ignore_hosts_are_set() {
        assert_eq!(merge_loopback_bypass(""), LOOPBACK_BYPASS);
        assert_eq!(
            merge_loopback_bypass("corp.example,localhost,proxy.lan"),
            "localhost,127.0.0.1,::1,corp.example,proxy.lan"
        );
    }

    #[test]
    fn system_proxy_keeps_loopback_bypass_with_gnome_ignore_hosts() {
        use gtk4::gio::prelude::SettingsExt as _;
        // Reuse the in-memory backend harness, then open the desktop proxy schema.
        let _harness = proxy_test_settings();
        let Some(source) = gtk4::gio::SettingsSchemaSource::default() else {
            return;
        };
        if source.lookup("org.gnome.system.proxy", true).is_none() {
            eprintln!("SKIP: org.gnome.system.proxy schema is not installed");
            return;
        }
        let s = gtk4::gio::Settings::new("org.gnome.system.proxy");
        let http = s.child("http");
        s.set_string("mode", "manual").unwrap();
        s.set_boolean("use-same-proxy", true).unwrap();
        http.set_string("host", "proxy.example").unwrap();
        http.set_int("port", 8080).unwrap();
        // A non-empty ignore list is what used to replace the loopback bypass.
        // Set it explicitly: a distro default that already contains a loopback
        // entry would let this test pass on the old replace behavior.
        s.set_strv("ignore-hosts", ["corp.example"]).unwrap();
        let proxy = system_proxy().expect("manual system proxy with a valid HTTP leg");
        let entries: Vec<&str> = proxy.no_proxy_env.split(',').collect();
        for expected in ["localhost", "127.0.0.1", "::1"] {
            assert!(
                entries.contains(&expected),
                "missing {expected} in {}",
                proxy.no_proxy_env
            );
        }
        s.set_string("mode", "none").unwrap();
        http.reset("host");
        http.reset("port");
        s.reset("use-same-proxy");
        s.reset("ignore-hosts");
    }

    #[test]
    fn private_ip_classification_matches_host_check() {
        for a in ["127.0.0.1", "10.1.2.3", "::1", "::ffff:10.0.0.1", "fd00::1"] {
            assert!(is_private_ip(a.parse().unwrap()), "private: {a}");
        }
        for a in ["8.8.8.8", "2606:4700:4700::1111", "::ffff:8.8.8.8"] {
            assert!(!is_private_ip(a.parse().unwrap()), "public: {a}");
        }
    }

    #[test]
    fn retain_public_drops_private_answers_only() {
        let kept = retain_public(vec![sa("127.0.0.1:0"), sa("8.8.8.8:0"), sa("[fd00::1]:0")]);
        assert_eq!(kept, vec![sa("8.8.8.8:0")]);
        assert!(retain_public(vec![sa("192.168.1.5:0")]).is_empty());
    }

    #[test]
    fn public_resolution_marks_only_public_destinations() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut set = lock_recover(cache);
            std::mem::take(&mut *set)
        };
        assert!(require_public_resolution("Marked-Name.EXAMPLE."));
        assert!(is_untrusted_handoff_host("marked-name.example"));
        // Public literals are recorded so extractor subprocesses can guard
        // the wider request tree, even though the literal itself cannot rebind.
        assert!(require_public_resolution("8.8.8.8"));
        assert!(is_untrusted_handoff_host("8.8.8.8"));
        for h in ["127.0.0.1", "[::1]", "localhost", "printer.local", "nas"] {
            assert!(!require_public_resolution(h), "must reject {h}");
            assert!(!is_untrusted_handoff_host(h), "must not mark {h}");
        }
        assert!(!is_untrusted_handoff_host("never-marked.example"));
        *lock_recover(cache) = previous;
    }

    #[test]
    fn proxy_url_brackets_bare_ipv6_hosts() {
        assert_eq!(proxy_url("http", "::1", 9050), "http://[::1]:9050");
        assert_eq!(proxy_url("socks5h", "[::1]", 9050), "socks5h://[::1]:9050");
        assert_eq!(
            proxy_url("http", "example.com", 8080),
            "http://example.com:8080"
        );
        assert_eq!(
            proxy_url("http", "localhost", 3128),
            "http://localhost:3128"
        );
    }

    #[test]
    fn same_host_redirects_still_register_dns_filter() {
        // Same-host: register (Connection: close can force a
        // rebindable re-resolution). A public name from a private
        // origin also registers (it can still rebind); only
        // private-literal targets keep the LAN allowance.
        assert!(redirect_needs_dns_filter(false));
        assert!(!redirect_needs_dns_filter(true));
    }

    #[test]
    fn redirect_dns_policy_does_not_mark_user_queue_rows_as_untrusted() {
        let policy = public_dns_policy();
        assert!(require_public_dns_filter(&policy, "redirect-only.example"));
        assert!(requires_public_dns_filter("redirect-only.example", &policy));
        assert!(!is_untrusted_handoff_host("redirect-only.example"));
    }

    #[test]
    fn public_destination_check_is_pure_and_rejects_local_hosts() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut hosts = lock_recover(cache);
            std::mem::take(&mut *hosts)
        };
        assert!(is_public_destination_host("cdn.example.test"));
        assert!(is_public_destination_host("8.8.8.8"));
        for host in [
            "127.0.0.1",
            "[::1]",
            "localhost",
            "printer.local",
            "nas",
            "",
        ] {
            assert!(!is_public_destination_host(host), "must reject {host}");
        }
        assert!(
            lock_recover(cache).is_empty(),
            "pure validation must not register hosts"
        );
        *lock_recover(cache) = previous;
    }

    #[test]
    fn leases_keep_hosts_registered_until_the_last_clone_is_dropped() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut hosts = lock_recover(cache);
            std::mem::take(&mut *hosts)
        };

        let lease = acquire_public_resolution("lease.example").expect("public host lease");
        let clone = Arc::clone(&lease);
        assert!(is_untrusted_handoff_host("lease.example"));
        assert_eq!(public_resolution_refs("lease.example"), Some(1));
        drop(lease);
        assert!(is_untrusted_handoff_host("lease.example"));
        drop(clone);
        assert!(!is_untrusted_handoff_host("lease.example"));

        *lock_recover(cache) = previous;
    }

    #[test]
    fn cloned_set_leases_keep_hosts_registered_after_the_owner_drops() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut hosts = lock_recover(cache);
            std::mem::take(&mut *hosts)
        };

        let mut owner = PublicResolutionSet::default();
        let lease =
            acquire_public_resolution("background-count.example").expect("public host lease");
        owner.insert(lease.host().to_string(), lease);
        let background = owner.lease_guard();

        drop(owner);
        assert!(
            is_untrusted_handoff_host("background-count.example"),
            "background work keeps the policy after its UI owner closes"
        );
        drop(background);
        assert!(
            !is_untrusted_handoff_host("background-count.example"),
            "the policy is released when the final background owner completes"
        );

        *lock_recover(cache) = previous;
    }

    #[test]
    fn expired_unreferenced_hosts_are_reclaimed_before_cap_check() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut hosts = lock_recover(cache);
            std::mem::take(&mut *hosts)
        };
        lock_recover(cache).insert(
            "stale.example".to_string(),
            HandoffHostEntry {
                references: 0,
                last_seen: Instant::now() - UNREFERENCED_HANDOFF_HOST_TTL - Duration::from_secs(1),
            },
        );
        assert!(require_public_resolution("fresh.example"));
        assert!(!is_untrusted_handoff_host("stale.example"));
        assert!(is_untrusted_handoff_host("fresh.example"));
        *lock_recover(cache) = previous;
    }

    #[test]
    fn untrusted_policy_is_exact_and_children_are_registered_explicitly() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut set = lock_recover(cache);
            std::mem::take(&mut *set)
        };
        assert!(require_public_resolution("www.example.com"));
        assert!(is_untrusted_handoff_host("www.example.com"));
        assert!(!is_untrusted_handoff_host("example.com"));
        assert!(!is_untrusted_handoff_host("cdn.www.example.com"));
        let mut children = PublicResolutionSet::default();
        children
            .inherit(
                "https://www.example.com/list",
                "https://example.com/video.mp4",
            )
            .expect("cross-origin collection child should be leased");
        assert!(is_untrusted_handoff_host("example.com"));
        drop(children);
        assert!(!is_untrusted_handoff_host("example.com"));
        assert!(!is_untrusted_handoff_host("other-example.com"));
        *lock_recover(cache) = previous;
    }

    #[test]
    fn resolution_set_contains_uses_the_normalized_insert_key() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = std::mem::take(&mut *lock_recover(cache));

        let mut hosts = PublicResolutionSet::default();
        let lease = acquire_public_resolution("Mixed.Example.").expect("public host lease");
        hosts.insert(lease.host().to_string(), lease);
        assert!(
            hosts.contains("mixed.example"),
            "contains must normalize like insert"
        );
        assert!(hosts.contains("MIXED.EXAMPLE."));
        assert!(!hosts.contains("other.example"));

        drop(hosts);
        *lock_recover(cache) = previous;
    }

    #[test]
    fn collection_host_limit_is_shared_and_counts_only_accepted_hosts() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut set = lock_recover(cache);
            std::mem::take(&mut *set)
        };
        assert!(require_public_resolution("collection-limit.example"));
        let mut seen = PublicResolutionSet::default();
        for i in 0..MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION {
            seen.inherit(
                "https://collection-limit.example/list",
                &format!("https://child-{i}.example/video"),
            )
            .expect("each host below the limit should be accepted");
        }
        assert_eq!(seen.len(), MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION);
        assert_eq!(
            seen.inherit(
                "https://collection-limit.example/list",
                "https://too-many.example/video",
            ),
            Err(CollectionHostError::TooManyDistinctHosts)
        );
        assert!(!is_untrusted_handoff_host("too-many.example"));
        // Repeated hosts remain allowed after the limit; they do not consume
        // another slot or become unguarded.
        seen.inherit(
            "https://collection-limit.example/list",
            "https://child-0.example/another-video",
        )
        .expect("an already-counted host should remain accepted");
        assert_eq!(seen.len(), MAX_GUARDED_CHILD_HOSTS_PER_COLLECTION);
        assert!(is_untrusted_handoff_host("child-0.example"));
        drop(seen);
        assert!(!is_untrusted_handoff_host("child-0.example"));
        assert!(is_untrusted_handoff_host("collection-limit.example"));
        *lock_recover(cache) = previous;
    }

    #[test]
    fn primary_and_headerless_clients_share_redirect_dns_filter_state() {
        let ((_, primary), (_, fallback)) = guarded_network_policy_pair();
        let redirected_host = "redirected-resource.example.test";

        assert!(
            require_public_dns_filter(&primary.public_dns_hosts, redirected_host),
            "a cross-host redirect must register its destination on the primary client"
        );
        let fallback_public_only =
            requires_public_dns_filter(redirected_host, &fallback.public_dns_hosts);
        assert!(
            fallback_public_only,
            "the headerless fallback must retain the primary client's redirect-host policy"
        );
        assert!(
            filter_public_addresses(
                redirected_host,
                fallback_public_only,
                vec![sa("127.0.0.1:0")]
            )
            .is_err(),
            "the fallback resolver must reject a redirect host that rebinds to loopback"
        );
    }

    #[test]
    fn redirect_dns_policy_cap_is_scoped_to_one_client() {
        let first = public_dns_policy();
        for i in 0..PUBLIC_DNS_HOSTS_CAP {
            assert!(require_public_dns_filter(
                &first,
                &format!("redirect-{i}.example")
            ));
        }
        assert!(!require_public_dns_filter(
            &first,
            "redirect-overflow.example"
        ));
        assert!(requires_public_dns_filter("redirect-0.example", &first));

        let next = public_dns_policy();
        assert!(require_public_dns_filter(
            &next,
            "redirect-overflow.example"
        ));
        assert!(!requires_public_dns_filter(
            "redirect-overflow.example",
            &first
        ));
        assert!(requires_public_dns_filter(
            "redirect-overflow.example",
            &next
        ));
    }

    #[test]
    fn untrusted_collection_policy_is_inherited_by_queued_children() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut set = lock_recover(cache);
            std::mem::take(&mut *set)
        };
        assert!(require_public_resolution("collection.example"));
        let mut children = PublicResolutionSet::default();
        children
            .inherit(
                "https://collection.example/list",
                "https://cdn.example/video.mp4",
            )
            .expect("public child host should be leased");
        assert!(is_untrusted_handoff_host("cdn.example"));
        assert_eq!(
            children.inherit("https://collection.example/list", "http://127.0.0.1/admin",),
            Err(CollectionHostError::UnsafeDestination)
        );
        drop(children);
        assert!(!is_untrusted_handoff_host("cdn.example"));
        *lock_recover(cache) = previous;
    }

    #[test]
    fn ordinary_manifest_child_loopback_is_refused_unless_parent_is_loopback() {
        let mut children = PublicResolutionSet::default();
        assert_eq!(
            children.inherit(
                "https://ordinary.example/list.m3u8",
                "http://127.0.0.1:9/segment.ts",
            ),
            Err(CollectionHostError::UnsafeDestination)
        );
        assert_eq!(
            children.inherit(
                "https://ordinary.example/list.m3u8",
                "http://localhost/segment.ts",
            ),
            Err(CollectionHostError::UnsafeDestination)
        );
        assert_eq!(
            children.inherit(
                "https://ordinary.example/list.m3u8",
                "http://0.0.0.0:9/segment.ts",
            ),
            Err(CollectionHostError::UnsafeDestination),
            "unspecified-address children are loopback too"
        );
        // LAN-private children of an ordinary parent stay allowed: only
        // loopback (this machine) is special.
        children
            .inherit(
                "https://ordinary.example/list.m3u8",
                "http://192.168.1.5/segment.ts",
            )
            .expect("LAN child of an ordinary parent is allowed");
        // A loopback parent the user opened may list loopback children.
        children
            .inherit(
                "http://127.0.0.1:8080/list.m3u8",
                "http://127.0.0.1:8080/segment.ts",
            )
            .expect("loopback child of a loopback parent is allowed");
    }

    #[test]
    fn public_resolution_cap_fails_closed() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut set = lock_recover(cache);
            std::mem::take(&mut *set)
        };
        for i in 0..UNTRUSTED_HANDOFF_HOSTS_CAP {
            let host = format!("test-{i}.example");
            assert!(require_public_resolution(&host));
            retain_public_resolution(&host);
        }
        assert!(is_untrusted_handoff_host("test-0.example"));
        let mut children = PublicResolutionSet::default();
        assert_eq!(
            children.inherit(
                "https://test-0.example/list",
                "https://overflow.example/video",
            ),
            Err(CollectionHostError::PolicyCapReached)
        );
        assert!(!require_public_resolution("overflow.example"));
        assert!(
            is_untrusted_handoff_host("test-0.example"),
            "an active row's policy must survive cap pressure"
        );
        // Releasing the final owner frees the host slot without evicting any
        // still-active registration.
        release_public_resolution("test-0.example");
        assert!(!is_untrusted_handoff_host("test-0.example"));
        assert!(require_public_resolution("overflow.example"));
        *lock_recover(cache) = previous;
    }

    #[test]
    fn releasing_the_last_row_reclaims_its_host_registration() {
        let _test_lock = lock_untrusted_handoff_policy_for_test();
        let cache = UNTRUSTED_HANDOFF_HOSTS.get_or_init(Default::default);
        let previous = {
            let mut set = lock_recover(cache);
            std::mem::take(&mut *set)
        };
        assert!(require_public_resolution("idle.example"));
        retain_public_resolution("idle.example");
        release_public_resolution("idle.example");
        assert!(!is_untrusted_handoff_host("idle.example"));
        // A second release is harmless and cannot wrap the reference count.
        release_public_resolution("idle.example");
        assert!(!is_untrusted_handoff_host("idle.example"));
        *lock_recover(cache) = previous;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lookup_blocks_private_answer_only_when_required() {
        // `localhost` resolves to loopback via the hosts file: no network needed.
        let err = lookup_filtered("localhost", true).await.unwrap_err();
        assert!(err.contains("refusing to connect"), "{err}");
        let ok = lookup_filtered("localhost", false).await.unwrap();
        assert!(!ok.is_empty() && ok.iter().all(|a| a.ip().is_loopback()));
    }

    #[test]
    fn loopback_hosts_classify_separately_from_lan_private() {
        for h in [
            "127.0.0.1",
            "127.5.0.9",
            "::1",
            "[::1]",
            "localhost",
            "dev.localhost",
            "::ffff:127.0.0.1",
            "::ffff:7f00:1",
            "::7f00:1",
            "64:ff9b::7f00:1",
            // Unspecified addresses connect to the local host on Linux.
            "0.0.0.0",
            "0.1.2.3",
            "::",
            "[::]",
            "::ffff:0.0.0.0",
            "::ffff:0:0",
        ] {
            assert!(is_loopback_host(h), "loopback: {h}");
        }
        for h in [
            "192.168.1.5",
            "10.0.0.8",
            "8.8.8.8",
            "::ffff:808:808",
            "2001:4860:4860::8888",
            "[fe80::1]",
            "nas.local",
        ] {
            assert!(!is_loopback_host(h), "not loopback: {h}");
        }
    }

    #[test]
    fn local_or_private_host_classification() {
        // Loopback and private v4.
        for h in [
            "127.0.0.1",
            "127.1.2.3",
            "10.0.0.5",
            "172.16.4.9",
            "192.168.1.1",
            "169.254.10.20",
            "0.0.0.0",
            "100.64.0.1",  // CGNAT
            "100.127.9.9", // CGNAT
        ] {
            assert!(is_local_or_private_host(h), "private: {h}");
        }
        // Public v4, including CGNAT-adjacent ranges.
        for h in [
            "8.8.8.8",
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "93.184.216.34",
        ] {
            assert!(!is_local_or_private_host(h), "public: {h}");
        }
        for h in [
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.7",
            "224.0.0.1",
            "239.255.255.255",
        ] {
            assert!(is_local_or_private_host(h), "non-global: {h}");
        }
        for h in ["2001:db8::1", "2001:2::1", "2002::1", "3fff::1", "ff02::1"] {
            assert!(is_local_or_private_host(h), "non-global IPv6: {h}");
        }
        // v6: loopback, ULA, link-local, mapped v4.
        for h in [
            "::1",
            "[::1]",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:192.168.0.1",
        ] {
            assert!(is_local_or_private_host(h), "private v6: {h}");
        }
        assert!(
            !is_local_or_private_host("2606:4700:4700::1111"),
            "public v6"
        );
        assert!(
            !is_local_or_private_host("::ffff:8.8.8.8"),
            "mapped public v4"
        );
        // Embedded v4 (NAT64, IPv4-compatible), site-local, zone ids, newer v4 ranges.
        for h in [
            "64:ff9b::7f00:1",
            "64:ff9b::a00:1",
            "::127.0.0.1",
            "::7f00:1",
            "::808:808",
            "fec0::1",
            "fe80::1%eth0",
            "198.18.0.1",
            "198.19.255.255",
            "240.0.0.1",
            "255.255.255.255",
            "0.1.2.3",
        ] {
            assert!(is_local_or_private_host(h), "private (extended): {h}");
        }
        for h in ["64:ff9b::808:808", "198.20.0.1", "8.8.8.8"] {
            assert!(!is_local_or_private_host(h), "public (extended): {h}");
        }
        // Dotless names resolve locally; dotted public names do not.
        for h in ["router", "nas", "intranet"] {
            assert!(is_local_or_private_host(h), "dotless: {h}");
        }
        assert!(!is_local_or_private_host("example.com"));
        // Names: localhost family and mDNS/internal suffixes.
        for h in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "foo.localhost",
            "printer.local",
            "db.internal",
        ] {
            assert!(is_local_or_private_host(h), "local name: {h}");
        }
        // Public names, and lookalikes that must NOT match the suffix rules.
        for h in [
            "example.com",
            "example.local.evil.com",
            "localhost.evil.com",
        ] {
            assert!(!is_local_or_private_host(h), "public name: {h}");
        }
        // No DNS: a public name resolving to a private address is not caught.
        assert!(!is_local_or_private_host("internal.example.com"));
    }

    /// In-memory GSettings for proxy tests; the serial suite makes the
    /// process-global backend safe to mutate.
    fn proxy_test_settings() -> gtk4::gio::Settings {
        // SAFETY: single-threaded setup phase (cargo runs with --test-threads=1).
        unsafe {
            std::env::set_var("GSETTINGS_SCHEMA_DIR", env!("GRAB_SCHEMA_DIR"));
            std::env::set_var("GSETTINGS_BACKEND", "memory");
        }
        gtk4::gio::Settings::new(crate::APP_ID)
    }

    fn set_manual_proxy(s: &gtk4::gio::Settings, host: &str, port: i32) {
        use gtk4::gio::prelude::SettingsExt as _;
        s.set_string("proxy-mode", "manual").unwrap();
        s.set_string("proxy-type", "http").unwrap();
        s.set_string("proxy-host", host).unwrap();
        s.set_int("proxy-port", port).unwrap();
    }

    fn reset_proxy(s: &gtk4::gio::Settings) {
        use gtk4::gio::prelude::SettingsExt as _;
        s.set_string("proxy-mode", "system").unwrap();
    }

    #[test]
    fn tool_client_builder_proxied_fails_closed_on_invalid_manual_proxy() {
        let s = proxy_test_settings();
        set_manual_proxy(&s, "not a host!!", 8080);
        let err = super::tool_client_builder_proxied().unwrap_err();
        assert!(
            err.contains("invalid characters"),
            "must fail loudly, never go direct: {err}"
        );
        reset_proxy(&s);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tool_client_builder_proxied_routes_through_app_proxy() {
        // Fake HTTP proxy: records the absolute-form request line, then
        // answers with a canned body. A direct fetch would fail DNS on
        // example.invalid; reaching the proxy proves the app proxy was applied.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_clone = seen.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            use tokio::io::AsyncReadExt as _;
            use tokio::io::AsyncWriteExt as _;
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            *seen_clone.lock().unwrap() = request.lines().next().unwrap_or("").to_string();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nproxied")
                .await
                .unwrap();
        });

        let s = proxy_test_settings();
        set_manual_proxy(&s, "127.0.0.1", proxy_port as i32);
        let client = super::tool_client_builder_proxied()
            .expect("valid manual proxy")
            .build()
            .expect("client builds");
        let body = client
            .get("http://example.invalid/")
            .send()
            .await
            .expect("proxy answers")
            .text()
            .await
            .expect("body");
        assert_eq!(body, "proxied");
        let request_line = seen.lock().unwrap().clone();
        assert!(
            request_line.starts_with("GET http://example.invalid/"),
            "proxy must see absolute-form URI, got: {request_line}"
        );
        reset_proxy(&s);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn guarded_resolver_rejects_private_dns_answers_before_connecting() {
        use tokio::time::{Duration, timeout};

        let _policy = isolate_untrusted_handoff_policy_for_test();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind resolver test listener");
        let port = listener
            .local_addr()
            .expect("read resolver test port")
            .port();
        let host = "manifest-rebinding.example.test";
        assert!(require_public_resolution(host));

        let (client, dns_override_hits) = http_client_for_with_dns_overrides_for_test(
            None,
            std::collections::HashMap::from([(
                host.to_string(),
                vec![
                    format!("127.0.0.1:{port}")
                        .parse()
                        .expect("loopback socket address"),
                ],
            )]),
        )
        .expect("build guarded client with deterministic DNS");

        let mut request = tokio::spawn(async move {
            client
                .get(format!("http://{host}:{port}/master.m3u8"))
                .send()
                .await
        });
        match timeout(Duration::from_millis(300), listener.accept()).await {
            Ok(Ok((socket, _))) => {
                drop(socket);
                request.abort();
                panic!("the guarded client connected to a private DNS answer");
            }
            Ok(Err(error)) => {
                request.abort();
                panic!("the resolver fixture failed to accept: {error}");
            }
            Err(_) => {}
        }
        let result = match timeout(Duration::from_secs(2), &mut request).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => panic!("guarded request task failed: {error}"),
            Err(_) => {
                request.abort();
                panic!("guarded request did not finish after DNS rejection");
            }
        };
        assert!(dns_override_hits.load(Ordering::Relaxed));
        assert!(result.is_err(), "private DNS answer must be rejected");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn redirect_target_dns_is_filtered_by_the_same_client_resolver() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::time::{Duration, timeout};

        let _policy = isolate_untrusted_handoff_policy_for_test();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind redirect test listener");
        let port = listener
            .local_addr()
            .expect("read redirect test port")
            .port();
        let target_host = "redirect-rebinding.example.test";
        let (client, dns_override_hits) = http_client_for_with_dns_overrides_for_test(
            None,
            std::collections::HashMap::from([(
                target_host.to_string(),
                vec![
                    format!("127.0.0.1:{port}")
                        .parse()
                        .expect("loopback socket address"),
                ],
            )]),
        )
        .expect("build guarded client with deterministic DNS");

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept initial request");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read initial request");
                assert_ne!(read, 0, "initial request ended before its headers");
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                assert!(
                    request.len() <= 16 * 1024,
                    "request headers exceeded test limit"
                );
            }
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_host}:{port}/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write redirect response");
            drop(socket);

            timeout(Duration::from_secs(1), listener.accept())
                .await
                .is_err()
        });

        let result = client
            .get(format!("http://127.0.0.1:{port}/start"))
            .send()
            .await;
        assert!(
            result.is_err(),
            "redirect target resolving to loopback must be rejected"
        );
        assert!(
            server.await.expect("redirect fixture task"),
            "the redirected request must be rejected before a second socket is opened"
        );
        assert!(dns_override_hits.load(Ordering::Relaxed));
    }

    #[test]
    fn redirect_refusal_variants_name_the_policy_that_stopped_the_hop() {
        assert!(
            RedirectRefusal::Downgrade
                .message()
                .contains("HTTPS downgrade")
        );
        assert!(RedirectRefusal::PrivateBounce.message().contains("private"));
        assert!(
            RedirectRefusal::UnregisteredHost
                .message()
                .contains("not registered")
        );
    }

    #[test]
    fn guarded_proxy_refusal_names_the_current_download_target() {
        let lease = acquire_public_resolution("unrelated-download.example")
            .expect("register a public-only host");
        let proxy = ResolvedProxy {
            proxies: vec![reqwest::Proxy::http("http://127.0.0.1:9050").expect("valid proxy")],
            cli_url: "http://127.0.0.1:9050".to_string(),
            no_proxy_env: "localhost".to_string(),
        };
        let error = guarded_proxy_refusal(Some(&proxy), "https://download.example/video.mp4")
            .expect_err("a proxy on a guarded client must fail closed");
        assert!(error.contains("download.example"), "{error}");
        assert!(!error.contains("unrelated-download.example"), "{error}");
        drop(lease);
    }

    #[test]
    fn guarded_client_refuses_proxy_with_registered_public_hosts() {
        let lease = acquire_public_resolution("guarded-proxy.example")
            .expect("register a public-only host");
        let proxy = ResolvedProxy {
            proxies: vec![reqwest::Proxy::http("http://127.0.0.1:9050").expect("valid proxy")],
            cli_url: "http://127.0.0.1:9050".to_string(),
            no_proxy_env: "localhost".to_string(),
        };
        assert!(
            guarded_proxy_refusal(Some(&proxy), "https://download.example/video.mp4").is_err(),
            "a proxy on a guarded client must fail closed while public-only hosts are registered"
        );
        assert!(
            guarded_proxy_refusal(None, "https://download.example/video.mp4").is_ok(),
            "direct clients keep GuardedResolver filtering"
        );
        drop(lease);
    }

    #[test]
    fn manual_redirect_policy_client_refuses_proxy_during_extension_handoff() {
        let lease = acquire_public_resolution("manual-redirect-handoff.example")
            .expect("register an extension handoff host");
        let proxy = ResolvedProxy {
            proxies: vec![reqwest::Proxy::http("http://127.0.0.1:9050").expect("valid proxy")],
            cli_url: "http://127.0.0.1:9050".to_string(),
            no_proxy_env: "localhost".to_string(),
        };
        let error = http_client_and_policy_for_manual_redirects(
            Some(&proxy),
            "https://manual-redirect-download.example/video.mp4",
        )
        .err()
        .expect("manual-redirect direct download must fail closed with a proxy");
        assert!(
            error.contains("manual-redirect-download.example"),
            "{error}"
        );
        drop(lease);
    }

    #[test]
    fn jar_manual_redirect_policy_client_refuses_proxy_during_extension_handoff() {
        let lease = acquire_public_resolution("jar-manual-redirect-handoff.example")
            .expect("register an extension handoff host");
        let proxy = ResolvedProxy {
            proxies: vec![reqwest::Proxy::http("http://127.0.0.1:9050").expect("valid proxy")],
            cli_url: "http://127.0.0.1:9050".to_string(),
            no_proxy_env: "localhost".to_string(),
        };
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let error = http_client_and_policy_with_jar(
            Some(&proxy),
            jar,
            "https://jar-manual-redirect-download.example/video.mp4",
        )
        .err()
        .expect("jar-backed manual-redirect direct download must fail closed with a proxy");
        assert!(
            error.contains("jar-manual-redirect-download.example"),
            "{error}"
        );
        drop(lease);
    }
}
