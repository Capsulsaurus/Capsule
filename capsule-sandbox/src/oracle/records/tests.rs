use fips204::traits::Signer as _;

use super::*;

/// Signs as a server or a device does.
#[derive(Clone)]
struct Signer {
    classical: ed25519_dalek::SigningKey,
    quantum: ml_dsa_65::PrivateKey,
}

impl Signer {
    fn from_seeds(seeds: &[u8; 64]) -> Self {
        let (classical, quantum) = seeds.split_at(32);
        let (_, quantum) = ml_dsa_65::KG::keygen_from_seed(quantum.try_into().expect("32 bytes"));
        Self {
            classical: ed25519_dalek::SigningKey::from_bytes(classical.try_into().expect("32")),
            quantum,
        }
    }

    fn sign(&self, context: &str, signed: &[u8]) -> Value {
        use ed25519_dalek::Signer as _;
        let message = [context.as_bytes(), &[0], signed].concat();
        let classical = self.classical.sign(&message).to_bytes().to_vec();
        let quantum = self
            .quantum
            .try_sign_with_seed(&[0; 32], &message, &[])
            .expect("signing works")
            .to_vec();
        Value::Map(vec![
            ("ed".into(), Value::Bytes(classical)),
            ("ml".into(), Value::Bytes(quantum)),
        ])
    }
}

fn map(fields: &[(&str, Value)]) -> Value {
    Value::Map(
        fields
            .iter()
            .map(|(key, value)| ((*key).into(), value.clone()))
            .collect(),
    )
}

fn hash(value: &Value) -> Value {
    Value::Bytes(sha256(&encode(value)).to_vec())
}

fn number_value(number: u64) -> Value {
    Value::Integer(number.into())
}

const SEEDS: [u8; 64] = [7; 64];

fn receipt(position: u64, prior: Option<&Value>, address: u8, size: u64) -> Value {
    let core = map(&[
        ("receipt_seq", number_value(position)),
        ("prior_receipt_hash", prior.map_or(Value::Null, hash)),
        ("ciphertext_hash", Value::Bytes(vec![address; 32])),
        ("asset_id", "a".into()),
        ("blob_role", "original".into()),
        ("size", number_value(size)),
    ]);
    let signature = Signer::from_seeds(&SEEDS).sign(RECEIPT, &encode(&core));
    map(&[("core", core), ("server_sig", signature)])
}

fn entry(position: u64, prior: Option<&Value>, event: Value) -> Value {
    let core = map(&[
        ("seq", number_value(position)),
        ("prior_entry_hash", prior.map_or(Value::Null, hash)),
        ("event", event),
    ]);
    let signature = Signer::from_seeds(&SEEDS).sign(LEDGER, &encode(&core));
    map(&[("core", core), ("server_sig", signature)])
}

fn frames(entries: &[Value]) -> Vec<u8> {
    entries
        .iter()
        .flat_map(|entry| {
            let body = encode(entry);
            [&(body.len() as u32).to_be_bytes()[..], &body].concat()
        })
        .collect()
}

/// Custody of a blob, its receipt, and a second receipt after it.
fn good_ledger() -> Vec<Value> {
    let custody = map(&[
        ("kind", "custody".into()),
        ("content_hash", Value::Bytes(vec![1; 32])),
        ("size", number_value(9)),
    ]);
    let first = receipt(1, None, 1, 9);
    let second = receipt(2, Some(&first), 2, 5);
    let say = |receipt: &Value| map(&[("kind", "indexed".into()), ("receipt", receipt.clone())]);
    let a = entry(1, None, custody);
    let b = entry(2, Some(&a), say(&first));
    let c = entry(3, Some(&b), say(&second));
    vec![a, b, c]
}

fn read(entries: &[Value]) -> Ledger {
    read_ledger(&frames(entries), &Key::from_seeds(&SEEDS))
}

#[test]
fn an_honest_ledger_has_no_fault() {
    let ledger = read(&good_ledger());
    assert_eq!(ledger.faults, Vec::<String>::new());
    assert_eq!(
        (ledger.entries, ledger.receipts, ledger.unsigned),
        (3, 2, 0)
    );
}

#[test]
fn a_changed_byte_anywhere_in_a_ledger_is_a_fault() {
    let bytes = frames(&good_ledger());
    let key = Key::from_seeds(&SEEDS);
    for at in (0..bytes.len()).step_by(997) {
        let mut changed = bytes.clone();
        changed[at] ^= 1;
        assert!(!read_ledger(&changed, &key).faults.is_empty(), "byte {at}");
    }
}

#[test]
fn a_ledger_with_an_entry_taken_out_is_a_fault() {
    let mut entries = good_ledger();
    entries.remove(1);
    assert!(!read(&entries).faults.is_empty());
}

#[test]
fn a_ledger_under_another_servers_key_is_a_fault() {
    let ledger = read_ledger(&frames(&good_ledger()), &Key::from_seeds(&[8; 64]));
    assert!(
        ledger
            .faults
            .iter()
            .any(|fault| fault.contains("signature"))
    );
}

#[test]
fn a_receipt_that_skips_a_place_is_a_fault() {
    let first = receipt(1, None, 1, 9);
    let third = receipt(3, Some(&first), 2, 5);
    let say = |receipt: &Value| map(&[("kind", "receipt".into()), ("receipt", receipt.clone())]);
    let a = entry(1, None, say(&first));
    let b = entry(2, Some(&a), say(&third));
    assert_eq!(
        read(&[a, b]).faults,
        ["receipt 3 does not follow the one before it"]
    );
}

#[test]
fn a_signature_needs_both_halves_and_its_own_context() {
    let key = Key::from_seeds(&SEEDS);
    let signature = Signer::from_seeds(&SEEDS).sign(RECEIPT, b"core");
    assert!(key.verifies(RECEIPT, b"core", &signature));
    assert!(!key.verifies(LEDGER, b"core", &signature));
    let other = Signer::from_seeds(&[8; 64]).sign(RECEIPT, b"core");
    for (ed, ml) in [(&signature, &other), (&other, &signature)] {
        let mixed = map(&[
            ("ed", get(ed, "ed").unwrap().clone()),
            ("ml", get(ml, "ml").unwrap().clone()),
        ]);
        assert!(!key.verifies(RECEIPT, b"core", &mixed));
    }
}

fn link(number: u8, action: &str, prior: Option<u8>) -> Link {
    Link {
        hash: [number; 32],
        asset: vec![1],
        action: action.to_owned(),
        prior: prior.map(|prior| vec![prior; 32]),
        checkpoint: None,
        original: vec![],
        metadata: None,
    }
}

#[test]
fn a_whole_history_has_no_fault() {
    let links = [
        link(1, "create", None),
        link(2, "replace", Some(1)),
        link(3, "delete", Some(2)),
    ];
    assert_eq!(check_chain(&links), Vec::<String>::new());
}

#[test]
fn a_history_with_a_gap_a_fork_or_two_beginnings_is_a_fault() {
    let gap = [link(1, "create", None), link(3, "delete", Some(2))];
    let fork = [
        link(1, "create", None),
        link(2, "replace", Some(1)),
        link(3, "delete", Some(1)),
    ];
    let twice = [link(1, "create", None), link(2, "create", None)];
    for links in [&gap[..], &fork, &twice] {
        assert_eq!(check_chain(links).len(), 1, "{links:?}");
    }
}

#[test]
fn a_checkpoint_stands_for_the_records_it_names_and_no_others() {
    let mut checkpoint = link(5, "replace", Some(3));
    checkpoint.checkpoint = Some((vec![1; 32], vec![vec![2; 32], vec![3; 32]]));
    let create = link(1, "create", None);
    assert_eq!(
        check_chain(&[create.clone(), checkpoint.clone()]),
        Vec::<String>::new()
    );
    checkpoint.checkpoint = Some((vec![1; 32], vec![vec![2; 32]]));
    assert_eq!(check_chain(&[create, checkpoint]).len(), 1);
}

fn golden(name: &str) -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../capsule-e2e/tests/fixtures/golden/2026-05-31/records.json"
    );
    let records: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    hex::decode(records[name].as_str().unwrap()).unwrap()
}

/// Bytes the product made, which this code shares nothing with.
#[test]
fn a_record_that_the_product_signed_verifies_and_a_changed_one_does_not() {
    let mut devices = Devices::default();
    let (directory, identity) = (golden("device_directory"), golden("user_ik_public"));
    assert!(devices.add(&directory, &identity).unwrap() > 0);
    let record = golden("provenance_record");
    let link = read_link(&record, &devices).unwrap();
    assert_eq!(link.hash, sha256(&record));
    for at in (0..record.len()).step_by(211) {
        let mut changed = record.clone();
        changed[at] ^= 1;
        // The write signature is the one part the oracle cannot judge.
        let same = |other: &Link| other.hash == link.hash;
        assert!(
            !read_link(&changed, &devices).is_ok_and(|other| same(&other)),
            "byte {at}"
        );
    }
    assert_eq!(
        read_link(&record, &Devices::default()).unwrap_err(),
        "no directory names the device that signed"
    );
    let mut forged = directory;
    let middle = forged.len() / 4;
    forged[middle] ^= 1;
    assert!(Devices::default().add(&forged, &identity).is_err());
}
