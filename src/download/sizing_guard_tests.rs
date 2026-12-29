use super::*;

#[test]
fn sizing_guard_balances_the_counter_when_dropped() {
    let inflight = Rc::new(Cell::new(0));
    let guard = SizingGuard::new(Rc::clone(&inflight));
    assert_eq!(inflight.get(), 1);

    let second = SizingGuard::new(Rc::clone(&inflight));
    assert_eq!(inflight.get(), 2);

    drop(guard);
    assert_eq!(inflight.get(), 1);
    drop(second);
    assert_eq!(inflight.get(), 0);
}
