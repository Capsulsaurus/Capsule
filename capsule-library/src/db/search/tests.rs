use super::*;

fn row(view: View, caption: &str, names: &[(NameKind, &str)]) -> SearchRow {
    SearchRow {
        view,
        caption: caption.into(),
        captured: 0,
        names: names.iter().map(|(k, n)| (*k, (*n).to_owned())).collect(),
    }
}

fn names(found: &[NameRow]) -> Vec<(&str, u64)> {
    found
        .iter()
        .map(|n| (n.name.as_str(), n.carriers))
        .collect()
}

const A: Uuid = Uuid::from_u128(1);
const B: Uuid = Uuid::from_u128(2);

#[test]
fn a_name_is_held_once_and_goes_with_its_last_carrier() {
    let db = DatabaseDriver::open_in_memory().unwrap();
    let beach = [(NameKind::Label, "Beach")];
    db.index_search(&A, &row(View::Visible, "", &beach))
        .unwrap();
    db.index_search(&B, &row(View::Hidden, "", &beach)).unwrap();
    let find = |view| db.names_containing("beach", view).unwrap().rows;
    assert_eq!(names(&find(View::Visible)), [("Beach", 1)]);
    assert_eq!(names(&find(View::Hidden)), [("Beach", 1)]);
    assert_eq!(names(&find(View::Trash)), []);

    db.index_search(&A, &row(View::Trash, "", &beach)).unwrap();
    assert_eq!(names(&find(View::Visible)), []);
    db.remove_search(&A).unwrap();
    db.remove_search(&B).unwrap();
    assert_eq!(db.newest_name().unwrap(), 0);
    let left: i64 = db
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM search_names_fts WHERE key MATCH 'bea')
                  + (SELECT COUNT(*) FROM search_carriers)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        left, 0,
        "nothing is left of it in the full-text table either"
    );
}

/// Text with every sign FTS5 and SQL give a meaning to is only ever text.
#[test]
fn hostile_text_is_matched_literally() {
    let db = DatabaseDriver::open_in_memory().unwrap();
    let hostile = [
        r#"a" OR "b"#,
        "key:x* NEAR(y)",
        "'; DROP TABLE assets; --",
        "100% _ \\ ^",
        "\"\"\"",
        "- AND NOT",
    ];
    for (i, text) in hostile.iter().enumerate() {
        let id = Uuid::from_u128(i as u128 + 10);
        let label = [(NameKind::Label, *text)];
        db.index_search(&id, &row(View::Visible, text, &label))
            .unwrap();
    }
    for text in hostile {
        let key = fold(text);
        let found = db.names_containing(&key, View::Visible).unwrap();
        assert_eq!(names(&found.rows), [(text, 1)]);
        let captions = db.captions_containing(&key, View::Visible).unwrap();
        assert_eq!(captions.rows.len(), 1, "{text}");
    }
    // SQLite would stop reading at the NUL and match "abc".
    db.index_search(&A, &row(View::Visible, "abc", &[]))
        .unwrap();
    let found = db.captions_containing("abc\0d", View::Visible).unwrap();
    assert!(found.rows.is_empty());
}

#[test]
fn one_or_two_characters_are_found_by_a_scan_that_gives_up() {
    let db = DatabaseDriver::open_in_memory().unwrap();
    db.index_search(
        &A,
        &row(View::Visible, "東京の夜", &[(NameKind::Label, "京都")]),
    )
    .unwrap();
    let found = db.names_containing("京", View::Visible).unwrap();
    assert_eq!(names(&found.rows), [("京都", 1)]);
    assert!(found.complete);
    let captions = db.captions_containing("東京", View::Visible).unwrap();
    assert_eq!(captions.rows, [A]);

    db.connection()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i <= ?1)
             INSERT INTO search_names (kind, key, name, visible) SELECT 0, 'n' || i, 'n' || i, 1 FROM n",
            params![SCAN_ROWS as i64],
        )
        .unwrap();
    assert!(!db.names_containing("zz", View::Visible).unwrap().complete);
    assert!(db.names_containing("zzz", View::Visible).unwrap().complete);
}

#[test]
fn twenty_recent_searches_are_kept_newest_first() {
    let db = DatabaseDriver::open_in_memory().unwrap();
    for i in 0..25 {
        db.remember_search(&format!("q{i}")).unwrap();
    }
    db.remember_search("q10").unwrap();
    let recent = db.recent_searches().unwrap();
    assert_eq!(recent.len(), 20);
    assert_eq!(recent[..3], ["q10", "q24", "q23"]);
    assert_eq!(db.forget_searches().unwrap(), 20);
    assert!(db.recent_searches().unwrap().is_empty());
}
