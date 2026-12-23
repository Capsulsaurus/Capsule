use super::*;

fn table(markdown: &str) -> Table {
    Table {
        name: "x",
        markdown: markdown.to_string(),
    }
}

#[test]
fn only_what_is_between_the_markers_changes() {
    let page = "a\n<!-- table:x:start -->\nold\n<!-- table:x:end -->\nb\n";
    let once = splice(page, &table("| new |\n")).unwrap();
    assert_eq!(
        once,
        "a\n<!-- table:x:start -->\n\n| new |\n\n<!-- table:x:end -->\nb\n"
    );
    assert_eq!(splice(&once, &table("| new |\n")).unwrap(), once);
}

#[test]
fn a_page_without_the_markers_is_an_error() {
    assert!(splice("a\n", &table("")).is_err());
    assert!(splice("<!-- table:x:start -->\n", &table("")).is_err());
}

#[test]
fn cells_are_padded_by_characters() {
    let rows = vec![vec!["é".to_string(), "—".to_string()]];
    assert_eq!(
        markdown(&["Name", "B"], &rows),
        "| Name | B   |\n| ---- | --- |\n| é    | —   |\n"
    );
}

/// The gate `mise run doc-tables-check` runs, so that the test suite alone also catches drift.
#[test]
fn the_committed_pages_are_current() {
    run(&crate::repo_root(), true).unwrap();
}
