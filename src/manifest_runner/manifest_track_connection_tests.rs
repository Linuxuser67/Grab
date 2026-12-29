use super::*;

#[test]
fn split_track_connection_budget_is_positive_and_bounded() {
    for configured in 2..=MAX_RESOURCE_CONNECTIONS {
        let (video, audio) = split_manifest_track_connections(configured);
        assert!(video >= 1);
        assert!(audio >= 1);
        assert_eq!(video + audio, configured);
    }

    assert_eq!(
        split_manifest_track_connections(MAX_RESOURCE_CONNECTIONS + 1),
        (MAX_RESOURCE_CONNECTIONS / 2, MAX_RESOURCE_CONNECTIONS / 2)
    );
}
