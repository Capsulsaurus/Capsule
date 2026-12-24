use super::*;
use crate::crypto::hash::hash_bytes;

#[test]
fn case_and_accents_do_not_matter() {
    for (a, b) in [
        ("Straße", "STRASSE"),
        ("Málaga", "malaga"),
        ("ΟΔΟΣ", "οδος"),
        ("ΟΔΌΣ", "οδός"),
        ("Đà Nẵng", "đa nang"),
        ("e\u{301}te\u{301}", "ÉTÉ"),
        ("ﬁn", "FIN"),
    ] {
        assert_eq!(fold(a), fold(b), "{a} {b}");
    }
}

#[test]
fn letters_of_other_scripts_stay_apart() {
    for (a, b) in [("か", "が"), ("क", "क़"), ("क्", "क"), ("東京", "京都")] {
        assert_ne!(fold(a), fold(b), "{a} {b}");
    }
    assert_eq!(fold("が"), "が");
}

/// Every code point, so no table changes without a decision.
#[test]
fn the_tables_are_pinned() {
    let mut all = String::new();
    for c in ('\u{80}'..=char::MAX).filter(|c| !c.is_ascii()) {
        let folded = fold(c.encode_utf8(&mut [0; 4]));
        assert_eq!(fold(&folded), folded, "{c:?} folds once");
        if folded.chars().ne([c]) {
            all.push(c);
            all.push_str(&folded);
            all.push('\n');
        }
    }
    assert_eq!(
        hash_bytes(all.as_bytes()).to_hex(),
        "025e8e0d30cb1b32b1b27e5294ab241bb1c19659aef3deb205e21d20ab1ddf62"
    );
}
