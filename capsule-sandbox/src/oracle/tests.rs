use super::*;

#[test]
fn every_check_that_can_fail_on_data_has_a_planted_defect() {
    let planted: BTreeSet<&str> = Plant::ALL.iter().map(|(_, check)| *check).collect();
    // `disks` fails on what e2fsck repairs, which a copied file cannot show.
    assert_eq!(
        planted,
        BTreeSet::from([
            "originals",
            "leaks",
            "ledgers",
            "receipts",
            "histories",
            "blobs",
            "server_scrub"
        ])
    );
    for plant in <Plant as clap::ValueEnum>::value_variants() {
        assert!(
            Plant::ALL.iter().any(|(known, _)| known == plant),
            "{plant:?}"
        );
    }
}

#[test]
fn a_check_that_could_not_run_does_not_pass() {
    let mut check = Check::new("blobs");
    assert!(check.passed());
    check.unchecked.push("no disk".to_owned());
    assert!(!check.passed());
    assert_eq!(check.document()["result"], "unchecked");
    check.violations.push("a blob".to_owned());
    assert_eq!(check.document()["result"], "fail");
}

#[test]
fn a_document_holds_the_first_violations_and_the_count_of_all() {
    let mut check = Check::new("leaks");
    check.violations = (0..500).map(|n| n.to_string()).collect();
    let document = check.document();
    assert_eq!(document["violations"], 500);
    assert_eq!(document["first_violations"].as_array().unwrap().len(), 10);
}

#[test]
fn the_last_frame_starts_after_the_ones_before_it() {
    let bytes = [&[0, 0, 0, 2, 9, 9][..], &[0, 0, 0, 1, 9]].concat();
    assert_eq!(last_frame(&bytes), 6);
    assert_eq!(last_frame(&[]), 0);
}

fn report(change: impl FnOnce(&mut Value)) -> Doctor {
    let checks: Vec<Value> = DOCTOR_CHECKS
        .iter()
        .map(|name| json!({ "name": name, "status": "completed", "to_act_on": 0 }))
        .collect();
    let mut report = json!({ "complete": true, "checks": checks, "counts": [], "findings": [] });
    change(&mut report);
    Doctor {
        code: Some(0),
        report,
        said: "the last line".to_owned(),
    }
}

fn scrubbed(doctor: &Doctor) -> (usize, usize) {
    let mut check = Check::new("server_scrub");
    read_doctor("server-a", doctor, &mut check);
    (check.violations.len(), check.unchecked.len())
}

#[test]
fn a_doctor_that_did_not_finish_a_check_is_not_a_pass() {
    assert_eq!(scrubbed(&report(|_| {})), (0, 0));
    let stopped = report(|report| {
        report["checks"][3]["status"] = json!("cut_short");
        report["checks"][3]["reason"] = json!("the budget was spent");
        report["complete"] = json!(false);
    });
    assert_eq!(scrubbed(&stopped), (0, 2), "the check, and the whole");
    let missing = report(|report| drop(report["checks"].as_array_mut().unwrap().remove(4)));
    assert_eq!(scrubbed(&missing), (0, 1));
    let exited = |code| Doctor {
        code,
        ..report(|_| {})
    };
    assert_eq!(scrubbed(&exited(Some(3))), (0, 1));
    assert_eq!(scrubbed(&exited(None)), (0, 1));
    assert_eq!(
        scrubbed(&exited(Some(1))),
        (0, 1),
        "a finding it does not list"
    );
    assert_eq!(scrubbed(&Doctor::default()), (0, 1), "no report");
}

#[test]
fn what_a_doctor_finds_counts_beside_what_it_could_not_check() {
    let mut found = report(|report| {
        report["findings"] = json!([
            { "code": "byte_mismatch", "subject": "ab" },
            { "code": "job_overdue", "subject": "capsule-server gc" },
        ]);
        report["checks"][5]["status"] = json!("could_not_run");
        report["complete"] = json!(false);
    });
    found.code = Some(1);
    assert_eq!(scrubbed(&found), (1, 2));
}

fn server(root: &Path) -> ServerCopy {
    fs::create_dir_all(root.join("blobs/ledger")).unwrap();
    ServerCopy {
        name: "server-a".to_owned(),
        root: root.to_path_buf(),
        key: Key::from_seeds(&[7; 64]),
        evidence: Evidence::default(),
        ledgers: BTreeMap::new(),
    }
}

/// A chain of entries that nobody signed.
fn unsigned(entries: usize) -> Vec<u8> {
    use ciborium::Value as Cbor;
    let mut bytes = Vec::new();
    let mut prior = Cbor::Null;
    for seq in 1..=entries {
        let core = Cbor::Map(vec![
            ("seq".into(), Cbor::Integer(seq.into())),
            ("prior_entry_hash".into(), prior),
            (
                "event".into(),
                Cbor::Map(vec![("action".into(), "x".into())]),
            ),
        ]);
        let entry = records::encode(&Cbor::Map(vec![("core".into(), core)]));
        prior = Cbor::Bytes(records::sha256(&entry).to_vec());
        bytes.extend((entry.len() as u32).to_be_bytes());
        bytes.extend(entry);
    }
    bytes
}

#[test]
fn a_ledger_that_nobody_signs_and_an_anchor_without_one_are_violations() {
    let dir = tempfile::tempdir().unwrap();
    let judge = |server: &mut ServerCopy| {
        let mut check = Check::new("ledgers");
        check_ledgers(server, &mut Devices::default(), &mut check).unwrap();
        check.violations
    };
    let mut server = server(dir.path());
    let owner = dir.path().join("blobs/ledger/one");
    fs::create_dir(&owner).unwrap();
    fs::write(owner.join("1.log"), unsigned(63)).unwrap();
    assert_eq!(judge(&mut server), Vec::<String>::new());
    fs::write(owner.join("1.log"), unsigned(64)).unwrap();
    let said = judge(&mut server);
    assert!(
        said.len() == 1 && said[0].contains("no signature"),
        "{said:?}"
    );

    fs::write(owner.join("1.log"), unsigned(2)).unwrap();
    server.evidence.anchors = vec![evidence::Anchor {
        owner: "two".to_owned(),
        seq: 9,
        hash: "ab".repeat(32),
    }];
    let said = judge(&mut server);
    assert!(said.len() == 1 && said[0].contains("owner two"), "{said:?}");
}

#[test]
fn a_thiefs_own_history_is_not_judged_and_everybody_elses_is() {
    let dir = tempfile::tempdir().unwrap();
    let clients: Vec<(String, PathBuf)> = ["client-1", "client-2"]
        .map(|name| {
            let home = dir.path().join(name);
            fs::create_dir(&home).unwrap();
            fs::write(home.join("photo.provenance.cbor"), b"no history").unwrap();
            (name.to_owned(), home)
        })
        .into();
    let question = Question {
        hostile: vec!["client-2".to_owned()],
        ..Question::default()
    };
    let judge = |clients: &[_]| check_histories(clients, &Devices::default(), &question).unwrap();
    let said = judge(&clients);
    assert!(
        said.violations.len() == 1 && said.violations[0].starts_with("client-1"),
        "{said:?}"
    );
    // A thief alone leaves nothing to judge, which is no pass.
    assert_eq!(judge(&clients[1..]).unchecked.len(), 1);
}

#[test]
fn only_metadata_that_a_later_edit_replaced_may_be_gone() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = server(dir.path());
    let address = "cd".repeat(32);
    let receipt = |role: &str| records::Receipt {
        position: 1,
        prior: None,
        address: vec![0xcd; 32],
        size: 9,
        asset: "photo".to_owned(),
        role: role.to_owned(),
    };
    let gone = |server: &ServerCopy, role: &str| may_be_gone(server, &receipt(role), &address);
    assert!(!gone(&server, "metadata"), "a photo nobody knows");
    let state = "visible".to_owned();
    server.evidence.assets.insert("photo".to_owned(), state);
    assert!(gone(&server, "metadata"));
    for role in ["original", "derivative", "provenance", "?"] {
        assert!(!gone(&server, role), "{role}");
    }
    server.evidence.blobs = vec![evidence::Named {
        asset: "photo".to_owned(),
        role: "metadata".to_owned(),
        address: address.clone(),
        size: 9,
    }];
    assert!(!gone(&server, "metadata"), "a row still names it");
    let mut ledger = Ledger::default();
    ledger.purged.insert("photo".to_owned());
    server.ledgers.insert("one".to_owned(), ledger);
    assert!(gone(&server, "original"), "it was purged");
}

#[test]
fn an_address_from_outside_is_never_a_path() {
    let root = Path::new("/server");
    assert!(blob_path(root, &"ab".repeat(32)).is_ok());
    for address in ["", "a", "../../x", "/etc", "\u{e9}\u{e9}\u{e9}"] {
        assert!(blob_path(root, address).is_err(), "{address}");
    }
}
