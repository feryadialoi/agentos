//! AgentOS TUI — the interactive terminal UI for the `agentos` CLI.
//!
//! A model-update-view Ratatui application that consumes the AgentOS SDK
//! (`Agent::stream`, `ApprovalHandler`, `SessionStore`) over bounded
//! channels. See `docs/architecture/tui.md` for the architecture.

pub mod app;
pub mod bridge;
pub mod commands;
pub mod editor;
pub mod events;
pub mod highlight;
pub mod markdown;
pub mod model_picker;
pub mod picker;
pub mod prefs;
pub mod render;
pub mod state;
pub mod terminal;
pub mod theme;
pub mod transcript;
pub mod util;

pub use app::run;
pub use bridge::{MakeAgentFn, TuiContext};
pub use commands::COMMANDS;
pub use events::{ApprovalAnswer, UiEvent};
pub use state::RunPhase;
pub use terminal::agentos_terminal;
pub use theme::{ColorDepth, ThemeId};
pub use util::parse_session_id;
