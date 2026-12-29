use super::*;

#[test]
fn pre_muxed_output_is_always_finalizing() {
    assert_eq!(
        finalization_phase(
            ManifestFinalizationMode::PublishPreMuxedDestinationPart,
            true
        ),
        "Finalizing downloaded stream…"
    );
}

#[test]
fn concatenated_hls_ts_publication_is_finalizing() {
    assert_eq!(
        finalization_phase(ManifestFinalizationMode::PublishConcatenatedHlsTs, true),
        "Finalizing downloaded stream…"
    );
}

#[test]
fn single_stream_mux_is_finalizing() {
    assert_eq!(
        finalization_phase(ManifestFinalizationMode::MuxStagedTracks, false),
        "Finalizing downloaded stream…"
    );
}

#[test]
fn separate_audio_mux_is_merging() {
    assert_eq!(
        finalization_phase(ManifestFinalizationMode::MuxStagedTracks, true),
        "Merging audio and video…"
    );
}

#[test]
fn subtitle_only_mux_is_finalizing() {
    assert_eq!(
        finalization_phase(ManifestFinalizationMode::MuxStagedTracks, false),
        "Finalizing downloaded stream…"
    );
}

#[test]
fn restored_live_dash_phase_follows_local_audio_state() {
    let with_audio = Tracks::DashLiveOffline { has_audio: true };
    assert_eq!(
        finalization_phase(
            ManifestFinalizationMode::MuxStagedTracks,
            has_separate_audio_input(&with_audio)
        ),
        "Merging audio and video…"
    );

    let without_audio = Tracks::DashLiveOffline { has_audio: false };
    assert_eq!(
        finalization_phase(
            ManifestFinalizationMode::MuxStagedTracks,
            has_separate_audio_input(&without_audio)
        ),
        "Finalizing downloaded stream…"
    );
}
