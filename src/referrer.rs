//! Canonical source-page identity shared by request metadata and preview caches.

use sha2::{Digest, Sha256};

const MAX_SOURCE_URL_LEN: usize = 2048;

/// The source page and the exact request target that gives it meaning.
///
/// Keeping both URLs in one named value prevents callers from swapping two
/// string parameters or supplying a source without a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RefererContext<'a> {
    pub(crate) source: &'a str,
    pub(crate) target: &'a str,
}

/// Parse a bounded, credential-free HTTP(S) source-page URL.
///
/// Fragments do not participate in HTTP requests. Keeping validation here
/// ensures handoffs, request headers, and cache identities agree.
pub(crate) fn parse_source(raw: &str) -> Option<url::Url> {
    if raw.len() > MAX_SOURCE_URL_LEN {
        return None;
    }
    let mut source = url::Url::parse(raw.trim()).ok()?;
    if !matches!(source.scheme(), "http" | "https")
        || source.host_str().is_none()
        || !source.username().is_empty()
        || source.password().is_some()
    {
        return None;
    }
    source.set_fragment(None);
    Some(source)
}

/// Return the source origin without its path, query, or fragment.
pub(crate) fn origin_only(raw: &str) -> Option<String> {
    let mut source = parse_source(raw)?;
    source.set_path("/");
    source.set_query(None);
    source.set_fragment(None);
    Some(source.to_string())
}

/// The validated source-page headers for one HTTP request context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceHeaders {
    /// Origin-only Referer, serialized with the HTTP URL's trailing slash.
    pub(crate) referer: String,
    /// WHATWG ASCII-serialized Origin, without a trailing slash.
    pub(crate) origin: String,
}

/// Whether the source context may be disclosed to the target request.
fn source_can_be_disclosed(source: &url::Url, target: &url::Url) -> bool {
    matches!(target.scheme(), "http" | "https")
        && !(source.scheme() == "https" && target.scheme() == "http")
}

/// Derive the Referer and Origin headers together under one validation policy.
///
/// The pair intentionally remains available for same-origin media URLs as
/// well as cross-origin URLs: child resources and redirects may be served by
/// a CDN even when the initial page or manifest shares the source origin.
#[must_use]
pub(crate) fn source_headers(context: Option<RefererContext<'_>>) -> Option<SourceHeaders> {
    let RefererContext { source, target } = context?;
    let mut source = parse_source(source)?;
    let target = url::Url::parse(target).ok()?;
    if !source_can_be_disclosed(&source, &target) {
        return None;
    }

    let origin = source.origin();
    if !origin.is_tuple() {
        return None;
    }
    source.set_path("/");
    source.set_query(None);

    Some(SourceHeaders {
        referer: source.to_string(),
        origin: origin.ascii_serialization(),
    })
}

/// Identity of the source context used by an outbound request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SourceIdentity {
    /// No source page was supplied.
    Absent,
    /// The canonical source origin used in the Referer header.
    Origin([u8; 32]),
    /// A supplied source page failed validation and must not share cache entries
    /// with an unbound request.
    Invalid,
}

/// Identify a source page by the validated origin used for outbound Referer headers.
#[must_use]
pub(crate) fn cache_identity(raw: Option<&str>) -> SourceIdentity {
    let Some(raw) = raw else {
        return SourceIdentity::Absent;
    };
    let Some(origin) = origin_only(raw) else {
        return SourceIdentity::Invalid;
    };
    SourceIdentity::Origin(Sha256::digest(origin.as_bytes()).into())
}

#[cfg(test)]
mod tests {
    use super::{
        RefererContext, SourceIdentity, cache_identity, origin_only, parse_source, source_headers,
    };

    #[test]
    fn parse_source_accepts_only_bounded_credential_free_http_urls() {
        assert_eq!(
            parse_source(" https://example.test/watch?id=one#player ")
                .expect("valid source URL")
                .as_str(),
            "https://example.test/watch?id=one"
        );
        assert!(parse_source("file:///etc/passwd").is_none());
        assert!(parse_source("javascript:alert(1)").is_none());
        assert!(parse_source("https://user:pass@example.test/watch").is_none());
        assert!(parse_source(&format!("https://example.test/{}", "x".repeat(2048))).is_none());
    }

    #[test]
    fn origin_only_removes_page_path_query_and_fragment() {
        assert_eq!(
            origin_only("https://example.test:8443/watch/private?token=secret#player"),
            Some("https://example.test:8443/".to_string())
        );
        assert_eq!(
            origin_only("http://example.test/path?token=secret"),
            Some("http://example.test/".to_string())
        );
        assert_eq!(origin_only("https://user:pass@example.test/watch"), None);
    }

    #[test]
    fn source_headers_suppress_secure_source_on_insecure_requests() {
        assert_eq!(
            source_headers(Some(RefererContext {
                source: "https://source.example.test/watch?token=secret",
                target: "http://media.example.test/video",
            })),
            None
        );
    }

    #[test]
    fn source_headers_preserve_source_context_for_same_and_cross_origin_targets() {
        let same_origin = source_headers(Some(RefererContext {
            source: "https://source.example.test/watch/private?token=secret#player",
            target: "https://source.example.test/media/file",
        }))
        .expect("same-origin media still uses source context");
        assert_eq!(same_origin.referer, "https://source.example.test/");
        assert_eq!(same_origin.origin, "https://source.example.test");

        let cross_origin = source_headers(Some(RefererContext {
            source: "https://source.example.test/watch/private?token=secret#player",
            target: "https://cdn.example.test/media/file",
        }))
        .expect("cross-origin media uses source context");
        assert_eq!(cross_origin, same_origin);
    }

    #[test]
    fn source_headers_serialize_ports_and_ipv6_without_page_data() {
        assert_eq!(
            source_headers(Some(RefererContext {
                source: "https://source.example.test:443/watch/private?token=secret#player",
                target: "https://cdn.example.test/master.m3u8",
            })),
            Some(super::SourceHeaders {
                referer: "https://source.example.test/".to_string(),
                origin: "https://source.example.test".to_string(),
            })
        );
        assert_eq!(
            source_headers(Some(RefererContext {
                source: "http://source.example.test:8080/watch",
                target: "http://cdn.example.test/master.m3u8",
            })),
            Some(super::SourceHeaders {
                referer: "http://source.example.test:8080/".to_string(),
                origin: "http://source.example.test:8080".to_string(),
            })
        );
        assert_eq!(
            source_headers(Some(RefererContext {
                source: "https://[2001:db8::1]:443/watch",
                target: "https://cdn.example.test/master.m3u8",
            }))
            .map(|headers| headers.origin),
            Some("https://[2001:db8::1]".to_string())
        );
    }

    #[test]
    fn source_headers_require_valid_http_context_and_prevent_downgrades() {
        assert_eq!(source_headers(None), None);
        for (source, target) in [
            (
                "https://source.example.test/watch",
                "http://cdn.example.test/file",
            ),
            ("https://source.example.test/watch", "file:///tmp/video"),
            (
                "https://source.example.test/watch",
                "ftp://cdn.example.test/file",
            ),
            ("file:///etc/passwd", "https://cdn.example.test/file"),
            (
                "https://user:pass@example.test/watch",
                "https://cdn.example.test/file",
            ),
        ] {
            assert_eq!(
                source_headers(Some(RefererContext { source, target })),
                None,
                "unsafe source/target pair must not produce a partial header pair"
            );
        }
        let upgraded = source_headers(Some(RefererContext {
            source: "http://source.example.test/watch?token=private",
            target: "https://cdn.example.test/file",
        }))
        .expect("HTTP source may be used for HTTPS target");
        assert_eq!(upgraded.origin, "http://source.example.test");
    }

    #[test]
    fn cache_identity_matches_the_canonical_request_origin() {
        let source = cache_identity(Some("https://example.test/watch?id=one#player"));
        assert!(matches!(source, SourceIdentity::Origin(_)));
        assert_eq!(
            source,
            cache_identity(Some("https://example.test/other/path?token=two#other"))
        );
        assert_ne!(
            source,
            cache_identity(Some("https://other.example.test/watch?id=one"))
        );
        assert_ne!(
            source,
            cache_identity(Some("http://example.test/watch?id=one"))
        );
        assert_eq!(SourceIdentity::Absent, cache_identity(None));
        assert_eq!(
            SourceIdentity::Invalid,
            cache_identity(Some("file:///etc/passwd"))
        );
        assert_eq!(
            SourceIdentity::Invalid,
            cache_identity(Some("https://user:pass@example.test/watch"))
        );
        assert_eq!(
            SourceIdentity::Invalid,
            cache_identity(Some(&"x".repeat(2049)))
        );
    }
}
