//! The mascot: a small dragon in blocks, in the color of the person's choice.
//! It flaps its wings while the agent works, blinks now and then, and wiggles
//! when clicked.

use std::time::{Duration, Instant};

use agentos::config::MascotColor;
use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::theme::{self, Rgb, blend};

pub const COLS: u16 = 14;
pub const ROWS: u16 = 6;

/// Each cell holds two pixels, one above the other: the body `g`, the wing
/// `d`, the horns and belly `l` and the eye `e`. What is not drawn shows the
/// terminal.
type Frame = [&'static str; 12];

const REST: Frame = [
    ".......l...l..",
    "..dd...ggggg..",
    ".dddd..gggeggg",
    "ddddd..ggggggg",
    "d.dddd.ggg....",
    "....dddggl....",
    ".....dgggll...",
    "g....ggggll...",
    "gg...ggggglll.",
    ".gg.gggggll...",
    "..ggggggll....",
    ".....gg.gg....",
];

const WINGS_UP: Frame = [
    ".dd....l...l..",
    "dddd...ggggg..",
    "ddddd..gggeggg",
    "d.dddd.ggggggg",
    "...ddddggg....",
    ".....ddggl....",
    ".g...dgggll...",
    "gg...ggggll...",
    "g....ggggglll.",
    ".gg.gggggll...",
    "..ggggggll....",
    ".....gg.gg....",
];

/// The wing lies over the body, clear of the tail.
const WINGS_DOWN: Frame = [
    ".......l...l..",
    ".......ggggg..",
    ".......gggeggg",
    ".......ggggggg",
    ".......ggg....",
    ".....ddggl....",
    "....dddggll...",
    "g...dddggll...",
    "gg..dddggglll.",
    ".gg.ddgggll...",
    "..ggggggll....",
    ".....gg.gg....",
];

const BLINK: Frame = [
    REST[0],
    REST[1],
    ".dddd..ggggggg",
    REST[3],
    REST[4],
    REST[5],
    REST[6],
    REST[7],
    REST[8],
    REST[9],
    REST[10],
    REST[11],
];

const FLAP: [&Frame; 4] = [&REST, &WINGS_UP, &REST, &WINGS_DOWN];
/// How long one frame of a flap stays, in milliseconds.
const STEP: u64 = 160;
/// What it does when it wakes up: three flaps.
const HELLO: u64 = 3 * 4 * STEP;
/// At rest it blinks and flaps once in this time.
const CALM: u64 = 9000;
const BLINK_AT: u64 = 4000;
const FLAP_AT: u64 = CALM - 4 * STEP;

/// The colors of one dragon.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Scales {
    body: Color,
    wing: Color,
    light: Color,
    /// A bright one has a hole for an eye, a dark one an eye that glows.
    eye: Option<Color>,
}

impl Scales {
    pub fn of(color: MascotColor) -> Self {
        use MascotColor as M;
        match color {
            M::Green => Self::bright((47, 185, 143), Color::LightGreen, Color::Green),
            M::Cyan => Self::bright((54, 190, 214), Color::LightCyan, Color::Cyan),
            M::Blue => Self::bright((84, 148, 245), Color::LightBlue, Color::Blue),
            M::Violet => Self::bright((158, 122, 245), Color::LightMagenta, Color::Magenta),
            M::Pink => Self::bright((236, 112, 176), Color::LightMagenta, Color::Magenta),
            M::Red => Self::bright((232, 92, 86), Color::LightRed, Color::Red),
            M::Gold => Self::bright((236, 178, 62), Color::LightYellow, Color::Yellow),
            // The wing is lighter than the body, to show on a black terminal.
            M::Onyx => Self {
                body: theme::exact((50, 52, 61), Color::DarkGray),
                wing: theme::exact((74, 77, 90), Color::DarkGray),
                light: theme::exact((96, 100, 114), Color::Gray),
                eye: Some(theme::exact((214, 222, 235), Color::White)),
            },
            M::Obsidian => Self {
                body: theme::exact((74, 78, 92), Color::DarkGray),
                wing: theme::exact((158, 38, 52), Color::Red),
                light: theme::exact((134, 140, 158), Color::Gray),
                eye: Some(theme::exact((255, 184, 64), Color::LightYellow)),
            },
            M::Midnight => Self {
                body: theme::exact((58, 74, 124), Color::Blue),
                wing: theme::exact((104, 78, 196), Color::Magenta),
                light: theme::exact((134, 156, 216), Color::LightBlue),
                eye: Some(theme::exact((110, 232, 255), Color::LightCyan)),
            },
            M::Shadow => Self {
                body: theme::exact((82, 66, 108), Color::Magenta),
                wing: theme::exact((48, 132, 124), Color::Cyan),
                light: theme::exact((156, 134, 190), Color::LightMagenta),
                eye: Some(theme::exact((255, 214, 92), Color::LightYellow)),
            },
        }
    }

    /// Three colors to know it by in a list. The body of a dark one would not
    /// show on the chosen row.
    pub fn sample(self) -> [Color; 3] {
        match self.eye {
            Some(eye) => [self.light, self.wing, eye],
            None => [self.body, self.wing, self.light],
        }
    }

    /// One color, with a darker wing and a lighter belly. A terminal with 16
    /// colors has no lighter one.
    fn bright(body: Rgb, plain: Color, dark: Color) -> Self {
        Self {
            body: theme::exact(body, plain),
            wing: theme::exact(blend(body, (0, 0, 0), 0.33), dark),
            light: theme::exact(blend(body, (255, 255, 255), 0.45), plain),
            eye: None,
        }
    }
}

pub struct Dragon {
    woken: Instant,
}

impl Default for Dragon {
    fn default() -> Self {
        Self {
            woken: Instant::now(),
        }
    }
}

impl Dragon {
    pub fn wake(&mut self) {
        self.woken = Instant::now();
    }

    pub fn rows(&self, working: bool, color: MascotColor) -> Vec<Vec<Span<'static>>> {
        rows(pose(self.age(), working).0, Scales::of(color))
    }

    /// When it looks different next.
    pub fn moves_in(&self, working: bool) -> Duration {
        Duration::from_millis(pose(self.age(), working).1)
    }

    fn age(&self) -> u64 {
        self.woken.elapsed().as_millis() as u64
    }
}

/// The frame `age` milliseconds after it woke up, and how long it stays.
fn pose(age: u64, working: bool) -> (&'static Frame, u64) {
    let flap = |at: u64| (FLAP[(at / STEP % 4) as usize], STEP - at % STEP);
    if working || age < HELLO {
        return flap(age);
    }
    match (age - HELLO) % CALM {
        at @ 0..BLINK_AT => (&REST, BLINK_AT - at),
        at if at < BLINK_AT + STEP => (&BLINK, BLINK_AT + STEP - at),
        at @ ..FLAP_AT => (&REST, FLAP_AT - at),
        at => flap(at - FLAP_AT),
    }
}

fn rows(frame: &Frame, scales: Scales) -> Vec<Vec<Span<'static>>> {
    let color = |pixel: u8| match pixel {
        b'g' => Some(scales.body),
        b'd' => Some(scales.wing),
        b'l' => Some(scales.light),
        b'e' => scales.eye,
        _ => None,
    };
    let cell = |(top, bottom): (u8, u8)| match (color(top), color(bottom)) {
        (Some(t), Some(b)) if t == b => Span::styled("█", Style::default().fg(t)),
        (Some(t), Some(b)) => Span::styled("▀", Style::default().fg(t).bg(b)),
        (Some(t), None) => Span::styled("▀", Style::default().fg(t)),
        (None, Some(b)) => Span::styled("▄", Style::default().fg(b)),
        (None, None) => Span::raw(" "),
    };
    frame
        .chunks(2)
        .map(|pair| pair[0].bytes().zip(pair[1].bytes()).map(cell).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_has_the_same_size() {
        for frame in FLAP.into_iter().chain([&BLINK]) {
            assert!(frame.iter().all(|row| row.len() == COLS as usize));
            let scales = Scales::of(MascotColor::Green);
            assert_eq!(rows(frame, scales).len(), ROWS as usize);
        }
    }

    // spec: agentos-code.R-026
    #[test]
    fn the_wing_never_touches_the_tail() {
        for frame in FLAP {
            let places = |pixel: u8| {
                let rows = frame.iter().enumerate();
                rows.flat_map(move |(y, row)| {
                    let row = row.bytes().enumerate();
                    row.filter(move |(_, p)| *p == pixel)
                        .map(move |(x, _)| (x, y))
                })
            };
            // The tail is what stands up at the left end.
            for (x, y) in places(b'g').filter(|(x, y)| *x < 2 && *y < 9) {
                let near = |(a, b): (usize, usize)| a.abs_diff(x) < 2 && b.abs_diff(y) < 2;
                assert!(!places(b'd').any(near), "{frame:?}");
            }
        }
    }

    // spec: agentos-code.R-026
    #[test]
    fn a_dark_one_has_an_eye_that_glows_and_closes() {
        for color in [
            MascotColor::Onyx,
            MascotColor::Obsidian,
            MascotColor::Midnight,
            MascotColor::Shadow,
        ] {
            let scales = Scales::of(color);
            let glows = |frame| {
                let cells = rows(frame, scales).concat();
                cells.iter().any(|cell| cell.style.fg == scales.eye)
            };
            assert!(scales.eye.is_some() && glows(&REST) && !glows(&BLINK));
        }
        assert_eq!(Scales::of(MascotColor::Green).eye, None);
    }

    #[test]
    fn it_wiggles_then_rests_and_blinks_and_flaps_while_working() {
        assert_eq!(pose(STEP, false), (&WINGS_UP, STEP));
        assert_eq!(pose(HELLO, false), (&REST, BLINK_AT));
        assert_eq!(pose(HELLO + BLINK_AT, false), (&BLINK, STEP));
        assert_eq!(pose(HELLO + FLAP_AT + STEP, false).0, &WINGS_UP);
        assert_eq!(pose(HELLO + 4 * STEP + 3 * STEP, true).0, &WINGS_DOWN);
        // It never asks to be drawn again at once.
        assert!((0..30_000).all(|age| pose(age, false).1 > 0 && pose(age, true).1 > 0));
    }
}
