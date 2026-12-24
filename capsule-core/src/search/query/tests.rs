use proptest::prelude::*;

use super::*;

fn printed(text: &str) -> String {
    Query::parse(text).to_string()
}

fn kinds(text: &str) -> Vec<DiagnosticKind> {
    let query = Query::parse(text);
    query.diagnostics.into_iter().map(|d| d.kind).collect()
}

fn word(text: &str) -> Expr {
    Expr::Atom(Atom::Text(text.into()))
}

#[test]
fn or_binds_tighter_than_and() {
    let expected = Expr::And(vec![
        word("beach"),
        Expr::Or(vec![word("sunset"), word("sunrise")]),
    ]);
    for text in ["beach sunset OR sunrise", "beach AND (sunset OR sunrise)"] {
        assert_eq!(Query::parse(text).expr, Some(expected.clone()), "{text}");
    }
    let lower = Query::parse("a or b and c").expr;
    assert!(matches!(lower, Some(Expr::And(of)) if of.len() == 5));
}

#[test]
fn canonical_text_is_short_and_lower_case() {
    for (text, canonical) in [
        ("  a   b ", "a b"),
        ("TAG:Beach", "#Beach"),
        ("label:\"red car\"", "#\"red car\""),
        ("in:Trip IN:Trip", "album:Trip album:Trip"),
        ("during:2024/06", "on:2024-06"),
        ("rating:=5 iso:>3200", "rating:5 iso:>3200"),
        ("IS:Pick has:LOCATION", "is:pick has:location"),
        ("-(a b) -(c OR d) -e", "-(a b) -(c OR d) -e"),
        ("(a b) OR c", "(a b) OR c"),
        ("((a)) (b (c))", "a b c"),
        ("\"beach\"", "beach"),
        (r#""say \"hi\"" "#, r#""say \"hi\"""#),
        (r#""in:x" "-y" "OR""#, r#""in:x" "-y" "OR""#),
        ("@\"Ana Li\" @Bo", "@\"Ana Li\" @Bo"),
    ] {
        assert_eq!(printed(text), canonical, "{text}");
        assert_eq!(kinds(text), [], "{text}");
    }
}

#[test]
fn whatever_is_wrong_is_reported_and_the_rest_is_kept() {
    use DiagnosticKind::*;
    for (text, canonical, expected) in [
        ("\"a b", "\"a b\"", vec![UnclosedQuote]),
        ("a) b", "a b", vec![UnmatchedParenthesis]),
        ("(a b", "a b", vec![UnmatchedParenthesis]),
        ("OR a", "a", vec![DanglingOperator]),
        ("a OR", "a", vec![DanglingOperator]),
        ("a AND", "a", vec![DanglingOperator]),
        ("colour:red", "colour:red", vec![UnknownKey]),
        ("is:blurry", "\"is:blurry\"", vec![BadValue]),
        ("rating:high", "\"rating:high\"", vec![BadValue]),
        ("tag:", "\"tag:\"", vec![BadValue]),
        ("on:2024-02-30", "\"on:2024-02-30\"", vec![BadValue]),
        ("on:06/01/2024", "\"on:06/01/2024\"", vec![AmbiguousDate]),
        ("https://example.org/a", "https://example.org/a", vec![]),
        ("12:30", "12:30", vec![]),
        ("()", "", vec![]),
        ("", "", vec![]),
    ] {
        assert_eq!(printed(text), canonical, "{text}");
        assert_eq!(kinds(text), expected, "{text}");
    }
}

#[test]
fn a_period_starts_and_ends_where_the_calendar_says() {
    for (text, start, end) in [
        ("2024", "2024-01-01T00:00:00", "2025-01-01T00:00:00"),
        ("2024-02", "2024-02-01T00:00:00", "2024-03-01T00:00:00"),
        ("2024/02/29", "2024-02-29T00:00:00", "2024-03-01T00:00:00"),
        ("2024-12-31", "2024-12-31T00:00:00", "2025-01-01T00:00:00"),
    ] {
        let period = Period::parse(text).unwrap();
        assert_eq!(period.start().to_string(), start);
        assert_eq!(period.end().to_string(), end);
    }
    for text in [
        "0000",
        "9999",
        "24",
        "2024-6",
        "2024-13",
        "2024-06/01",
        "+024",
        "2024-01-01-01",
    ] {
        assert_eq!(Period::parse(text), None, "{text}");
    }
}

#[test]
fn the_caps_hold() {
    let long = "é".repeat(MAX_QUERY_BYTES);
    assert_eq!(kinds(&long), [DiagnosticKind::TooLong]);
    assert_eq!(printed(&long).len(), MAX_QUERY_BYTES);

    let many = Query::parse(&"a ".repeat(MAX_TERMS + 1));
    assert!(matches!(many.expr, Some(Expr::And(of)) if of.len() == MAX_TERMS));
    assert_eq!(many.diagnostics[0].kind, DiagnosticKind::TooMany);

    let deep = format!("a {}b \")\" ( c ){} d", "(".repeat(9), ")".repeat(9));
    assert_eq!(printed(&deep), "a d");
    assert_eq!(kinds(&deep), [DiagnosticKind::TooDeep]);
    // A thousand parentheses do not grow the stack.
    assert!(!kinds(&"(".repeat(MAX_QUERY_BYTES)).is_empty());
}

const PIECES: [&str; 34] = [
    "a", "Beach", "東京", "é", " ", "  ", "\t", "(", ")", "\"", "\\", "\\\"", "-", "@", "#", ":",
    "AND", "OR", "and", "tag:", "in:", "near:", "on:", "2024", "2024-06", "/", "is:", "pick",
    "has:", "rating:", ">=", "4", "x:", "\u{a0}",
];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]

    /// Any text gives a tree, and the tree's text gives the tree again.
    #[test]
    fn any_text_parses_and_its_tree_round_trips(
        pieces in proptest::collection::vec(proptest::sample::select(&PIECES[..]), 0..14),
        noise in "\\PC{0,12}",
    ) {
        for text in [pieces.concat(), format!("{noise}{}", pieces.concat())] {
            let first = Query::parse(&text);
            let canonical = first.to_string();
            let again = Query::parse(&canonical);
            prop_assert_eq!(&again.expr, &first.expr, "{:?} printed as {:?}", text, canonical);
            prop_assert_eq!(again.to_string(), canonical);
        }
    }
}
