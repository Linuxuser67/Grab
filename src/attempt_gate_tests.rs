use crate::attempt_gate::AttemptGate;

#[tokio::test]
async fn unmatched_finish_rollback_does_not_wedge_waiters() {
    // An unmatched finish must saturate at zero, not wrap to
    // usize::MAX and hang every later waiter forever.
    let gate = AttemptGate::new();
    gate.finish_rollback();
    tokio::time::timeout(
        std::time::Duration::from_millis(200),
        gate.wait_for_rollbacks(),
    )
    .await
    .expect("waiter must not hang on a wrapped rollback counter");
}

#[test]
fn a_fresh_gate_is_active_until_commit_or_discard() {
    let gate = AttemptGate::new();
    assert!(gate.is_active(), "a new attempt can continue");
    assert!(gate.try_commit(), "nothing has claimed the attempt yet");
    assert!(
        !gate.is_active(),
        "a committing attempt no longer accepts work"
    );

    let discarded = AttemptGate::new();
    assert!(discarded.is_active());
    assert!(discarded.discard());
    assert!(
        !discarded.is_active(),
        "a discarded attempt no longer accepts work"
    );
}

#[test]
fn a_gate_commits_only_once() {
    let gate = AttemptGate::new();
    assert!(gate.try_commit());
    assert!(!gate.try_commit(), "a second commit must not also win");
}

#[test]
fn a_discard_before_a_commit_blocks_the_commit() {
    // The window the design closes: a first removal wins outright, worker delivers nothing.
    let gate = AttemptGate::new();
    assert!(gate.discard(), "the first discard wins");
    assert!(!gate.discard(), "a second discard must not also win");
    assert!(!gate.try_commit(), "a discarded attempt must not deliver");
}

#[test]
fn a_commit_before_a_discard_blocks_the_discard() {
    // Mirror: commit wins, so the finalizer needs `was_delivered` to know if a file was placed.
    let gate = AttemptGate::new();
    assert!(gate.try_commit());
    assert!(!gate.discard(), "the commit already had it");
}

#[test]
fn delivery_is_recorded_only_after_marking() {
    let gate = AttemptGate::new();
    assert!(!gate.was_delivered());
    gate.mark_delivered();
    assert!(gate.was_delivered());
}

#[test]
fn a_shared_gate_is_the_same_gate() {
    // The manager and the worker must arbitrate on one object, not copies.
    let gate = AttemptGate::new();
    let worker = std::sync::Arc::clone(&gate);
    assert!(worker.discard());
    assert!(
        !gate.try_commit(),
        "the other handle did not observe the discard"
    );
}

#[test]
fn rollback_waiter_waits_for_every_registered_job() {
    use std::future::Future as _;
    use std::task::{Context, Poll, Waker};

    let gate = AttemptGate::new();
    gate.begin_rollback();
    gate.begin_rollback();
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    let mut waiting = std::pin::pin!(gate.wait_for_rollbacks());

    assert!(
        matches!(waiting.as_mut().poll(&mut context), Poll::Pending),
        "registered rollback jobs must keep the waiter pending"
    );
    gate.finish_rollback();
    assert!(
        matches!(waiting.as_mut().poll(&mut context), Poll::Pending),
        "one remaining rollback job must keep the waiter pending"
    );
    gate.finish_rollback();
    assert!(
        matches!(waiting.as_mut().poll(&mut context), Poll::Ready(())),
        "the waiter completes after every rollback job finishes"
    );
}
