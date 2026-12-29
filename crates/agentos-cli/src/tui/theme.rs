//! Colors and styles. Everything is drawn with the terminal's own named
//! ANSI colors and its default background, the way CodeOS draws, so the
//! TUI follows the terminal theme, light or dark, without settings.
//!
//! Tints (selections, changed lines, the input, code) are mixed from the
//! background the terminal says it has. A terminal that does not say gets
//! none, and reverse video for a selection.

use std::sync::{LazyLock, OnceLock};

use ratatui::style::{Color, Modifier, Style};

pub const ACCENT: Color = Color::Blue;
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

type Rgb = (u8, u8, u8);

static GROUND: OnceLock<Rgb> = OnceLock::new();

/// The background of the terminal, once, before anything is drawn.
pub fn set_ground(ground: Rgb) {
    let _ = GROUND.set(ground);
}

/// Whether the terminal has a dark background. One that does not say is
/// taken for dark, as most are.
pub fn is_dark() -> bool {
    GROUND
        .get()
        .is_none_or(|(r, g, b)| u32::from(*r) * 3 + u32::from(*g) * 6 + u32::from(*b) < 1280)
}

/// The background with `part` of `color` in it, where the terminal can show
/// such a color.
fn tint(color: Rgb, part: f32) -> Option<Color> {
    static TRUE_COLOR: LazyLock<bool> = LazyLock::new(|| {
        std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor" || v == "24bit")
    });
    let ground = GROUND.get().filter(|_| *TRUE_COLOR)?;
    let (r, g, b) = blend(*ground, color, part);
    Some(Color::Rgb(r, g, b))
}

/// The surface of the input and of code, a little off the background.
pub fn surface() -> Option<Color> {
    if is_dark() {
        tint((255, 255, 255), 0.07)
    } else {
        tint((0, 0, 0), 0.045)
    }
}

/// Text on the surface, where there is one.
pub fn on_surface() -> Style {
    surface().map_or(Style::default(), |color| Style::default().bg(color))
}

/// `part` of the way from `a` to `b`.
fn blend(a: Rgb, b: Rgb, part: f32) -> Rgb {
    let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * part).round() as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// The colors from little to much, as ChartOS has them: teal, green, amber
/// and red.
pub fn ramp_rgb(part: f32) -> Rgb {
    const RAMP: [Rgb; 4] = [(38, 166, 154), (124, 179, 66), (255, 179, 0), (229, 57, 53)];
    let at = part.clamp(0.0, 1.0) * (RAMP.len() - 1) as f32;
    let i = (at as usize).min(RAMP.len() - 2);
    blend(RAMP[i], RAMP[i + 1], at - i as f32)
}

pub fn ramp(part: f32) -> Color {
    tint(ramp_rgb(part), 1.0).unwrap_or(match part {
        p if p < 0.6 => Color::Green,
        p if p < 0.85 => Color::Yellow,
        _ => Color::Red,
    })
}

/// The two shades of the mascot: its body, and its wing behind it.
pub fn dragon(body: bool) -> Color {
    match body {
        true => tint((47, 185, 143), 1.0).unwrap_or(Color::LightGreen),
        false => tint((28, 127, 99), 1.0).unwrap_or(Color::Green),
    }
}

fn accent_rgb() -> Rgb {
    if is_dark() {
        (96, 165, 250)
    } else {
        (37, 99, 235)
    }
}

/// The chosen row of a list, across its whole width.
pub fn chosen() -> Style {
    let part = if is_dark() { 0.30 } else { 0.16 };
    match tint(accent_rgb(), part) {
        Some(color) => Style::default().bg(color),
        None => Style::default().add_modifier(Modifier::REVERSED),
    }
}

/// Selected text: the text keeps its color on a ground that stands out, as
/// where other programs show a selection.
pub fn selected() -> Style {
    let part = if is_dark() { 0.42 } else { 0.27 };
    match tint(accent_rgb(), part) {
        Some(color) => Style::default().bg(color),
        None => Style::default().add_modifier(Modifier::REVERSED),
    }
}

/// A key to press, as a small button in the color of what it does.
pub fn button(color: Color) -> Style {
    let rgb = match color {
        OK => (40, 160, 70),
        ERR => (220, 60, 60),
        _ => accent_rgb(),
    };
    let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    match tint(rgb, if is_dark() { 0.30 } else { 0.18 }) {
        Some(ground) => style.bg(ground),
        None => style.add_modifier(Modifier::REVERSED),
    }
}

/// The edge of the input: the accent, `part` of it, over the surface.
pub fn glow(part: f32) -> Option<Color> {
    let accent = accent_rgb();
    let least = if is_dark() { 0.12 } else { 0.08 };
    tint(accent, least + (0.9 - least) * part.clamp(0.0, 1.0))
}

/// The two sides of a change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    Removed,
    Added,
}

impl Side {
    fn rgb(self) -> Rgb {
        match self {
            Side::Removed => (240, 60, 60),
            Side::Added => (40, 180, 80),
        }
    }
}

pub fn changed_line(side: Side) -> Style {
    let part = if is_dark() { 0.20 } else { 0.13 };
    tint(side.rgb(), part).map_or(Style::default(), |color| Style::default().bg(color))
}

/// The words that changed inside a changed line.
pub fn changed_word(side: Side) -> Style {
    let part = if is_dark() { 0.45 } else { 0.36 };
    match tint(side.rgb(), part) {
        Some(color) => Style::default().bg(color),
        None => Style::default().add_modifier(Modifier::UNDERLINED),
    }
}
