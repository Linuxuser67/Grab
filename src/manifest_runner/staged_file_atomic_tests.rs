#[tokio::test]
async fn replace_publishes_new_contents_without_a_missing_target_window() {
    let directory = tempfile::tempdir().expect("create staging directory");
    let target = directory.path().join("local.m3u8");
    tokio::fs::write(&target, b"old playlist")
        .await
        .expect("write existing playlist");

    crate::staged_file::write_staged_file_atomic(
        directory.path(),
        "local.m3u8.part",
        "local.m3u8",
        b"new playlist",
        crate::staged_file::StagedPublish::Replace,
    )
    .await
    .expect("atomically replace playlist");

    assert_eq!(
        tokio::fs::read(&target)
            .await
            .expect("read published playlist"),
        b"new playlist"
    );
    assert!(
        tokio::fs::symlink_metadata(directory.path().join("local.m3u8.part"))
            .await
            .is_err(),
        "the temporary file must be renamed away"
    );
}

#[tokio::test]
async fn no_replace_keeps_existing_target_and_removes_temporary_file() {
    let directory = tempfile::tempdir().expect("create staging directory");
    let target = directory.path().join("marker");
    tokio::fs::write(&target, b"existing marker")
        .await
        .expect("write existing marker");

    assert!(
        crate::staged_file::write_staged_file_atomic(
            directory.path(),
            "marker.part",
            "marker",
            b"new marker",
            crate::staged_file::StagedPublish::NoReplace,
        )
        .await
        .is_err(),
        "no-replace publication must reject an existing target"
    );
    assert_eq!(
        tokio::fs::read(&target)
            .await
            .expect("read existing marker"),
        b"existing marker"
    );
    assert!(
        tokio::fs::symlink_metadata(directory.path().join("marker.part"))
            .await
            .is_err(),
        "failed publication must clean its temporary file"
    );
}
