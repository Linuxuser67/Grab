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

/// Validate the source page and target URL pair shared by every
/// source-context header decision.
///
/// A secure source must not be disclosed in an insecure HTTP request, and a
/// canvas without an HTTP(S) target cannot carry a source header at all.
fn validated_pair(context: Option<RefererContext<'_>>) -> Option<(url::Url, url::Url)> {
    let RefererContext { source, target } = context?;
    let source = parse_source(source)?;
    let target = url::Url::parse(target).ok()?;
    if !matches!(target.scheme(), "http" | "https")
        || (source.scheme() == "https" && target.scheme() == "http")
    {
        return None;
    }
    Some((source, target))
}

/// Return the source origin only when it is safe for the target request.
///
/// A secure source must not be disclosed in an insecure HTTP request. Requiring
/// an explicit HTTP(S) target also prevents callers without request context
/// from accidentally attaching a Referer to an unrelated URL.
pub(crate) fn origin_for_target(context: Option<RefererContext<'_>>) -> Option<String> {
    let (mut source, _) = validated_pair(context)?;
    source.set_path("/");
    source.set_query(None);
    Some(source.to_string())
}

/// Return the WHATWG-serialized source origin for an HTTP Origin header.
///
/// Unlike a Referer value, an Origin value has no trailing slash and never
/// includes the source page's path, query, or fragment. It is omitted when
/// the target is not HTTP(S), or when it would disclose a secure source to an
/// insecure target.
pub(crate) fn http_origin_for_target(context: Option<RefererContext<'_>>) -> Option<String> {
    let (source, target) = validated_pair(context)?;

    let source_origin = source.origin();
    if source_origin == target.origin() {
        return None;
    }
    source_origin
        .is_tuple()
        .then(|| source_origin.ascii_serialization())
}

/// Return the source Origin used by yt-dlp's extractor request context.
///
/// Suppressing Referer (`include_referer == false`) does **not** suppress the
/// Origin: a caller that also leaves Origin enabled still discloses the source
/// page's origin, which is why the two flags are separate inputs.
///
/// yt-dlp historically receives the source origin even when the extractor page
/// itself is same-origin. Keep that argv behavior separate from browser Fetch,
/// which omits Origin for same-origin subresources.
pub(crate) fn ytdlp_origin_for_target(context: Option<RefererContext<'_>>) -> Option<String> {
    let (source, _) = validated_pair(context)?;
    let origin = source.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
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
        RefererContext, SourceIdentity, cache_identity, http_origin_for_target, origin_for_target,
        origin_only, parse_source,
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
    fn origin_for_target_suppresses_secure_source_on_insecure_requests() {
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: "https://source.example.test/watch?token=secret",
                target: "http://media.example.test/video",
            })),
            None
        );
    }

    #[test]
    fn origin_for_target_keeps_only_origin_for_allowed_scheme_pairs() {
        let secure_source = "https://source.example.test/watch?token=secret";
        let insecure_source = "http://source.example.test/watch?token=secret";
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: secure_source,
                target: "https://media.example.test/video",
            })),
            Some("https://source.example.test/".to_string())
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: insecure_source,
                target: "http://media.example.test/video",
            })),
            Some("http://source.example.test/".to_string())
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: insecure_source,
                target: "https://media.example.test/video",
            })),
            Some("http://source.example.test/".to_string())
        );
        assert_eq!(origin_for_target(None), None);
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: secure_source,
                target: "file:///tmp/video",
            })),
            None
        );
        assert_eq!(
            origin_for_target(Some(RefererContext {
                source: secure_source,
                target: "ftp://media.example.test/video",
            })),
            None
        );
    }

    #[test]
    fn http_origin_uses_whatwg_ascii_serialization() {
        assert_eq!(
            http_origin_for_target(Some(RefererContext {
                source: "https://source.example.test:443/watch/private?token=secret#player",
                target: "https://cdn.example.test/master.m3u8",
            })),
            Some("https://source.example.test".to_string())
        );
        assert_eq!(
            http_origin_for_target(Some(RefererContext {
                source: "http://source.example.test:8080/watch",
                target: "http://cdn.example.test/master.m3u8",
            })),
            Some("http://source.example.test:8080".to_string())
        );
        assert_eq!(
            http_origin_for_target(Some(RefererContext {
                source: "https://[2001:db8::1]:443/watch",
                target: "https://cdn.example.test/master.m3u8",
            })),
            Some("https://[2001:db8::1]".to_string())
        );
    }

    #[test]
    fn http_origin_obeys_target_scheme_and_source_validation() {
        assert_eq!(http_origin_for_target(None), None);
        assert_eq!(
            http_origin_for_target(Some(RefererContext {
                source: "https://source.example.test/watch",
                target: "http://cdn.example.test/master.m3u8",
            })),
            None
        );
        assert_eq!(
            http_origin_for_target(Some(RefererContext {
                source: "http://source.example.test/watch",
                target: "https://cdn.example.test/master.m3u8",
            })),
            Some("http://source.example.test".to_string())
        );
        assert_eq!(
            http_origin_for_target(Some(RefererContext {
                source: "https://source.example.test/watch",
                target: "ftp://cdn.example.test/master.m3u8",
            })),
            None
        );
        assert_eq!(
            http_origin_for_target(Some(RefererContext {
                source: "file:///etc/passwd",
                target: "https://cdn.example.test/master.m3u8",
            })),
            None
        );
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
