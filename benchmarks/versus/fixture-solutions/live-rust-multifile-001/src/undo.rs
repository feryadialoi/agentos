//! Undo: the latest 32 frames.

use std::collections::VecDeque;

const CAPACITY: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub seq: u64,
    pub note: String,
}

#[derive(Debug, Default)]
pub struct UndoStack {
    frames: VecDeque<Frame>,
    last: u64,
}

pub fn push_undo(stack: &mut UndoStack, note: String) -> u64 {
    stack.last += 1;
    if stack.frames.len() == CAPACITY {
        stack.frames.pop_front();
    }
    stack.frames.push_back(Frame {
        seq: stack.last,
        note,
    });
    stack.last
}

pub fn pop_undo(stack: &mut UndoStack) -> Option<Frame> {
    stack.frames.pop_back()
}
