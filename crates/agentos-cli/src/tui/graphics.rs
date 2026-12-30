//! Terminal graphics: capability probing and the kitty graphics protocol.
//!
//! Images are shown through kitty Unicode placeholders: the image is transmitted once with
//! a virtual placement, then drawn by writing U+10EEEE cells (row and column in combining
//! diacritics, image id in the 24-bit foreground color) into the ratatui buffer. The
//! terminal treats those cells as text, so scrolling, redraws and overlapping popups need
//! no image bookkeeping.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use flate2::Compression;
use flate2::write::ZlibEncoder;

use super::diacritics::DIACRITICS;

#[derive(Clone, Copy, Debug)]
pub struct Caps {
    pub kitty: bool,
    pub cell_w: u16,
    pub cell_h: u16,
}

impl Caps {
    /// Takes the cell size the terminal has now. Returns whether it is a new
    /// one.
    pub fn update_cell(&mut self) -> bool {
        if cell_size_override().is_some() {
            return false;
        }
        let Ok(ws) = crossterm::terminal::window_size() else {
            return false;
        };
        let w = ws.width.checked_div(ws.columns).unwrap_or(0);
        let h = ws.height.checked_div(ws.rows).unwrap_or(0);
        if w == 0 || h == 0 || (w, h) == (self.cell_w, self.cell_h) {
            return false;
        }
        (self.cell_w, self.cell_h) = (w, h);
        true
    }
}

/// Asks the terminal whether it speaks the kitty graphics protocol and how big a cell is.
/// Must run in raw mode, before anything else reads stdin.
pub fn probe() -> Caps {
    let mut caps = Caps {
        kitty: false,
        cell_w: 0,
        cell_h: 0,
    };
    caps.update_cell();

    // A 1x1 query image, the cell size report, the background color, then primary device
    // attributes. Every terminal answers DA1, so its reply marks the end of whatever else
    // came back.
    let query = "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[16t\x1b]11;?\x1b\\\x1b[c";
    let mut out = io::stdout();
    if out
        .write_all(query.as_bytes())
        .and_then(|_| out.flush())
        .is_ok()
    {
        let reply = read_until_da1(Duration::from_millis(600));
        caps.kitty = reply.contains("_Gi=31;OK");
        if let Some(ground) = parse_ground(&reply) {
            super::theme::set_ground(ground);
        }
        if let Some((h, w)) = parse_cell_size(&reply) {
            caps.cell_w = w;
            caps.cell_h = h;
        }
    }

    if let Some((w, h)) = cell_size_override() {
        caps.cell_w = w;
        caps.cell_h = h;
    }
    if caps.cell_w == 0 || caps.cell_h == 0 {
        caps.cell_w = 8;
        caps.cell_h = 16;
    }
    caps
}

/// Asks the terminal for its background again, after it may have changed
/// between light and dark. Nothing else may read stdin meanwhile.
pub fn probe_ground() -> bool {
    let mut out = io::stdout();
    let asked = out.write_all(b"\x1b]11;?\x1b\\\x1b[c");
    if asked.and_then(|()| out.flush()).is_err() {
        return false;
    }
    let reply = read_until_da1(Duration::from_millis(200));
    parse_ground(&reply).is_some_and(super::theme::set_ground)
}

/// Makes the background of the terminal that of the theme, so that no edge
/// of another color stays around the text. `None`: its own again.
pub fn paint_ground(ground: Option<(u8, u8, u8)>) {
    let mut out = io::stdout();
    let _ = match ground {
        Some((r, g, b)) => write!(out, "\x1b]11;rgb:{r:02x}/{g:02x}/{b:02x}\x1b\\"),
        None => write!(out, "\x1b]111\x1b\\"),
    };
    let _ = out.flush();
}

/// `AGENTOS_CELL_SIZE=WxH`, for terminals that report no cell size or a wrong one.
pub fn cell_size_override() -> Option<(u16, u16)> {
    let v = std::env::var("AGENTOS_CELL_SIZE").ok()?;
    let (w, h) = v.split_once('x')?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

fn read_until_da1(timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&mut pfd, 1, left.as_millis() as libc::c_int) };
        if ready <= 0 {
            break;
        }
        let mut chunk = [0u8; 512];
        // SAFETY: reads into a stack buffer of the given length.
        let n = unsafe { libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        if has_da1(&buf) {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn has_da1(buf: &[u8]) -> bool {
    let s = String::from_utf8_lossy(buf);
    s.match_indices("\x1b[?").any(|(i, _)| {
        let rest = &s[i + 3..];
        let end = rest.find(|c: char| !(c.is_ascii_digit() || c == ';'));
        end.is_some_and(|e| rest[e..].starts_with('c'))
    })
}

/// Parses `CSI 6 ; height ; width t`.
fn parse_cell_size(s: &str) -> Option<(u16, u16)> {
    let start = s.find("\x1b[6;")? + 4;
    let rest = &s[start..];
    let end = rest.find('t')?;
    let mut parts = rest[..end].split(';');
    let h = parts.next()?.parse().ok()?;
    let w = parts.next()?.parse().ok()?;
    (h > 0 && w > 0).then_some((h, w))
}

/// Parses the background color, `OSC 11 ; rgb:RRRR/GGGG/BBBB`.
fn parse_ground(s: &str) -> Option<(u8, u8, u8)> {
    let (_, rest) = s.split_once("\x1b]11;rgb:")?;
    let end = rest.find(['\x1b', '\x07'])?;
    let mut parts = rest[..end].split('/').map(|part| {
        // One to four hex digits; the first two say enough.
        let value = u32::from_str_radix(part, 16).ok()?;
        let most = (1_u32 << (4 * part.len().min(4))) - 1;
        Some((value * 255 / most.max(1)) as u8)
    });
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// Escapes that upload an RGBA image under `id` and create its virtual placement of
/// `cols` x `rows` cells. Nothing is drawn until placeholder cells reference it.
pub fn kitty_upload(id: u32, rgba: &[u8], w: u32, h: u32, cols: u16, rows: u16) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
        let compressed = z
            .write_all(rgba)
            .and_then(|_| z.finish())
            .unwrap_or_default();
        let payload = B64.encode(compressed);
        let bytes = payload.as_bytes();
        let chunks: Vec<&[u8]> = bytes.chunks(4096).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let more = u8::from(i + 1 < chunks.len());
            let control = if i == 0 {
                format!("a=t,f=32,s={w},v={h},o=z,i={id},q=2,m={more}")
            } else {
                format!("m={more}")
            };
            out.extend_from_slice(b"\x1b_G");
            out.extend_from_slice(control.as_bytes());
            out.push(b';');
            out.extend_from_slice(chunk);
            out.extend_from_slice(b"\x1b\\");
        }
    }
    out.extend_from_slice(format!("\x1b_Ga=p,U=1,i={id},c={cols},r={rows},q=2\x1b\\").as_bytes());
    out
}

/// Frees the image `id` and its placements.
pub fn kitty_delete(id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\").into_bytes()
}

/// The widest an image gets, in columns: placeholders cannot count further.
pub const MAX_COLS: u16 = DIACRITICS.len() as u16;

/// The text of one placeholder cell at `row`, `col` of an image.
pub fn placeholder(row: u16, col: u16) -> String {
    let mut s = String::with_capacity(12);
    s.push('\u{10EEEE}');
    s.push(DIACRITICS[row as usize]);
    s.push(DIACRITICS[col as usize]);
    s
}

static NEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A fresh image id. Ids start from a per-process base so two explorers in one terminal
/// never share images in one terminal, and stay within 24 bits for the foreground color.
pub fn alloc_id() -> u32 {
    use std::sync::atomic::Ordering;
    let _ = NEXT_ID.compare_exchange(
        0,
        (std::process::id() % 0x8000) * 0x100 + 1,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    loop {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed) & 0xFF_FFFF;
        if id != 0 {
            return id;
        }
    }
}

/// Image ids ride in the 24-bit foreground color, so they stay below 2^24 and above 0.
pub fn id_color(id: u32) -> ratatui::style::Color {
    ratatui::style::Color::Rgb((id >> 16) as u8, (id >> 8) as u8, id as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_reply() {
        let reply = "\x1b]11;rgb:1e1e/ffff/0000\x1b\\\x1b[?62;22c";
        assert_eq!(parse_ground(reply), Some((0x1e, 255, 0)));
        assert_eq!(
            parse_ground("\x1b]11;rgb:ff/00/80\x07"),
            Some((255, 0, 128))
        );
        assert_eq!(parse_ground("\x1b[?62;22c"), None);
    }

    #[test]
    fn cell_size_reply() {
        assert_eq!(
            parse_cell_size("\x1b_Gi=31;OK\x1b\\\x1b[6;34;16t\x1b[?62;22c"),
            Some((34, 16))
        );
        assert_eq!(parse_cell_size("\x1b[?1;2c"), None);
    }

    #[test]
    fn da1_detection() {
        assert!(has_da1(b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c"));
        assert!(!has_da1(b"\x1b_Gi=31;OK\x1b\\"));
    }

    #[test]
    fn placeholder_cells() {
        assert_eq!(placeholder(0, 0), "\u{10EEEE}\u{0305}\u{0305}");
        assert_eq!(placeholder(1, 2), "\u{10EEEE}\u{030D}\u{030E}");
    }

    #[test]
    fn upload_chunks_end_with_placement() {
        let rgba = vec![255u8; 64 * 64 * 4];
        let out = String::from_utf8(kitty_upload(7, &rgba, 64, 64, 8, 4)).unwrap();
        assert!(out.starts_with("\x1b_Ga=t,f=32,s=64,v=64,o=z,i=7,q=2,m="));
        assert!(out.ends_with("\x1b_Ga=p,U=1,i=7,c=8,r=4,q=2\x1b\\"));
    }
}
