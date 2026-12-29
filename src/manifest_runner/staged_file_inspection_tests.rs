use super::*;

#[tokio::test]
async fn staged_file_inspection_distinguishes_missing_regular_and_nonregular_paths() {
    let directory = tempfile::tempdir().expect("create staging directory");
    let missing = directory.path().join("missing");
    assert!(
        inspect_staged_regular_file(&missing)
            .await
            .expect("inspect missing staged file")
            .is_none()
    );

    let regular = directory.path().join("regular");
    tokio::fs::write(&regular, b"staged")
        .await
        .expect("write regular staged file");
    assert!(
        inspect_staged_regular_file(&regular)
            .await
            .expect("inspect regular staged file")
            .is_some()
    );

    let nonregular = directory.path().join("directory");
    tokio::fs::create_dir(&nonregular)
        .await
        .expect("create non-regular staged path");
    assert!(matches!(
        inspect_staged_regular_file(&nonregular).await,
        Err(StagedFileError::NotRegularFile)
    ));
}
