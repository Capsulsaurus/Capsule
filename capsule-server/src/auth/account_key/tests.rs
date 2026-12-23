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
