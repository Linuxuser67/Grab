use super::*;

#[test]
fn staged_resource_size_validation_covers_bounds_ranges_and_keys() {
    assert!(staged_resource_size_ok(1, None, false));
    assert!(!staged_resource_size_ok(0, None, false));
    assert!(!staged_resource_size_ok(
        MAX_RESOURCE_BYTES + 1,
        None,
        false
    ));

    let range = ManifestByteRange {
        offset: 16,
        length: 32,
    };
    assert!(staged_resource_size_ok(32, Some(range), false));
    assert!(!staged_resource_size_ok(31, Some(range), false));

    assert!(staged_resource_size_ok(16, None, true));
    assert!(!staged_resource_size_ok(15, None, true));
}
