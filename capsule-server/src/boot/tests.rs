use std::collections::BTreeMap;

use super::{App, BootError, assemble, assemble_on};
use crate::config::{Config, Demands, Overrides};
use crate::store::memory::ManualClock;

/// A PKCS#8 v1 Ed25519 key, base64. Signs nothing; see `config`'s own tests.
const EXAMPLE_DER: &str = "MC4CAQAwBQYDK2VwBCIEIN6eTvXEL7xMZWHY8rTk7VbQSGSuRkle5MVfiiYUStLF";

fn memory_config(root: &std::path::Path) -> Config {
    memory_config_with(root, &[])
}

/// The same, with `extra` on top of the environment.
fn memory_config_with(root: &std::path::Path, extra: &[(&str, &str)]) -> Config {
    let mut environment: BTreeMap<String, String> = [
        ("BLOB_ROOT".to_owned(), root.display().to_string()),
        ("JWT_ED25519_DER".to_owned(), EXAMPLE_DER.to_owned()),
    ]
    .into_iter()
    .collect();
    for (key, value) in extra {
        environment.insert((*key).to_owned(), (*value).to_owned());
    }
    let overrides = Overrides {
        memory: true,
        ..Overrides::default()
    };
    Config::load(&environment, &overrides, Demands::Serve).expect("the configuration loads")
}

/// The registration body of the account the auth cases sign in with, at a server on its default
/// domain.
pub(crate) fn registration(password: &str) -> serde_json::Value {
    use base64::Engine as _;
    let email = "somebody@example.test";
    let key = capsule_core::crypto::keys::HybridSigningKey::from_seed_bytes(&[5; 32], &[6; 32]);
    let proof = capsule_core::crypto::registration::RegistrationProof::sign(
        &key,
        crate::config::DEFAULT_DOMAIN,
        email,
    );
    let encode = |bytes: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(bytes);
    serde_json::json!({
        "email": email,
        "password": password,
        "identity_key": encode(proof.identity_key.to_bytes()),
        "identity_proof": encode(proof.signature.to_bytes()),
    })
}

/// Register the account the auth cases sign in with, through the surface.
async fn register(client: &kynos::test::TestClient<App>, password: &str) {
    client
        .post("/v1/auth/register")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&registration(password))
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK);
}

/// Attempt a sign-in and return the status the route answered with.
async fn login(client: &kynos::test::TestClient<App>, password: &str) -> kynos::http::StatusCode {
    client
        .post("/v1/auth/login")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&serde_json::json!({ "email": "somebody@example.test", "password": password }))
        .send()
        .await
        .status()
}

#[tokio::test]
async fn the_memory_profile_assembles_a_server_whose_router_builds() {
    // The property nothing in this crate asserted before: seventeen module contexts, every
    // port filled, and a router Kynos will build out of them.
    let root = tempfile::tempdir().expect("a scratch directory");
    let assembled = assemble(&memory_config(root.path()))
        .await
        .expect("it assembles");
    assembled.service().expect("the router builds");
}

#[tokio::test]
async fn the_blob_root_is_created_rather_than_required_to_exist() {
    let parent = tempfile::tempdir().expect("a scratch directory");
    let root = parent.path().join("does/not/exist/yet");
    let assembled = assemble(&memory_config(&root)).await.expect("it assembles");
    assert!(root.join("blobs").is_dir(), "the store's tree is created");
    assert!(
        root.join("ledger").is_dir(),
        "and the owner ledgers live beside the blobs"
    );
    drop(assembled);
}

#[tokio::test]
async fn a_signing_key_that_is_not_ed25519_refuses_the_boot() {
    // `SigningKeyError` has always been documented as a startup failure. This is the startup
    // it fails.
    let root = tempfile::tempdir().expect("a scratch directory");
    let environment: BTreeMap<String, String> = [
        ("BLOB_ROOT".to_owned(), root.path().display().to_string()),
        (
            "JWT_ED25519_DER".to_owned(),
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                b"not a PKCS#8 document",
            ),
        ),
    ]
    .into_iter()
    .collect();
    let overrides = Overrides {
        memory: true,
        ..Overrides::default()
    };
    let config = Config::load(&environment, &overrides, Demands::Serve).expect("it is well-formed");
    let error = assemble(&config).await.expect_err("it refuses");
    assert!(matches!(error, BootError::SigningKey { .. }), "{error:?}");
}

#[tokio::test]
async fn a_durable_backend_without_a_database_url_refuses_by_name() {
    // `Config::load` is the front door that demands `DATABASE_URL` for a durable boot (#520),
    // so this path's own demand is the backstop for a `Config` that reached it without one —
    // asserted to be made by name rather than discovered as a `None` somewhere further in.
    let root = tempfile::tempdir().expect("a scratch directory");
    let mut config = Config::load(
        &durable_environment(root.path()),
        &Overrides::default(),
        Demands::Serve,
    )
    .expect("it is well-formed");
    config.database_url = None;
    let error = assemble(&config).await.expect_err("it refuses");
    assert!(
        matches!(
            error,
            BootError::Missing {
                key: "DATABASE_URL"
            }
        ),
        "{error:?}"
    );
}

/// The environment a durable `serve` needs, with backend URLs nothing answers on.
///
/// `DATABASE_URL` names a port nothing listens on; a case that reaches a database replaces
/// it.
fn durable_environment(root: &std::path::Path) -> BTreeMap<String, String> {
    [
        ("BLOB_ROOT".to_owned(), root.display().to_string()),
        ("JWT_ED25519_DER".to_owned(), EXAMPLE_DER.to_owned()),
        (
            "DATABASE_URL".to_owned(),
            "postgres://127.0.0.1:1/capsule".to_owned(),
        ),
        ("QUOTA_HARD_LIMIT".to_owned(), "unlimited".to_owned()),
        // A durable deployment supplies its own attestation identity rather than having one
        // derived from the token signer; `config` refuses without it.
        (
            "ATTESTATION_KEY_SEED".to_owned(),
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                [9_u8; 64].as_slice(),
            ),
        ),
        (
            "ACCOUNT_SECRET_KEY".to_owned(),
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                [8_u8; 32].as_slice(),
            ),
        ),
    ]
    .into_iter()
    .collect()
}

/// What a durable boot does once it can actually reach a database.
mod postgres_conformance {
    use super::{BTreeMap, BootError, Config, Demands, Overrides, assemble, durable_environment};
    use crate::postgres::testing;

    /// A config pointing at `url`, with everything else a durable `serve` needs.
    fn config_for(root: &std::path::Path, url: &str) -> Config {
        let mut environment: BTreeMap<String, String> = durable_environment(root);
        environment.insert("DATABASE_URL".to_owned(), url.to_owned());
        Config::load(&environment, &Overrides::default(), Demands::Serve)
            .expect("it is well-formed")
    }

    /// A durable boot assembles on Postgres alone, and a leftover `VALKEY_URL` changes nothing.
    ///
    /// Valkey is retired (ADR-0015). An environment that still names it — here an address
    /// nothing listens at — must neither be dialled nor refused: the variable is read by
    /// nothing, and the arm comes up on the one database it needs.
    #[tokio::test]
    async fn the_durable_arm_assembles_on_postgres_and_ignores_a_leftover_valkey_url() {
        let Some(database) = testing::start("the durable boot arm").await else {
            return;
        };
        let root = tempfile::tempdir().expect("a scratch directory");
        let mut environment: BTreeMap<String, String> = durable_environment(root.path());
        environment.insert("DATABASE_URL".to_owned(), database.url().to_owned());
        environment.insert("VALKEY_URL".to_owned(), "redis://127.0.0.1:1".to_owned());
        let config = Config::load(&environment, &Overrides::default(), Demands::Serve)
            .expect("it is well-formed");
        let assembled = assemble(&config).await.expect("the durable arm assembles");
        assert!(
            assembled.expiry.is_some(),
            "the durable arm sweeps its expired state"
        );
        assembled.service().expect("the router builds");
    }

    /// A database that has not been migrated refuses, and names the command that fixes it.
    ///
    /// The whole reason `serve` reads `seaql_migrations` rather than running
    /// `Migrator::up`: the alternative is a rolling deploy in which every replica races to
    /// apply the same schema change.
    #[tokio::test]
    async fn an_unmigrated_database_refuses_and_names_the_migration_command() {
        let Some(database) = testing::start("an unmigrated durable boot").await else {
            return;
        };
        database.roll_back().await;
        let root = tempfile::tempdir().expect("a scratch directory");
        let config = config_for(root.path(), database.url());
        let error = assemble(&config).await.expect_err("it refuses");
        assert!(matches!(error, BootError::Database { .. }), "{error:?}");
        let rendered = format!("{error}");
        assert!(
            rendered.contains("capsule-server-migration up"),
            "the refusal must name the command that fixes it, got {rendered}"
        );
        assert!(
            !rendered.contains(database.url()),
            "a startup error must never carry the connection URL: {rendered}"
        );
    }

    /// A durable `serve` assembles a whole server on Postgres, and what it wrote
    /// is there for the next one.
    ///
    /// The property #446 exists for: the arm used to refuse after both probes because some
    /// ports had no durable adapter. Now it builds every module context, and an account
    /// registered through the first assembly signs in through a second one built over the same
    /// database — the in-process half of a restart. The process half is
    /// `tests/binary.rs`'s.
    #[tokio::test]
    async fn the_durable_arm_assembles_a_server_whose_state_outlives_it() {
        let Some(database) = testing::start("the durable boot arm, whole").await else {
            return;
        };
        let root = tempfile::tempdir().expect("a scratch directory");
        let config = config_for(root.path(), database.url());

        let first = assemble(&config).await.expect("the durable arm assembles");
        let client = kynos::test::TestClient::new(first.service().expect("the router builds"));
        super::register(&client, "correct horse battery staple").await;
        assert_eq!(
            super::login(&client, "correct horse battery staple").await,
            kynos::http::StatusCode::OK
        );
        drop(client);
        drop(first);

        let second = assemble(&config).await.expect("it assembles again");
        let client = kynos::test::TestClient::new(second.service().expect("the router builds"));
        assert_eq!(
            super::login(&client, "correct horse battery staple").await,
            kynos::http::StatusCode::OK,
            "an account the first assembly registered is the second one's to sign in to"
        );
    }

    /// A durable `serve` that configures OIDC assembles on Postgres (#460).
    ///
    /// It used to be refused by name before either probe, because its two stores had
    /// in-memory adapters only. Discovery is lazy, so an issuer nothing answers at still
    /// assembles; what this proves is that the durable arm now builds both OIDC ports.
    #[tokio::test]
    async fn the_durable_arm_assembles_with_a_relying_party() {
        let Some(database) = testing::start("the durable boot arm, with OIDC").await else {
            return;
        };
        let root = tempfile::tempdir().expect("a scratch directory");
        let mut environment: BTreeMap<String, String> = durable_environment(root.path());
        environment.insert("DATABASE_URL".to_owned(), database.url().to_owned());
        environment.insert(
            "OIDC_ISSUER".to_owned(),
            "http://127.0.0.1:9/nothing-listens-here".to_owned(),
        );
        environment.insert("OIDC_CLIENT_ID".to_owned(), "capsule".to_owned());
        let config = Config::load(&environment, &Overrides::default(), Demands::Serve)
            .expect("it is well-formed");
        assert!(config.oidc.is_some(), "the relying party is configured");
        let assembled = assemble(&config).await.expect("the durable arm assembles");
        assembled.service().expect("the router builds");
    }

    /// The durable arm's pulled albums are assembled with the configured caching budget, so
    /// `serve` on Postgres charges [`PeerBudgetCharge`](crate::federation::pull::pulled::postgres::PeerBudgetCharge)
    /// rather than the uncharged default.
    #[tokio::test]
    async fn the_durable_pulled_albums_charge_the_configured_peer_budget() {
        let Some(database) = testing::start("the durable pulled-album budget").await else {
            return;
        };
        let root = tempfile::tempdir().expect("a scratch directory");
        let mut environment: BTreeMap<String, String> = durable_environment(root.path());
        environment.insert("DATABASE_URL".to_owned(), database.url().to_owned());
        environment.insert("FEDERATION_PEER_BUDGET_PERCENT".to_owned(), "0".to_owned());
        let config = Config::load(&environment, &Overrides::default(), Demands::Serve)
            .expect("it is well-formed");
        let base = super::super::base(&config, std::sync::Arc::new(super::super::SystemClock))
            .await
            .expect("the base opens");
        let connection = super::super::open_durable_database(&config)
            .await
            .expect("the database opens");
        let state = super::super::state_stores(&config, &connection, &base.clock);
        let stores = base.durable(&connection, &state);
        super::a_new_pulled_blob_is_refused_at_a_zero_budget(&stores).await;
    }

    /// `serve`'s and `gc`'s durable arm counts the pulled albums' claims (#1141): the page's
    /// blob lands in the blob root through the durable adapter, and the collector over the same
    /// database keeps it past the grace window.
    #[tokio::test]
    async fn the_durable_collector_keeps_the_blobs_pulled_albums_hold() {
        let Some(database) = testing::start("the durable collector and pulled albums").await else {
            return;
        };
        let root = tempfile::tempdir().expect("a scratch directory");
        let mut environment: BTreeMap<String, String> = durable_environment(root.path());
        environment.insert("DATABASE_URL".to_owned(), database.url().to_owned());
        let config = Config::load(&environment, &Overrides::default(), Demands::Serve)
            .expect("it is well-formed");
        let clock = std::sync::Arc::new(crate::store::memory::ManualClock::new(super::new_year()));
        let base = super::super::base(&config, clock.clone())
            .await
            .expect("the base opens");
        let connection = super::super::open_durable_database(&config)
            .await
            .expect("the database opens");
        let state = super::super::state_stores(&config, &connection, &base.clock);
        let stores = base.durable(&connection, &state);
        super::a_pulled_blob_outlives_the_assembled_collector(&stores, &clock).await;
    }

    /// A durable `gc` keeps its marks between processes, so a later pass can sweep.
    ///
    /// The reason the maintenance arm exists: the collector marks a blob on one pass and
    /// sweeps it on a later one, so a mark store that forgets is a collector that can only
    /// ever mark. Each pass here assembles its own workers, as each `gc` invocation does.
    #[tokio::test]
    async fn a_durable_collection_sweeps_what_an_earlier_pass_marked() {
        use crate::gc::{Mode, collect};

        let Some(database) = testing::start("the durable maintenance arm").await else {
            return;
        };
        let root = tempfile::tempdir().expect("a scratch directory");
        let address = "b".repeat(64);
        let shard = root.path().join("blobs").join("bb").join("bb");
        std::fs::create_dir_all(&shard).expect("the shard is created");
        let blob = shard.join(format!("{address}.bin"));
        std::fs::write(&blob, b"an orphan a crashed finalization left").expect("written");

        let mut environment: BTreeMap<String, String> = [
            ("BLOB_ROOT".to_owned(), root.path().display().to_string()),
            ("DATABASE_URL".to_owned(), database.url().to_owned()),
        ]
        .into_iter()
        .collect();
        // No grace at all, so the second pass is the first one past the window.
        environment.insert("GC_GRACE_WINDOW_HOURS".to_owned(), "0".to_owned());
        let config = Config::load(&environment, &Overrides::default(), Demands::Maintenance)
            .expect("it is well-formed");

        let first = super::super::assemble_maintenance(&config)
            .await
            .expect("the durable maintenance arm assembles");
        let report = collect(&first.collection, Mode::Apply)
            .await
            .expect("a pass runs");
        assert_eq!(report.marked.len(), 1, "{report:?}");
        assert!(report.swept.is_empty(), "{report:?}");
        drop(first);

        let second = super::super::assemble_maintenance(&config)
            .await
            .expect("it assembles again");
        let report = collect(&second.collection, Mode::Apply)
            .await
            .expect("a pass runs");
        assert_eq!(
            report.swept.len(),
            1,
            "a later process sweeps what an earlier one marked: {report:?}"
        );
        assert!(!blob.exists(), "the orphan is reclaimed");
    }
}

#[tokio::test]
async fn a_durable_backend_with_oidc_configured_goes_on_to_the_probes() {
    // Until #460 a durable boot with `OIDC_ISSUER` was refused before either probe, naming
    // the adapters it lacked. Both exist now, so it proceeds exactly as one without OIDC
    // does — to the first probe, which refuses here only because no database is named. The
    // name is dropped after loading, because `Config::load` demands it.
    let root = tempfile::tempdir().expect("a scratch directory");
    let environment: BTreeMap<String, String> = [
        ("BLOB_ROOT".to_owned(), root.path().display().to_string()),
        ("JWT_ED25519_DER".to_owned(), EXAMPLE_DER.to_owned()),
        (
            "DATABASE_URL".to_owned(),
            "postgres://127.0.0.1:1/capsule".to_owned(),
        ),
        ("QUOTA_HARD_LIMIT".to_owned(), "unlimited".to_owned()),
        (
            "ATTESTATION_KEY_SEED".to_owned(),
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                [9_u8; 64].as_slice(),
            ),
        ),
        (
            "ACCOUNT_SECRET_KEY".to_owned(),
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                [8_u8; 32].as_slice(),
            ),
        ),
        (
            "OIDC_ISSUER".to_owned(),
            "https://idp.example.test".to_owned(),
        ),
        ("OIDC_CLIENT_ID".to_owned(), "capsule".to_owned()),
    ]
    .into_iter()
    .collect();
    let mut config = Config::load(&environment, &Overrides::default(), Demands::Serve)
        .expect("it is well-formed");
    config.database_url = None;
    assert!(config.oidc.is_some(), "the relying party is configured");
    let error = assemble(&config).await.expect_err("it refuses");
    assert!(
        matches!(
            error,
            BootError::Missing {
                key: "DATABASE_URL"
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_ca_bundle_is_read_at_boot_and_refused_by_name_when_unusable() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let bundle = root.path().join("idp-ca.pem");

    // Missing: refused, naming the path.
    let config = memory_config_with(
        root.path(),
        &[
            ("OIDC_ISSUER", "https://idp.example.test"),
            ("OIDC_CLIENT_ID", "capsule"),
            ("OIDC_CA_BUNDLE", &bundle.display().to_string()),
        ],
    );
    let error = assemble(&config).await.expect_err("it refuses");
    assert!(matches!(error, BootError::OidcClient { .. }), "{error:?}");
    assert!(format!("{error}").contains("idp-ca.pem"), "{error}");

    // Present and not a certificate: refused, and the contents are not echoed.
    std::fs::write(
        &bundle,
        "this is not a certificate, it is a secret-looking string",
    )
    .expect("writes");
    let error = assemble(&config).await.expect_err("it refuses");
    assert!(matches!(error, BootError::OidcClient { .. }), "{error:?}");
    assert!(!format!("{error}").contains("secret-looking"), "{error}");

    // A real CA certificate: the server boots, trusting it.
    let key = rcgen::KeyPair::generate().expect("a key");
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = params.self_signed(&key).expect("a CA");
    let body = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, ca.der());
    let pem = format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n");
    std::fs::write(&bundle, pem).expect("writes");
    let assembled = assemble(&config).await.expect("it assembles");
    assembled.service().expect("the router builds");
}

#[tokio::test]
async fn a_peers_ca_bundle_is_refused_at_boot_by_name() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let missing = root.path().join("alice-ca.pem");
    let config = memory_config_with(
        root.path(),
        &[
            ("FEDERATION_ENABLED", "true"),
            ("FEDERATION_URL", "https://capsule.test/v1"),
            (
                "FEDERATION_PEER_CA_BUNDLES",
                &format!("alice.test={}", missing.display()),
            ),
        ],
    );
    let error = assemble(&config).await.expect_err("it refuses");
    assert!(matches!(error, BootError::EgressClient { .. }), "{error:?}");
    assert!(format!("{error}").contains("alice-ca.pem"), "{error}");
}

#[tokio::test]
async fn the_memory_profile_assembles_with_a_relying_party_without_reaching_it() {
    // Discovery is lazy: an issuer nothing answers at is still a server that boots.
    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config_with(
        root.path(),
        &[
            ("OIDC_ISSUER", "http://127.0.0.1:9/nothing-listens-here"),
            ("OIDC_CLIENT_ID", "capsule"),
        ],
    );
    let assembled = assemble(&config).await.expect("it assembles");
    assembled.service().expect("the router builds");
}

#[tokio::test]
async fn the_published_signing_key_is_the_one_the_tokens_verify_under() {
    // Not a coincidence to be re-checked at every deployment: `ServerInfo` is built from
    // `tokens.public_key()`, so there is no second copy for an operator to paste wrongly.
    use crate::auth::SessionTokens;
    use crate::store::SystemClock;

    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config(root.path());
    let assembled = assemble(&config).await.expect("it assembles");
    let expected = SessionTokens::from_pkcs8(
        config
            .signing_key_der
            .as_ref()
            .expect("the key is configured")
            .expose(),
        std::sync::Arc::new(SystemClock),
    )
    .expect("the key parses")
    .public_key()
    .to_vec();

    // Read back the way a client would, through the surface rather than through a field.
    let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));
    let body: serde_json::Value = client
        .get("/.well-known/capsule/server-info")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK)
        .json();
    let published = body["signing_key"].as_str().expect("it is published");
    assert_eq!(
        published,
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &expected)
    );
}

#[tokio::test]
async fn the_capability_codec_signs_under_the_published_key() {
    // A peer verifies a capability against `server-info`'s `signing_key`. The codec is
    // built from the same DER as the session signer, so the two are one key — asserted
    // through the surface and through the codec, rather than assumed from the wiring.
    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config(root.path());
    let assembled = assemble(&config).await.expect("it assembles");
    let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));
    let body: serde_json::Value = client
        .get("/.well-known/capsule/server-info")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK)
        .json();
    let published = body["signing_key"].as_str().expect("it is published");
    let codec = crate::federation::CapabilityCodec::from_pkcs8(
        config
            .signing_key_der
            .as_ref()
            .expect("the key is configured")
            .expose(),
        config.server_domain.clone(),
        std::sync::Arc::new(crate::store::SystemClock),
    )
    .expect("the key parses");
    assert_eq!(
        published,
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            codec.public_key()
        )
    );
    assert_eq!(codec.server_id(), config.server_domain);
    assert!(
        body.get("federation_url").is_none(),
        "a deployment without FEDERATION_URL publishes no federation endpoint"
    );
}

#[tokio::test]
async fn federation_url_is_published_only_when_federation_is_switched_on() {
    // Opt-in by the switch (#509), and the record is the only way a peer learns it. A URL
    // on its own is a deployment that never decided, so it publishes nothing and mounts a
    // federation surface that answers `404`.
    let root = tempfile::tempdir().expect("a scratch directory");
    for (enabled, published) in [(false, None), (true, Some("https://capsule.example/v1"))] {
        let mut pairs = vec![("FEDERATION_URL", "https://capsule.example/v1")];
        if enabled {
            pairs.push(("FEDERATION_ENABLED", "true"));
        }
        let config = memory_config_with(root.path(), &pairs);
        let assembled = assemble(&config).await.expect("it assembles");
        let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));
        let body: serde_json::Value = client
            .get("/.well-known/capsule/server-info")
            .header("accept", "application/json")
            .send()
            .await
            .assert_status(kynos::http::StatusCode::OK)
            .json();
        assert_eq!(
            body.get("federation_url")
                .and_then(serde_json::Value::as_str),
            published,
            "FEDERATION_ENABLED={enabled}"
        );

        let report = client
            .post("/v1/federation/reports")
            .header("accept", "application/json")
            .header(
                "x-capsule-protocol",
                capsule_core::crypto::primitives::PROTOCOL_VERSION,
            )
            .json(&serde_json::json!({}))
            .send()
            .await;
        assert_eq!(
            report.status() == kynos::http::StatusCode::NOT_FOUND,
            !enabled,
            "FEDERATION_ENABLED={enabled}: report intake answered {}",
            report.status()
        );
    }
}

#[tokio::test]
async fn a_pull_worker_is_assembled_and_started_only_when_federation_is_switched_on() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let off = assemble(&memory_config_with(
        root.path(),
        &[("FEDERATION_URL", "https://capsule.example/v1")],
    ))
    .await
    .expect("it assembles");
    assert!(off.pull_worker.is_none(), "a URL alone federates nothing");
    assert!(off.spawn_pull_worker().is_none(), "and nothing is pulled");
    assert!(off.spawn_hint_sender().is_none(), "and no peer is told");
    let federation: crate::federation::FederationContext = kynos::di::Provides::provide(&off.app);
    assert!(federation.hints().is_none(), "and no hint reaches anything");

    let on = assemble(&memory_config_with(
        root.path(),
        &[
            ("FEDERATION_URL", "https://capsule.example/v1"),
            ("FEDERATION_ENABLED", "true"),
        ],
    ))
    .await
    .expect("it assembles");
    assert!(on.pull_worker.is_some());
    let federation: crate::federation::FederationContext = kynos::di::Provides::provide(&on.app);
    assert!(
        federation.hints().is_some(),
        "a verified hint reaches the worker the server runs"
    );
    let running = on
        .spawn_pull_worker()
        .expect("a federating server starts its worker");
    assert!(
        !running.is_finished(),
        "the loop runs until the process stops"
    );
    running.abort();
    on.spawn_hint_sender()
        .expect("a federating server tells its peers")
        .abort();
}

/// Assert `stores` refuses a pulled page holding a blob new to its one subscriber, as the
/// budget of `FEDERATION_PEER_BUDGET_PERCENT=0` must and a store assembled without the
/// configured budget never does.
async fn a_new_pulled_blob_is_refused_at_a_zero_budget(stores: &super::Stores) {
    use crate::federation::pull::JobKey;
    use crate::federation::pull::pulled::{Committed, PulledAlbum, ValidatedPage};
    use crate::federation::{CapabilityToken, PeerId, Scope, Subscription};
    use crate::store::{AlbumId, UserId};

    let job = JobKey::new(PeerId::new("home.test"), AlbumId::new("budgeted"));
    let subscriber = UserId::new("budgeted-member");
    let now = jiff::Timestamp::from_second(1_767_225_600).expect("a representable instant");
    stores
        .subscriptions
        .put(Subscription {
            subscriber: subscriber.clone(),
            peer: job.peer.clone(),
            album: job.album.clone(),
            scope: Scope::Read,
            jti: "budgeted-jti".to_owned(),
            token: CapabilityToken::new("header.payload.signature"),
            issued_at: now,
            expires_at: jiff::Timestamp::MAX,
            min_protocol_version: capsule_core::crypto::primitives::PROTOCOL_VERSION.to_owned(),
            subscribed_at: now,
            updated_at: now,
            failing_since: None,
        })
        .await
        .expect("the subscription is recorded");
    let bytes = b"a metadata blob new to everyone".to_vec();
    let size = u64::try_from(bytes.len()).expect("a small blob");
    let page = ValidatedPage {
        entries: Vec::new(),
        metadata_blobs: BTreeMap::from([(capsule_core::crypto::hash::hash_bytes(&bytes), bytes)]),
        state: PulledAlbum {
            cursor: Some("c1".to_owned()),
            high_water: Some(1),
            ..PulledAlbum::default()
        },
    };
    match stores
        .pulled
        .commit(&job, None, page)
        .await
        .expect("the commit is answered")
    {
        Committed::OverBudget(over) => {
            assert_eq!(over.subscriber, subscriber);
            assert_eq!(
                over.budget, 0,
                "the configured percentage of the hard limit"
            );
            assert_eq!(over.used, size);
        }
        other => panic!("a zero budget must refuse a page holding a new blob, got {other:?}"),
    }
    assert_eq!(
        stores.pulled.read(&job).await.expect("a read"),
        PulledAlbum::default(),
        "the refused page moved nothing"
    );
    assert_eq!(
        stores
            .quotas
            .usage(&subscriber)
            .await
            .expect("reading usage")
            .used,
        0,
        "and charged nobody's quota"
    );
}

/// 2026-01-01, for a clock that only has to move on from where it starts.
fn new_year() -> jiff::Timestamp {
    "2026-01-01T00:00:00Z".parse().expect("a timestamp")
}

/// The bytes [`a_pulled_blob_outlives_the_assembled_collector`] pulls.
const PULLED_METADATA: &[u8] = b"a pulled metadata blob the assembled collector must keep";

/// Assert the collector and the scrub `stores` assemble — the ones `serve` and `gc` run — keep
/// a pulled page's metadata blob in the blob root past the grace window (#1141), while sweeping
/// an orphan beside it. The page carries [`PULLED_METADATA`], which must already be in the blob
/// root once the commit returns; `clock` is the stores' own.
async fn a_pulled_blob_outlives_the_assembled_collector(
    stores: &super::Stores,
    clock: &ManualClock,
) {
    use crate::blob::{BlobStore as _, ContentAddress};
    use crate::federation::PeerId;
    use crate::federation::pull::JobKey;
    use crate::federation::pull::pulled::{Committed, PulledAlbum, ValidatedPage};
    use crate::gc::{DEFAULT_GRACE_WINDOW, Mode, collect};
    use crate::store::AlbumId;

    let hash = capsule_core::crypto::hash::hash_bytes(PULLED_METADATA);
    let job = JobKey::new(PeerId::new("home.test"), AlbumId::new("held"));
    let page = ValidatedPage {
        entries: Vec::new(),
        metadata_blobs: BTreeMap::from([(hash, PULLED_METADATA.to_vec())]),
        state: PulledAlbum {
            cursor: Some("c1".to_owned()),
            high_water: Some(1),
            ..PulledAlbum::default()
        },
    };
    assert_eq!(
        stores
            .pulled
            .commit(&job, None, page)
            .await
            .expect("the commit is answered"),
        Committed::Written
    );
    let held = ContentAddress::parse(&hash.to_hex()).expect("an address");
    let orphan_bytes = b"an orphan beside the pulled blob";
    let orphan =
        ContentAddress::parse(&capsule_core::crypto::hash::hash_bytes(orphan_bytes).to_hex())
            .expect("an address");
    stores
        .blobs
        .put(&orphan, orphan_bytes)
        .await
        .expect("the orphan is stored");

    let maintenance = stores.maintenance(
        DEFAULT_GRACE_WINDOW,
        crate::ledger::replay::LedgerKeys::default(),
        None,
        empty_account_stores(),
    );
    let report = collect(&maintenance.collection, Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(report.marked, vec![orphan.clone()], "{report:?}");
    clock.advance(jiff::SignedDuration::from_hours(72));
    let report = collect(&maintenance.collection, Mode::Apply)
        .await
        .expect("a pass past the window");
    assert_eq!(report.swept, vec![orphan], "{report:?}");
    assert!(
        stores.blobs.stat(&held).await.expect("stat").is_some(),
        "the assembled collector must count the pulled albums' claims"
    );
    let scrubbed = crate::scrub::scrub(&maintenance.scrub, crate::scrub::Depth::Structural)
        .await
        .expect("a scrub pass");
    assert_eq!(
        scrubbed.count("orphan"),
        0,
        "and so must the assembled scrub: {:?}",
        scrubbed.findings
    );
}

/// `serve`'s and `gc`'s in-memory arm counts the pulled albums' claims (#1141).
#[tokio::test]
async fn the_in_memory_collector_keeps_the_blobs_pulled_albums_hold() {
    use crate::blob::BlobStore as _;

    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config(root.path());
    let clock = std::sync::Arc::new(ManualClock::new(new_year()));
    let stores = super::base(&config, clock.clone())
        .await
        .expect("the base opens")
        .in_memory(
            std::sync::Arc::new(super::InMemoryReceipts::new()),
            super::InMemoryFacts::default(),
        );
    // The in-memory pulled albums keep their blobs in memory; put the bytes in the blob root
    // as the durable adapter does, so the collector has something to sweep.
    let address = crate::blob::ContentAddress::parse(
        &capsule_core::crypto::hash::hash_bytes(PULLED_METADATA).to_hex(),
    )
    .expect("an address");
    stores
        .blobs
        .put(&address, PULLED_METADATA)
        .await
        .expect("stored");
    a_pulled_blob_outlives_the_assembled_collector(&stores, &clock).await;
}

/// A quota ledger whose drift audit names `drift`, delegating everything else to `inner`.
///
/// The in-memory ledger derives its pulled total and cannot drift, so only an injected audit
/// tells a scrub that runs check 8 from one that never asked.
#[derive(Debug, Default)]
struct DriftedQuota {
    inner: crate::quota::InMemoryQuota,
    drift: Vec<crate::quota::PulledDrift>,
}

impl crate::quota::QuotaStore for DriftedQuota {
    fn usage<'a>(
        &'a self,
        user: &'a crate::store::UserId,
    ) -> crate::store::StoreFuture<'a, crate::quota::StoredUsage> {
        self.inner.usage(user)
    }

    fn charge<'a>(
        &'a self,
        user: &'a crate::store::UserId,
        address: &'a crate::blob::ContentAddress,
        size: u64,
        at: jiff::Timestamp,
        limits: crate::quota::QuotaLimits,
    ) -> crate::store::StoreFuture<'a, crate::quota::ChargeOutcome> {
        self.inner.charge(user, address, size, at, limits)
    }

    fn reserve<'a>(
        &'a self,
        user: &'a crate::store::UserId,
        address: &'a crate::blob::ContentAddress,
        size: u64,
        at: jiff::Timestamp,
        until: jiff::Timestamp,
        limits: crate::quota::QuotaLimits,
    ) -> crate::store::StoreFuture<'a, crate::quota::ChargeOutcome> {
        self.inner.reserve(user, address, size, at, until, limits)
    }

    fn settle<'a>(
        &'a self,
        address: &'a crate::blob::ContentAddress,
    ) -> crate::store::StoreFuture<'a, bool> {
        self.inner.settle(address)
    }

    fn expired_reservations(
        &self,
        now: jiff::Timestamp,
        limit: usize,
    ) -> crate::store::StoreFuture<'_, Vec<crate::quota::ExpiredReservation>> {
        self.inner.expired_reservations(now, limit)
    }

    fn extend_reservation<'a>(
        &'a self,
        address: &'a crate::blob::ContentAddress,
        until: jiff::Timestamp,
    ) -> crate::store::StoreFuture<'a, bool> {
        self.inner.extend_reservation(address, until)
    }

    fn release_expired<'a>(
        &'a self,
        user: &'a crate::store::UserId,
        address: &'a crate::blob::ContentAddress,
        now: jiff::Timestamp,
    ) -> crate::store::StoreFuture<'a, bool> {
        self.inner.release_expired(user, address, now)
    }

    fn release<'a>(
        &'a self,
        user: &'a crate::store::UserId,
        address: &'a crate::blob::ContentAddress,
    ) -> crate::store::StoreFuture<'a, bool> {
        self.inner.release(user, address)
    }

    fn release_attribution<'a>(
        &'a self,
        address: &'a crate::blob::ContentAddress,
    ) -> crate::store::StoreFuture<'a, Option<(crate::store::UserId, u64)>> {
        self.inner.release_attribution(address)
    }

    fn suspend<'a>(
        &'a self,
        user: &'a crate::store::UserId,
        at: jiff::Timestamp,
    ) -> crate::store::StoreFuture<'a, bool> {
        self.inner.suspend(user, at)
    }

    fn unsuspend<'a>(
        &'a self,
        user: &'a crate::store::UserId,
    ) -> crate::store::StoreFuture<'a, bool> {
        self.inner.unsuspend(user)
    }

    fn set_limits<'a>(
        &'a self,
        user: &'a crate::store::UserId,
        own: Option<crate::quota::QuotaLimits>,
        defaults: crate::quota::QuotaLimits,
        at: jiff::Timestamp,
    ) -> crate::store::StoreFuture<'a, ()> {
        self.inner.set_limits(user, own, defaults, at)
    }

    fn pulled_drift(&self) -> crate::store::StoreFuture<'_, Vec<crate::quota::PulledDrift>> {
        let drift = self.drift.clone();
        Box::pin(async move { Ok(drift) })
    }

    fn reconcile_pulled(&self) -> crate::store::StoreFuture<'_, Vec<crate::quota::PulledDrift>> {
        let drift = self.drift.clone();
        Box::pin(async move { Ok(drift) })
    }
}

/// The assembled maintenance scrub audits the stores' own quota ledger (#1183).
///
/// Check 8 rides `ScrubContext::with_quotas`, so an assembly that dropped it would keep every
/// scrub unit test green while `capsule-server scrub` silently stopped reporting drift. Only a
/// case over `Stores::maintenance` sees it: the stores' ledger is swapped for one whose audit
/// names a drifted account, and the assembled scrub must report exactly that account.
#[tokio::test]
async fn the_assembled_scrub_reports_the_drift_the_stores_quota_ledger_audits() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config(root.path());
    let mut stores = super::base(&config, std::sync::Arc::new(ManualClock::default()))
        .await
        .expect("the base opens")
        .in_memory(
            std::sync::Arc::new(super::InMemoryReceipts::new()),
            super::InMemoryFacts::default(),
        );
    let user = crate::store::UserId::new("drifted");
    stores.quotas = std::sync::Arc::new(DriftedQuota {
        drift: vec![crate::quota::PulledDrift {
            user: user.clone(),
            stored: 11,
            derived: 8,
            holdings: true,
        }],
        ..DriftedQuota::default()
    });

    let maintenance = stores.maintenance(
        crate::gc::DEFAULT_GRACE_WINDOW,
        crate::ledger::replay::LedgerKeys::default(),
        None,
        empty_account_stores(),
    );
    let scrubbed = crate::scrub::scrub(&maintenance.scrub, crate::scrub::Depth::Structural)
        .await
        .expect("a scrub pass");
    assert_eq!(
        scrubbed.count("pulled_quota_drift"),
        1,
        "the assembled scrub must audit the stores' quota ledger: {:?}",
        scrubbed.findings
    );
    assert!(
        scrubbed.findings.iter().any(|finding| matches!(
            finding,
            crate::scrub::Finding::PulledQuotaDrift { user: drifted, stored: 11, derived: 8, holdings: true }
                if *drifted == user
        )),
        "{:?}",
        scrubbed.findings
    );
}

/// The in-memory arm's pulled albums are assembled with the configured caching budget.
#[tokio::test]
async fn the_in_memory_pulled_albums_charge_the_configured_peer_budget() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config_with(root.path(), &[("FEDERATION_PEER_BUDGET_PERCENT", "0")]);
    let stores = super::base(&config, std::sync::Arc::new(super::SystemClock))
        .await
        .expect("the base opens")
        .in_memory(
            std::sync::Arc::new(super::InMemoryReceipts::new()),
            super::InMemoryFacts::default(),
        );
    a_new_pulled_blob_is_refused_at_a_zero_budget(&stores).await;
}

/// `serve`'s in-memory arm counts pulled metadata blobs in `quota_used`, as the durable arm's
/// usage statement does: a page the pull worker's store writes is charged in full to each of
/// the job's subscribers, a lapsed one too, and an unsubscribe releases that subscriber only.
#[tokio::test]
async fn the_in_memory_quota_counts_the_blobs_pulled_albums_hold() {
    use crate::federation::pull::JobKey;
    use crate::federation::pull::pulled::{Committed, PulledAlbum, ValidatedPage};
    use crate::federation::{CapabilityToken, PeerId, Scope, Subscription};
    use crate::store::{AlbumId, UserId};

    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config(root.path());
    let stores = super::base(&config, std::sync::Arc::new(super::SystemClock))
        .await
        .expect("the base opens")
        .in_memory(
            std::sync::Arc::new(super::InMemoryReceipts::new()),
            super::InMemoryFacts::default(),
        );

    let job = JobKey::new(PeerId::new("home.quota.test"), AlbumId::new("quota-a"));
    let (alice, bob) = (UserId::new("quota-alice"), UserId::new("quota-bob"));
    let lapsed = jiff::Timestamp::UNIX_EPOCH;
    for user in [&alice, &bob] {
        stores
            .subscriptions
            .put(Subscription {
                subscriber: user.clone(),
                peer: job.peer.clone(),
                album: job.album.clone(),
                scope: Scope::Read,
                jti: format!("quota-{user}"),
                token: CapabilityToken::new("header.payload.signature"),
                issued_at: lapsed,
                expires_at: lapsed,
                min_protocol_version: capsule_core::crypto::primitives::PROTOCOL_VERSION.to_owned(),
                subscribed_at: lapsed,
                updated_at: lapsed,
                failing_since: None,
            })
            .await
            .expect("the subscription is recorded");
    }

    let held = b"a metadata blob the quota counts".to_vec();
    let size = u64::try_from(held.len()).expect("a small blob");
    let page = ValidatedPage {
        entries: Vec::new(),
        metadata_blobs: BTreeMap::from([(capsule_core::crypto::hash::hash_bytes(&held), held)]),
        state: PulledAlbum {
            cursor: Some("c1".to_owned()),
            high_water: Some(1),
            ..PulledAlbum::default()
        },
    };
    assert_eq!(
        stores
            .pulled
            .commit(&job, None, page)
            .await
            .expect("the commit is answered"),
        Committed::Written
    );
    let used = |user: &UserId| {
        let (quotas, user) = (stores.quotas.clone(), user.clone());
        async move { quotas.usage(&user).await.expect("reading usage").used }
    };
    assert_eq!(
        used(&alice).await,
        size,
        "charged in full to each subscriber"
    );
    assert_eq!(used(&bob).await, size);

    assert!(
        stores
            .subscriptions
            .remove(&alice, &job.peer, &job.album)
            .await
            .expect("unsubscribing")
    );
    assert_eq!(used(&alice).await, 0, "the unsubscribe released it");
    assert_eq!(used(&bob).await, size, "for that subscriber only");
}

#[tokio::test]
async fn the_pull_worker_reads_the_subscriptions_and_peers_the_application_writes() {
    use kynos::di::Provides as _;

    use crate::federation::pull::{JobKey, JobOutcome};
    use crate::federation::{CapabilityToken, FederationContext, PeerId, Scope, Subscription};
    use crate::store::{AlbumId, UserId};

    let root = tempfile::tempdir().expect("a scratch directory");
    let assembled = assemble(&memory_config_with(
        root.path(),
        &[
            ("FEDERATION_URL", "https://capsule.example/v1"),
            ("FEDERATION_ENABLED", "true"),
        ],
    ))
    .await
    .expect("it assembles");
    let federation: FederationContext = assembled.app.provide();
    let now = federation.clock().now();
    let peer = PeerId::new("home.test");
    let album = AlbumId::new("album");
    federation
        .subscriptions()
        .put(Subscription {
            subscriber: UserId::new("member"),
            peer: peer.clone(),
            album: album.clone(),
            scope: Scope::Read,
            jti: "jti".to_owned(),
            token: CapabilityToken::new("header.payload.signature"),
            issued_at: now,
            expires_at: jiff::Timestamp::MAX,
            min_protocol_version: capsule_core::crypto::primitives::PROTOCOL_VERSION.to_owned(),
            subscribed_at: now,
            updated_at: now,
            failing_since: None,
        })
        .await
        .expect("the subscription is recorded");
    // Blocked through the application's own peer store, so the round reaches the job and stops
    // before any request leaves the process.
    federation
        .peers()
        .block(&peer, now, None)
        .await
        .expect("the peer is blocked");

    let worker = assembled
        .pull_worker
        .expect("a federating server has a worker");
    let report = worker.tick().await;
    assert_eq!(
        report.outcomes,
        vec![(JobKey::new(peer, album), JobOutcome::PeerBlocked)],
        "the subscription the application recorded is the worker's job, and the block the \
         application recorded is the worker's"
    );
}

#[tokio::test]
async fn the_published_protocol_window_is_the_configured_one() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config(root.path());
    let assembled = assemble(&config).await.expect("it assembles");
    let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));
    let body: serde_json::Value = client
        .get("/.well-known/capsule/server-info")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK)
        .json();
    assert_eq!(body["protocol_version"]["min"], config.protocol_min);
    assert_eq!(body["protocol_version"]["max"], config.protocol_max);
    assert_eq!(body["server_id"], config.server_domain);
    assert_eq!(body["api_base_url"], config.api_base_url);
}

/// The window the handshake enforces and advertises is the configured one (issue #404).
///
/// Before this the upload policy was `UploadPolicy::default()` regardless of `PROTOCOL_MIN`
/// and `PROTOCOL_MAX`, so a deployment that narrowed its window published one range on
/// `/.well-known/capsule/server-info` and enforced another on `POST /v1/upload`.
#[tokio::test]
async fn the_enforced_and_advertised_window_is_the_configured_one() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config(root.path());
    let assembled = assemble(&config).await.expect("it assembles");
    let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));

    // Every response advertises the window, an exempt read included.
    let response = client
        .get("/v1/version")
        .header("accept", "application/json")
        .send()
        .await;
    response.assert_status(kynos::http::StatusCode::OK);
    assert_eq!(
        response.header("x-capsule-protocol-min"),
        Some(config.protocol_min.as_str())
    );
    assert_eq!(
        response.header("x-capsule-protocol-max"),
        Some(config.protocol_max.as_str())
    );
    assert_eq!(
        response.header("x-capsule-min-client-build"),
        Some(config.min_client_build.as_str())
    );

    // And the gate holds a write to the same window: a version one day below the
    // configured minimum is refused before authentication is even looked at. (A read would
    // be admitted at any date — threat-model/validation.md — which is why this is a `DELETE`.)
    let below = format!(
        "{}",
        config
            .protocol_min
            .parse::<jiff::civil::Date>()
            .expect("the configured minimum is a date")
            .yesterday()
            .expect("there is a day before it")
    );
    let refused = client
        .delete("/v1/upload/anything")
        .header("x-capsule-protocol", &below)
        .send()
        .await;
    refused.assert_status(kynos::http::StatusCode::UPGRADE_REQUIRED);
    assert_eq!(
        refused.header("x-capsule-protocol-min"),
        Some(config.protocol_min.as_str())
    );
}

#[tokio::test]
async fn an_account_can_be_registered_and_signed_in_to() {
    // The whole point of the amended deliverable boundary: `mise run serve-memory` is a
    // server a client developer can point at, not a surface they can only read.
    let root = tempfile::tempdir().expect("a scratch directory");
    let assembled = assemble(&memory_config(root.path()))
        .await
        .expect("it assembles");
    let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));

    let registered: serde_json::Value = client
        .post("/v1/auth/register")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&registration("correct horse battery staple"))
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK)
        .json();
    assert!(registered["access_token"].is_string(), "{registered}");

    let signed_in: serde_json::Value = client
        .post("/v1/auth/login")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "email": "somebody@example.test",
            "password": "correct horse battery staple",
        }))
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK)
        .json();
    assert!(signed_in["access_token"].is_string(), "{signed_in}");
}

#[tokio::test]
async fn the_assembled_maintenance_workers_see_the_links_the_application_issues() {
    // #653, Decision 5: the share store lives in `Stores`, so the collector and the scrub
    // read the very store `issue_share` writes. Two stores would mean a collector that sees
    // no links and sweeps every record, which only an assembly-level case can catch.
    use base64::Engine as _;

    let root = tempfile::tempdir().expect("a scratch directory");
    let assembled = assemble(&memory_config(root.path()))
        .await
        .expect("it assembles");
    let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));

    let registered: serde_json::Value = client
        .post("/v1/auth/register")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&registration("correct horse battery staple"))
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK)
        .json();
    let token = registered["access_token"]
        .as_str()
        .expect("an access token");

    let record = b"a share's sealed metadata record";
    let metadata = capsule_core::crypto::hash::hash_bytes(record).to_hex();
    client
        .post("/v1/shares")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("authorization", &format!("Bearer {token}"))
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "opaque_id": "0123456789abcdef0123456789abcdef",
            "metadata_hash": metadata,
            "serves": [metadata],
            "metadata_blob": base64::engine::general_purpose::STANDARD.encode(record),
        }))
        .send()
        .await
        .assert_status(kynos::http::StatusCode::CREATED);

    let address = crate::blob::ContentAddress::parse(&metadata).expect("an address");
    let report = crate::gc::collect(&assembled.maintenance.collection, crate::gc::Mode::Apply)
        .await
        .expect("a collection pass");
    assert!(
        !report.marked.contains(&address),
        "the collector must read the store the link was issued into: {report:?}"
    );
    let scrubbed = crate::scrub::scrub(
        &assembled.maintenance.scrub,
        crate::scrub::Depth::Structural,
    )
    .await
    .expect("a scrub pass");
    assert_eq!(
        scrubbed.count("orphan"),
        0,
        "and so must the scrub: {:?}",
        scrubbed.findings
    );
}

#[tokio::test]
async fn the_assembled_collector_sweeps_the_activity_the_application_records() {
    // #1112: the sweep rides the collection context, so an assembly that dropped
    // `with_activity_sweep` would keep every unit test green and leave expired rows forever.
    // Only a case over the assembled `Maintenance` and the application's own store sees it.
    use crate::activity::{ActivityEvent, ActivityKind};

    let root = tempfile::tempdir().expect("a scratch directory");
    let assembled = assemble(&memory_config(root.path()))
        .await
        .expect("it assembles");
    let store = assembled.app.activity().store();
    store
        .record(
            ActivityEvent {
                event_id: "expired-1".to_owned(),
                user_id: crate::store::UserId::new("gone-quiet"),
                kind: ActivityKind::SignOut,
                at: jiff::Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_hours(24),
                request_id: None,
                session_id: None,
                subject: None,
            },
            jiff::Timestamp::MIN,
        )
        .await
        .expect("a record");
    let horizon = crate::activity::horizon(new_year());

    let dry = crate::gc::collect(&assembled.maintenance.collection, crate::gc::Mode::DryRun)
        .await
        .expect("a dry run");
    assert_eq!(dry.expired_activity, 1, "the assembled pass counts it");
    assert_eq!(store.count_expired(horizon).await.expect("a count"), 1);

    let applied = crate::gc::collect(&assembled.maintenance.collection, crate::gc::Mode::Apply)
        .await
        .expect("an applied pass");
    assert_eq!(applied.expired_activity, 1, "the assembled pass deletes it");
    assert_eq!(store.count_expired(horizon).await.expect("a count"), 0);
}

#[tokio::test]
async fn a_durable_maintenance_command_without_a_database_url_refuses_by_name() {
    // An operator running `capsule-server scrub` without `--memory` is asking for the
    // durable stores, and every one of them is on the database. `Config::load` names it
    // (#520); this is the boot path's backstop, reached by a `Config` that lost it after
    // loading.
    let root = tempfile::tempdir().expect("a scratch directory");
    let environment: BTreeMap<String, String> = [
        ("BLOB_ROOT".to_owned(), root.path().display().to_string()),
        (
            "DATABASE_URL".to_owned(),
            "postgres://127.0.0.1:1/capsule".to_owned(),
        ),
        ("QUOTA_HARD_LIMIT".to_owned(), "unlimited".to_owned()),
    ]
    .into_iter()
    .collect();
    let mut config = Config::load(&environment, &Overrides::default(), Demands::Maintenance)
        .expect("maintenance demands nothing else");
    config.database_url = None;
    let error = super::assemble_maintenance(&config)
        .await
        .expect_err("it refuses");
    assert!(
        matches!(
            error,
            BootError::Missing {
                key: "DATABASE_URL"
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_wrong_password_is_refused_rather_than_granted() {
    // The property that makes the adapter real rather than permissive: the credential
    // double `tests/support/mod.rs` warns about would accept this.
    let root = tempfile::tempdir().expect("a scratch directory");
    let assembled = assemble(&memory_config(root.path()))
        .await
        .expect("it assembles");
    let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));
    client
        .post("/v1/auth/register")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&registration("correct horse battery staple"))
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK);
    client
        .post("/v1/auth/login")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "email": "somebody@example.test",
            "password": "the wrong password entirely",
        }))
        .send()
        .await
        .assert_status(kynos::http::StatusCode::UNAUTHORIZED);
}

/// Sign in through the credential route at `path` and return the refresh token it issued.
async fn signed_in_refresh_token(
    client: &kynos::test::TestClient<App>,
    path: &str,
    password: &str,
) -> String {
    let body: serde_json::Value = client
        .post(path)
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&if path.ends_with("register") {
            registration(password)
        } else {
            serde_json::json!({ "email": "somebody@example.test", "password": password })
        })
        .send()
        .await
        .assert_status(kynos::http::StatusCode::OK)
        .json();
    body["refresh_token"]
        .as_str()
        .expect("a sign-in issues a refresh token")
        .to_owned()
}

/// Exchange `token` at the refresh route: the rotated refresh token, or the refusing status.
async fn refresh(
    client: &kynos::test::TestClient<App>,
    token: &str,
) -> Result<String, kynos::http::StatusCode> {
    let response = client
        .post("/v1/auth/refresh")
        .header(
            "x-capsule-protocol",
            capsule_core::crypto::primitives::PROTOCOL_VERSION,
        )
        .header("accept", "application/json")
        .json(&serde_json::json!({ "refresh_token": token }))
        .send()
        .await;
    let status = response.status();
    if status != kynos::http::StatusCode::OK {
        return Err(status);
    }
    let body: serde_json::Value = response.json();
    Ok(body["refresh_token"]
        .as_str()
        .expect("a refresh answers with a rotated refresh token")
        .to_owned())
}

#[tokio::test]
async fn the_configured_session_window_and_hard_cap_reach_the_session_store() {
    // Through the refresh route on the assembly `serve --memory` runs, so what is asserted is
    // that `SESSION_TTL_DAYS` and `SESSION_HARD_CAP_DAYS` reach the store boot builds, not that
    // the store honours a lifetime it was handed (the store's own tests do that). A one-day
    // window under a two-day cap, crossed on an injected clock. It starts at the real present
    // because `jsonwebtoken` checks `exp` against the system clock.
    let root = tempfile::tempdir().expect("a scratch directory");
    let config = memory_config_with(
        root.path(),
        &[("SESSION_TTL_DAYS", "1"), ("SESSION_HARD_CAP_DAYS", "2")],
    );
    let clock = ManualClock::new(jiff::Timestamp::now());
    let assembled = assemble_on(&config, std::sync::Arc::new(clock.clone()))
        .await
        .expect("it assembles");
    let client = kynos::test::TestClient::new(assembled.service().expect("the router builds"));
    let password = "correct horse battery staple";

    let mut token = signed_in_refresh_token(&client, "/v1/auth/register", password).await;
    // Each refresh inside the one-day window slides it on.
    for _ in 0..2 {
        clock.advance(jiff::SignedDuration::from_hours(23));
        token = refresh(&client, &token)
            .await
            .expect("inside the sliding window the session refreshes");
    }
    // 49 hours after sign-in and three after the last refresh: the window is open and the
    // two-day cap is not, so the refusal is the cap's.
    clock.advance(jiff::SignedDuration::from_hours(3));
    assert_eq!(
        refresh(&client, &token).await,
        Err(kynos::http::StatusCode::UNAUTHORIZED),
        "the configured hard cap ends the session however recently it refreshed"
    );

    // A fresh session left idle past the one-day window ends well inside the default 180.
    let idle = signed_in_refresh_token(&client, "/v1/auth/login", password).await;
    clock.advance(jiff::SignedDuration::from_hours(25));
    assert_eq!(
        refresh(&client, &idle).await,
        Err(kynos::http::StatusCode::UNAUTHORIZED),
        "the configured sliding window ends an idle session"
    );
}

/// Empty account stores, for a [`Stores::maintenance`] built by hand.
fn empty_account_stores() -> super::AccountStores {
    let clock: std::sync::Arc<dyn crate::store::Clock> =
        std::sync::Arc::new(crate::store::SystemClock);
    super::AccountStores {
        links: std::sync::Arc::new(crate::auth::InMemoryAccounts::new(
            super::credentials().expect("the platform hashes"),
        )),
        sessions: std::sync::Arc::new(crate::store::memory::InMemoryAuthState::with_default_ttl(
            clock,
        )),
        second_factors: std::sync::Arc::new(crate::auth::InMemoryTotp::new()),
    }
}

/// A server that rotated publishes both keys, the first one's signature on the second included,
/// and does not boot on a history that ends in another key.
#[tokio::test]
async fn a_rotated_server_publishes_the_history_it_was_given() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;

    let root = tempfile::tempdir().expect("a scratch directory");
    let (old, new) = (BASE64.encode([1u8; 64]), BASE64.encode([2u8; 64]));
    let before = memory_config_with(
        root.path(),
        &[
            ("SERVER_DOMAIN", "capsule.example"),
            ("ATTESTATION_KEY_SEED", &old),
            ("ATTESTATION_KEY_NEXT_SEED", &new),
        ],
    );
    let history = root.path().join("keys.json");
    std::fs::write(
        &history,
        super::rotate_attestation_key(&before, None).expect("the key rotates"),
    )
    .expect("the history is written");
    let rotated = |seed: &str| {
        memory_config_with(
            root.path(),
            &[
                ("SERVER_DOMAIN", "capsule.example"),
                ("ATTESTATION_KEY_SEED", seed),
                ("ATTESTATION_KEY_HISTORY", &history.display().to_string()),
            ],
        )
    };

    let assembled = assemble(&rotated(&new)).await.expect("it assembles");
    let client = kynos::test::TestClient::new(assembled.service().expect("it builds"));
    let published: serde_json::Value = client
        .get("/.well-known/capsule/attestation-keys")
        .send()
        .await
        .json();
    let on_file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&history).expect("readable")).expect("JSON");
    for (served, stored) in ["key_id", "public", "succession"]
        .into_iter()
        .flat_map(|field| (0..2).map(move |i| (field, i)))
        .map(|(field, i)| (&published["keys"][i][field], &on_file["keys"][i][field]))
    {
        assert_eq!(served, stored);
    }
    assert!(published["keys"][1]["succession"].is_string());

    assert!(matches!(
        assemble(&rotated(&old)).await,
        Err(BootError::AttestationKeyHistory { .. })
    ));
}

/// S1, L2: the server itself looks after its upload sessions, once a minute.
#[tokio::test(start_paused = true)]
async fn the_upload_upkeep_runs_by_itself_once_a_minute() {
    use kynos::di::Provides as _;

    use crate::store::upload::{
        BlobRole, CommittedSet, FinalizeClaim, UploadSessionRecord, UploadSessionStatus,
    };
    use crate::store::{AssetId, OwnerId, UploadId, UserId};
    use crate::upload::upkeep::UPKEEP_TICK;

    assert_eq!(UPKEEP_TICK, std::time::Duration::from_mins(1));
    let root = tempfile::tempdir().expect("a scratch directory");
    let assembled = assemble(&memory_config(root.path()))
        .await
        .expect("it assembles");
    let uploads: crate::upload::UploadContext = assembled.app.provide();
    let sessions = uploads.sessions();
    // A finalization whose finisher is gone, and its bytes with it.
    let id = UploadId::new("stranded");
    let now = jiff::Timestamp::now();
    sessions
        .open(UploadSessionRecord {
            upload_id: id.clone(),
            asset_id: AssetId::new("asset"),
            owner_id: OwnerId::new("owner"),
            upload_user_id: UserId::new("owner"),
            album_id: None,
            content_type: None,
            expected_hash: "0".repeat(64),
            crypto_suite_id: 1,
            protocol_version: "2026-01-01".to_owned(),
            blob_role: BlobRole::Original,
            intent_id: None,
            manifest_envelope: "{}".to_owned(),
            committed: CommittedSet::default(),
            in_flight_cap: 1,
            total_size: 4096,
            status: UploadSessionStatus::Uploading,
            failure_code: None,
            created_at: now,
            last_progress_at: now,
        })
        .await
        .expect("it opens");
    let claim = sessions.claim_finalize(&id).await.expect("a claim");
    assert!(matches!(claim, FinalizeClaim::Won(_)));
    let status = async || {
        let record = sessions.read(&id).await.expect("it reads");
        record.expect("the session is there").status
    };

    let upkeep = assembled.spawn_upload_upkeep();
    let second = std::time::Duration::from_secs(1);
    tokio::time::sleep(UPKEEP_TICK - second).await;
    assert_eq!(status().await, UploadSessionStatus::WaitingForProcessing);
    tokio::time::sleep(second * 2).await;
    assert_eq!(status().await, UploadSessionStatus::FailedProcessing);
    upkeep.abort();
}
