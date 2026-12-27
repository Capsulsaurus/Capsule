use super::*;

const NOW: &str = "2026-01-01T00:00:00Z";

fn now() -> jiff::Timestamp {
    NOW.parse().expect("a timestamp")
}

fn entry(limits: LinkCaps) -> DropLinkEntry {
    DropLinkEntry {
        opaque_id: "a5".repeat(16),
        created_at: "2025-12-01T00:00:00Z".to_owned(),
        revoked_at: None,
        passphrase_protected: false,
        limits,
        used_bytes: 0,
        used_files: 0,
    }
}

#[test]
fn a_listed_link_says_whether_it_still_takes_files() {
    let expiring = |at: &str| LinkCaps {
        expires_at: Some(at.to_owned()),
        ..LinkCaps::default()
    };
    let once = LinkCaps {
        single_use: true,
        ..LinkCaps::default()
    };
    let used = |mut link: DropLinkEntry| {
        link.used_files = 1;
        link
    };
    let mut revoked = entry(expiring("2025-12-31T00:00:00Z"));
    revoked.revoked_at = Some(NOW.to_owned());
    for (link, state) in [
        (entry(LinkCaps::default()), "open, 0 files"),
        (entry(expiring("2026-06-01T00:00:00Z")), "open, 0 files"),
        (entry(expiring(NOW)), "expired, 0 files"),
        (entry(once.clone()), "open, 0 files"),
        (used(entry(once)), "used, 1 file "),
        (used(entry(LinkCaps::default())), "open, 1 file "),
        (revoked, "revoked, 0 files"),
    ] {
        let line = describe_entry(&link, now());
        assert!(line.contains(state), "{line:?} says {state:?}");
    }
}

#[test]
fn limits_read_as_one_sentence() {
    assert_eq!(
        describe_limits(&LinkCaps {
            expires_at: Some(NOW.to_owned()),
            max_total_bytes: Some(1000),
            max_file_count: Some(3),
            max_file_size: Some(500),
            single_use: false,
        }),
        "It takes at most 3 files, at most 1000 bytes in total, at most 500 bytes per file, until \
         2026-01-01T00:00:00Z."
    );
    assert!(describe_limits(&LinkCaps::default()).contains("until you revoke it"));
}

#[tokio::test]
async fn a_malformed_id_or_expiry_is_refused_before_any_session_is_needed() {
    let dir = std::env::temp_dir().join(format!("capsule-cli-drop-{}", nanoid::nanoid!()));
    let unreachable = "http://127.0.0.1:9".to_owned();
    let remote = RemoteConfig {
        auth_endpoint: unreachable.clone(),
        sync_endpoint: unreachable.clone(),
        upload_endpoint: unreachable.clone(),
        albums_endpoint: unreachable,
    };
    let store = SessionStore::new(dir.join("session.json"));
    let error = revoke(&remote, &store, "https://capsule.example.com/u/abc")
        .await
        .unwrap_err();
    assert!(
        matches!(error, DropLinkCommandError::InvalidOpaqueId(_)),
        "{error:?}"
    );
    assert!(describe_error(&error).contains("after /u/"));

    let library = dir.join("lib");
    std::fs::create_dir_all(&library).expect("scratch library dir");
    let mut ws = Workspace::create_with_params(
        &library,
        b"pw",
        capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .expect("create workspace");
    let caps = LinkCaps {
        expires_at: Some(NOW.to_owned()),
        ..LinkCaps::default()
    };
    let error = create(&remote, &store, &mut ws, caps, None, now())
        .await
        .unwrap_err();
    assert!(
        matches!(error, DropLinkCommandError::Expiry(_)),
        "{error:?}"
    );
    // A good request gets as far as the session.
    let error = create(&remote, &store, &mut ws, LinkCaps::default(), None, now())
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            DropLinkCommandError::Remote(RemoteError::NotAuthenticated)
        ),
        "{error:?}"
    );
    std::fs::remove_dir_all(&dir).expect("cleaned up");
}

#[test]
fn a_printed_link_keeps_its_secret_out_of_debug_and_in_the_document() {
    let issued = IssuedDropLink {
        opaque_id: "a5".repeat(16),
        url: "https://capsule.example/u/a5#v1.the-secret".to_owned(),
        passphrase_protected: true,
        limits: LinkCaps::default(),
    };
    let printed = format!("{issued:?}");
    assert!(!printed.contains("the-secret"), "{printed}");
    assert!(printed.contains(&issued.opaque_id), "{printed}");
    let document = serde_json::to_value(&issued).expect("a document");
    assert_eq!(document["url"], issued.url);
}
