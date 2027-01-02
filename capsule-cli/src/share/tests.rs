use super::*;

fn at(raw: &str) -> jiff::Timestamp {
    raw.parse().expect("a timestamp")
}

#[test]
fn an_expiry_is_normalized_to_utc() {
    let now = at("2026-01-01T00:00:00Z");
    assert_eq!(
        normalize_expiry("2026-12-31T23:59:59+02:00", now).expect("valid"),
        "2026-12-31T21:59:59Z"
    );
    assert_eq!(
        normalize_expiry(" 2026-06-01T00:00:00Z\n", now).expect("valid"),
        "2026-06-01T00:00:00Z"
    );
}

#[test]
fn an_expiry_that_does_not_parse_is_refused_naming_what_was_typed() {
    let now = at("2026-01-01T00:00:00Z");
    for raw in ["tomorrow", "2026-12-31", ""] {
        assert!(
            matches!(
                normalize_expiry(raw, now),
                Err(ShareCommandError::InvalidExpiry(ref typed)) if typed == raw
            ),
            "{raw:?} is not RFC 3339"
        );
    }
}

#[test]
fn an_expiry_at_or_before_now_is_refused() {
    let now = at("2026-01-01T00:00:00Z");
    for raw in ["2026-01-01T00:00:00Z", "2025-12-31T23:59:59Z"] {
        assert!(matches!(
            normalize_expiry(raw, now),
            Err(ShareCommandError::ExpiryNotInFuture(_))
        ));
    }
}

#[test]
fn an_opaque_id_is_32_lowercase_hex_characters() {
    let id = "0123456789abcdef0123456789abcdef";
    assert_eq!(validate_opaque_id(id).expect("valid"), id);
    assert_eq!(validate_opaque_id(&format!(" {id}\n")).expect("valid"), id);
    for raw in [
        "0123456789ABCDEF0123456789ABCDEF",
        "0123456789abcdef0123456789abcde",
        "0123456789abcdef0123456789abcdef0",
        "0123456789abcdef0123456789abcdeg",
        "https://capsule.example.com/s/0123456789abcdef0123456789abcdef",
    ] {
        assert!(
            matches!(
                validate_opaque_id(raw),
                Err(ShareCommandError::InvalidOpaqueId(_))
            ),
            "{raw:?} is not an opaque id"
        );
    }
}

#[test]
fn the_metadata_record_is_never_reported_missing_and_every_unheld_ciphertext_is() {
    let record = Hash32([1; 32]);
    let held = Hash32([2; 32]);
    let unheld = Hash32([3; 32]);
    let on_server: HashSet<String> = [held.to_hex()].into_iter().collect();
    assert_eq!(
        missing_ciphertexts(&[record, held, unheld], &on_server),
        vec![unheld.to_hex()]
    );
    assert!(missing_ciphertexts(&[record, held], &on_server).is_empty());
    assert!(missing_ciphertexts(&[record], &HashSet::<String>::new()).is_empty());
}

#[test]
fn every_local_refusal_is_described_in_its_own_words() {
    let cases = [
        ShareCommandError::InvalidExpiry("tomorrow".to_owned()),
        ShareCommandError::ExpiryNotInFuture("2020-01-01T00:00:00Z".to_owned()),
        ShareCommandError::InvalidOpaqueId("nope".to_owned()),
        ShareCommandError::EmptyScope,
        ShareCommandError::NotHeld {
            missing: vec!["ab".to_owned(), "cd".to_owned()],
        },
        ShareCommandError::Sharing(SharingError::ScopeUnavailable),
        ShareCommandError::Remote(RemoteError::NotAuthenticated),
    ];
    let mut seen = HashSet::new();
    for error in &cases {
        let described = describe_error(error);
        assert!(
            !described.is_empty() && seen.insert(described.clone()),
            "{error:?} renders a distinct sentence: {described}"
        );
    }
    assert!(describe_error(&cases[0]).contains("tomorrow"));
    assert!(describe_error(&cases[4]).starts_with("2 shared assets are"));
    assert!(
        describe_error(&ShareCommandError::NotHeld {
            missing: vec!["ab".to_owned()],
        })
        .starts_with("1 shared asset is")
    );
}

#[test]
fn a_request_never_prints_its_link_passphrase() {
    let request = CreateRequest {
        scope: ShareScope::Asset(uuid::Uuid::nil()),
        hidden: HiddenAssets::LeftOut,
        expires_at: None,
        passphrase: Some("hunter2-correct-horse".to_owned()),
    };
    let printed = format!("{request:?}");
    assert!(!printed.contains("hunter2"), "{printed}");
    assert!(printed.contains("<redacted>"), "{printed}");
}

#[test]
fn an_issued_share_keeps_its_secret_out_of_debug_and_in_the_document() {
    let issued = IssuedShare {
        opaque_id: "a5".repeat(16),
        url: "https://capsule.example/s/a5#v1.the-secret".to_owned(),
        covered: 3,
        hidden_left_out: 0,
        passphrase_protected: false,
        expires_at: None,
    };
    let printed = format!("{issued:?}");
    assert!(!printed.contains("the-secret"), "{printed}");
    assert!(printed.contains(&issued.opaque_id), "{printed}");
    let document = serde_json::to_value(&issued).expect("a document");
    assert_eq!(document["url"], issued.url);
}

/// A fast-cost workspace with one album holding `count` imported assets, in a scratch
/// directory removed on drop, plus a CLI state that has never signed in: a `create` that
/// got as far as the session would fail with `NotAuthenticated` and write nothing.
struct EmptyScopeFixture {
    dir: std::path::PathBuf,
    ws: Workspace,
    album: uuid::Uuid,
    ids: Vec<uuid::Uuid>,
    remote: RemoteConfig,
    store: SessionStore,
}

impl EmptyScopeFixture {
    fn with_assets(count: usize) -> Self {
        const FAST_KDF: capsule_core::crypto::primitives::Argon2Params =
            capsule_core::crypto::primitives::Argon2Params {
                mem_kib: 64,
                t_cost: 1,
                p_cost: 1,
            };
        let dir = std::env::temp_dir().join(format!("capsule-cli-share-{}", nanoid::nanoid!()));
        let lib = dir.join("lib");
        std::fs::create_dir_all(&lib).expect("scratch library dir");
        let mut ws =
            Workspace::create_with_params(&lib, b"pw", FAST_KDF).expect("create workspace");
        let album = ws.create_album("Shared").expect("create album");
        let ids = (0..count)
            .map(|n| {
                let mut bytes = b"\xFF\xD8\xFF".to_vec();
                bytes.extend_from_slice(format!(" asset {n}").as_bytes());
                ws.import_bytes(album, &format!("photo-{n}.jpg"), &bytes)
                    .expect("import")
            })
            .collect();
        // Nothing listens here; a request that went out would fail, not hang.
        let unreachable = "http://127.0.0.1:9".to_owned();
        let remote = RemoteConfig {
            auth_endpoint: unreachable.clone(),
            sync_endpoint: unreachable.clone(),
            upload_endpoint: unreachable.clone(),
            albums_endpoint: unreachable,
        };
        let store = SessionStore::new(dir.join("session.json"));
        Self {
            dir,
            ws,
            album,
            ids,
            remote,
            store,
        }
    }

    async fn create_album_link(
        &mut self,
        hidden: HiddenAssets,
    ) -> Result<IssuedShare, ShareCommandError> {
        let request = CreateRequest {
            scope: ShareScope::Album(self.album),
            hidden,
            expires_at: None,
            passphrase: None,
        };
        create(
            &self.remote,
            &self.store,
            &mut self.ws,
            &request,
            at("2026-01-01T00:00:00Z"),
        )
        .await
    }
}

impl Drop for EmptyScopeFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn an_album_with_no_asset_is_refused_as_empty_before_any_request() {
    let mut fixture = EmptyScopeFixture::with_assets(0);
    let outcome = fixture.create_album_link(HiddenAssets::LeftOut).await;
    assert!(
        matches!(outcome, Err(ShareCommandError::EmptyScope)),
        "{outcome:?}"
    );
    assert!(
        !fixture.dir.join("session.json").exists(),
        "an empty scope never reaches the session"
    );
}

#[tokio::test]
async fn an_album_whose_every_asset_is_in_trash_is_refused_as_empty_before_any_request() {
    let mut fixture = EmptyScopeFixture::with_assets(2);
    for id in fixture.ids.clone() {
        fixture.ws.soft_delete(&id, 30).expect("trash");
    }
    let outcome = fixture.create_album_link(HiddenAssets::LeftOut).await;
    assert!(
        matches!(outcome, Err(ShareCommandError::EmptyScope)),
        "{outcome:?}"
    );
    assert!(
        !fixture.dir.join("session.json").exists(),
        "an empty scope never reaches the session"
    );
}

#[tokio::test]
async fn an_album_with_one_asset_outside_trash_gets_past_the_scope_check() {
    // The falsifier for the two refusals above: the same fixture with one asset left
    // outside trash is not empty, so `create` goes on to the session and stops there.
    let mut fixture = EmptyScopeFixture::with_assets(2);
    let trashed = fixture.ids[0];
    fixture.ws.soft_delete(&trashed, 30).expect("trash");
    let outcome = fixture.create_album_link(HiddenAssets::LeftOut).await;
    assert!(
        matches!(
            outcome,
            Err(ShareCommandError::Remote(RemoteError::NotAuthenticated))
        ),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn an_album_of_hidden_photos_is_refused_before_any_request_unless_asked() {
    let mut fixture = EmptyScopeFixture::with_assets(2);
    for id in fixture.ids.clone() {
        fixture.ws.set_hidden(&id, true).expect("hide");
    }
    let refused = fixture
        .create_album_link(HiddenAssets::LeftOut)
        .await
        .expect_err("nothing to share");
    assert!(
        matches!(refused, ShareCommandError::OnlyHidden),
        "{refused:?}"
    );
    assert!(describe_error(&refused).contains("--include-hidden"));
    assert!(!fixture.dir.join("session.json").exists());
    let asked = fixture.create_album_link(HiddenAssets::Included).await;
    assert!(
        matches!(
            asked,
            Err(ShareCommandError::Remote(RemoteError::NotAuthenticated))
        ),
        "{asked:?}"
    );
}

#[test]
fn a_link_says_how_many_hidden_photos_it_leaves_out() {
    assert_eq!(left_out_note(0), None);
    assert!(left_out_note(1).is_some_and(|note| note.starts_with("1 hidden photo of")));
    assert!(left_out_note(2).is_some_and(|note| note.starts_with("2 hidden photos of")));
}

#[test]
fn a_server_refusal_is_described_by_its_error_code() {
    let error = ShareCommandError::Share(ShareError::Unavailable {
        code: Some("error.share.unavailable".to_owned()),
    });
    assert_eq!(error.error_code(), Some("error.share.unavailable"));
    assert_eq!(
        describe_error(&error),
        "Capsule couldn't reach that share. Please try again."
    );
}

fn listed(id: &str, files: &[Hash32]) -> ListedShare {
    ListedShare {
        opaque_id: id.to_owned(),
        files: files.to_vec(),
        is_passphrase_protected: false,
        expires_at: None,
    }
}

/// Links are told apart by the files they name, and a photo is counted once whatever number of its
/// files the link has.
#[test]
fn only_a_link_that_names_a_hidden_file_is_reported() {
    let [photo, raw, other, stack] = std::array::from_fn(|_| Uuid::now_v7());
    let at = |byte| Hash32([byte; 32]);
    let hidden: HiddenFiles = [
        (at(1), BTreeMap::from([(photo, stack)])),
        (at(2), BTreeMap::from([(raw, stack)])),
        (at(3), BTreeMap::from([(other, other)])),
    ]
    .into();
    let links = [
        listed("a", &[at(1), at(2), at(9)]),
        listed("b", &[at(9)]),
        listed("c", &[at(3), at(1)]),
        listed("d", &[]),
    ];
    let found = with_hidden(&links, &hidden);
    let found: Vec<_> = found
        .iter()
        .map(|link| (link.opaque_id.as_str(), link.hidden_photos, &link.asset_ids))
        .collect();
    assert_eq!(
        found,
        [
            ("a", 1, &BTreeSet::from([photo, raw])),
            ("c", 2, &BTreeSet::from([photo, other])),
        ]
    );
    assert!(with_hidden(&links, &HiddenFiles::new()).is_empty());
}

/// A server that takes the connection and never answers ends the wait, and a hide that is done
/// says that the links were not checked.
#[tokio::test(start_paused = true)]
async fn a_server_that_never_answers_leaves_the_links_unchecked() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let endpoint = format!("http://{}", silent.local_addr().expect("an address"));
    let fixture = EmptyScopeFixture::with_assets(0);
    fixture
        .store
        .save(&capsule_sdk::auth::PersistedSession {
            access_token: "access".to_owned().into(),
            refresh_token: "refresh".to_owned().into(),
            access_expires_at_unix: 4_102_444_800,
        })
        .expect("a session");
    let remote = RemoteConfig::for_server(&endpoint);
    let told = after_hiding(&remote, &fixture.store, &HiddenFiles::new()).await;
    assert!(!told.checked);
    let reason = told.reason.expect("a reason");
    assert!(reason.contains("could not be reached"), "{reason}");
}

/// Only a command that lists the links speaks of the list, and each keeps what broke the connection.
#[test]
fn a_failed_list_is_described_apart_from_a_failed_create_or_revoke() {
    for status in [404, 405] {
        let error = ShareCommandError::Share(ShareError::Unexpected { status, code: None });
        assert!(describe_list_error(&error).contains("too old"), "{status}");
        let other = describe_error(&error);
        assert!(other.contains(&status.to_string()), "{other}");
        assert!(!other.contains("list"), "{other}");
    }
    let error = ShareCommandError::Share(ShareError::Transport("dns error".to_owned()));
    assert!(describe_list_error(&error).contains("could not be reached"));
    for described in [describe_list_error(&error), describe_error(&error)] {
        assert!(described.contains("dns error"), "{described}");
    }
}

/// Another sentence follows the reason.
#[test]
fn the_reason_the_links_were_not_checked_ends_as_a_sentence() {
    let unauthorized = ShareCommandError::Share(ShareError::Unauthorized { code: None });
    let too_old = ShareCommandError::Share(ShareError::Unexpected {
        status: 404,
        code: None,
    });
    for (error, end) in [(unauthorized, "authorized."), (too_old, "too old.")] {
        let told = LinksAfterHiding::unchecked(describe_list_error(&error));
        let reason = told.reason.expect("a reason");
        assert!(reason.ends_with(end), "{reason}");
    }
}

#[test]
fn the_list_says_what_it_cannot_know() {
    let note = beyond_the_list("https://capsule.example");
    assert!(
        note.contains("your account on https://capsule.example"),
        "{note}"
    );
    assert!(note.contains("another server"), "{note}");
}
