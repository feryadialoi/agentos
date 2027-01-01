//! Images attached to messages: loading pasted or dropped files and the
//! clipboard, preparing them for the model, and thumbnails for the screen.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos_core::message::ContentBlock;
use image::GenericImageView;

/// An image waiting to be sent with the next message.
#[derive(Clone, Debug, PartialEq)]
pub struct Attachment {
    pub key: u64,
    pub label: String,
    pub media_type: String,
    pub data: Arc<Vec<u8>>,
    pub dims: (u32, u32),
}

impl Attachment {
    /// The image as the model gets it.
    pub fn block(&self) -> ContentBlock {
        ContentBlock::Image {
            media_type: self.media_type.clone(),
            data: (*self.data).clone(),
        }
    }
}

/// An uploaded thumbnail: its kitty image id and size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thumb {
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
}

/// The largest side sent to a model; bigger images are scaled down, the
/// size vision models work at anyway.
const MAX_SIDE: u32 = 1568;
/// Above this the image is re-encoded even when its size is fine.
const MAX_BYTES: usize = 3_500_000;

pub fn media_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];

/// The image files a paste names, when it is nothing but image paths (a
/// file dropped on the terminal, or a copied path). Handles `file://`
/// URLs, quotes and backslash-escaped spaces.
pub fn pasted_paths(text: &str) -> Option<Vec<PathBuf>> {
    let text = text.trim();
    if text.is_empty() || text.len() > 4096 {
        return None;
    }
    let mut paths = Vec::new();
    for part in split_paths(text) {
        let part = part.strip_prefix("file://").unwrap_or(&part).to_owned();
        let part = match part.strip_prefix("~/") {
            Some(rest) => format!("{}/{rest}", std::env::var("HOME").ok()?),
            None => part,
        };
        let path = PathBuf::from(&part);
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        if !EXTENSIONS.contains(&ext.as_str()) || !path.is_file() {
            return None;
        }
        paths.push(path);
    }
    (!paths.is_empty()).then_some(paths)
}

/// Splits on unescaped whitespace, honoring quotes and `\ `.
fn split_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', None) => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            ('\'' | '"', None) => quote = Some(c),
            (q, Some(open)) if q == open => quote = None,
            (c, None) if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (c, _) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// An image ready to send: its bytes, media type and original size.
#[derive(Debug)]
pub struct Prepared {
    pub data: Vec<u8>,
    pub media_type: String,
    pub dims: (u32, u32),
}

/// Prepares image bytes for a model: keeps them when small enough, else
/// scales to `MAX_SIDE` and re-encodes (PNG for images with transparency,
/// JPEG otherwise). Returns the bytes, media type and original size.
pub fn prepare(bytes: Vec<u8>) -> Result<Prepared, String> {
    let kind = media_type(&bytes).ok_or("not a PNG, JPEG, GIF or WebP image")?;
    let img = image::load_from_memory(&bytes).map_err(|e| format!("cannot read the image: {e}"))?;
    let dims = img.dimensions();
    if dims.0.max(dims.1) <= MAX_SIDE && bytes.len() <= MAX_BYTES {
        return Ok(Prepared {
            data: bytes,
            media_type: kind.to_owned(),
            dims,
        });
    }
    let img = if dims.0.max(dims.1) > MAX_SIDE {
        img.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let mut out = std::io::Cursor::new(Vec::new());
    let media = if img.color().has_alpha() {
        img.write_to(&mut out, image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        "image/png"
    } else {
        img.to_rgb8()
            .write_to(&mut out, image::ImageFormat::Jpeg)
            .map_err(|e| e.to_string())?;
        "image/jpeg"
    };
    Ok(Prepared {
        data: out.into_inner(),
        media_type: media.to_owned(),
        dims,
    })
}

pub fn load_file(path: &Path) -> Result<Prepared, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    prepare(bytes)
}

/// The image on the clipboard as PNG bytes (macOS), if there is one.
pub fn clipboard_png() -> Option<Vec<u8>> {
    let out = std::process::Command::new("osascript")
        .args(["-e", "the clipboard as «class PNGf»"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // Output looks like «data PNGf89504E47...»
    let text = String::from_utf8(out.stdout).ok()?;
    let hex = text.trim().strip_prefix("«data PNGf")?.strip_suffix('»')?;
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

/// A thumbnail at most `max_cols` x `max_rows` cells, keeping the aspect
/// ratio, as RGBA pixels with its size in pixels and cells.
pub fn thumbnail(
    bytes: &[u8],
    cell: (u16, u16),
    max_cols: u16,
    max_rows: u16,
) -> Option<(Vec<u8>, u32, u32, u16, u16)> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = img.dimensions();
    let (cw, ch) = (cell.0.max(1) as f64, cell.1.max(1) as f64);
    // Cells the full image would take, then scale to fit the box.
    let full_cols = w as f64 / cw;
    let full_rows = h as f64 / ch;
    let scale = (max_cols as f64 / full_cols)
        .min(max_rows as f64 / full_rows)
        .min(1.0);
    let cols = ((full_cols * scale).round() as u16).max(1);
    let rows = ((full_rows * scale).round() as u16).max(1);
    let px_w = (cols as f64 * cw) as u32;
    let px_h = (rows as f64 * ch) as u32;
    let small = img.resize_exact(
        px_w.max(1),
        px_h.max(1),
        image::imageops::FilterType::Triangle,
    );
    let rgba = small.to_rgba8();
    let (tw, th) = rgba.dimensions();
    Some((rgba.into_raw(), tw, th, cols, rows))
}

pub fn human_size(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{} KB", n / 1024)
    } else {
        format!("{:.1} MB", n as f64 / 1_048_576.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([10, 20, 30, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn sniffs_media_types() {
        assert_eq!(media_type(&png(2, 2)), Some("image/png"));
        assert_eq!(media_type(b"hello"), None);
    }

    #[test]
    fn small_images_are_sent_unchanged() {
        let bytes = png(100, 50);
        let p = prepare(bytes.clone()).unwrap();
        assert_eq!(p.data, bytes);
        assert_eq!(p.media_type, "image/png");
        assert_eq!(p.dims, (100, 50));
    }

    #[test]
    fn large_images_are_scaled_down() {
        let p = prepare(png(4000, 1000)).unwrap();
        assert_eq!(p.dims, (4000, 1000));
        let img = image::load_from_memory(&p.data).unwrap();
        assert_eq!(img.dimensions(), (1568, 392));
    }

    #[test]
    fn thumbnail_keeps_aspect_in_cells() {
        // 800x400 px with 10x20 px cells is 80x20 cells; fit into 40x12.
        let (_, w, h, cols, rows) = thumbnail(&png(800, 400), (10, 20), 40, 12).unwrap();
        assert_eq!((cols, rows), (40, 10));
        assert_eq!((w, h), (400, 200));
    }

    #[test]
    fn pasted_paths_need_existing_image_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("my shot.png");
        std::fs::write(&p, png(2, 2)).unwrap();
        let escaped = p.display().to_string().replace(' ', "\\ ");
        assert_eq!(pasted_paths(&escaped), Some(vec![p.clone()]));
        assert_eq!(
            pasted_paths(&format!("'{}'", p.display())),
            Some(vec![p.clone()])
        );
        assert_eq!(
            pasted_paths(&format!("file://{}", p.display()).replace(' ', "\\ ")),
            Some(vec![p])
        );
        assert_eq!(pasted_paths("just some text"), None);
        assert_eq!(pasted_paths("/no/such/file.png"), None);
    }
}
