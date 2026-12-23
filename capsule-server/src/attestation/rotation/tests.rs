use super::*;
use crate::attestation::LocalAttestationKey;

const SERVER: &str = "capsule.example";

fn key(seed: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed64(&[seed; 64])
}

fn at(day: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_hours(24 * day)
}

fn first(seed: u8) -> KeyHistory {
    let signer = LocalAttestationKey::new(SERVER, key(seed));
    KeyHistory(vec![PublishedKey::first(&signer, Timestamp::UNIX_EPOCH)])
}

fn rotate(history: KeyHistory, from: u8, to: u8, day: i64) -> KeyHistory {
    history
        .succeeded_by(SERVER, &key(from), &key(to).verifying_key(), at(day))
        .expect("a rotation")
}

fn written(document: &AttestationKeysResponse) -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), serde_json::to_vec(document).unwrap()).unwrap();
    file
}

#[test]
fn a_rotated_history_reads_back_under_the_new_key_only() {
    let history = rotate(rotate(first(1), 1, 2, 10), 2, 3, 20);
    assert_eq!(history.0[0].active_to, Some(at(10)));
    assert_eq!(history.0[2].active_to, None);
    let file = written(&document(SERVER, &history.0));

    let read = |seed: u8| KeyHistory::read(file.path(), SERVER, Some(&key(seed).verifying_key()));
    assert_eq!(read(3), Ok(history.clone()));
    assert_eq!(read(2), Err(HistoryError::NotTheActiveKey));
    // A maintenance host without the seed still learns every key a ledger may be signed under.
    assert_eq!(KeyHistory::read(file.path(), SERVER, None), Ok(history));
    assert!(matches!(
        KeyHistory::read(file.path(), "other.example", None),
        Err(HistoryError::OtherServer { .. })
    ));
}

#[test]
fn only_the_last_key_signs_the_next_one_in() {
    let next = key(3).verifying_key();
    assert_eq!(
        rotate(first(1), 1, 2, 10).succeeded_by(SERVER, &key(1), &next, at(20)),
        Err(HistoryError::NotTheActiveKey)
    );
    assert_eq!(
        rotate(first(1), 1, 2, 10).succeeded_by(SERVER, &key(2), &key(1).verifying_key(), at(20)),
        Err(HistoryError::AlreadyPublished),
        "a retired key does not come back"
    );
}

#[test]
fn a_wrong_succession_is_refused_and_an_absent_one_is_not() {
    let mut keys = rotate(first(1), 1, 2, 10).into_keys();
    keys[1].active_from = at(11);
    assert_eq!(
        KeyHistory::checked(SERVER, keys.clone(), None),
        Err(HistoryError::BrokenSuccession { position: 2 })
    );
    keys[1].succession = None;
    assert!(KeyHistory::checked(SERVER, keys, None).is_ok());
}

#[test]
fn an_unreadable_history_is_refused() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), "{}").unwrap();
    assert!(matches!(
        KeyHistory::read(file.path(), SERVER, None),
        Err(HistoryError::Malformed(_))
    ));
    assert!(matches!(
        KeyHistory::read(Path::new("/nonexistent/keys.json"), SERVER, None),
        Err(HistoryError::Unreadable(_))
    ));
    assert_eq!(
        KeyHistory::read(written(&document(SERVER, &[])).path(), SERVER, None),
        Err(HistoryError::NotTheActiveKey)
    );
}
