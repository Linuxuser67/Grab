use super::*;

#[test]
fn empty_stop_channel_does_not_interrupt_finalization() {
    let (_sender, mut receiver) = tokio::sync::oneshot::channel();
    assert_eq!(pending_manifest_stop_intent(&mut receiver), None);
}

#[test]
fn pending_stop_intents_are_preserved() {
    for intent in [
        crate::video::StopIntent::Pause,
        crate::video::StopIntent::Finish,
        crate::video::StopIntent::Discard,
    ] {
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        sender.send(intent).expect("queue stop intent");
        assert_eq!(pending_manifest_stop_intent(&mut receiver), Some(intent));
    }
}

#[test]
fn closed_stop_channel_defaults_to_pause() {
    let (sender, mut receiver) = tokio::sync::oneshot::channel();
    drop(sender);
    assert_eq!(
        pending_manifest_stop_intent(&mut receiver),
        Some(crate::video::StopIntent::Pause)
    );
}
