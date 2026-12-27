use super::super::Said;
use super::*;

fn said(code: i64, error: &str, document: Value) -> Said {
    Said {
        code,
        document,
        error: error.to_owned(),
    }
}

#[test]
fn only_a_refusal_that_names_a_version_is_one() {
    assert_eq!(met(&said(0, "", Value::Null)), Met::Opened);
    let named = json!({ "error": { "message": "It was made by a newer version of Capsule." } });
    assert_eq!(met(&said(1, "", named.clone())), Met::Refused);
    let behind = "the database schema is not current: m2 has not been applied";
    assert_eq!(met(&said(1, behind, Value::Null)), Met::Refused);
    // A crash, a wrong flag, damage, no server, half of the work, and a refusal over nothing.
    for (code, text) in [
        (101, "thread 'main' panicked"),
        (-1, ""),
        (2, "unexpected argument '--library'"),
        (6, "the backup does not verify"),
        (7, "the server was not reached"),
        (8, "3 of 9 photos"),
        (1, "No such file or directory: old.backup"),
        (4, "forbidden"),
    ] {
        assert_eq!(met(&said(code, text, Value::Null)), Met::Failed, "{code}");
    }
    assert_eq!(met(&said(6, "", named)), Met::Failed, "damage stays damage");
}

#[test]
fn a_push_that_fails_and_leaves_a_photo_is_a_thief_who_got_further() {
    let before = json!({ "photos": 5, "blobs": 25, "hash": "a" });
    let after = json!({ "photos": 6, "blobs": 28, "hash": "b" });
    assert_eq!(got_further("write", 4, &before, &before), None);
    for code in [4, 8] {
        let said = got_further("write", code, &before, &after).unwrap();
        assert!(said.contains("still changed"), "{said}");
    }
    assert!(got_further("write", 0, &before, &before).is_some());
}

/// What `capsule sync --json` prints of a library, for photos that failed and how many were left.
fn synced(code: i64, failed: &[&str], waiting: &[&str], not_tried: usize) -> Said {
    let named = |ids: &[&str], reason: &str| -> Vec<Value> {
        let one = |id: &&str| json!({ "asset": id, "reason": reason, "code": null, "detail": "" });
        ids.iter().map(one).collect()
    };
    let library = json!({
        "applied": 1,
        "failed": named(failed, "fetch"),
        "waiting": named(waiting, "awaiting_original"),
        "not_tried": not_tried,
    });
    said(code, "", json!({ "library": library }))
}

#[test]
fn a_sync_that_refuses_exactly_the_damaged_photos_is_right() {
    let tampered = ["a-1".to_owned(), "b-2".to_owned()];
    // The order is the feed's, and an id is the same one without its dashes.
    let right = synced(8, &["b2", "a-1"], &[], 0);
    assert_eq!(not_refused(&right, &tampered), None);
}

#[test]
fn a_sync_that_accepts_a_damaged_photo_or_refuses_another_is_not() {
    let tampered = ["a-1".to_owned(), "b-2".to_owned()];
    let both = &["a-1", "b-2"];
    for (what, wrong) in [
        ("accepted all", synced(0, &[], &[], 0)),
        ("accepted one", synced(8, &["a-1"], &[], 0)),
        ("refused another", synced(8, &["a-1", "b-2", "c-3"], &[], 0)),
        ("refused the wrong one", synced(8, &["a-1", "c-3"], &[], 0)),
        ("named them and said it worked", synced(0, both, &[], 0)),
        ("failed as a whole", synced(7, both, &[], 0)),
        ("stopped early", synced(8, both, &[], 1)),
        ("left one waiting", synced(8, both, &["c-3"], 0)),
        ("said nothing", said(8, "", Value::Null)),
        (
            "named no photo",
            said(8, "", json!({ "library": { "failed": [{}] } })),
        ),
    ] {
        assert!(not_refused(&wrong, &tampered).is_some(), "{what}");
    }
}
