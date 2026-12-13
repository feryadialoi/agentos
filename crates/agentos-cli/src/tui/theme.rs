//! Colors and styles. The background is never painted: the TUI uses the
//! terminal's own background so it fits light and dark themes alike.

use ratatui::style::{Color, Modifier, Style};

pub const ACCENT: Color = Color::Rgb(122, 162, 247);
pub const AGENT: Color = Color::Rgb(158, 206, 106);
pub const OK: Color = Color::Rgb(115, 201, 145);
pub const WARN: Color = Color::Rgb(224, 175, 104);
pub const ERR: Color = Color::Rgb(247, 118, 142);
pub const DIM: Color = Color::Rgb(130, 136, 150);
pub const FAINT: Color = Color::Rgb(84, 90, 104);
pub const CODE: Color = Color::Rgb(230, 180, 120);
pub const SELECT_BG: Color = Color::Rgb(58, 76, 120);
pub const ADD: Color = Color::Rgb(115, 201, 145);
pub const DEL: Color = Color::Rgb(247, 118, 142);

pub fn dim() -> Style {
    Style::default().fg(DIM)
}

pub fn faint() -> Style {
    Style::default().fg(FAINT)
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
