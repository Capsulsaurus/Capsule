use super::*;

#[test]
fn a_call_that_does_not_end_is_ended() {
    let ended = within(Duration::from_millis(20), || async {
        std::future::pending::<()>().await;
        Ok(())
    });
    assert_eq!(ended, Err(KeyStoreError::TimedOut));
}

/// The CLI opens a library from inside its runtime, where another cannot be waited for.
#[tokio::test]
async fn a_call_can_be_made_from_inside_a_runtime() {
    assert_eq!(within(CALL_LIMIT, || async { Ok(7) }), Ok(7));
}

/// What the bus answers to a client where nobody listens.
fn nowhere() -> Error {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let address = "unix:path=/nonexistent/capsule/bus";
    let connected = runtime.block_on(async {
        let builder = zbus::connection::Builder::address(address);
        builder.build().await
    });
    Error::Zbus(connected.map(drop).unwrap_err())
}

#[test]
fn what_the_bus_answers_is_told_in_the_clients_terms() {
    use zbus::fdo;

    let absent = || fdo::Error::ServiceUnknown("no such name".to_owned());
    for (error, why) in [
        (Error::Unavailable, KeyStoreError::Absent),
        (Error::ZbusFdo(absent()), KeyStoreError::Absent),
        (
            Error::Zbus(zbus::Error::FDO(Box::new(absent()))),
            KeyStoreError::Absent,
        ),
        (
            Error::Zbus(zbus::Error::Address("no bus".to_owned())),
            KeyStoreError::Absent,
        ),
        // No bus in this session, as in a container.
        (nowhere(), KeyStoreError::Absent),
        (Error::Locked, KeyStoreError::Locked),
        (Error::Prompt, KeyStoreError::Locked),
        (Error::NoResult, KeyStoreError::NoCollection),
    ] {
        assert_eq!(told(&error), why, "{error}");
    }
    let denied = Error::ZbusFdo(fdo::Error::AccessDenied("not you".to_owned()));
    assert!(matches!(told(&denied), KeyStoreError::Refused(why) if why.contains("not you")));
}

/// Against the key store of this session, whose default collection must be unlocked: `dbus-run-session`
/// with a `gnome-keyring-daemon` gives one of its own.
#[test]
#[ignore = "needs a session bus with a key store"]
fn a_real_key_store_keeps_finds_replaces_and_deletes_an_item() {
    let store = SecretService;
    let (library, other) = (Uuid::now_v7(), Uuid::now_v7());
    assert_eq!(store.items(Some(library)), Ok(Vec::new()));
    store.put(library, "first", &[1; 32]).unwrap();
    store.put(library, "second", &[2; 32]).unwrap();
    store.put(other, "other", &[3; 32]).unwrap();

    let found = store.items(Some(library)).unwrap();
    assert_eq!(found.len(), 1, "one item for a library: {found:?}");
    assert_eq!(found[0].label, "second");
    assert_eq!(store.secret(&found[0]).unwrap().as_slice(), [2; 32]);
    let all = store.items(None).unwrap();
    assert!(all.iter().any(|item| item.library_id == Some(other)));

    for id in [library, other] {
        for item in store.items(Some(id)).unwrap() {
            store.delete(&item).unwrap();
        }
        assert_eq!(store.items(Some(id)), Ok(Vec::new()));
    }
}
