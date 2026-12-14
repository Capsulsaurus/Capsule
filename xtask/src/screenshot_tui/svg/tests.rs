//! SVG renderer tests: escaping, colours and modifiers, wide graphemes, backgrounds and
//! determinism.

use super::*;

fn cell(symbol: &str, fg: &str, bg: &str, modifiers: &[&str]) -> Cell {
    Cell {
        symbol: symbol.to_owned(),
        fg: fg.to_owned(),
        bg: bg.to_owned(),
        modifiers: modifiers.iter().map(|&m| m.to_owned()).collect(),
    }
}

fn plain(symbol: &str) -> Cell {
    cell(symbol, "Reset", "Reset", &[])
}

fn screen(width: u16, cells: Vec<Cell>) -> Screen {
    let height = u16::try_from(cells.len()).expect("small") / width;
    Screen {
        name: "t".to_owned(),
        caption: "caption".to_owned(),
        alt: "alt".to_owned(),
        width,
        height,
        cells,
    }
}

fn row(text: &str) -> Vec<Cell> {
    text.chars().map(|c| plain(&c.to_string())).collect()
}

#[test]
fn markup_in_cells_and_alt_text_is_escaped() {
    assert_eq!(
        escape(r#"<a href="x">&'"#),
        "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
    );
    let mut s = screen(6, row(r#"<&>"' "#));
    s.alt = r#"a "quoted" <alt> & 'more'"#.to_owned();
    let svg = render(&s).expect("render");
    assert!(svg.contains(">&lt;&amp;&gt;&quot;&#39;</tspan>"), "{svg}");
    assert!(
        svg.contains(r#"aria-label="a &quot;quoted&quot; &lt;alt&gt; &amp; &#39;more&#39;""#),
        "{svg}"
    );
    assert!(svg.contains("<title>a &quot;quoted&quot;"), "{svg}");
    assert!(!svg.contains("<alt>"));
}

#[test]
fn colours_resolve_against_the_palette() {
    assert_eq!(parse_color("Reset").expect("reset"), None);
    assert_eq!(parse_color("Cyan").expect("cyan"), Some(ANSI[6]));
    assert_eq!(parse_color("White").expect("white"), Some(ANSI[15]));
    assert_eq!(parse_color("#0102FF").expect("rgb"), Some(Rgb(1, 2, 255)));
    assert_eq!(parse_color("9").expect("index"), Some(ANSI[9]));
    assert_eq!(parse_color("16").expect("cube"), Some(Rgb(0, 0, 0)));
    assert_eq!(parse_color("231").expect("cube"), Some(Rgb(255, 255, 255)));
    assert_eq!(parse_color("196").expect("cube"), Some(Rgb(255, 0, 0)));
    assert_eq!(parse_color("232").expect("grey"), Some(Rgb(8, 8, 8)));
    assert_eq!(parse_color("255").expect("grey"), Some(Rgb(238, 238, 238)));
    assert!(parse_color("Chartreuse").is_err());
    assert!(parse_color("#12345").is_err());
    assert!(parse_color("256").is_err());
}

#[test]
fn styles_become_tspan_attributes_in_a_fixed_order() {
    let s = screen(
        4,
        vec![
            cell(
                "a",
                "Red",
                "Reset",
                &["BOLD", "ITALIC", "UNDERLINED", "DIM"],
            ),
            cell("b", "#102030", "Reset", &["CROSSED_OUT"]),
            cell("c", "Reset", "Reset", &[]),
            cell("d", "Blue", "Green", &["REVERSED"]),
        ],
    );
    let svg = render(&s).expect("render");
    let red = ANSI[1];
    assert!(
        svg.contains(&format!(
            r#"<tspan x="0" fill="{red}" font-weight="bold" font-style="italic" text-decoration="underline" fill-opacity="0.6">a</tspan>"#
        )),
        "{svg}"
    );
    assert!(
        svg.contains(r##"<tspan x="9" fill="#102030" text-decoration="line-through">b</tspan>"##),
        "{svg}"
    );
    assert!(
        svg.contains(&format!(r#"<tspan x="18" fill="{DEFAULT_FG}">c</tspan>"#)),
        "{svg}"
    );
    // Reversed: drawn in the background colour over the foreground.
    let (green, blue) = (ANSI[2], ANSI[4]);
    assert!(
        svg.contains(&format!(r#"<tspan x="27" fill="{green}">d</tspan>"#)),
        "{svg}"
    );
    assert!(
        svg.contains(&format!(
            r#"<rect x="27" y="0" width="9" height="18" fill="{blue}"/>"#
        )),
        "{svg}"
    );
}

#[test]
fn backgrounds_merge_per_run_and_the_default_draws_none() {
    let s = screen(
        5,
        vec![
            cell(" ", "Reset", "Blue", &[]),
            cell(" ", "Reset", "Blue", &[]),
            plain(" "),
            cell(" ", "Reset", "Red", &[]),
            cell(" ", "Reset", "Blue", &[]),
        ],
    );
    let svg = render(&s).expect("render");
    let rects: Vec<&str> = svg.lines().filter(|l| l.starts_with("<rect x=")).collect();
    assert_eq!(
        rects,
        [
            format!(
                r#"<rect x="0" y="0" width="18" height="18" fill="{}"/>"#,
                ANSI[4]
            ),
            format!(
                r#"<rect x="27" y="0" width="9" height="18" fill="{}"/>"#,
                ANSI[1]
            ),
            format!(
                r#"<rect x="36" y="0" width="9" height="18" fill="{}"/>"#,
                ANSI[4]
            ),
        ]
    );
    // Nothing but blanks: no text at all.
    assert!(!svg.contains("<text"), "{svg}");
}

#[test]
fn a_wide_grapheme_covers_the_cell_after_it() {
    // ratatui leaves a blank in the cell a wide grapheme covers.
    let s = screen(4, vec![plain("写"), plain(" "), plain("x"), plain("✓")]);
    let svg = render(&s).expect("render");
    assert!(
        svg.contains(&format!(
            r#"<tspan x="0 18 27" fill="{DEFAULT_FG}">写x✓</tspan>"#
        )),
        "{svg}"
    );
}

#[test]
fn blanks_join_runs_and_trailing_blanks_go() {
    let mut cells = row("ab");
    cells.push(cell(" ", "Red", "Reset", &[]));
    cells.push(plain("c"));
    cells.extend(row("   "));
    let svg = render(&screen(7, cells)).expect("render");
    assert!(
        svg.contains(&format!(
            r#"<text y="14"><tspan x="0 9 18 27" fill="{DEFAULT_FG}">ab c</tspan></text>"#
        )),
        "{svg}"
    );
}

#[test]
fn an_underlined_blank_keeps_its_own_run() {
    let mut cells = row("a");
    cells.push(cell(" ", "Reset", "Reset", &["UNDERLINED"]));
    let svg = render(&screen(2, cells)).expect("render");
    assert!(
        svg.contains(r#"text-decoration="underline"> </tspan>"#),
        "{svg}"
    );
}

#[test]
fn rows_stack_and_the_document_is_sized_to_the_grid() {
    let mut cells = row("ab");
    cells.extend(row("cd"));
    let svg = render(&screen(2, cells)).expect("render");
    assert!(
        svg.starts_with(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="42" height="60" viewBox="0 0 42 60""#
        ),
        "{svg}"
    );
    assert!(svg.contains(r#"<text y="14">"#));
    assert!(svg.contains(r#"<text y="32">"#));
    assert!(svg.ends_with("</g>\n</svg>\n"));
    assert_eq!(pixel_width(2), 42);
}

#[test]
fn rendering_is_deterministic() {
    let cells = vec![
        cell("x", "Cyan", "DarkGray", &["BOLD"]),
        plain("y"),
        cell("z", "200", "#ABCDEF", &["ITALIC"]),
        plain(" "),
    ];
    let s = screen(2, cells);
    assert_eq!(render(&s).expect("a"), render(&s).expect("b"));
}

#[test]
fn a_frame_of_the_wrong_size_is_refused() {
    let mut s = screen(2, row("ab"));
    s.height = 2;
    assert!(render(&s).is_err());
    let mut s = screen(2, row("ab"));
    s.cells[0].fg = "Puce".to_owned();
    assert!(render(&s).is_err());
}
