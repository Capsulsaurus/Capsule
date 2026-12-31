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
