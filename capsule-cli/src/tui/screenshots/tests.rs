//! Screenshot capture tests: every screen is reached and drawn at the fixed size, the capture
//! is deterministic, and the JSON document carries every cell.

use ratatui::style::{Color, Modifier};

use super::*;
use crate::tui::driver::frame_text;

fn frame_of<'a>(shots: &'a [Shot], name: &str) -> &'a Buffer {
    &shots
        .iter()
        .find(|shot| shot.name == name)
        .unwrap_or_else(|| panic!("no screen named {name}"))
        .buffer
}

#[tokio::test]
async fn every_screen_is_reached_at_the_fixed_size() {
    let shots = capture().await;
    let names: Vec<&str> = shots.iter().map(|shot| shot.name).collect();
    assert_eq!(
        names,
        [
            "home",
            "help",
            "library",
            "labels",
            "import",
            "sync",
            "transfers",
            "share"
        ]
    );
    for shot in &shots {
        assert_eq!(
            (shot.buffer.area.width, shot.buffer.area.height),
            (WIDTH, HEIGHT),
            "{}",
            shot.name
        );
        assert!(!shot.caption.is_empty() && !shot.alt.is_empty());
    }
}

/// Each screen shows what its caption promises, so a keymap change that strands the script on
/// the wrong screen fails here rather than shipping a wrong picture.
#[tokio::test]
async fn each_frame_shows_its_screen() {
    let shots = capture().await;
    let expect: &[(&str, &[&str])] = &[
        ("home", &["Signed out", "b Browse a library"]),
        ("help", &["Browse a library", "Quit"]),
        (
            "library",
            &["Timeline", "History", "lisbon, harbour, sunset"],
        ),
        ("labels", &["Labels", "Ada", "boat"]),
        (
            "import",
            &["46 files were imported", "unexpected end of file"],
        ),
        ("sync", &["applied 128 change(s)"]),
        (
            "transfers",
            &["9f86d081", "verified (receipt 12)", "already on the server"],
        ),
        (
            "share",
            &["https://photos.example.org/s/", "2027-01-31T23:59:59Z"],
        ),
    ];
    for (name, needles) in expect {
        let frame = frame_text(frame_of(&shots, name));
        for needle in *needles {
            assert!(frame.contains(needle), "{name} lacks {needle:?}:\n{frame}");
        }
    }
}

#[tokio::test]
async fn the_capture_is_deterministic() {
    let first = capture().await;
    let second = capture().await;
    assert_eq!(first.len(), second.len());
    for (a, b) in first.iter().zip(&second) {
        assert_eq!(a.buffer, b.buffer, "{} differs between runs", a.name);
    }
}

#[test]
fn the_json_carries_every_cell_with_its_style() {
    let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 3, 2));
    buffer[(1, 0)]
        .set_symbol("<")
        .set_fg(Color::Cyan)
        .set_bg(Color::Rgb(1, 2, 255))
        .set_style(Modifier::BOLD | Modifier::UNDERLINED);
    let shots = [Shot {
        name: "x",
        caption: "c",
        alt: "a",
        buffer,
    }];
    let doc = to_json(&shots);
    let screen = &doc["screens"][0];
    assert_eq!(screen["name"], "x");
    assert_eq!(screen["caption"], "c");
    assert_eq!(screen["alt"], "a");
    assert_eq!(
        (screen["width"].as_u64(), screen["height"].as_u64()),
        (Some(3), Some(2))
    );
    let cells = screen["cells"].as_array().expect("cells");
    assert_eq!(cells.len(), 6);
    assert_eq!(
        cells[1],
        json!({
            "symbol": "<",
            "fg": "Cyan",
            "bg": "#0102FF",
            "modifiers": ["BOLD", "UNDERLINED"],
        })
    );
    assert_eq!(
        cells[0],
        json!({ "symbol": " ", "fg": "Reset", "bg": "Reset", "modifiers": [] })
    );
}
