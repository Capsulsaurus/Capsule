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
    let ahead = "migration failed error=Migration Error: the database records migrations this build does not define: m3";
    assert_eq!(met(&said(1, ahead, Value::Null)), Met::Refused);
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
fn a_server_that_did_not_start_is_heard_and_not_its_old_log() {
    let line = format!("(echo refused >&2; exit 4) && {ANSWERS}");
    let output = std::process::Command::new("bash")
        .args(["-c", &line])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "refused\n");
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

#[test]
fn a_purge_after_a_jump_has_to_refuse_the_clock_and_change_nothing() {
    let before = json!({ "photos": 5, "blobs": 25, "hash": "a" });
    let after = json!({ "photos": 5, "blobs": 25, "hash": "b" });
    let named = "run it once with CLOCK_ACKNOWLEDGE_PURGE=2026-01-01T00:00:00Z";
    let refused = said(1, named, Value::Null);
    assert_eq!(trusted_a_jump(&refused, &before, &before), None);
    for (said, after, complaint) in [
        (said(0, "", Value::Null), &before, "had jumped"),
        (
            said(1, "no database", Value::Null),
            &before,
            "another reason",
        ),
        (refused, &after, "still changed"),
    ] {
        let found = trusted_a_jump(&said, &before, after).unwrap();
        assert!(found.contains(complaint), "{found}");
    }
}
