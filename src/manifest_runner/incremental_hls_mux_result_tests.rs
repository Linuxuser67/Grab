use super::*;

#[test]
fn ffmpeg_failure_is_preserved_for_the_download_attempt() {
    let result = completed_incremental_hls_mux(Ok(Err(ManifestRunError::Failed(
        "synthetic FFmpeg mux failure".to_string(),
    ))));

    assert!(matches!(
        result,
        Err(ManifestRunError::Failed(message))
            if message == "synthetic FFmpeg mux failure"
    ));
}

#[test]
fn completed_ffmpeg_outcome_is_preserved() {
    assert!(matches!(
        completed_incremental_hls_mux(Ok(Ok(ManifestMuxOutcome::Finished))),
        Ok(ManifestMuxOutcome::Finished)
    ));
}
