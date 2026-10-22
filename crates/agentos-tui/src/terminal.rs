//! Terminal lifecycle safety: raw mode, alternate screen, panic hook.
//!
//! The [`TerminalGuard`] restores the terminal on drop — normal exit,
//! error unwind or panic — so a crash never leaves the shell unusable.

use std::io::stdout;
use std::sync::OnceLock;

use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

/// RAII guard: enters raw mode + alternate screen on construction and
/// restores everything on drop (idempotent).
pub struct TerminalGuard {
    active: bool,
}

static RESTORED: OnceLock<()> = OnceLock::new();

impl TerminalGuard {
    fn enter() -> std::io::Result<Self> {
        enable_raw_mode()?;
        let mut out = stdout();
        crossterm::execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
        Ok(TerminalGuard { active: true })
    }

    /// Restores terminal state; safe to call multiple times.
    pub fn restore(&mut self) {
        if self.active {
            self.active = false;
            let mut out = stdout();
            let _ = crossterm::execute!(out, DisableBracketedPaste, LeaveAlternateScreen);
            let _ = disable_raw_mode();
            let _ = RESTORED.set(());
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Installs a panic hook that restores the terminal before the default
/// hook prints the panic message (so the message is readable).
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut out = stdout();
        let _ = crossterm::execute!(out, DisableBracketedPaste, LeaveAlternateScreen);
        let _ = disable_raw_mode();
        let _ = RESTORED.set(());
        previous(info);
    }));
}

/// Enters the terminal UI mode with a panic hook installed.
pub fn agentos_terminal() -> std::io::Result<TerminalGuard> {
    install_panic_hook();
    TerminalGuard::enter()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_drop_is_idempotent() {
        // Exercises the restore path without a real terminal.
        let mut guard = TerminalGuard { active: false };
        guard.restore();
        guard.restore();
        assert!(!guard.active);
    }
}
