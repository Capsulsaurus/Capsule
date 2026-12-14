//! A terminal frame as a standalone SVG.
//!
//! Each cell sits on a fixed grid: backgrounds are merged into one `<rect>` per run of a row,
//! and each row is one `<text>` whose `<tspan>`s carry a style and an `x` per character, so the
//! grid holds whatever the font's advance and the text stays selectable as a line. A wide
//! grapheme takes the cells it covers. Colours resolve against a fixed dark palette; output
//! depends on nothing but the frame, attributes are written in a fixed order, and numbers are
//! integers, so the same frame is always the same bytes.

use std::fmt::Write as _;

use eyre::{Result, bail};
use unicode_width::UnicodeWidthStr as _;

use super::{Cell, Screen};

/// Cell width and height, in SVG units, and the font size they fit.
const CELL_W: u32 = 9;
const CELL_H: u32 = 18;
const FONT_SIZE: u32 = 15;
/// The text baseline below a row's top.
const BASELINE: u32 = 14;
/// Space around the grid.
const PAD: u32 = 12;

/// The terminal's own background and foreground (ratatui's `Reset`).
pub(crate) const DEFAULT_BG: Rgb = Rgb(0x0d, 0x11, 0x17);
pub(crate) const DEFAULT_FG: Rgb = Rgb(0xc9, 0xd1, 0xd9);

/// The sixteen named colours, in ANSI index order.
const ANSI: [Rgb; 16] = [
    Rgb(0x48, 0x4f, 0x58), // Black
    Rgb(0xff, 0x7b, 0x72), // Red
    Rgb(0x3f, 0xb9, 0x50), // Green
    Rgb(0xd2, 0x99, 0x22), // Yellow
    Rgb(0x58, 0xa6, 0xff), // Blue
    Rgb(0xbc, 0x8c, 0xff), // Magenta
    Rgb(0x39, 0xc5, 0xcf), // Cyan
    Rgb(0xb1, 0xba, 0xc4), // Gray
    Rgb(0x6e, 0x76, 0x81), // DarkGray
    Rgb(0xff, 0xa1, 0x98), // LightRed
    Rgb(0x56, 0xd3, 0x64), // LightGreen
    Rgb(0xe3, 0xb3, 0x41), // LightYellow
    Rgb(0x79, 0xc0, 0xff), // LightBlue
    Rgb(0xd2, 0xa8, 0xff), // LightMagenta
    Rgb(0x56, 0xd4, 0xdd), // LightCyan
    Rgb(0xf0, 0xf6, 0xfc), // White
];

const NAMES: [&str; 16] = [
    "Black",
    "Red",
    "Green",
    "Yellow",
    "Blue",
    "Magenta",
    "Cyan",
    "Gray",
    "DarkGray",
    "LightRed",
    "LightGreen",
    "LightYellow",
    "LightBlue",
    "LightMagenta",
    "LightCyan",
    "White",
];

/// An sRGB colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rgb(pub u8, pub u8, pub u8);

impl std::fmt::Display for Rgb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

/// A ratatui colour as it displays, or `None` for `Reset` (the terminal's default).
pub(crate) fn parse_color(spelled: &str) -> Result<Option<Rgb>> {
    if spelled == "Reset" {
        return Ok(None);
    }
    if let Some(at) = NAMES.iter().position(|&n| n == spelled) {
        return Ok(Some(ANSI[at]));
    }
    if let Some(hex) = spelled.strip_prefix('#')
        && hex.len() == 6
        && let Ok(v) = u32::from_str_radix(hex, 16)
    {
        let [_, r, g, b] = v.to_be_bytes();
        return Ok(Some(Rgb(r, g, b)));
    }
    if let Ok(index) = spelled.parse::<u8>() {
        return Ok(Some(indexed(index)));
    }
    bail!("unknown colour `{spelled}`")
}

/// The xterm 256-colour palette: the sixteen above, a 6×6×6 cube, a grey ramp.
fn indexed(index: u8) -> Rgb {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match index {
        0..=15 => ANSI[usize::from(index)],
        16..=231 => {
            let i = index - 16;
            Rgb(
                LEVELS[usize::from(i / 36)],
                LEVELS[usize::from(i / 6 % 6)],
                LEVELS[usize::from(i % 6)],
            )
        }
        232..=255 => {
            let v = 8 + (index - 232) * 10;
            Rgb(v, v, v)
        }
    }
}

/// Text with `&`, `<` and `>` escaped: safe as element content, not in an attribute.
pub(crate) fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Text with `&`, `<`, `>`, `"` and `'` escaped, safe in content and attribute values alike.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// How a run of text is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextStyle {
    fill: Rgb,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    dim: bool,
}

/// A cell resolved: what to draw, in which colours, over how many columns.
struct Resolved<'a> {
    symbol: &'a str,
    width: u32,
    bg: Rgb,
    style: TextStyle,
}

fn resolve(cell: &Cell) -> Result<Resolved<'_>> {
    let has = |name: &str| cell.modifiers.iter().any(|m| m == name);
    let mut fg = parse_color(&cell.fg)?.unwrap_or(DEFAULT_FG);
    let mut bg = parse_color(&cell.bg)?.unwrap_or(DEFAULT_BG);
    if has("REVERSED") {
        std::mem::swap(&mut fg, &mut bg);
    }
    let hidden = has("HIDDEN");
    let symbol = if hidden { " " } else { cell.symbol.as_str() };
    let width = u32::try_from(cell.symbol.width()).unwrap_or(1).max(1);
    Ok(Resolved {
        symbol,
        width,
        bg,
        style: TextStyle {
            fill: fg,
            bold: has("BOLD"),
            italic: has("ITALIC"),
            underline: has("UNDERLINED"),
            strike: has("CROSSED_OUT"),
            dim: has("DIM"),
        },
    })
}

/// A run of characters in one style; `xs` holds each character's column.
struct Span {
    style: TextStyle,
    text: String,
    xs: Vec<u32>,
}

/// The width of a `cols`-column frame's SVG, padding included.
pub(crate) fn pixel_width(cols: u16) -> u32 {
    u32::from(cols) * CELL_W + 2 * PAD
}

/// `screen` as a standalone SVG document.
pub(crate) fn render(screen: &Screen) -> Result<String> {
    let (cols, rows) = (u32::from(screen.width), u32::from(screen.height));
    if screen.cells.len() != (cols * rows) as usize {
        bail!("{} cells for a {cols}×{rows} frame", screen.cells.len());
    }
    let (w, h) = (pixel_width(screen.width), rows * CELL_H + 2 * PAD);
    let alt = escape(&screen.alt);
    let mut out = String::new();
    let _ = writeln!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="img" aria-label="{alt}" xml:space="preserve">"#
    );
    let _ = writeln!(out, "<title>{alt}</title>");
    let _ = writeln!(
        out,
        "<style>text{{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,\"DejaVu Sans Mono\",\"Liberation Mono\",monospace;font-size:{FONT_SIZE}px;white-space:pre}}</style>"
    );
    let _ = writeln!(
        out,
        r#"<rect width="{w}" height="{h}" rx="8" fill="{DEFAULT_BG}"/>"#
    );
    let _ = writeln!(out, r#"<g transform="translate({PAD} {PAD})">"#);

    let mut texts = String::new();
    for (row, cells) in screen.cells.chunks(cols as usize).enumerate() {
        let row = u32::try_from(row).unwrap_or(u32::MAX);
        let resolved = cells.iter().map(resolve).collect::<Result<Vec<_>>>()?;
        write_backgrounds(&mut out, row, &resolved);
        let spans = spans(&resolved);
        if !spans.is_empty() {
            write_text(&mut texts, row, &spans);
        }
    }
    out.push_str(&texts);
    out.push_str("</g>\n</svg>\n");
    Ok(out)
}

/// The non-default backgrounds of one row, a `<rect>` per run of one colour.
fn write_backgrounds(out: &mut String, row: u32, cells: &[Resolved<'_>]) {
    let mut run: Option<(u32, u32, Rgb)> = None;
    let flush = |out: &mut String, run: Option<(u32, u32, Rgb)>| {
        if let Some((start, len, bg)) = run {
            let _ = writeln!(
                out,
                r#"<rect x="{}" y="{}" width="{}" height="{CELL_H}" fill="{bg}"/>"#,
                start * CELL_W,
                row * CELL_H,
                len * CELL_W
            );
        }
    };
    for (col, cell) in (0_u32..).zip(cells) {
        let bg = cell.bg;
        match &mut run {
            Some((_, len, run_bg)) if *run_bg == bg => *len += 1,
            _ => {
                flush(out, run.take());
                if bg != DEFAULT_BG {
                    run = Some((col, 1, bg));
                }
            }
        }
    }
    flush(out, run);
}

/// One row's characters grouped into styled runs, trailing blanks dropped. A blank with no line
/// through or under it joins the run before it when that run draws none either, since it looks
/// the same in any fill; the cells a wide grapheme covers are skipped.
fn spans(cells: &[Resolved<'_>]) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut covered = 0_u32;
    for (at, cell) in (0_u32..).zip(cells) {
        if covered > 0 {
            covered -= 1;
            continue;
        }
        if cell.symbol.is_empty() {
            continue;
        }
        covered = cell.width - 1;
        let lined = |style: &TextStyle| style.underline || style.strike;
        let blank = cell.symbol.trim().is_empty() && !lined(&cell.style);
        let joins = spans
            .last()
            .is_some_and(|last| last.style == cell.style || (blank && !lined(&last.style)));
        match spans.last_mut() {
            Some(last) if joins => {
                last.text.push_str(cell.symbol);
                last.xs.push(at);
            }
            _ => spans.push(Span {
                style: cell.style,
                text: cell.symbol.to_owned(),
                xs: vec![at],
            }),
        }
    }
    // Trailing blanks carry nothing unless a line is drawn under or through them: trim them,
    // and drop runs left empty.
    while let Some(last) = spans.last_mut() {
        if last.style.underline || last.style.strike {
            break;
        }
        while last.text.ends_with(' ') {
            last.text.pop();
            last.xs.pop();
        }
        if last.text.is_empty() {
            spans.pop();
        } else {
            break;
        }
    }
    spans
}

fn write_text(out: &mut String, row: u32, spans: &[Span]) {
    let _ = write!(out, r#"<text y="{}">"#, row * CELL_H + BASELINE);
    for span in spans {
        let xs: Vec<String> = span.xs.iter().map(|x| (x * CELL_W).to_string()).collect();
        let _ = write!(
            out,
            r#"<tspan x="{}" fill="{}""#,
            xs.join(" "),
            span.style.fill
        );
        if span.style.bold {
            out.push_str(r#" font-weight="bold""#);
        }
        if span.style.italic {
            out.push_str(r#" font-style="italic""#);
        }
        match (span.style.underline, span.style.strike) {
            (true, true) => out.push_str(r#" text-decoration="underline line-through""#),
            (true, false) => out.push_str(r#" text-decoration="underline""#),
            (false, true) => out.push_str(r#" text-decoration="line-through""#),
            (false, false) => {}
        }
        if span.style.dim {
            out.push_str(r#" fill-opacity="0.6""#);
        }
        let _ = write!(out, ">{}</tspan>", escape(&span.text));
    }
    out.push_str("</text>\n");
}

#[cfg(test)]
mod tests;
