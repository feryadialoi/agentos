//! Colors and styles. Everything is drawn with the terminal's own named
//! ANSI colors and its default background, the way CodeOS draws, so the
//! TUI follows the terminal theme, light or dark, without settings.
//! Selections use reverse video for the same reason.

use ratatui::style::{Color, Modifier, Style};

pub const ACCENT: Color = Color::Blue;
/// The focused card's border, like CodeOS's focused panel.
pub const FOCUS: Color = Color::Cyan;
pub const AGENT: Color = Color::Green;
pub const OK: Color = Color::Green;
pub const WARN: Color = Color::Yellow;
pub const ERR: Color = Color::Red;
/// Bright black: readable as secondary text on dark and light themes,
/// where ANSI white (`Color::Gray`) disappears on a light background.
pub const DIM: Color = Color::DarkGray;
pub const CODE: Color = Color::Cyan;
pub const ADD: Color = Color::Green;
pub const DEL: Color = Color::Red;

pub fn dim() -> Style {
    Style::default().fg(DIM)
}

/// Less than dim: rules, gutters and hints.
pub fn faint() -> Style {
    Style::default().fg(DIM).add_modifier(Modifier::DIM)
}

pub fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}

pub fn key() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}
