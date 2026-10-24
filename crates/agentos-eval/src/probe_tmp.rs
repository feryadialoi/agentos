#[test]
fn probe() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let scheduled = AtomicI64::new(2);
    let r1 = scheduled.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |r| r.checked_sub(1)).is_ok();
    let r2 = scheduled.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |r| r.checked_sub(1)).is_ok();
    let r3 = scheduled.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |r| r.checked_sub(1)).is_ok();
    assert!(r1 && r2 && !r3, "{r1} {r2} {r3}");
}
