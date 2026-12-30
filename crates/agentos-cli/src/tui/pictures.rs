//! Pictures the TUI draws itself: Mermaid diagrams and SVG in answers, and
//! the chart of token use. They are drawn as pixels off the event loop and
//! shown through the kitty protocol (`graphics.rs`).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::LazyLock;

use merman::svg::SvgPipeline;
use merman::theme::{Appearance, ThemeCompiler, ThemeSelection};
use merman::{OperationControl, RenderOutput, RenderRequest, Renderer, SvgRequest};
use resvg::tiny_skia::{self, Paint, PathBuilder, Pixmap, Stroke, Transform};
use resvg::usvg;

use super::diff::Change;
use super::graphics::MAX_COLS;
use super::images::Thumb;
use super::{charts, theme};

/// Longer sources stay text.
const MAX_SOURCE: usize = 50_000;
/// The highest a picture gets, in rows.
const MAX_ROWS: u16 = 24;
/// The widest a chart gets, in columns.
const MAX_CHART: u16 = 120;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    Mermaid,
    Svg,
    Chart,
}

impl Kind {
    /// What a code fence with this language and text is a picture of.
    pub fn of(language: &str, source: &str) -> Option<Self> {
        let is_svg = || source.trim_start().starts_with("<svg");
        match language.to_ascii_lowercase().as_str() {
            _ if source.len() > MAX_SOURCE => None,
            "mermaid" | "mmd" => Some(Self::Mermaid),
            "chart" | "chartos" => Some(Self::Chart),
            "svg" | "xml" | "html" | "" if is_svg() => Some(Self::Svg),
            _ => None,
        }
    }

    /// What a file that was written as a whole is a picture of.
    pub fn of_file(change: &Change) -> Option<Self> {
        let (_, extension) = change.path.rsplit_once('.')?;
        let is = matches!(extension, "svg" | "mmd" | "mermaid") && change.whole;
        is.then(|| Self::of(extension, &change.new)).flatten()
    }
}

/// A picture to draw for this many columns.
#[derive(Debug)]
pub struct Wanted {
    pub key: u64,
    pub kind: Kind,
    pub source: String,
    pub cols: u16,
}

/// Pixels (RGBA, straight alpha) and the cells they cover.
pub struct Image {
    pub rgba: Vec<u8>,
    pub size: (u32, u32),
    pub cells: (u16, u16),
}

#[derive(Default)]
struct Slot {
    /// The width it was asked for.
    cols: u16,
    /// It is being drawn. The next width waits for the end of it, so that
    /// a window that is being resized does not start a drawing per column.
    busy: bool,
    thumb: Option<Thumb>,
    failed: Option<String>,
}

/// What a code block shows of its picture right now.
pub enum Shown {
    /// The terminal shows no pictures.
    Never,
    Drawing,
    Thumb(Thumb),
    Failed(String),
}

/// The pictures of a conversation, by source.
#[derive(Default)]
pub struct Pictures {
    /// Whether the terminal can show them.
    pub on: bool,
    slots: RefCell<HashMap<u64, Slot>>,
    wanted: RefCell<Vec<Wanted>>,
    /// Counts up with each change, to draw the text around them again.
    rev: Cell<u64>,
}

impl Pictures {
    pub fn rev(&self) -> u64 {
        self.rev.get()
    }

    /// The picture for `cols` columns. One that is not there yet is wanted
    /// from now on.
    pub fn show(&self, kind: Kind, source: &str, cols: u16) -> Shown {
        if !self.on {
            return Shown::Never;
        }
        let cols = cols.min(MAX_COLS);
        let mut hasher = DefaultHasher::new();
        (kind, source).hash(&mut hasher);
        let key = hasher.finish();
        let mut slots = self.slots.borrow_mut();
        let slot = slots.entry(key).or_default();
        if slot.cols != cols && !slot.busy {
            slot.cols = cols;
            slot.busy = true;
            slot.failed = None;
            self.wanted.borrow_mut().push(Wanted {
                key,
                kind,
                source: source.to_owned(),
                cols,
            });
        }
        match (&slot.failed, slot.thumb) {
            (Some(why), _) => Shown::Failed(why.clone()),
            // After a resize the old one stays until the new one is there,
            // cut off where it is too wide.
            (None, Some(thumb)) => Shown::Thumb(Thumb {
                cols: thumb.cols.min(cols),
                ..thumb
            }),
            _ => Shown::Drawing,
        }
    }

    /// The cells have another size now: all pictures are drawn again.
    pub fn redraw(&self) {
        for slot in self.slots.borrow_mut().values_mut() {
            slot.cols = 0;
        }
        self.rev.set(self.rev.get() + 1);
    }

    pub fn take_wanted(&self) -> Vec<Wanted> {
        self.wanted.take()
    }

    /// Takes a finished picture and returns the one it replaces.
    pub fn drawn(&self, key: u64, result: Result<Thumb, String>) -> Option<Thumb> {
        self.rev.set(self.rev.get() + 1);
        let mut slots = self.slots.borrow_mut();
        let slot = slots.get_mut(&key)?;
        slot.busy = false;
        match result {
            Ok(thumb) => slot.thumb.replace(thumb),
            Err(why) => {
                slot.failed = Some(why);
                slot.thumb.take()
            }
        }
    }
}

thread_local! {
    static DRAWING: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread draws a picture: a panic then costs only the picture.
pub fn drawing() -> bool {
    DRAWING.get()
}

/// Draws a picture. Slow the first time, when it looks for fonts.
pub fn draw(wanted: &Wanted, cell: (u16, u16)) -> Result<Image, String> {
    DRAWING.set(true);
    let drawn = std::panic::catch_unwind(|| {
        let svg = match wanted.kind {
            Kind::Mermaid => mermaid(&wanted.source)?,
            Kind::Svg => wanted.source.clone(),
            // As wide as there is room, up to where bars get far apart.
            Kind::Chart => {
                let (cell_w, cell_h) = (f64::from(cell.0.max(1)), f64::from(cell.1.max(1)));
                let cols = f64::from(wanted.cols.min(MAX_CHART));
                let most = f64::from(MAX_ROWS) * charts::ROW;
                charts::svg(&wanted.source, cols * cell_w / cell_h * charts::ROW, most)?
            }
        };
        raster(&svg, wanted, cell)
    });
    DRAWING.set(false);
    drawn.unwrap_or_else(|_| Err("the drawing failed".into()))
}

fn mermaid(source: &str) -> Result<String, String> {
    let appearance = match theme::is_dark() {
        true => Appearance::Dark,
        false => Appearance::Light,
    };
    let document = br##"{"schema_version":2,"extends":"studio","seed":{"accent":"#3B82F6"}}"##;
    let look = ThemeCompiler::new()
        .compile_json(document, Some(appearance))
        .map_err(|error| error.to_string())?;
    let mut request = SvgRequest::default().with_native_theme(ThemeSelection::compiled(look));
    request.pipeline = Some(SvgPipeline::resvg_safe());
    let request = RenderRequest::svg(source, OperationControl::new(), request);
    match Renderer::new().render(request) {
        Ok(RenderOutput::Svg(Some(svg))) => Ok(svg.svg().to_owned()),
        Ok(_) => Err("this is no Mermaid diagram".into()),
        Err(error) => Err(error.to_string()),
    }
}

fn raster(svg: &str, wanted: &Wanted, cell: (u16, u16)) -> Result<Image, String> {
    let cols = wanted.cols;
    static FONTS: LazyLock<usvg::FontdbResolver> = LazyLock::new(usvg::FontdbResolver::system);
    let options = usvg::Options {
        font_family: "Helvetica".into(),
        ..usvg::Options::default()
    };
    let resolvers = usvg::Resolvers {
        font: &*FONTS,
        // The model wrote this: it must not read files of this computer.
        image_href: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _, _| None),
            ..usvg::ImageHrefResolver::default()
        },
    };
    let tree = usvg::Tree::from_str(svg, &options, &resolvers).map_err(|e| e.to_string())?;
    let (cell_w, cell_h) = (f32::from(cell.0.max(1)), f32::from(cell.1.max(1)));
    let (w, h) = (tree.size().width(), tree.size().height());
    // Text of the usual 16 px gets about the size of the terminal's own.
    let scale = (cell_h / 20.0)
        .min(f32::from(cols) * cell_w / w)
        .min(f32::from(MAX_ROWS) * cell_h / h);
    let cells = (
        ((w * scale / cell_w).ceil() as u16).clamp(1, cols.max(1)),
        ((h * scale / cell_h).ceil() as u16).clamp(1, MAX_ROWS),
    );
    let size = (
        u32::from(cells.0) * u32::from(cell.0.max(1)),
        u32::from(cells.1) * u32::from(cell.1.max(1)),
    );
    let mut pixels = Pixmap::new(size.0, size.1).ok_or("the picture has no size")?;
    // A drawing without a ground of its own is made for a light page: a dark
    // terminal would hide its black lines.
    if wanted.kind == Kind::Svg && theme::is_dark() {
        pixels.fill(tiny_skia::Color::WHITE);
    }
    let left = (size.0 as f32 - w * scale) / 2.0;
    let top = (size.1 as f32 - h * scale) / 2.0;
    let place = Transform::from_scale(scale, scale).post_translate(left, top);
    resvg::render(&tree, place, &mut pixels.as_mut());
    Ok(image(pixels, size, cells))
}

fn image(pixels: Pixmap, size: (u32, u32), cells: (u16, u16)) -> Image {
    let straight = pixels.pixels().iter().flat_map(|pixel| {
        let c = pixel.demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    });
    Image {
        rgba: straight.collect(),
        size,
        cells,
    }
}

/// The values as a line over a fading ground, the last one marked. The
/// colors go up from teal to red, which is where `limit` is.
pub fn chart(values: &[u64], limit: u64, cell: (u16, u16), cells: (u16, u16)) -> Option<Image> {
    let size = (
        u32::from(cells.0) * u32::from(cell.0),
        u32::from(cells.1) * u32::from(cell.1),
    );
    let mut pixels = Pixmap::new(size.0, size.1)?;
    let (w, h) = (size.0 as f32, size.1 as f32);
    let line = f32::from(cell.1) / 11.0;
    let dot = line * 2.0;
    let most = values.iter().copied().max().filter(|most| *most > 0)? as f32;
    let top_part = most / (limit as f32).max(most);
    let color = |part: f32, alpha| {
        let (r, g, b) = theme::ramp_rgb(part);
        tiny_skia::Color::from_rgba8(r, g, b, alpha)
    };
    // From the top down, `alpha` at both ends.
    let gradient = |top: u8, bottom: u8| {
        let stops = (0..=8_u8).map(|i| {
            let down = f32::from(i) / 8.0;
            let alpha = f32::from(top) + (f32::from(bottom) - f32::from(top)) * down;
            tiny_skia::GradientStop::new(down, color(top_part * (1.0 - down), alpha as u8))
        });
        tiny_skia::LinearGradient::new(
            tiny_skia::Point::from_xy(0.0, 0.0),
            tiny_skia::Point::from_xy(0.0, h),
            stops.collect(),
            tiny_skia::SpreadMode::Pad,
            Transform::identity(),
        )
    };
    let y = |value: u64| {
        let part = value as f32 / most;
        h - line - part * (h - 2.0 * dot - line)
    };
    // One value is a level line.
    let steps = values.len().saturating_sub(1).max(1) as f32;
    let mut points: Vec<(f32, f32)> = values
        .iter()
        .enumerate()
        .map(|(i, value)| (dot + i as f32 / steps * (w - 2.0 * dot), y(*value)))
        .collect();
    if let [(_, only)] = points[..] {
        points.push((w - dot, only));
    }
    let (first, last) = (*points.first()?, *points.last()?);

    // Smooth, with level ends at each point, so it never overshoots.
    let mut path = PathBuilder::new();
    path.move_to(first.0, first.1);
    for pair in points.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        let middle = (x0 + x1) / 2.0;
        path.cubic_to(middle, y0, middle, y1, x1, y1);
    }
    let mut under = path.clone();
    under.line_to(last.0, h);
    under.line_to(first.0, h);
    under.close();

    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.shader = gradient(150, 12)?;
    let rule = tiny_skia::FillRule::Winding;
    pixels.fill_path(&under.finish()?, &paint, rule, Transform::identity(), None);
    paint.shader = gradient(255, 255)?;
    let stroke = Stroke {
        width: line,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Stroke::default()
    };
    pixels.stroke_path(
        &path.finish()?,
        &paint,
        &stroke,
        Transform::identity(),
        None,
    );
    let end = PathBuilder::from_circle(last.0, last.1, dot)?;
    pixels.fill_path(&end, &paint, rule, Transform::identity(), None);
    Some(image(pixels, size, cells))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIAGRAM: &str = "flowchart LR\n  a[Terminal] -->|ACP| b[Agent]\n";

    fn wanted(kind: Kind, source: &str) -> Wanted {
        Wanted {
            key: 1,
            kind,
            source: source.into(),
            cols: 60,
        }
    }

    #[test]
    fn a_diagram_becomes_pixels_that_fill_whole_cells() {
        let image = draw(&wanted(Kind::Mermaid, DIAGRAM), (10, 20)).unwrap();
        let (cols, rows) = image.cells;
        assert!(cols <= 60 && cols > 10, "{cols}");
        assert_eq!(image.size, (u32::from(cols) * 10, u32::from(rows) * 20));
        assert_eq!(image.rgba.len() as u32, image.size.0 * image.size.1 * 4);
    }

    #[test]
    fn a_chart_fills_the_width_and_is_not_scaled() {
        for (i, source) in charts::tests::SAMPLES.iter().enumerate() {
            let image = draw(
                &wanted(Kind::of("chart", source).unwrap(), source),
                (18, 40),
            )
            .unwrap();
            assert_eq!(image.cells.0, 60);
            // To look at them: AGENTOS_CHARTS names a folder.
            if let Some(folder) = std::env::var_os("AGENTOS_CHARTS") {
                let size = tiny_skia::IntSize::from_wh(image.size.0, image.size.1).unwrap();
                let faded = image.rgba.chunks_exact(4).flat_map(|p| {
                    let of = |c: u8| (u16::from(c) * u16::from(p[3]) / 255) as u8;
                    [of(p[0]), of(p[1]), of(p[2]), p[3]]
                });
                let pixels = Pixmap::from_vec(faded.collect(), size).unwrap();
                let file = std::path::Path::new(&folder).join(format!("chart{i}.png"));
                pixels.save_png(file).unwrap();
            }
        }
    }

    #[test]
    fn both_branches_of_a_sequence_are_drawn() {
        let source = "sequenceDiagram\n  A->>B: ask\n  alt yes\n  B->>A: fine\n  else no\n  B->>A: refused\n  end\n";
        let svg = mermaid(source).unwrap();
        assert!(svg.contains("fine") && svg.contains("refused"), "{svg}");
    }

    #[test]
    fn a_broken_diagram_says_why() {
        let why = draw(
            &wanted(Kind::Mermaid, "flowchart LR\n A[open --> B"),
            (10, 20),
        );
        assert!(why.err().unwrap().contains("Unterminated"));
        assert!(!drawing());
    }

    #[test]
    fn an_svg_does_not_read_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("red.svg");
        let square = |inner: &str| {
            format!("<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>{inner}</svg>")
        };
        std::fs::write(&file, square("<rect width='40' height='40' fill='red'/>")).unwrap();
        let source = square(&format!(
            "<image href='{}' width='40' height='40'/><circle cx='5' cy='5' r='2'/>",
            file.display()
        ));
        let image = draw(&wanted(Kind::Svg, &source), (10, 20)).unwrap();
        let red = |p: &[u8]| p[0] > 200 && p[1] < 60;
        assert!(!image.rgba.chunks_exact(4).any(red));
    }

    #[test]
    fn a_fence_is_a_picture_only_when_it_is_one() {
        assert_eq!(Kind::of("mermaid", DIAGRAM), Some(Kind::Mermaid));
        assert_eq!(Kind::of("xml", " <svg/>"), Some(Kind::Svg));
        assert_eq!(Kind::of("xml", "<a/>"), None);
        assert_eq!(Kind::of("rust", "fn main() {}"), None);
    }

    #[test]
    fn a_picture_is_asked_for_once_per_width() {
        let pictures = Pictures {
            on: true,
            ..Pictures::default()
        };
        let show = |cols| pictures.show(Kind::Mermaid, DIAGRAM, cols);
        assert!(matches!(show(60), Shown::Drawing));
        assert!(matches!(show(60), Shown::Drawing));
        let asked = pictures.take_wanted();
        assert_eq!(asked.len(), 1);
        let thumb = Thumb {
            id: 7,
            cols: 50,
            rows: 4,
        };
        assert!(pictures.drawn(asked[0].key, Ok(thumb)).is_none());
        assert!(matches!(show(60), Shown::Thumb(_)));
        assert!(pictures.take_wanted().is_empty());
        // Narrower: what fits of the old one stays, and one new one is drawn
        // at a time, however many widths go by.
        for cols in (30..=40).rev() {
            assert!(matches!(show(cols), Shown::Thumb(t) if t.cols == cols));
        }
        let asked = pictures.take_wanted();
        assert_eq!(asked.iter().map(|w| w.cols).collect::<Vec<_>>(), [40]);
        pictures.drawn(asked[0].key, Ok(thumb));
        show(30);
        assert_eq!(pictures.take_wanted()[0].cols, 30);
    }

    #[test]
    fn a_picture_is_no_wider_than_its_cells_can_count() {
        let pictures = Pictures {
            on: true,
            ..Pictures::default()
        };
        pictures.show(Kind::Mermaid, DIAGRAM, 400);
        assert_eq!(pictures.take_wanted()[0].cols, MAX_COLS);
        // The last column has a cell.
        crate::tui::graphics::placeholder(0, MAX_COLS - 1);
    }

    #[test]
    fn the_chart_draws_one_value_and_many() {
        for values in [&[5][..], &[1, 9, 4, 12]] {
            let image = chart(values, 20, (10, 20), (30, 4)).unwrap();
            assert_eq!(image.size, (300, 80));
            assert!(image.rgba.iter().any(|b| *b > 0));
        }
        assert!(chart(&[], 20, (10, 20), (30, 4)).is_none());
    }
}
