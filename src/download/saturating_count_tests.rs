use super::saturating_u32;

#[test]
fn count_conversion_saturates_without_truncating() {
    assert_eq!(saturating_u32(0), 0);
    assert_eq!(saturating_u32(42), 42);
    assert_eq!(saturating_u32(usize::MAX), u32::MAX);
}
