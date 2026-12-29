use super::*;

#[tokio::test]
async fn stop_intent_drops_pending_manifest_lookup() {
    struct DropNotice(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for DropNotice {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    let (stop_sender, stop_receiver) = tokio::sync::oneshot::channel();
    let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
    let (dropped_sender, dropped_receiver) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut abort = stop_receiver;
        let operation = async move {
            let _drop_notice = DropNotice(Some(dropped_sender));
            let _ = started_sender.send(());
            std::future::pending::<()>().await;
        };
        await_manifest_operation_or_stop(&mut abort, operation).await
    });

    started_receiver.await.expect("manifest lookup must start");
    stop_sender
        .send(crate::video::StopIntent::Pause)
        .expect("manifest preparation receiver must remain active");
    assert_eq!(
        task.await.expect("stop race task must complete"),
        Err(crate::video::StopIntent::Pause)
    );
    dropped_receiver
        .await
        .expect("stop intent must drop the pending manifest lookup");
}
