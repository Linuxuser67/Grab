use super::{probe_cookie_identity, probe_json_key};
use crate::referrer::SourceIdentity;

#[test]
fn cookie_probe_identity_uses_a_128_bit_digest_suffix() {
    let suffix = super::cookie_identity_suffix(b"stable test cookie export");
    let digest = suffix.strip_prefix("#cookies:").expect("cookie digest");
    assert_eq!(
        digest.len(),
        32,
        "cache identity should retain 128 digest bits"
    );
}

#[tokio::test]
async fn probe_cookie_identity_refuses_bare_browser_profile() {
    assert_eq!(
        probe_cookie_identity("brave", "https://example.com/watch").await,
        None,
        "a bare browser profile cannot be content-bound"
    );
    assert_eq!(
        probe_cookie_identity("none", "https://example.com/watch").await,
        Some(String::new())
    );
}

#[test]
fn probe_json_key_uses_the_same_origin_identity_as_downloads() {
    let page = "https://media.example.test/watch?id=42".to_string();
    let first = probe_json_key(
        page.clone(),
        "none".to_string(),
        None,
        Some("https://source.example.test/watch/private?token=one#player"),
    );
    let same_origin = probe_json_key(
        page.clone(),
        "none".to_string(),
        None,
        Some("https://source.example.test/other/path?token=two#other"),
    );
    let different_origin = probe_json_key(
        page.clone(),
        "none".to_string(),
        None,
        Some("https://other.example.test/watch?token=one"),
    );
    let no_source = probe_json_key(page.clone(), "none".to_string(), None, None);
    let invalid_source =
        probe_json_key(page, "none".to_string(), None, Some("file:///etc/passwd"));

    assert_eq!(
        first, same_origin,
        "source page paths and queries do not change the forwarded origin"
    );
    assert_ne!(
        first, different_origin,
        "different source origins must not share JSON"
    );
    assert_ne!(
        first, no_source,
        "a source-bound probe must not match an unbound download"
    );
    assert_eq!(no_source.3, SourceIdentity::Absent);
    assert_eq!(invalid_source.3, SourceIdentity::Invalid);
    assert_ne!(
        invalid_source, no_source,
        "an invalid source must not be treated as an absent source"
    );
}
