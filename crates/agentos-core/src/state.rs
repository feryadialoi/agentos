//! The explicit agent execution state machine.
//!
//! Transient execution state is deliberately separate from persisted session
//! state. Every transition must pass through [`AgentState::transition`],
//! which validates the move; invalid transitions are programmer errors.

use serde::{Deserialize, Serialize};

/// Execution states of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Created,
    Ready,
    Running,
    WaitingForTool,
    WaitingForApproval,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

/// An invalid state transition.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("invalid state transition from {from:?} to {to:?}")]
pub struct TransitionError {
    pub from: AgentState,
    pub to: AgentState,
}

impl AgentState {
    /// Whether the state can never be left.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            AgentState::Completed | AgentState::Failed | AgentState::Cancelled
        )
    }

    /// Validates and performs a transition, returning the new state.
    pub fn transition(&self, to: AgentState) -> Result<AgentState, TransitionError> {
        if self.valid_successor(to) {
            Ok(to)
        } else {
            Err(TransitionError { from: *self, to })
        }
    }

    fn valid_successor(&self, to: AgentState) -> bool {
        use AgentState::*;
        matches!(
            (self, to),
            (Created, Ready)
                | (Created, Failed)
                | (Created, Cancelled)
                | (Ready, Running)
                | (Ready, Failed)
                | (Ready, Cancelled)
                | (Running, WaitingForTool)
                | (Running, WaitingForApproval)
                | (Running, Paused)
                | (Running, Completed)
                | (Running, Failed)
                | (Running, Cancelled)
                | (WaitingForTool, Running)
                | (WaitingForTool, WaitingForApproval)
                | (WaitingForTool, Failed)
                | (WaitingForTool, Cancelled)
                | (WaitingForApproval, Running)
                | (WaitingForApproval, Failed)
                | (WaitingForApproval, Cancelled)
                | (Paused, Running)
                | (Paused, Cancelled)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_lifecycle_transitions() {
        use AgentState::*;
        assert!(Created.transition(Ready).is_ok());
        assert!(Ready.transition(Running).is_ok());
        assert!(Running.transition(WaitingForTool).is_ok());
        assert!(WaitingForTool.transition(Running).is_ok());
        assert!(Running.transition(Completed).is_ok());
    }

    #[test]
    fn terminal_states_are_final() {
        use AgentState::*;
        for terminal in [Completed, Failed, Cancelled] {
            assert!(terminal.is_terminal());
            for to in [
                Created,
                Ready,
                Running,
                WaitingForTool,
                WaitingForApproval,
                Paused,
                Completed,
                Failed,
                Cancelled,
            ] {
                assert!(
                    terminal.transition(to).is_err(),
                    "terminal {terminal:?} must not transition to {to:?}"
                );
            }
        }
    }

    #[test]
    fn created_cannot_run_directly() {
        assert!(AgentState::Created.transition(AgentState::Running).is_err());
    }

    #[test]
    fn approval_loops_back_to_running() {
        use AgentState::*;
        for from in [Running, WaitingForTool] {
            assert!(from.transition(WaitingForApproval).is_ok());
        }
        assert!(WaitingForApproval.transition(Running).is_ok());
        assert!(WaitingForApproval.transition(Paused).is_err());
    }
}
