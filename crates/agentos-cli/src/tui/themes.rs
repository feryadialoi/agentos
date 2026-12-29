//! The themes of `/theme`. Without one the terminal decides (`AUTO`).

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};

use super::theme::{Rgb, blend};

/// The colors of the terminal, light or dark as it is.
pub const AUTO: &str = "auto";

/// What the named colors of the terminal are in a theme.
#[derive(Debug)]
pub struct Palette {
    pub name: &'static str,
    pub dark: bool,
    pub ground: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub red: Rgb,
    pub green: Rgb,
    pub yellow: Rgb,
    pub blue: Rgb,
    pub magenta: Rgb,
    pub cyan: Rgb,
}

const fn rgb(hex: u32) -> Rgb {
    ((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// Ground, text, dim, red, green, yellow, blue, magenta and cyan.
const fn palette(name: &'static str, dark: bool, colors: [u32; 9]) -> Palette {
    Palette {
        name,
        dark,
        ground: rgb(colors[0]),
        text: rgb(colors[1]),
        dim: rgb(colors[2]),
        red: rgb(colors[3]),
        green: rgb(colors[4]),
        yellow: rgb(colors[5]),
        blue: rgb(colors[6]),
        magenta: rgb(colors[7]),
        cyan: rgb(colors[8]),
    }
}

#[rustfmt::skip]
pub static THEMES: [Palette; 14] = [
    palette("dark", true, [0x15181c, 0xe4e7eb, 0x8b949e, 0xf47067, 0x57ab5a, 0xe0a83c, 0x60a5fa, 0xc297ff, 0x4cc3d9]),
    palette("light", false, [0xffffff, 0x1f2328, 0x656d76, 0xcf222e, 0x1a7f37, 0x9a6700, 0x2563eb, 0x8250df, 0x0b7a8c]),
    palette("catppuccin-mocha", true, [0x1e1e2e, 0xcdd6f4, 0x8f95b2, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xcba6f7, 0x94e2d5]),
    palette("catppuccin-latte", false, [0xeff1f5, 0x4c4f69, 0x6c6f85, 0xd20f39, 0x2b801d, 0xa26107, 0x1e66f5, 0x8839ef, 0x127b81]),
    palette("tokyo-night", true, [0x1a1b26, 0xc0caf5, 0x7f88b2, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff]),
    palette("gruvbox-dark", true, [0x282828, 0xebdbb2, 0xa89984, 0xfb4934, 0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c]),
    palette("gruvbox-light", false, [0xfbf1c7, 0x3c3836, 0x72675c, 0x9d0006, 0x6b660c, 0x96600f, 0x076678, 0x8f3f71, 0x3d7250]),
    palette("nord", true, [0x2e3440, 0xe5e9f0, 0x98a3b8, 0xda7e87, 0xa3be8c, 0xebcb8b, 0x88aede, 0xc09abb, 0x88c0d0]),
    palette("dracula", true, [0x282a36, 0xf8f8f2, 0x8f9bc4, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd]),
    palette("one-dark", true, [0x282c34, 0xc8cdd6, 0x8c94a3, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2]),
    palette("rose-pine", true, [0x191724, 0xe0def4, 0x908caa, 0xeb6f92, 0x6fb3a3, 0xf6c177, 0x86b7d6, 0xc4a7e7, 0x9ccfd8]),
    palette("rose-pine-dawn", false, [0xfaf4ed, 0x4b4668, 0x716c88, 0xb0476a, 0x34785f, 0x9c640f, 0x286983, 0x7a5fa3, 0x3a7c87]),
    palette("solarized-dark", true, [0x002b36, 0xb3c0c0, 0x7f9297, 0xe65e57, 0x9aab1a, 0xcfa01a, 0x4aa3e0, 0xdd5b98, 0x35b0a6]),
    palette("solarized-light", false, [0xfdf6e3, 0x43575d, 0x67767b, 0xc92f2c, 0x687500, 0x916900, 0x1f78b8, 0xc02f77, 0x1f7f78]),
];

pub fn find(name: &str) -> Option<&'static Palette> {
    THEMES.iter().find(|theme| theme.name == name)
}

impl Palette {
    /// The color that `named` has in this theme.
    fn color(&self, named: Color, ground: bool) -> Color {
        // The bright ones are a step towards the text.
        let bright = |color| blend(color, self.text, 0.25);
        let (r, g, b) = match named {
            Color::Reset if ground => self.ground,
            Color::Reset => self.text,
            Color::DarkGray => self.dim,
            Color::Red => self.red,
            Color::Green => self.green,
            Color::Yellow => self.yellow,
            Color::Blue => self.blue,
            Color::Magenta => self.magenta,
            Color::Cyan => self.cyan,
            Color::LightRed => bright(self.red),
            Color::LightGreen => bright(self.green),
            Color::LightYellow => bright(self.yellow),
            Color::LightBlue => bright(self.blue),
            Color::LightMagenta => bright(self.magenta),
            Color::LightCyan => bright(self.cyan),
            other => return other,
        };
        Color::Rgb(r, g, b)
    }

    /// Gives a drawn frame the colors of this theme.
    pub fn dress(&self, frame: &mut Buffer) {
        for cell in &mut frame.content {
            cell.fg = self.color(cell.fg, false);
            cell.bg = self.color(cell.bg, true);
            // Each terminal has its own idea of dim.
            if cell.modifier.contains(Modifier::DIM)
                && let (Color::Rgb(r, g, b), Color::Rgb(br, bg, bb)) = (cell.fg, cell.bg)
            {
                let (r, g, b) = blend((r, g, b), (br, bg, bb), 0.3);
                cell.fg = Color::Rgb(r, g, b);
                cell.modifier.remove(Modifier::DIM);
            }
        }
    }

    /// The colors that tell the themes apart in a list.
    pub fn sample(&self) -> [Color; 5] {
        [
            Color::Blue,
            Color::Green,
            Color::Yellow,
            Color::Red,
            Color::Magenta,
        ]
        .map(|named| self.color(named, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As WCAG has it.
    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let light = |(r, g, b): Rgb| {
            let part = |c: u8| {
                let c = f64::from(c) / 255.0;
                if c <= 0.03928 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * part(r) + 0.7152 * part(g) + 0.0722 * part(b)
        };
        let (a, b) = (light(a) + 0.05, light(b) + 0.05);
        a.max(b) / a.min(b)
    }

    #[test]
    fn every_theme_can_be_read() {
        for theme in &THEMES {
            let least = |color, least: f64, what: &str| {
                let is = contrast(color, theme.ground);
                assert!(is >= least, "{} {what}: {is:.2}", theme.name);
            };
            least(theme.text, 7.0, "text");
            least(theme.dim, 4.2, "dim");
            least(theme.red, 4.2, "red");
            least(theme.green, 4.2, "green");
            least(theme.yellow, 4.2, "yellow");
            least(theme.blue, 4.2, "blue");
            least(theme.magenta, 4.2, "magenta");
            least(theme.cyan, 4.2, "cyan");
            assert_eq!(theme.dark, contrast(theme.ground, (0, 0, 0)) < 4.0);
        }
    }

    #[test]
    fn a_frame_gets_the_colors_and_pictures_keep_theirs() {
        let mut frame = Buffer::empty(ratatui::layout::Rect::new(0, 0, 3, 1));
        frame.content[1].fg = Color::Blue;
        frame.content[2].fg = Color::Rgb(1, 2, 3);
        let theme = find("light").unwrap();
        theme.dress(&mut frame);
        assert_eq!(frame.content[0].bg, Color::Rgb(255, 255, 255));
        assert_eq!(frame.content[0].fg, Color::Rgb(0x1f, 0x23, 0x28));
        assert_eq!(frame.content[1].fg, Color::Rgb(0x25, 0x63, 0xeb));
        assert_eq!(frame.content[2].fg, Color::Rgb(1, 2, 3));
        assert!(find(AUTO).is_none());
    }
}
