use super::*;

#[test]
fn each_fact_has_its_line_and_what_needs_a_look_stands_apart() {
    let mut facts = Facts::default();
    facts.total(5188, "file was imported", "files were imported");
    facts.plain(0, "is not said", "are not said");
    facts.plain(1, "is a copy", "are copies");
    facts.attention(23, "is empty", "are empty");
    facts.attention(0, "is not said", "are not said");
    assert_eq!(
        facts.lines(true),
        [
            "  5188 files were imported",
            "     1 is a copy",
            "Needs attention:",
            "    23 are empty",
        ]
    );
}

#[test]
fn a_run_with_nothing_to_look_at_says_so() {
    let mut facts = Facts::default();
    facts.total(0, "file was imported", "files were imported");
    assert_eq!(
        facts.lines(true),
        ["  0 files were imported", "Nothing needs attention."]
    );
    assert_eq!(
        facts.lines(false),
        ["  0 files were imported"],
        "it was stopped"
    );
}

#[test]
fn the_first_files_that_need_a_look_are_named_and_where_the_others_are() {
    let mut facts = Facts::default();
    facts.attention(5, "is empty", "are empty");
    facts.named(["/a", "/b", "/c", "/d", "/e"], "they are above");
    facts.attention(12, "is unread", "are unread");
    facts.named([], "they are above");
    facts.attention(1, "is cut", "are cut");
    facts.named(["/f"], "it is above");
    facts.attention(0, "is damaged", "are damaged");
    facts.named(["/g"], "they are above");
    assert_eq!(
        facts.lines(true),
        [
            "Needs attention:",
            "   5 are empty",
            "       /a",
            "       /b",
            "       /c",
            "       and 2 more; they are above",
            "  12 are unread",
            "   1 is cut",
            "       /f",
        ]
    );
}
