use super::*;

const SECRET: &str = "JBSWY3DPEHPK3PXP";

fn key(byte: u8) -> AccountKey {
    AccountKey::new(&[byte; ACCOUNT_KEY_LEN])
}

#[test]
fn a_sealed_secret_opens_for_its_own_account_alone() {
    let key = key(1);
    let sealed = key.seal_totp("alice", SECRET).expect("seals");
    assert!(is_sealed(&sealed));
    assert!(!sealed.contains(SECRET));
    assert_eq!(key.open_totp("alice", &sealed).as_deref(), Ok(SECRET));
    assert_eq!(key.open_totp("bob", &sealed), Err(Unsealable));
}

#[test]
fn another_servers_key_opens_nothing() {
    let sealed = key(1).seal_totp("alice", SECRET).expect("seals");
    assert_eq!(key(2).open_totp("alice", &sealed), Err(Unsealable));
}

#[test]
fn one_secret_seals_to_a_different_value_every_time() {
    let key = key(1);
    assert_ne!(
        key.seal_totp("alice", SECRET).expect("seals"),
        key.seal_totp("alice", SECRET).expect("seals"),
    );
}

#[test]
fn a_changed_a_truncated_and_an_unsealed_value_are_refused() {
    let key = key(1);
    let sealed = key.seal_totp("alice", SECRET).expect("seals");
    let last = if sealed.ends_with('A') { "B" } else { "A" };
    let changed = format!("{}{last}", &sealed[..sealed.len() - 1]);
    for refused in [changed.as_str(), &sealed[..10], "v1:", "v1:****", SECRET] {
        assert_eq!(
            key.open_totp("alice", refused),
            Err(Unsealable),
            "{refused}"
        );
    }
    assert!(!is_sealed(SECRET));
}

#[test]
fn debug_prints_no_key() {
    assert_eq!(format!("{:?}", key(7)), "AccountKey { .. }");
}

#[test]
fn a_device_token_is_good_for_the_address_it_was_minted_for_and_no_other() {
    let server = key(1);
    let address = server.hash_address("somebody@example.test");
    let other = server.hash_address("Somebody@example.test");
    let token = server.mint_device_token(&address, Timestamp::UNIX_EPOCH);
    let id = server
        .read_device_token(&token, &address, Timestamp::UNIX_EPOCH)
        .expect("its own address");
    assert!(token.starts_with(&id));

    assert_eq!(
        server.read_device_token(&token, &other, Timestamp::UNIX_EPOCH),
        None
    );
    let elsewhere = key(2);
    assert_eq!(
        elsewhere.read_device_token(&token, &address, Timestamp::UNIX_EPOCH),
        None,
        "another server's key does not verify it"
    );
    for forged in ["", ".", "..", &token[1..], &token[..token.len() - 1]] {
        assert_eq!(
            server.read_device_token(forged, &address, Timestamp::UNIX_EPOCH),
            None,
            "{forged:?}"
        );
    }
}

#[test]
fn a_device_token_lapses_after_a_year() {
    let server = key(1);
    let address = server.hash_address("somebody@example.test");
    let token = server.mint_device_token(&address, Timestamp::UNIX_EPOCH);
    let lapses = crate::store::deadline(Timestamp::UNIX_EPOCH, DEVICE_TOKEN_TTL);
    let before = lapses
        .checked_sub(SignedDuration::from_secs(1))
        .expect("in range");
    assert!(server.read_device_token(&token, &address, before).is_some());
    assert_eq!(server.read_device_token(&token, &address, lapses), None);
}

#[test]
fn an_address_hash_does_not_show_the_address() {
    let server = key(1);
    let hash = server.hash_address("somebody@example.test");
    assert!(!hash.as_str().contains("somebody"));
    assert_ne!(hash, key(2).hash_address("somebody@example.test"));
}
