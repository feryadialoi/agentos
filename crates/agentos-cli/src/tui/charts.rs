//! Charts in answers: a fence marked `chart` that holds the JSON ChartOS
//! reads (`chartos --source json`), and `bar` besides. A chart becomes an
//! SVG, which `pictures.rs` draws as it draws any other.

use std::fmt::Write as _;

use serde_json::Value;

use super::client::millis;
use super::theme;
use crate::acp::records::rfc3339;

/// Height of one terminal row in the SVG.
pub const ROW: f64 = 20.0;
const TEXT: f64 = 14.5;
const MOST_SERIES: usize = 8;
const MOST_POINTS: usize = 5000;
const MOST_PANELS: usize = 4;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Type {
    Line,
    Bar,
    Histogram,
    Heatmap,
    Stat,
}

#[derive(Debug)]
struct Panel {
    kind: Type,
    title: String,
    unit: String,
    series: Vec<Series>,
    /// Count per bucket by its upper bound, in order.
    buckets: Vec<(f64, f64)>,
}

#[derive(Debug)]
struct Series {
    name: String,
    points: Vec<Point>,
}

#[derive(Debug)]
struct Point {
    /// Milliseconds since 1970, when it has a time.
    at: Option<f64>,
    label: String,
    value: f64,
}

/// The chart of `source`, `w` wide. As high as it needs, at most `most`.
pub fn svg(source: &str, w: f64, most: f64) -> Result<String, String> {
    let doc: Value = serde_json::from_str(source).map_err(|error| format!("no JSON: {error}"))?;
    let panels = match doc["panels"].as_array() {
        Some(panels) => panels.iter().map(panel).collect::<Result<Vec<_>, _>>()?,
        None => vec![panel(&doc)?],
    };
    if panels.is_empty() || panels.len() > MOST_PANELS {
        return Err(format!("a chart has 1 to {MOST_PANELS} panels"));
    }
    // Two beside each other where there is room.
    let gap = ROW;
    let beside = if panels.len() > 1 && w >= 760.0 { 2 } else { 1 };
    let cell_w = (w - gap * (beside - 1) as f64) / beside as f64;
    let lines = panels.len().div_ceil(beside) as f64;
    let room = (most - gap * (lines - 1.0)) / lines;
    let (mut out, mut top) = (String::new(), 0.0);
    for pair in panels.chunks(beside) {
        let high = pair.iter().map(|p| p.height(cell_w)).fold(0.0, f64::max);
        let high = high.min(room).max(3.0 * ROW);
        for (i, panel) in pair.iter().enumerate() {
            let left = i as f64 * (cell_w + gap);
            let id = format!("{}-{i}", top as u32);
            let inner = panel.draw(cell_w, high, &id)?;
            let _ = write!(
                out,
                r#"<g transform="translate({left:.1} {top:.1})">{inner}</g>"#
            );
        }
        top += high + gap;
    }
    let h = top - gap;
    Ok(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w:.1}" height="{h:.1}" viewBox="0 0 {w:.1} {h:.1}" font-family="Helvetica" font-size="{TEXT}">{out}</svg>"#
    ))
}

fn panel(value: &Value) -> Result<Panel, String> {
    let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
    let labels: Vec<String> = list(&value["labels"]).map(word).collect();
    let mut buckets = Vec::new();
    for (bound, count) in value["buckets"].as_object().into_iter().flatten() {
        let bound = match bound.trim_start_matches('+') {
            "Inf" | "inf" => f64::INFINITY,
            bound => bound.parse().map_err(|_| format!("bad bucket '{bound}'"))?,
        };
        buckets.push((bound, number(count).ok_or("a bucket has no count")?));
    }
    buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut series = Vec::new();
    for (i, one) in list(&value["series"]).enumerate() {
        let name = one["name"].as_str().map(str::to_owned);
        let name = name.unwrap_or_else(|| format!("series {}", i + 1));
        let points = one["points"].as_array().or(one["values"].as_array());
        let single = [one["value"].clone()];
        let points = points.map_or(&single[..], Vec::as_slice);
        let points = points.iter().enumerate().filter_map(|(at, value)| {
            let label = labels.get(at).cloned();
            point(value, label.unwrap_or_else(|| (at + 1).to_string()), &name)
        });
        let points = points.collect::<Result<Vec<_>, _>>()?;
        series.push(Series { name, points });
    }
    let kind = match value["type"].as_str() {
        None if !buckets.is_empty() => Type::Histogram,
        None if !labels.is_empty() => Type::Bar,
        None | Some("timeseries" | "graph" | "line" | "area") => Type::Line,
        Some("bar" | "barchart" | "column") => Type::Bar,
        Some("histogram" | "bargauge") => Type::Histogram,
        Some("heatmap") => Type::Heatmap,
        Some("stat" | "gauge") => Type::Stat,
        Some(other) => return Err(format!("no chart type '{other}'")),
    };
    let points: usize = series.iter().map(|s| s.points.len()).sum();
    match kind {
        Type::Histogram if buckets.iter().all(|(_, count)| *count <= 0.0) => {
            return Err("a histogram needs `buckets`".into());
        }
        Type::Histogram => {}
        _ if points == 0 => return Err("no `series` with points".into()),
        _ if points > MOST_POINTS => return Err(format!("more than {MOST_POINTS} points")),
        Type::Line | Type::Bar if series.len() > MOST_SERIES => {
            return Err(format!("more than {MOST_SERIES} series"));
        }
        _ => {}
    }
    Ok(Panel {
        kind,
        title: text("title"),
        unit: text("unit"),
        series,
        buckets,
    })
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn word(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn number(value: &Value) -> Option<f64> {
    let number = value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok());
    number.filter(|number| number.is_finite())
}

/// `[time or label, value]`, or a bare value. A gap (`null`) is nothing.
fn point(value: &Value, label: String, series: &str) -> Option<Result<Point, String>> {
    let (at, value) = match value.as_array().map(Vec::as_slice) {
        Some([at, value]) => (Some(at), value),
        _ => (None, value),
    };
    if value.is_null() {
        return None;
    }
    let Some(number) = number(value) else {
        return Some(Err(format!(
            "series '{series}': bad number '{}'",
            word(value)
        )));
    };
    let (at, label) = match at {
        Some(Value::String(text)) => (millis(text).map(|ms| ms as f64), text.clone()),
        // A small number is a place on the axis, not a time.
        Some(at) => match at.as_f64() {
            Some(ms) if ms > 1e11 => (Some(ms), rfc3339(ms as u64)),
            _ => (None, word(at)),
        },
        None => (None, label),
    };
    Some(Ok(Point {
        at,
        label,
        value: number,
    }))
}

// ----- numbers and words -----

/// At most three digits that matter, with `k`, `M` and so on.
fn short(value: f64) -> String {
    let (size, scaled) = match value.abs() {
        n if n >= 1e9 => ("B", value / 1e9),
        n if n >= 1e6 => ("M", value / 1e6),
        n if n >= 1e4 => ("k", value / 1e3),
        _ => ("", value),
    };
    let digits = match scaled.abs() {
        n if n >= 100.0 => 0,
        n if n >= 10.0 => 1,
        n if n >= 1.0 || n == 0.0 => 2,
        _ => 3,
    };
    let text = format!("{scaled:.digits$}");
    let text = match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.'),
        false => &text,
    };
    format!("{}{size}", if text == "-0" { "0" } else { text })
}

fn with_unit(value: f64, unit: &str) -> String {
    let size = value.abs();
    match unit {
        "s" | "ms" => {
            let ms = if unit == "s" { value * 1000.0 } else { value };
            match ms.abs() {
                0.0 => "0".into(),
                n if n < 1000.0 => format!("{}ms", short(ms)),
                n if n < 120_000.0 => format!("{}s", short(ms / 1000.0)),
                n if n < 7_200_000.0 => format!("{}min", short(ms / 60_000.0)),
                _ => format!("{}h", short(ms / 3_600_000.0)),
            }
        }
        "bytes" | "B" => match size {
            n if n >= 1e9 => format!("{} GB", short(value / 1e9)),
            n if n >= 1e6 => format!("{} MB", short(value / 1e6)),
            n if n >= 1e3 => format!("{} kB", short(value / 1e3)),
            _ => format!("{} B", short(value)),
        },
        "percent" | "%" => format!("{}%", short(value)),
        "reqps" => format!("{}/s", short(value)),
        "" | "short" | "none" => short(value),
        "$" | "€" | "£" | "¥" => format!("{unit}{}", short(value)),
        unit => format!("{} {unit}", short(value)),
    }
}

fn escape(text: &str) -> String {
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    text.replace('>', "&gt;").replace('"', "&quot;")
}

/// About how wide Helvetica sets `text`.
fn wide(text: &str) -> f64 {
    let of = |c: char| match c {
        'i' | 'l' | 'j' | '.' | ',' | ':' | '\'' | '|' | ' ' | 'I' | 't' | 'f' | 'r' => 0.32,
        'm' | 'w' | 'M' | 'W' | '%' => 0.87,
        c if c.is_ascii_uppercase() => 0.7,
        c if c.is_ascii() => 0.56,
        _ => 1.0,
    };
    text.chars().map(of).sum::<f64>() * TEXT
}

/// `text` cut to `room`.
fn cut(text: &str, room: f64) -> String {
    if wide(text) <= room {
        return text.to_owned();
    }
    let mut short = text.to_owned();
    while !short.is_empty() && wide(&short) + TEXT > room {
        short.pop();
    }
    format!("{}…", short.trim_end())
}

/// Round steps that cover `low` to `high`, about `count` of them.
fn steps(low: f64, high: f64, count: f64) -> Vec<f64> {
    let span = if high > low { high - low } else { 1.0 };
    let raw = span / count.max(1.0);
    let ten = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0]
        .map(|n| n * ten)
        .into_iter()
        .find(|step| *step >= raw * 0.999)
        .unwrap_or(raw);
    let first = (low / step).floor();
    let last = ((low + span) / step - 1e-9).ceil();
    (0..=(last - first) as usize)
        .map(|i| (first + i as f64) * step)
        .collect()
}

// ----- colors -----

fn hex((r, g, b): (u8, u8, u8)) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn ramp(part: f64) -> String {
    hex(theme::ramp_rgb(part as f32))
}

fn strong() -> &'static str {
    if theme::is_dark() {
        "#e6e8eb"
    } else {
        "#1f2328"
    }
}

fn dim() -> &'static str {
    if theme::is_dark() {
        "#9ca3af"
    } else {
        "#5b6370"
    }
}

fn grid() -> &'static str {
    if theme::is_dark() {
        "#33383f"
    } else {
        "#e3e6ea"
    }
}

fn color(series: usize) -> &'static str {
    const LIGHT: [&str; MOST_SERIES] = [
        "#3b6fe0", "#0f9d8a", "#d9822b", "#c2417c", "#7a5ad8", "#5b8c2a", "#0e8bb8", "#b45343",
    ];
    const DARK: [&str; MOST_SERIES] = [
        "#6e9bff", "#2cc9b0", "#f0a04b", "#ea6fa5", "#a48bf5", "#93c65a", "#4cc3ec", "#e58a7a",
    ];
    let colors = if theme::is_dark() { DARK } else { LIGHT };
    colors[series % MOST_SERIES]
}

// ----- drawing -----

#[derive(Clone, Copy)]
enum Anchor {
    Start,
    Middle,
    End,
}

fn text(out: &mut String, x: f64, y: f64, anchor: Anchor, fill: &str, text: &str) {
    let anchor = match anchor {
        Anchor::Start => "start",
        Anchor::Middle => "middle",
        Anchor::End => "end",
    };
    let text = escape(text);
    let _ = write!(
        out,
        r#"<text x="{x:.1}" y="{y:.1}" text-anchor="{anchor}" fill="{fill}">{text}</text>"#
    );
}

/// The part of a panel that holds the marks.
#[derive(Clone, Copy)]
struct Plot {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

/// Values up the side.
struct Scale {
    ticks: Vec<f64>,
    plot: Plot,
}

impl Scale {
    fn y(&self, value: f64) -> f64 {
        let (low, high) = (self.ticks[0], self.ticks[self.ticks.len() - 1]);
        let part = (value - low) / (high - low).max(f64::MIN_POSITIVE);
        self.plot.bottom - part * (self.plot.bottom - self.plot.top)
    }

    /// Where bars and areas stand.
    fn ground(&self) -> f64 {
        self.y(self.ticks[0].max(0.0).min(self.ticks[self.ticks.len() - 1]))
    }
}

impl Panel {
    fn values(&self) -> impl Iterator<Item = f64> {
        self.series
            .iter()
            .flat_map(|s| s.points.iter().map(|p| p.value))
    }

    /// The names of the places on the axis, from the longest series.
    fn places(&self) -> Vec<&str> {
        let longest = self.series.iter().max_by_key(|s| s.points.len());
        let points = longest.map_or(&[][..], |s| &s.points);
        points.iter().map(|p| p.label.as_str()).collect()
    }

    /// Whether the names of the bars need a row of their own each.
    fn lies(&self, w: f64) -> bool {
        let places = self.places();
        let slot = (w - 60.0) / places.len().max(1) as f64;
        places.iter().any(|place| wide(place) + 8.0 > slot)
    }

    fn heads(&self) -> f64 {
        let named = !self.title.is_empty() || self.series.len() > 1;
        if named { ROW * 1.5 } else { ROW * 0.4 }
    }

    fn height(&self, w: f64) -> f64 {
        let body = match self.kind {
            Type::Stat => 5.0,
            Type::Heatmap => self.series.len() as f64 * 1.3 + 1.2,
            Type::Bar if self.lies(w) => {
                let each = (self.series.len() as f64 * 0.8 + 0.5).max(1.3);
                self.places().len() as f64 * each
            }
            _ => 11.0,
        };
        // Whole rows, so that nothing is scaled.
        ((self.heads() / ROW + body).ceil() * ROW).max(4.0 * ROW)
    }

    fn draw(&self, w: f64, h: f64, id: &str) -> Result<String, String> {
        let mut out = String::new();
        self.draw_head(&mut out, w);
        let plot = Plot {
            left: 2.0,
            top: self.heads(),
            right: w - 2.0,
            bottom: h - 4.0,
        };
        match self.kind {
            Type::Line => self.draw_lines(&mut out, plot, id),
            Type::Bar if self.lies(w) => self.draw_lying_bars(&mut out, plot, id),
            Type::Bar => self.draw_bars(&mut out, plot, id),
            Type::Histogram => self.draw_histogram(&mut out, plot),
            Type::Heatmap => self.draw_heatmap(&mut out, plot),
            Type::Stat => self.draw_stat(&mut out, plot, id),
        }
        Ok(out)
    }

    /// The title, and at the right what the colors stand for.
    fn draw_head(&self, out: &mut String, w: f64) {
        let y = TEXT;
        let mut right = w - 2.0;
        if self.series.len() > 1 && matches!(self.kind, Type::Line | Type::Bar) {
            let title = wide(&self.title).min(w * 0.4);
            let room = (w - title - 30.0) / self.series.len() as f64;
            for (i, series) in self.series.iter().enumerate().rev() {
                let name = cut(&series.name, room - 26.0);
                text(out, right, y, Anchor::End, dim(), &name);
                right -= wide(&name) + 12.0;
                let _ = write!(
                    out,
                    r#"<circle cx="{right:.1}" cy="{:.1}" r="4.5" fill="{}"/>"#,
                    y - 5.0,
                    color(i)
                );
                right -= 20.0;
            }
        }
        if !self.title.is_empty() {
            let title = escape(&cut(&self.title, right - 8.0));
            let _ = write!(
                out,
                r#"<text x="2" y="{y}" font-weight="bold" fill="{}">{title}</text>"#,
                strong()
            );
        }
    }

    /// Draws the lines and numbers of the value axis for `low` to `high`,
    /// and leaves the rest of `plot` to the marks.
    fn draw_scale(&self, out: &mut String, plot: Plot, low: f64, high: f64) -> Scale {
        let plot = Plot {
            top: plot.top + TEXT / 2.0,
            bottom: plot.bottom - ROW,
            ..plot
        };
        let count = ((plot.bottom - plot.top) / (ROW * 2.2)).clamp(2.0, 6.0);
        let ticks = steps(low, high, count);
        let names: Vec<String> = ticks.iter().map(|t| with_unit(*t, &self.unit)).collect();
        let side = names.iter().map(|n| wide(n)).fold(0.0, f64::max);
        let left = plot.left + side + 10.0;
        let scale = Scale {
            ticks,
            plot: Plot { left, ..plot },
        };
        for (tick, name) in scale.ticks.iter().zip(&names) {
            let y = scale.y(*tick);
            let _ = write!(
                out,
                r#"<line x1="{left:.1}" x2="{:.1}" y1="{y:.1}" y2="{y:.1}" stroke="{}"/>"#,
                plot.right,
                grid()
            );
            text(out, left - 8.0, y + 5.0, Anchor::End, dim(), name);
        }
        scale
    }

    fn draw_lines(&self, out: &mut String, plot: Plot, id: &str) {
        let low = self.values().fold(f64::INFINITY, f64::min);
        let high = self.values().fold(f64::NEG_INFINITY, f64::max);
        // From zero, unless that would press the line flat.
        let low = if low > 0.0 && low < high * 0.6 {
            0.0
        } else {
            low
        };
        let scale = self.draw_scale(out, plot, low, high);
        let plot = scale.plot;

        let points = || self.series.iter().flat_map(|s| &s.points);
        let timed = points().all(|p| p.at.is_some());
        let longest = self
            .series
            .iter()
            .map(|s| s.points.len())
            .max()
            .unwrap_or(1);
        let place = |i: usize, p: &Point| if timed { p.at.unwrap_or(0.0) } else { i as f64 };
        let (from, to) = match timed {
            true => points()
                .filter_map(|p| p.at)
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(from, to), at| {
                    (from.min(at), to.max(at))
                }),
            false => (0.0, (longest - 1) as f64),
        };
        let inner = Plot {
            left: plot.left + 6.0,
            right: plot.right - 8.0,
            ..plot
        };
        let x = |at: f64| match to > from {
            true => inner.left + (at - from) / (to - from) * (inner.right - inner.left),
            false => (inner.left + inner.right) / 2.0,
        };

        let alone = self.series.len() == 1;
        for (i, series) in self.series.iter().enumerate() {
            let at: Vec<(f64, f64)> = series
                .points
                .iter()
                .enumerate()
                .map(|(i, p)| (x(place(i, p)), scale.y(p.value)))
                .collect();
            let (Some(first), Some(last)) = (at.first(), at.last()) else {
                continue;
            };
            let line = smooth(&at);
            let ground = scale.ground();
            let area = format!(
                "{line}L{:.1} {ground:.1}L{:.1} {ground:.1}Z",
                last.0, first.0
            );
            // One line goes through the colors of ChartOS with its height;
            // several have a color each.
            let stops = |top: f64, bottom: f64| -> String {
                (0..=6)
                    .map(|n| {
                        let down = f64::from(n) / 6.0;
                        let color = if alone { ramp(1.0 - down) } else { color(i).into() };
                        let alpha = top + (bottom - top) * down;
                        format!(
                            r#"<stop offset="{down:.2}" stop-color="{color}" stop-opacity="{alpha:.2}"/>"#
                        )
                    })
                    .collect()
            };
            let (high, fill) = (at.iter().map(|p| p.1).fold(ground, f64::min), 0.5);
            let (y1, y2) = (high, ground.max(high + 1.0));
            let span = format!(
                r#"gradientUnits="userSpaceOnUse" x1="0" x2="0" y1="{y1:.1}" y2="{y2:.1}""#
            );
            let fill = if alone {
                fill
            } else {
                fill / self.series.len() as f64
            };
            let _ = write!(
                out,
                r#"<defs><linearGradient id="l{id}{i}" {span}>{}</linearGradient><linearGradient id="a{id}{i}" {span}>{}</linearGradient></defs>"#,
                stops(1.0, 1.0),
                stops(fill, 0.03),
            );
            let _ = write!(
                out,
                r##"<path d="{area}" fill="url(#a{id}{i})"/><path d="{line}" fill="none" stroke="url(#l{id}{i})" stroke-width="2.4" stroke-linejoin="round" stroke-linecap="round"/>"##
            );
            let end = match alone {
                true => ramp((y2 - last.1) / (y2 - y1)),
                false => color(i).into(),
            };
            let _ = write!(
                out,
                r#"<circle cx="{:.1}" cy="{:.1}" r="4.5" fill="{end}"/>"#,
                last.0, last.1
            );
        }

        let names = match timed {
            true => time_names(
                from,
                to,
                ((inner.right - inner.left) / 110.0).clamp(2.0, 8.0),
            ),
            false => {
                let places = self.places();
                places
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (i as f64, (*p).to_owned()))
                    .collect()
            }
        };
        let names = names.into_iter().map(|(at, name)| (x(at), name)).collect();
        draw_names(out, plot, names);
    }

    fn draw_bars(&self, out: &mut String, plot: Plot, id: &str) {
        let low = self.values().fold(0.0, f64::min);
        let high = self.values().fold(0.0, f64::max);
        let scale = self.draw_scale(out, plot, low, high);
        let (plot, places) = (scale.plot, self.places());
        let slot = (plot.right - plot.left) / places.len().max(1) as f64;
        let bar = (slot * 0.72 / self.series.len() as f64).min(56.0);
        let group = bar * self.series.len() as f64;
        self.draw_fades(out, id, false);
        for (i, series) in self.series.iter().enumerate() {
            for (n, point) in series.points.iter().enumerate() {
                let x = plot.left + (n as f64 + 0.5) * slot - group / 2.0 + i as f64 * bar;
                let (y, ground) = (scale.y(point.value), scale.ground());
                let (w, h) = ((bar - 2.0).max(1.0), (ground - y).abs().max(1.0));
                let _ = write!(
                    out,
                    r##"<rect x="{:.1}" y="{:.1}" width="{w:.1}" height="{h:.1}" rx="{:.1}" fill="url(#b{id}{i})"/>"##,
                    x + 1.0,
                    y.min(ground),
                    (w / 6.0).min(4.0)
                );
                let name = with_unit(point.value, &self.unit);
                if wide(&name) < bar.max(slot / self.series.len() as f64) && y - 5.0 > plot.top {
                    text(out, x + bar / 2.0, y - 5.0, Anchor::Middle, strong(), &name);
                }
            }
        }
        let middle = |n: usize| plot.left + (n as f64 + 0.5) * slot;
        let names = places
            .iter()
            .enumerate()
            .map(|(n, p)| (middle(n), (*p).to_owned()));
        draw_names(out, plot, names.collect());
    }

    /// Bars that lie, each with its name before it.
    fn draw_lying_bars(&self, out: &mut String, plot: Plot, id: &str) {
        let places = self.places();
        let side = places.iter().map(|p| wide(p)).fold(0.0, f64::max);
        let side = side.min((plot.right - plot.left) * 0.4);
        let numbers = self
            .values()
            .map(|v| wide(&with_unit(v, &self.unit)))
            .fold(0.0, f64::max);
        let (left, right) = (plot.left + side + 10.0, plot.right - numbers - 10.0);
        let most = self
            .values()
            .map(f64::abs)
            .fold(f64::MIN_POSITIVE, f64::max);
        let slot = (plot.bottom - plot.top) / places.len().max(1) as f64;
        let bar = (slot * 0.76 / self.series.len() as f64).min(22.0);
        self.draw_fades(out, id, true);
        for (n, place) in places.iter().enumerate() {
            let middle = plot.top + (n as f64 + 0.5) * slot;
            text(
                out,
                left - 10.0,
                middle + 5.0,
                Anchor::End,
                dim(),
                &cut(place, side + 1.0),
            );
            for (i, series) in self.series.iter().enumerate() {
                let Some(point) = series.points.get(n) else {
                    continue;
                };
                let y = middle - bar * self.series.len() as f64 / 2.0 + i as f64 * bar;
                let w = (point.value.abs() / most * (right - left)).max(1.0);
                let _ = write!(
                    out,
                    r##"<rect x="{left:.1}" y="{:.1}" width="{w:.1}" height="{:.1}" rx="3" fill="url(#b{id}{i})"/>"##,
                    y + 1.0,
                    (bar - 2.0).max(1.0)
                );
                let name = with_unit(point.value, &self.unit);
                if bar >= TEXT * 0.8 {
                    text(
                        out,
                        left + w + 8.0,
                        y + bar / 2.0 + 5.0,
                        Anchor::Start,
                        strong(),
                        &name,
                    );
                }
            }
        }
    }

    /// A color per series that fades towards the ground.
    fn draw_fades(&self, out: &mut String, id: &str, lying: bool) {
        for i in 0..self.series.len() {
            let to = if lying {
                r#"x1="1" x2="0" y1="0" y2="0""#
            } else {
                r#"x1="0" x2="0" y1="0" y2="1""#
            };
            let color = color(i);
            let _ = write!(
                out,
                r#"<defs><linearGradient id="b{id}{i}" {to}><stop offset="0" stop-color="{color}"/><stop offset="1" stop-color="{color}" stop-opacity="0.45"/></linearGradient></defs>"#
            );
        }
    }

    fn draw_histogram(&self, out: &mut String, plot: Plot) {
        // The marks of p50, p95 and p99 are said in the last row.
        let plot = Plot {
            bottom: plot.bottom - ROW,
            ..plot
        };
        let high = self.buckets.iter().map(|b| b.1).fold(0.0, f64::max);
        let plain = Panel {
            unit: String::new(),
            series: Vec::new(),
            title: String::new(),
            buckets: Vec::new(),
            kind: Type::Histogram,
        };
        let scale = plain.draw_scale(out, plot, 0.0, high);
        let (plot, count) = (scale.plot, self.buckets.len() as f64);
        let slot = (plot.right - plot.left) / count;
        for (i, (_, value)) in self.buckets.iter().enumerate() {
            let (y, part) = (scale.y(*value), i as f64 / (count - 1.0).max(1.0));
            let _ = write!(
                out,
                r#"<rect x="{:.1}" y="{y:.1}" width="{:.1}" height="{:.1}" rx="2" fill="{}"/>"#,
                plot.left + i as f64 * slot + 1.0,
                (slot - 2.0).max(1.0),
                (plot.bottom - y).max(0.0),
                ramp(part)
            );
        }
        let bound = |bound: f64| match bound.is_finite() {
            true => with_unit(bound, &self.unit),
            false => "more".into(),
        };
        let names = self.buckets.iter().enumerate().map(|(i, bucket)| {
            // The last one has no end.
            let end = if bucket.0.is_finite() { 1.0 } else { 0.5 };
            (plot.left + (i as f64 + end) * slot, bound(bucket.0))
        });
        draw_names(out, plot, names.collect());

        let total: f64 = self.buckets.iter().map(|b| b.1).sum();
        let (mut x, y) = (plot.left, plot.bottom + 2.0 * ROW - 4.0);
        let all = format!("n = {}", short(total));
        text(out, x, y, Anchor::Start, dim(), &all);
        x += wide(&all) + 22.0;
        for (name, part) in [("p50", 0.5), ("p95", 0.95), ("p99", 0.99)] {
            let (value, place) = quantile(&self.buckets, part);
            let color = ramp(place / count);
            let at = plot.left + place * slot;
            let _ = write!(
                out,
                r#"<line x1="{at:.1}" x2="{at:.1}" y1="{:.1}" y2="{:.1}" stroke="{}" stroke-width="1.6" stroke-dasharray="4 3"/>"#,
                plot.top,
                plot.bottom,
                strong()
            );
            let said = format!("{name} {}", with_unit(value, &self.unit));
            let _ = write!(
                out,
                r#"<circle cx="{x:.1}" cy="{:.1}" r="4.5" fill="{color}"/>"#,
                y - 5.0
            );
            text(out, x + 10.0, y, Anchor::Start, strong(), &said);
            x += wide(&said) + 30.0;
        }
    }

    /// A row of cells per series.
    fn draw_heatmap(&self, out: &mut String, plot: Plot) {
        let side = self
            .series
            .iter()
            .map(|s| wide(&s.name))
            .fold(0.0, f64::max);
        let side = side.min((plot.right - plot.left) * 0.35);
        let plot = Plot {
            left: plot.left + side + 10.0,
            bottom: plot.bottom - ROW,
            ..plot
        };
        let places = self.places();
        let slot = (plot.right - plot.left) / places.len().max(1) as f64;
        let row = (plot.bottom - plot.top) / self.series.len() as f64;
        let low = self.values().fold(f64::INFINITY, f64::min);
        let high = self.values().fold(f64::NEG_INFINITY, f64::max);
        for (i, series) in self.series.iter().enumerate() {
            let y = plot.top + i as f64 * row;
            let name = cut(&series.name, side + 1.0);
            text(
                out,
                plot.left - 10.0,
                y + row / 2.0 + 5.0,
                Anchor::End,
                dim(),
                &name,
            );
            for (n, point) in series.points.iter().enumerate() {
                let part = (point.value - low) / (high - low).max(f64::MIN_POSITIVE);
                let x = plot.left + n as f64 * slot;
                let _ = write!(
                    out,
                    r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="2" fill="{}" fill-opacity="{:.2}"/>"#,
                    x + 1.0,
                    y + 1.0,
                    (slot - 2.0).max(1.0),
                    (row - 2.0).max(1.0),
                    ramp(part),
                    0.35 + 0.65 * part
                );
                let name = with_unit(point.value, &self.unit);
                if wide(&name) + 6.0 < slot && row >= TEXT {
                    let middle = (x + slot / 2.0, y + row / 2.0 + 5.0);
                    text(out, middle.0, middle.1, Anchor::Middle, strong(), &name);
                }
            }
        }
        let middle = |n: usize| plot.left + (n as f64 + 0.5) * slot;
        let names = places
            .iter()
            .enumerate()
            .map(|(n, p)| (middle(n), (*p).to_owned()));
        draw_names(out, plot, names.collect());
    }

    /// The last value of each series in large digits, over how it went.
    fn draw_stat(&self, out: &mut String, plot: Plot, id: &str) {
        let slot = (plot.right - plot.left) / self.series.len() as f64;
        for (i, series) in self.series.iter().enumerate() {
            let left = plot.left + i as f64 * slot;
            let Some(last) = series.points.last() else {
                continue;
            };
            let big = 40.0_f64.min((plot.bottom - plot.top) * 0.55);
            let said = with_unit(last.value, &self.unit);
            let big = big.min((slot - 12.0) / wide(&said) * TEXT);
            let _ = write!(
                out,
                r#"<text x="{left:.1}" y="{:.1}" font-size="{big:.1}" font-weight="bold" fill="{}">{}</text>"#,
                plot.top + big * 0.85,
                color(i),
                escape(&said)
            );
            let mut below = plot.top + big;
            if self.series.len() > 1 || self.title.is_empty() {
                below += ROW;
                text(
                    out,
                    left,
                    below - 4.0,
                    Anchor::Start,
                    dim(),
                    &cut(&series.name, slot - 8.0),
                );
            }
            let low = series
                .points
                .iter()
                .map(|p| p.value)
                .fold(f64::INFINITY, f64::min);
            let high = series
                .points
                .iter()
                .map(|p| p.value)
                .fold(f64::NEG_INFINITY, f64::max);
            let room = plot.bottom - below - 8.0;
            if series.points.len() < 2 || room < 12.0 {
                continue;
            }
            let step = (slot - 16.0) / (series.points.len() - 1) as f64;
            let at = series.points.iter().enumerate().map(|(n, p)| {
                let part = (p.value - low) / (high - low).max(f64::MIN_POSITIVE);
                (left + n as f64 * step, plot.bottom - 2.0 - part * room)
            });
            let line = smooth(&at.collect::<Vec<_>>());
            let color = color(i);
            let _ = write!(
                out,
                r##"<defs><linearGradient id="s{id}{i}" x1="0" x2="0" y1="0" y2="1"><stop offset="0" stop-color="{color}" stop-opacity="0.4"/><stop offset="1" stop-color="{color}" stop-opacity="0.02"/></linearGradient></defs><path d="{line}L{:.1} {:.1}L{left:.1} {:.1}Z" fill="url(#s{id}{i})"/><path d="{line}" fill="none" stroke="{color}" stroke-width="2.2"/>"##,
                left + slot - 16.0,
                plot.bottom,
                plot.bottom
            );
        }
    }
}

/// A curve through the points that never goes higher or lower than they do.
fn smooth(points: &[(f64, f64)]) -> String {
    let mut path = String::new();
    for (i, (x, y)) in points.iter().enumerate() {
        let _ = match i.checked_sub(1).map(|before| points[before]) {
            None => write!(path, "M{x:.1} {y:.1}"),
            Some((x0, y0)) => {
                let middle = (x0 + x) / 2.0;
                write!(
                    path,
                    "C{middle:.1} {y0:.1} {middle:.1} {y:.1} {x:.1} {y:.1}"
                )
            }
        };
    }
    path
}

/// Names under the marks, only those that have room.
fn draw_names(out: &mut String, plot: Plot, names: Vec<(f64, String)>) {
    let mut free = plot.left - 40.0;
    for (x, name) in names {
        let half = wide(&name) / 2.0;
        // Not out of the picture at the right.
        let x = x.min(plot.right - half + 2.0);
        if x - half < free {
            continue;
        }
        text(
            out,
            x,
            plot.bottom + ROW - 4.0,
            Anchor::Middle,
            dim(),
            &name,
        );
        free = x + half + 14.0;
    }
}

/// Round times between `from` and `to` with their names.
fn time_names(from: f64, to: f64, count: f64) -> Vec<(f64, String)> {
    const MINUTE: f64 = 60_000.0;
    const DAY: f64 = 1440.0 * MINUTE;
    let minutes = [
        1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 180.0, 360.0, 720.0, 1440.0, 2880.0,
        10_080.0, 20_160.0, 43_200.0, 86_400.0, 259_200.0, 525_600.0,
    ];
    let raw = (to - from) / count;
    if raw < MINUTE / 2.0 {
        let name = |at: f64| rfc3339(at as u64)[11..19].to_owned();
        return vec![(from, name(from)), (to, name(to))];
    }
    let step = minutes.iter().map(|m| m * MINUTE).find(|step| *step >= raw);
    let step = step.unwrap_or(1_051_200.0 * MINUTE);
    let mut at = (from / step).ceil() * step;
    let mut names = Vec::new();
    while at <= to {
        let said = rfc3339(at as u64);
        let name = if step >= DAY || at % DAY == 0.0 {
            &said[..10]
        } else {
            &said[11..16]
        };
        names.push((at, name.to_owned()));
        at += step;
    }
    names
}

/// The value below which `part` of all counts are, as Prometheus reckons it,
/// and its place in buckets.
fn quantile(buckets: &[(f64, f64)], part: f64) -> (f64, f64) {
    let rank = part * buckets.iter().map(|b| b.1).sum::<f64>();
    let (mut seen, mut lower) = (0.0, 0.0);
    for (i, (upper, count)) in buckets.iter().enumerate() {
        if seen + count >= rank && *count > 0.0 {
            if upper.is_infinite() {
                return (lower, i as f64);
            }
            let inside = (rank - seen) / count;
            return (lower + (upper - lower) * inside, i as f64 + inside);
        }
        seen += count;
        if upper.is_finite() {
            lower = *upper;
        }
    }
    (lower, buckets.len() as f64)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const SAMPLES: [&str; 7] = [
        r#"{"title": "Build time", "unit": "s", "series": [{"name": "main", "points":
            [["2026-12-17T09:00:00Z", 41.2], ["2026-12-17T10:00:00Z", 39.8],
             ["2026-12-17T11:30:00Z", 72.5], ["2026-12-17T13:00:00Z", 30.1]]}]}"#,
        r#"{"title": "Requests", "type": "line", "labels": ["Mon", "Tue", "Wed", "Thu"], "series":
            [{"name": "api", "points": [12, 40, 28, 55]}, {"name": "web", "points": [20, 22, null, 31]}]}"#,
        r#"{"type": "bar", "title": "Revenue", "unit": "$", "labels": ["Q1", "Q2", "Q3"], "series":
            [{"name": "2025", "values": [12000, 18000, 15500]}, {"name": "2026", "values": [16000, 21000, 26000]}]}"#,
        r#"{"type": "bar", "title": "Lines of code", "labels":
            ["crates/agentos-server/src", "crates/agentos-runtime/src", "crates/agentos-cli/src",
             "crates/agentos-tools/src", "crates/agentos-provider/src", "crates/agentos-gateway-discord/src"],
            "series": [{"name": "lines", "values": [41200, 18700, 23100, 15400, 9800, 7600]}]}"#,
        r#"{"title": "Request latency", "unit": "s", "buckets":
            {"0.1": 20, "0.25": 48, "0.5": 40, "1": 30, "2.5": 12, "+Inf": 4}}"#,
        r#"{"type": "heatmap", "title": "Commits", "labels": ["00", "06", "12", "18"], "series":
            [{"name": "Mon", "values": [1, 4, 9, 12]}, {"name": "Tue", "values": [0, 6, 14, 3]}]}"#,
        r#"{"panels": [{"type": "stat", "title": "p95", "unit": "ms", "series":
            [{"name": "p95", "points": [120, 90, 140, 87]}]},
            {"type": "stat", "series": [{"name": "failing <tests>", "value": 3}]}]}"#,
    ];

    #[test]
    fn every_chart_draws_at_every_width() {
        for source in SAMPLES {
            for w in [60.0, 200.0, 480.0, 1100.0] {
                let svg = svg(source, w, 24.0 * ROW).unwrap();
                assert!(!svg.contains("NaN") && !svg.contains("inf"), "{svg}");
                resvg::usvg::roxmltree::Document::parse(&svg).unwrap();
            }
        }
    }

    #[test]
    fn a_chart_without_sense_says_why() {
        let why = |source: &str| svg(source, 400.0, 400.0).unwrap_err();
        assert!(why("{").starts_with("no JSON"));
        assert_eq!(why("{}"), "no `series` with points");
        assert_eq!(
            why(r#"{"type": "pie", "series": []}"#),
            "no chart type 'pie'"
        );
        let bad = r#"{"series": [{"name": "x", "points": [1, "abc"]}]}"#;
        assert_eq!(why(bad), "series 'x': bad number 'abc'");
    }

    #[test]
    fn numbers_are_short_and_have_their_unit() {
        let said = [
            (0.4, "s"),
            (75.0, "s"),
            (21_000.0, "$"),
            (87.5, "percent"),
            (3.0, ""),
            (1.5e6, "bytes"),
        ];
        let said = said.map(|(n, unit)| with_unit(n, unit));
        assert_eq!(said, ["400ms", "75s", "$21k", "87.5%", "3", "1.5 MB"]);
    }

    #[test]
    fn the_axis_has_round_steps_and_quantiles_match_prometheus() {
        assert_eq!(steps(0.0, 72.5, 4.0), [0.0, 20.0, 40.0, 60.0, 80.0]);
        assert_eq!(steps(5.0, 5.0, 4.0).len(), 5);
        let buckets = [(0.1, 20.0), (0.5, 40.0), (1.0, 30.0), (f64::INFINITY, 10.0)];
        let (half, place) = quantile(&buckets, 0.5);
        assert!((half - 0.4).abs() < 1e-9 && (place - 1.75).abs() < 1e-9);
        assert_eq!(quantile(&buckets, 0.99), (1.0, 3.0));
    }
}
