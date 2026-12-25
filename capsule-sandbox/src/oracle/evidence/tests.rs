use serde_json::json;

use super::*;

fn answer(change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut data = json!(Evidence {
        anchors: vec![Anchor {
            owner: "somebody".to_owned(),
            seq: 3,
            hash: "ab".repeat(32),
        }],
        blobs: vec![Named {
            asset: "photo".to_owned(),
            role: "original".to_owned(),
            address: "cd".repeat(32),
            size: 9,
        }],
        ..Evidence::default()
    });
    change(&mut data);
    json!({ "ok": true, "verb": "judge", "data": data })
        .to_string()
        .into_bytes()
}

#[test]
fn an_answer_that_is_not_what_was_asked_for_is_a_server_not_checked() {
    let read = Evidence::read(&answer(|_| {})).unwrap();
    assert_eq!(read.blobs[0].size, 9);
    let hostile = [
        b"".to_vec(),
        b"{\"ok\":true}\n{\"ok\":true}".to_vec(),
        json!({ "ok": false, "error": { "message": "x".repeat(9000) } })
            .to_string()
            .into_bytes(),
        answer(|data| data["blobs"][0]["address"] = json!("../../runs/current")),
        answer(|data| data["blobs"][0]["address"] = json!("\u{e9}")),
        answer(|data| data["blobs"][0]["size"] = json!(-1)),
        answer(|data| data["anchors"][0]["hash"] = json!("AB".repeat(32))),
        answer(|data| data["doctor"] = json!("all is well")),
        answer(|data| *data = json!([])),
    ];
    for document in hostile {
        let failure = Evidence::read(&document).unwrap_err();
        assert_eq!(failure.reason, Reason::Unchecked);
        assert!(failure.message.len() < 400);
    }
}

#[test]
fn a_request_names_a_commit_a_server_and_a_key_and_nothing_else() {
    let good = Request {
        server: "server-a".to_owned(),
        revision: "0a".repeat(20),
        seed: STANDARD.encode([1; 64]),
        caption: None,
        alter: false,
    };
    assert!(good.clone().checked().is_ok());
    let refused = [
        Request {
            revision: "../copy".to_owned(),
            ..good.clone()
        },
        Request {
            server: "client-1".to_owned(),
            ..good.clone()
        },
        Request {
            seed: "AAAA".to_owned(),
            ..good
        },
    ];
    for request in refused {
        assert!(request.checked().is_err());
    }
}
