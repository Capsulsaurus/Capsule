//! Manifest and page-block tests.

use super::*;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn screen(name: &str, caption: &str, alt: &str) -> Screen {
    Screen {
        name: name.to_owned(),
        caption: caption.to_owned(),
        alt: alt.to_owned(),
        width: 100,
        height: 30,
        cells: Vec::new(),
    }
}

fn screens() -> Vec<Screen> {
    vec![
        screen("home", "The home screen.", "Home"),
        screen("share", "Ada's links & <secrets>.", r#"A "share" screen"#),
    ]
}

#[test]
fn the_manifest_names_the_commit_and_each_file_in_order() {
    let manifest = Manifest::new(COMMIT, &screens());
    let json = manifest.to_json().expect("json");
    assert_eq!(
        json,
        r#"{
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "screens": [
    {
      "name": "home",
      "file": "home.svg",
      "caption": "The home screen."
    },
    {
      "name": "share",
      "file": "share.svg",
      "caption": "Ada's links & <secrets>."
    }
  ]
}
"#
    );
    assert_eq!(manifest.short(), "0123456789ab");
    assert_eq!(Manifest::new("abc", &[]).short(), "abc");
}

#[test]
fn the_page_block_links_the_commit_and_embeds_each_screen() {
    let manifest = Manifest::new(COMMIT, &screens());
    let block = page_block(&manifest, &screens(), "/images/cli");
    assert!(block.starts_with(START));
    assert!(block.ends_with(END));
    assert!(block.contains(&format!(
        "Captured from commit [`0123456789ab`](https://github.com/Capsulsaurus/Capsule/tree/{COMMIT})."
    )));
    assert!(block.contains(r#"<img src="/images/cli/home.svg" alt="Home" width="924" />"#));
    assert!(
        block.contains(r#"alt="A &quot;share&quot; screen""#),
        "{block}"
    );
    assert!(block.contains("<figcaption>Ada's links &amp; &lt;secrets&gt;.</figcaption>"));
    assert!(block.find("home.svg") < block.find("share.svg"));
}

#[test]
fn the_block_replaces_only_the_text_between_the_markers() {
    let page = format!("intro\n\n{START}\nold\n{END}\n\noutro\n");
    let replaced = replace_block(&page, &format!("{START}\nnew\n{END}")).expect("replace");
    assert_eq!(replaced, format!("intro\n\n{START}\nnew\n{END}\n\noutro\n"));
    // Idempotent: replacing again with the same block changes nothing.
    assert_eq!(
        replace_block(&replaced, &format!("{START}\nnew\n{END}")).expect("again"),
        replaced
    );
}

#[test]
fn missing_repeated_or_reversed_markers_are_refused() {
    for page in [
        "no markers".to_owned(),
        format!("{START}\n"),
        format!("{START}{END}{START}{END}"),
        format!("{END}\n{START}"),
    ] {
        assert!(replace_block(&page, "x").is_err(), "{page}");
    }
}
