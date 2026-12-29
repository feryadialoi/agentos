//! The mascot: a small dragon in blocks of two shades. It flaps its wings
//! while the agent works, blinks now and then, and wiggles when clicked.

use std::time::{Duration, Instant};

use ratatui::style::Style;
use ratatui::text::Span;

use super::theme;

pub const COLS: u16 = 16;
pub const ROWS: u16 = 5;

/// Each cell holds two pixels, one above the other; what is not drawn shows
/// the terminal.
type Frame = [&'static str; 10];

const REST: Frame = [
    "..........g..g..",
    "...d......gggg..",
    ".ddd.....gg.gggg",
    "ddddd....ggggggg",
    "ddddd....gggg...",
    "d.dddd..ggggg...",
    "....ddggggggg...",
    "g...gggggggggg..",
    "gggggggggggg....",
    "....gg...gg.....",
];

const WINGS_UP: Frame = [
    ".dd.......g..g..",
    "dddd......gggg..",
    "ddddd....gg.gggg",
    "d.dddd...ggggggg",
    "...ddd...gggg...",
    "...dddd.ggggg...",
    "gg..ddggggggg...",
    ".g..gggggggggg..",
    ".ggggggggggg....",
    "....gg...gg.....",
];

const WINGS_DOWN: Frame = [
    "..........g..g..",
    "..........gggg..",
    ".........gg.gggg",
    ".........ggggggg",
    "..dddd...gggg...",
    ".ddddd..ggggg...",
    "dddddddgggggg...",
    "dd.dgggggggggg..",
    "d.gggggggggg....",
    "gg..gg...gg.....",
];

const BLINK: Frame = [
    REST[0],
    REST[1],
    ".ddd.....ggggggg",
    REST[3],
    REST[4],
    REST[5],
    REST[6],
    REST[7],
    REST[8],
    REST[9],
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

    pub fn rows(&self, working: bool) -> Vec<Vec<Span<'static>>> {
        rows(pose(self.age(), working).0)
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

fn rows(frame: &Frame) -> Vec<Vec<Span<'static>>> {
    let color = |pixel: u8| match pixel {
        b'g' => Some(theme::dragon(true)),
        b'd' => Some(theme::dragon(false)),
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
            assert_eq!(rows(frame).len(), ROWS as usize);
        }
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
