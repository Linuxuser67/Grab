use super::manifest_subtitle_language;

#[test]
fn only_safe_bounded_language_tags_are_used_in_sidecar_names() {
    assert_eq!(manifest_subtitle_language(Some("en-US")), "en-US");
    assert_eq!(manifest_subtitle_language(Some("")), "und");
    assert_eq!(manifest_subtitle_language(Some("../ar")), "und");
    assert_eq!(manifest_subtitle_language(None), "und");
}
