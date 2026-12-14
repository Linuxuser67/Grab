//! Resolved proxy shared by HTTP, yt-dlp spawns, and torrent sessions.
//! Also home of leaf cookie-domain helpers used by both intake sites.

/// Proxy for one attempt: reqwest interceptors plus CLI form for yt-dlp spawns.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedProxy {
    pub(crate) proxies: Vec<reqwest::Proxy>,
    /// Single URL for `--proxy` (SOCKS always remote-resolving).
    pub cli_url: String,
    /// Comma list for NO_PROXY env on yt-dlp spawns.
    pub no_proxy_env: String,
}

/// Whether `domain` is itself a public suffix (a cookie scoped to it
/// would be served to every host under that suffix). Leading dots are
/// registry noise. Unlisted single-label hosts (localhost, intranet
/// names) fall under the prevailing `*` rule and are hosts, not suffixes.
pub(crate) fn is_public_suffix_domain(domain: &str) -> bool {
    let undotted = domain.trim_start_matches('.');
    let Some(suffix) = psl::suffix(undotted.as_bytes()) else {
        return false;
    };
    // Only explicitly listed suffixes count: unlisted single labels are
    // suffixes by prevailing-rule fiat even though they are hosts.
    suffix.is_known()
        && psl::suffix_str(undotted).is_some_and(|known| known.eq_ignore_ascii_case(undotted))
}

impl ResolvedProxy {
    /// SOCKS5 URL for torrents: `socks5h://` normalizes to `socks5://` (librqbit demands it); peers arrive as IPs so nothing leaks, HTTP(S) yields `None` (no CONNECT path; torrent planning fails closed on it).
    pub fn torrent_socks_url(&self) -> Option<String> {
        let rest = self
            .cli_url
            .strip_prefix("socks5h://")
            .or_else(|| self.cli_url.strip_prefix("socks5://"))?;
        Some(format!("socks5://{rest}"))
    }
}
