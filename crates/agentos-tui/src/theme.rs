//! Terminal theme system: semantic tokens, AgentOS palettes and
//! color-depth fallback.
//!
//! Widgets never hardcode colors; every style goes through a
//! [`ThemeTokens`] lookup. Each token declares a truecolor value, a
//! 256-color index and a basic ANSI name, resolved at startup by
//! [`resolve_color_support`] so the UI stays coherent at every depth.

use ratatui::style::Color;

/// The color depth the terminal advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    TrueColor,
    Palette256,
    Basic,
}

/// Supported theme identifiers (mirrors the `tui.theme` config key).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeId {
    AgentosDark,
    AgentosLight,
    HighContrast,
}

impl ThemeId {
    /// Parses a theme name from config / `/theme` command.
    pub fn parse_named(name: &str) -> Option<ThemeId> {
        match name.trim().to_ascii_lowercase().as_str() {
            "agentos-dark" | "dark" => Some(ThemeId::AgentosDark),
            "agentos-light" | "light" => Some(ThemeId::AgentosLight),
            "high-contrast" | "highcontrast" => Some(ThemeId::HighContrast),
            _ => None,
        }
    }

    /// Canonical, persisted name.
    pub fn as_config_name(&self) -> &'static str {
        match self {
            ThemeId::AgentosDark => "agentos-dark",
            ThemeId::AgentosLight => "agentos-light",
            ThemeId::HighContrast => "high-contrast",
        }
    }

    /// All selectable themes, in display order.
    pub fn all() -> [ThemeId; 3] {
        [
            ThemeId::AgentosDark,
            ThemeId::AgentosLight,
            ThemeId::HighContrast,
        ]
    }

    /// Human presentation name.
    pub fn display_name(&self) -> &'static str {
        match self {
            ThemeId::AgentosDark => "AgentOS Dark",
            ThemeId::AgentosLight => "AgentOS Light",
            ThemeId::HighContrast => "High Contrast",
        }
    }
}

/// Resolved theme handed to all renderers: plain terminal colors,
/// already matched to the environment's palette depth.
#[derive(Debug, Clone, Copy)]
pub struct ThemeTokens {
    pub background: Color,
    pub surface: Color,
    pub surface_elevated: Color,
    pub foreground: Color,
    pub foreground_muted: Color,
    pub primary: Color,
    pub secondary: Color,
    pub accent: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub border: Color,
    pub border_focused: Color,
    pub selection: Color,
    pub code_background: Color,
}

impl ThemeTokens {
    /// Picks the accent for a status tone.
    pub fn tone(&self, tone: Tone) -> Color {
        match tone {
            Tone::Info => self.primary,
            Tone::Success => self.success,
            Tone::Warning => self.warning,
            Tone::Error => self.error,
            Tone::Focus => self.accent,
            Tone::Muted => self.foreground_muted,
        }
    }
}

/// Visual tone used by status rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Warning,
    Error,
    Focus,
    Muted,
}

/// A semantic theme instance.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub id: ThemeId,
    pub tokens: ThemeTokens,
}

impl Theme {
    pub fn resolve(id: ThemeId, depth: ColorDepth) -> Theme {
        let spec = match id {
            ThemeId::AgentosDark => dark_tokens(),
            ThemeId::AgentosLight => light_tokens(),
            ThemeId::HighContrast => high_contrast_tokens(),
        };
        let fill = |d: ((u8, u8, u8), u8, Color)| match depth {
            ColorDepth::TrueColor => Color::Rgb(d.0.0, d.0.1, d.0.2),
            ColorDepth::Palette256 => Color::Indexed(d.1),
            ColorDepth::Basic => d.2,
        };
        Theme {
            id,
            tokens: ThemeTokens {
                background: fill(spec.background),
                surface: fill(spec.surface),
                surface_elevated: fill(spec.surface_elevated),
                foreground: fill(spec.foreground),
                foreground_muted: fill(spec.foreground_muted),
                primary: fill(spec.primary),
                secondary: fill(spec.secondary),
                accent: fill(spec.accent),
                success: fill(spec.success),
                warning: fill(spec.warning),
                error: fill(spec.error),
                border: fill(spec.border),
                border_focused: fill(spec.border_focused),
                selection: fill(spec.selection),
                code_background: fill(spec.code_background),
            },
        }
    }
}

// Distinctive AgentOS identity: cool near-black scaffold, electric
// indigo primary, mint accent. Deliberately not derived from any
// existing coding agent palette.

fn dark_tokens() -> DeclaredTokens {
    DeclaredTokens {
        background: ((15, 17, 22), 0, Color::Black),
        surface: ((22, 25, 34), 235, Color::DarkGray),
        surface_elevated: ((30, 34, 46), 236, Color::DarkGray),
        foreground: ((225, 229, 240), 254, Color::White),
        foreground_muted: ((130, 138, 155), 102, Color::Gray),
        primary: ((139, 156, 255), 140, Color::Blue),
        secondary: ((160, 148, 255), 147, Color::Magenta),
        accent: ((111, 230, 164), 84, Color::Green),
        success: ((90, 220, 150), 84, Color::Green),
        warning: ((233, 181, 104), 179, Color::Yellow),
        error: ((240, 113, 120), 203, Color::Red),
        border: ((52, 58, 74), 59, Color::DarkGray),
        border_focused: ((139, 156, 255), 140, Color::Blue),
        selection: ((49, 56, 74), 237, Color::Blue),
        code_background: ((26, 30, 40), 234, Color::DarkGray),
    }
}

fn light_tokens() -> DeclaredTokens {
    DeclaredTokens {
        background: ((247, 248, 251), 231, Color::White),
        surface: ((255, 255, 255), 231, Color::White),
        surface_elevated: ((240, 242, 247), 253, Color::White),
        foreground: ((28, 33, 48), 236, Color::Black),
        foreground_muted: ((105, 112, 128), 241, Color::DarkGray),
        primary: ((72, 88, 240), 105, Color::Blue),
        secondary: ((108, 72, 216), 99, Color::Magenta),
        accent: ((0, 129, 88), 29, Color::Green),
        success: ((0, 129, 88), 29, Color::Green),
        warning: ((164, 96, 0), 136, Color::Yellow),
        error: ((192, 44, 62), 124, Color::Red),
        border: ((214, 218, 228), 250, Color::Gray),
        border_focused: ((72, 88, 240), 105, Color::Blue),
        selection: ((219, 226, 249), 254, Color::Cyan),
        code_background: ((240, 243, 248), 253, Color::White),
    }
}

fn high_contrast_tokens() -> DeclaredTokens {
    DeclaredTokens {
        background: ((0, 0, 0), 0, Color::Black),
        surface: ((20, 20, 20), 0, Color::Black),
        surface_elevated: ((30, 30, 30), 233, Color::Black),
        foreground: ((255, 255, 255), 231, Color::White),
        foreground_muted: ((167, 167, 167), 145, Color::Gray),
        primary: ((120, 176, 255), 117, Color::Cyan),
        secondary: ((255, 159, 255), 207, Color::Magenta),
        accent: ((0, 255, 135), 48, Color::Green),
        success: ((0, 255, 135), 48, Color::Green),
        warning: ((255, 215, 95), 220, Color::Yellow),
        error: ((255, 95, 95), 210, Color::Red),
        border: ((140, 140, 140), 145, Color::Gray),
        border_focused: ((255, 255, 255), 231, Color::White),
        selection: ((47, 47, 47), 236, Color::DarkGray),
        code_background: ((24, 24, 24), 234, Color::Black),
    }
}

type DeclaredTokens = ThemeDeclarations;

/// Declaration table (RGB triple, 256 index, basic ANSI fallback).
#[derive(Debug, Clone, Copy)]
pub struct ThemeDeclarations {
    pub background: ((u8, u8, u8), u8, Color),
    pub surface: ((u8, u8, u8), u8, Color),
    pub surface_elevated: ((u8, u8, u8), u8, Color),
    pub foreground: ((u8, u8, u8), u8, Color),
    pub foreground_muted: ((u8, u8, u8), u8, Color),
    pub primary: ((u8, u8, u8), u8, Color),
    pub secondary: ((u8, u8, u8), u8, Color),
    pub accent: ((u8, u8, u8), u8, Color),
    pub success: ((u8, u8, u8), u8, Color),
    pub warning: ((u8, u8, u8), u8, Color),
    pub error: ((u8, u8, u8), u8, Color),
    pub border: ((u8, u8, u8), u8, Color),
    pub border_focused: ((u8, u8, u8), u8, Color),
    pub selection: ((u8, u8, u8), u8, Color),
    pub code_background: ((u8, u8, u8), u8, Color),
}

/// Detects advertised color depth from the environment.
///
/// `COLORTERM=truecolor|24bit` -> truecolor; a `-256color` or
/// `direct`-style TERM -> 256; anything else -> basic.
pub fn resolve_color_support(env: &impl ColorEnv) -> ColorDepth {
    let colorterm = env.colorterm().unwrap_or_default();
    let term = env.term().unwrap_or_default();
    let lower_term = term.to_ascii_lowercase();
    let lower_ct = colorterm.to_ascii_lowercase();
    if lower_ct.contains("truecolor") || lower_ct.contains("24bit") {
        return ColorDepth::TrueColor;
    }
    if lower_term.contains("truecolor") || lower_term.contains("direct") {
        return ColorDepth::TrueColor;
    }
    if lower_term.contains("256color") {
        return ColorDepth::Palette256;
    }
    ColorDepth::Basic
}

/// Environment probe trait so tests can inject values.
pub trait ColorEnv {
    fn colorterm(&self) -> Option<String>;
    fn term(&self) -> Option<String>;
}

pub struct RealEnv;

impl ColorEnv for RealEnv {
    fn colorterm(&self) -> Option<String> {
        std::env::var("COLORTERM").ok()
    }
    fn term(&self) -> Option<String> {
        std::env::var("TERM").ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct FakeEnv {
        colorterm: Option<&'static str>,
        term: Option<&'static str>,
    }

    impl ColorEnv for FakeEnv {
        fn colorterm(&self) -> Option<String> {
            self.colorterm.map(String::from)
        }
        fn term(&self) -> Option<String> {
            self.term.map(String::from)
        }
    }

    #[test]
    fn detects_truecolor() {
        let env = FakeEnv {
            colorterm: Some("truecolor"),
            term: Some("xterm-256color"),
        };
        assert_eq!(resolve_color_support(&env), ColorDepth::TrueColor);
    }

    #[test]
    fn detects_256() {
        let env = FakeEnv {
            colorterm: None,
            term: Some("xterm-256color"),
        };
        assert_eq!(resolve_color_support(&env), ColorDepth::Palette256);
    }

    #[test]
    fn falls_back_to_basic() {
        let env = FakeEnv {
            colorterm: None,
            term: Some("vt100"),
        };
        assert_eq!(resolve_color_support(&env), ColorDepth::Basic);
    }

    #[test]
    fn themes_parse_into_ids() {
        assert_eq!(
            ThemeId::parse_named("agentos-dark"),
            Some(ThemeId::AgentosDark)
        );
        assert_eq!(
            ThemeId::parse_named("HIGH-CONTRAST"),
            Some(ThemeId::HighContrast)
        );
        assert_eq!(ThemeId::parse_named("neon"), None);
    }

    #[test]
    fn theme_resolves_at_every_depth() {
        for id in ThemeId::all() {
            let theme = Theme::resolve(id, ColorDepth::TrueColor);
            assert!(matches!(theme.tokens.primary, Color::Rgb(_, _, _)));
            let theme = Theme::resolve(id, ColorDepth::Palette256);
            assert!(matches!(theme.tokens.primary, Color::Indexed(_)));
            let theme = Theme::resolve(id, ColorDepth::Basic);
            assert!(!matches!(theme.tokens.primary, Color::Indexed(_)));
        }
    }
}
