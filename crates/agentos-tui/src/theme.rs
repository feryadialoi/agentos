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
    OpenCodeDark,
    AgentosDark,
    AgentosLight,
    HighContrast,
}

impl ThemeId {
    /// Parses a theme name from config / `/theme` command.
    pub fn parse_named(name: &str) -> Option<ThemeId> {
        match name.trim().to_ascii_lowercase().as_str() {
            "opencode" | "opencode-dark" | "oc" => Some(ThemeId::OpenCodeDark),
            "agentos-dark" | "dark" => Some(ThemeId::AgentosDark),
            "agentos-light" | "light" => Some(ThemeId::AgentosLight),
            "high-contrast" | "highcontrast" => Some(ThemeId::HighContrast),
            _ => None,
        }
    }

    /// Canonical, persisted name.
    pub fn as_config_name(&self) -> &'static str {
        match self {
            ThemeId::OpenCodeDark => "opencode",
            ThemeId::AgentosDark => "agentos-dark",
            ThemeId::AgentosLight => "agentos-light",
            ThemeId::HighContrast => "high-contrast",
        }
    }

    /// All selectable themes, in display order.
    pub fn all() -> [ThemeId; 4] {
        [
            ThemeId::OpenCodeDark,
            ThemeId::AgentosDark,
            ThemeId::AgentosLight,
            ThemeId::HighContrast,
        ]
    }

    /// Human presentation name.
    pub fn display_name(&self) -> &'static str {
        match self {
            ThemeId::OpenCodeDark => "OpenCode Dark",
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
            ThemeId::OpenCodeDark => opencode_tokens(),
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

// Spec palette (design specification, the source of truth): ink-black
// scaffold, sky primary, cyan accent, violet secondary. The declaration
// table keeps 256-color and basic ANSI approximations for each token so
// every depth stays coherent.

// OpenCode-flavored dark (values from opencode's published surface
// tokens): near-black canvas #0f0f0f, softly elevated composer/modal
// surfaces, off-white text, restrained blue primary, phosphor-green
// action accent. Terminal-palette echoes stay in code/diff rendering.
fn opencode_tokens() -> DeclaredTokens {
    DeclaredTokens {
        background: ((15, 15, 15), 233, Color::Black), // #0f0f0f
        surface: ((22, 22, 22), 234, Color::Black),    // #161616
        surface_elevated: ((31, 31, 31), 236, Color::Black), // #1f1f1f
        foreground: ((223, 223, 223), 253, Color::White), // #dfdfdf
        foreground_muted: ((148, 148, 148), 245, Color::Gray), // #949494
        primary: ((99, 126, 248), 111, Color::Blue),   // #637ef8
        secondary: ((162, 190, 232), 152, Color::Cyan), // #a2bee8
        accent: ((90, 247, 142), 48, Color::Green),    // #5af78e phosphor
        success: ((63, 185, 80), 71, Color::Green),    // #3fb950
        warning: ((251, 191, 36), 214, Color::Yellow), // #fbbf24
        error: ((248, 113, 113), 203, Color::Red),     // #f87171
        border: ((42, 42, 42), 236, Color::DarkGray),  // #2a2a2a
        border_focused: ((99, 126, 248), 111, Color::Blue),
        selection: ((45, 58, 102), 61, Color::Blue),
        code_background: ((5, 5, 5), 232, Color::Black), // #050505
    }
}

fn dark_tokens() -> DeclaredTokens {
    DeclaredTokens {
        background: ((11, 15, 20), 16, Color::Black),  // #0B0F14
        surface: ((17, 24, 39), 234, Color::DarkGray), // #111827
        surface_elevated: ((31, 41, 55), 236, Color::DarkGray), // #1F2937
        foreground: ((248, 250, 252), 231, Color::White), // #F8FAFC
        foreground_muted: ((148, 163, 184), 245, Color::Gray), // #94A3B8
        primary: ((96, 165, 250), 111, Color::Blue),   // #60A5FA
        secondary: ((167, 139, 250), 141, Color::Magenta), // #A78BFA
        accent: ((34, 211, 238), 81, Color::Cyan),     // #22D3EE
        success: ((52, 211, 153), 79, Color::Green),   // #34D399
        warning: ((251, 191, 36), 214, Color::Yellow), // #FBBF24
        error: ((248, 113, 113), 203, Color::Red),     // #F87171
        border: ((51, 65, 85), 238, Color::DarkGray),  // #334155
        border_focused: ((96, 165, 250), 111, Color::Blue),
        selection: ((37, 99, 235), 26, Color::Blue), // #2563EB derived from primary
        code_background: ((15, 23, 42), 235, Color::DarkGray), // #0F172A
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
    fn opencode_theme_matches_published_tokens() {
        let theme = Theme::resolve(ThemeId::OpenCodeDark, ColorDepth::TrueColor);
        let rgb = |c: Color| match c {
            Color::Rgb(r, g, b) => (r, g, b),
            _ => panic!("expected truecolor"),
        };
        assert_eq!(rgb(theme.tokens.background), (15, 15, 15)); // #0f0f0f
        assert_eq!(rgb(theme.tokens.surface), (22, 22, 22)); // #161616
        assert_eq!(rgb(theme.tokens.surface_elevated), (31, 31, 31)); // #1f1f1f
        assert_eq!(rgb(theme.tokens.foreground), (223, 223, 223)); // #dfdfdf
        assert_eq!(rgb(theme.tokens.foreground_muted), (148, 148, 148)); // #949494
        assert_eq!(rgb(theme.tokens.primary), (99, 126, 248)); // #637ef8
        assert_eq!(rgb(theme.tokens.accent), (90, 247, 142)); // #5af78e
        assert_eq!(theme.id, ThemeId::OpenCodeDark);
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

    #[test]
    fn dark_theme_matches_spec_tokens() {
        let theme = Theme::resolve(ThemeId::AgentosDark, ColorDepth::TrueColor);
        let rgb = |c: Color| match c {
            Color::Rgb(r, g, b) => (r, g, b),
            _ => panic!("expected truecolor"),
        };
        assert_eq!(rgb(theme.tokens.background), (11, 15, 20)); // #0B0F14
        assert_eq!(rgb(theme.tokens.surface), (17, 24, 39)); // #111827
        assert_eq!(rgb(theme.tokens.surface_elevated), (31, 41, 55)); // #1F2937
        assert_eq!(rgb(theme.tokens.primary), (96, 165, 250)); // #60A5FA
        assert_eq!(rgb(theme.tokens.secondary), (167, 139, 250)); // #A78BFA
        assert_eq!(rgb(theme.tokens.accent), (34, 211, 238)); // #22D3EE
        assert_eq!(rgb(theme.tokens.foreground), (248, 250, 252)); // #F8FAFC
        assert_eq!(rgb(theme.tokens.foreground_muted), (148, 163, 184)); // #94A3B8
        assert_eq!(rgb(theme.tokens.border), (51, 65, 85)); // #334155
        assert_eq!(rgb(theme.tokens.success), (52, 211, 153)); // #34D399
        assert_eq!(rgb(theme.tokens.warning), (251, 191, 36)); // #FBBF24
        assert_eq!(rgb(theme.tokens.error), (248, 113, 113)); // #F87171
    }
}
