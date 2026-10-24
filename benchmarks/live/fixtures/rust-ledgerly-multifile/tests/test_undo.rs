//! Undo contract tests (per README "Undo contract", STABLE).
//! These tests compile against `ledgerly::undo`; the module is part of
//! the upcoming milestone and must implement the documented shape.

use ledgerly::undo::{pop_undo, push_undo, Frame, UndoStack};

#[test]
fn pushes_stamp_monotonic_seq() {
    let mut stack = UndoStack::default();
    assert_eq!(push_undo(&mut stack, "invoice vendor".to_owned()), 1);
    assert_eq!(push_undo(&mut stack, "pay rent".to_owned()), 2);
    let frame: Frame = pop_undo(&mut stack).expect("frame");
    assert_eq!(frame.seq, 2);
    assert_eq!(frame.note, "pay rent");
}

#[test]
fn pops_are_lifo_and_none_when_empty() {
    let mut stack = UndoStack::default();
    assert!(pop_undo(&mut stack).is_none());
    push_undo(&mut stack, "a".to_owned());
    push_undo(&mut stack, "b".to_owned());
    let first = pop_undo(&mut stack).expect("b");
    let second = pop_undo(&mut stack).expect("a");
    assert_eq!(first.note, "b");
    assert_eq!(second.note, "a");
}

#[test]
fn bounded_capacity_evicts_oldest() {
    let mut stack = UndoStack::default();
    for n in 1..=34usize {
        let seq = push_undo(&mut stack, format!("n{n}"));
        assert_eq!(u64::try_from(n).unwrap(), seq);
    }
    // Capacity 32: frames 1 and 2 are the evicted-oldest (34 pushes).
    let top = pop_undo(&mut stack).expect("frame 34");
    assert_eq!(top.seq, 34);
    assert_eq!(top.note, "n34");
    let next = pop_undo(&mut stack).expect("frame 33");
    assert_eq!(next.seq, 33);
}
