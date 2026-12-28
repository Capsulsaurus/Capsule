//! The harness behind the bounded E2E cases, and the index of those cases (below).
//!
//! Three real things, wired the way production wires them, and nothing standing in for any of
//! them:
//!
//! - **The server** is the composition root — [`capsule_server::boot::assemble`] under the
//!   memory profile, the same function `capsule-server serve --memory` runs — bound to an
//!   ephemeral port. The backup drill boots the durable profile instead
//!   ([`Server::boot_durable`]) over a Postgres it starts itself. Real argon2 accounts, the real provisioned write authority, a real
//!   filesystem blob store under a temp root, the system clock. Not the test-only `Fixture`
//!   the server's own suites use: its `SwallowingBlobs`, `TestAuthority` and `ManualClock` are
//!   doubles, and a case that passed against them would prove the doubles.
//! - **The client** is `capsule-sdk` as shipped: every request leaves through the SDK's one
//!   HTTP client and therefore carries the protocol handshake the server gates on.
//! - **The library** is a real [`capsule_library::lifecycle::Workspace`] on a temp root, with a
//!   fast Argon2id parameter set for the *library* passphrase only (the wrap records its own
//!   parameters, so nothing under test reads a weaker setting than it would in the field).
//!
//! The harness hand-writes no request of its own: every call, the directory publish
//! ([`Device::publish_directory`]) included, goes through an SDK client. A seam the SDK lacks
//! is an SDK finding to fix, not a request to add here.
//!
//! The library adopts the *server's* account id at registration
//! ([`Workspace::bind_account_id`]), so the directory and every manifest it signs name the
//! account the server knows.
//!
//! The kill-anywhere suite (`tests/kill_anywhere.rs`) needs what an in-process server cannot
//! give: processes that die. [`processes`] drives the real `capsule` and `capsule-server`
//! binaries, and [`killpoints`] draws the seeded schedule of where they are `SIGKILL`ed.
//!
//! # E2E Test Surface
//!
//! The surface is **bounded**: adding a case means justifying why the cross-module surface is
//! irreducible, and each case stays backed primarily by unit and adapter-contract tests. Code
//! names the case it covers — `E2E case N` — so `rg "E2E case N"` finds it. A new case takes the
//! next free number, and a number is never used again.
//!
//! Each entry ends with where the case is. The tests of this file compare the list with `tests/`
//! both ways, so a case without an entry, or an entry whose file is gone, fails.
//!
//! 1. **Auth → sync → client-side library query.** Sign in, apply the sync feed, a local
//!    `library.sqlite` query lists the expected albums. `tests/case_01_auth_sync_query.rs`.
//! 2. **Import + upload + finalize.** Scan → plan → execute → upload → finalize; the blob is at
//!    its content address and the index row is uploaded.
//!    `tests/case_02_import_upload_finalize.rs`; interrupted: `tests/kill_anywhere.rs`.
//! 3. **Sync feed pickup.** Device A uploads; device B's feed advances and B fetches metadata
//!    and the original. `tests/case_03_sync_pickup.rs`.
//! 4. **Federation cross-server pull.** A capability lets Bob's server pull Alice's metadata and
//!    blobs and Bob's client renders them. `tests/case_04_federation_cross_server_pull.rs`.
//! 5. **LAN peering A→B.** TLS → delta artifact → the receiver holds what was offered. No file
//!    here: it needs no server, and runs between two libraries in one process in
//!    `capsule-cli/src/peer/sync/tests.rs`. Discovery is a stand-in in every test of it.
//! 6. **Backup → restore on a fresh device.** Passphrase and escrow bootstrap; every asset
//!    present and verifiable. `tests/case_06_backup_restore.rs`; interrupted:
//!    `tests/kill_anywhere.rs`.
//! 7. **Full lifecycle.** Create → update → trash → restore → delete → purge after retention;
//!    the provenance chain advances and the server refuses purge before `retention_until`.
//!    `tests/case_07_lifecycle.rs`.
//! 8. **Album upgrade ceremony.** The server's half: a signed proposal quiesces the album, and an
//!    abort frees it. `tests/case_08_upgrade_ceremony.rs`. The client's half (drain → tombstone →
//!    fork → replay, with a resume after a crash) runs without a server in
//!    `capsule-core/src/crypto/authority/openmls_authority/tests.rs`.
//! 9. **Cross-version protocol gate.** A write outside the server's protocol window gets `426`
//!    and a coded error, and a read is served. No file of its own number:
//!    `tests/protocol_contract.rs`.
//! 10. **Model regen after version bump.** Stale embeddings are excluded from queries until
//!     regen replaces them. No file here: no server takes part, so it is
//!     `capsule-library/tests/model_regen_e2e.rs`.
//! 11. **Server crash mid-finalization.** A crash between blob rename and index commit leaves
//!     the session `FailedProcessing`, the asset `Pending`, and **nothing referencing the
//!     blob**; an orphaned blob is permitted and collected. No file of its own number: that
//!     instant is injected in `capsule-server/tests/upload.rs`. The process-restart variant,
//!     `tests/kill_anywhere.rs`, `SIGKILL`s the CLI or the server at seeded points of import,
//!     push and restore and reruns the phase until every asset is durable exactly once, no
//!     index row lacks its blob, and the restore is byte-equal.
//! 12. **Cross-device enrollment.** A authorizes B over a verified channel and cross-signs it;
//!     includes one MITM-on-relay abort. `tests/case_12_enrollment.rs`. Not built: B joining each
//!     album's MLS group (#1787).
//! 13. **Web drop → adopt.** A guest without an account seals a drop, natively here, and the
//!     owner's client rewraps and adopts it. `tests/case_13_web_drop_adopt.rs`. The browser's
//!     seal is compared with it in `capsule-core/tests/drop_adopt_kat.rs`.
//! 14. **Share link over TCP.** A link issued by the CLI opens from the URL alone through the
//!     `capsule-wasm` entry points, and revocation turns it into the public path's `404`.
//!     `tests/case_14_share_link.rs`.
//! 15. **Upload delegation.** A hands a sealed bundle to B, B uploads it, A releases the
//!     original only after verifying the receipt against its own hash; B's death mid-upload
//!     makes A re-queue it. `tests/case_15_upload_delegation.rs`.
//! 16. **Signed durability verdict.** `capsule verify --signed` checks the server's attestation
//!     and keeps it beside the custody receipts. `tests/case_16_verify_signed.rs`.
//! 17. **Every original round-trips.** Files no codec handles, or that Capsule does not know, are
//!     imported, pushed and restored byte for byte.
//!     `tests/case_17_every_original_round_trips.rs`.
//! 18. **Repair of a rotted blob.** Bytes that rot on the server are uploaded again by a push
//!     from a client that holds them. `tests/case_18_repair_corrupt_blob.rs`.
//! 19. **Replaced account keys.** `capsule auth rotate-keys`, stopped after every step, is
//!     finished by a rerun or a recovery. `tests/case_19_replaced_keys.rs`.
//! 20. **Device add.** `capsule device add` and `capsule device join` over the relay; the new
//!     device opens the account's photos, and is listed and removed.
//!     `tests/case_20_add_device.rs`.
//! 21. **Recovery kit.** The account's recovery backup outlives the server's copy of it.
//!     `tests/case_21_recovery_kit.rs`.
//! 22. **Contacts.** Two people compare one number, and an ended account shows as ended.
//!     `tests/case_22_contacts.rs`.
//! 23. **Streaming import.** `capsule import --stream` keeps no local original and loses none.
//!     `tests/case_23_streaming_import.rs`.
//! 24. **A photo in two albums.** The second album's entry is pushed without the original being
//!     sent again. `tests/case_24_photo_in_two_albums.rs`.
//! 25. **Operator acts are explained.** What an operator does reaches the account as entries it
//!     can check and keep. `tests/case_25_operator_acts_are_explained.rs`.
//! 26. **User block.** A blocked person is shut out of a shared album until the block is lifted.
//!     `tests/case_26_user_block.rs`.
//! 27. **Push custody.** `capsule push` confirms custody, keeps the receipts and carries on past
//!     a failed asset. `tests/case_27_push_custody.rs`.
//!
//! Two files are drills of this harness and not cases: `tests/backup_restore_drill.rs` follows
//! the self-hosting guide's backup, and `tests/golden_wire.rs` replays recorded exchanges.

pub mod federation;
pub mod fixtures;
pub mod killpoints;
pub mod processes;
pub mod proxy;
pub mod push;

use std::collections::BTreeMap;
use std::path::PathBuf;

use capsule_core::crypto::keys::{DeviceDirectory, DeviceEntry, HybridSigningKey};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::provenance::ProvenanceRecord;
use capsule_library::lifecycle::Workspace;
use capsule_sdk::albums::{AlbumClient, AlbumTransport};
use capsule_sdk::auth::{AuthClient, Session};
use capsule_sdk::client::AuthenticatedClient;
use capsule_sdk::directory::DirectoryClient;
use capsule_sdk::sync::{FeedEntry, SyncConsumer, SyncState};
use capsule_sdk::upload::{UploadClient, UploadTransport};
use capsule_server::blob::address::{ContentAddress, blob_path};
use capsule_server::boot::{self, Assembled};
use capsule_server::config::{Config, Demands, Overrides};
use capsule_server::escrow::{EscrowContext, RootRecord, RootSlot, RootStored};
use capsule_server::quota::QuotaLimits;
use capsule_server::store::UserId;
use kynos::di::Provides as _;
use tempfile::TempDir;
use uuid::Uuid;

/// The protocol date this build speaks — the same constant the SDK's transport sends.
pub const PROTOCOL_VERSION: &str = capsule_core::crypto::primitives::PROTOCOL_VERSION;

/// A PKCS#8 v1 Ed25519 key, base64: the retired deployment's `.env.example` value, which signs
/// nothing anywhere (the server's own binary test uses the same bytes for the same reason).
pub const JWT_ED25519_DER: &str =
    "MC4CAQAwBQYDK2VwBCIEIN6eTvXEL7xMZWHY8rTk7VbQSGSuRkle5MVfiiYUStLF";

/// Every account's password. The server hashes it with its production argon2 parameters.
pub const PASSWORD: &str = "correct horse battery staple";

/// Every library's passphrase, wrapped under [`FAST_KDF`] or [`SHIPPED_KDF`].
pub const PASSPHRASE: &[u8] = b"library passphrase";

/// Fast Argon2id for the fixture libraries — the CLI's own precedent
/// (`capsule-cli/tests/import_round_trip.rs`). The wrapped blob records these parameters and
/// `unwrap` reads them back, so no code under test runs a weaker setting than it would in the
/// field; only the fixture's own unlock is cheap.
pub const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// The cost of a library that the real `capsule` binary opens: the cheapest one a shipped build
/// accepts. The binary is built without `test-support`, so it refuses [`FAST_KDF`].
pub const SHIPPED_KDF: Argon2Params = Argon2Params::FLOOR;

/// The feed page size the harness pulls with; small enough that `has_more` paging is exercised
/// by any case that pushes more than a handful of assets.
pub const PAGE_SIZE: u32 = 64;

/// A 64-byte attestation seed, base64, for the durable profile.
///
/// The memory profile derives its seed from the signing key; a durable deployment must supply
/// one of its own, independent of `JWT_ED25519_DER`. The same bytes `capsule-server`'s process
/// tests use, and they sign nothing anywhere. A drill that boots a second host keeps the seed,
/// as a restored deployment keeps its secrets, so the ledgers verify under the same key.
pub const ATTESTATION_KEY_SEED: &str =
    "CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQ==";

/// A 32-byte account secret key, base64: what a durable deployment seals second-factor secrets
/// under. A drill that boots a second host keeps it, as it keeps the seed.
pub const ACCOUNT_SECRET_KEY: &str = "CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg=";

/// Where a durable [`Server`] finds its one external service.
#[derive(Debug, Clone)]
pub struct DurableBackends {
    /// `DATABASE_URL`: a Postgres that already carries the server's schema.
    pub database_url: String,
}

/// The composition root, assembled and listening on an ephemeral port.
///
/// Holds the [`Assembled`] so a case can reach the operator workers
/// (`assembled.maintenance`) over the same stores the router serves, and the blob root so a
/// case can assert bytes at their content address on disk.
pub struct Server {
    base_url: String,
    /// The assembled application: `app` for the router, `maintenance` for the operator workers.
    pub assembled: Assembled,
    /// `BLOB_ROOT`: where the filesystem blob store files finalized bytes.
    pub blob_root: TempDir,
    serve: tokio::task::JoinHandle<()>,
}

impl Server {
    /// Boot with the server's default protocol window.
    pub async fn boot() -> Self {
        Self::boot_with(&[]).await
    }

    /// Boot with `PROTOCOL_MIN`/`PROTOCOL_MAX` overridden — the knob case 9 turns to put this
    /// build outside the window.
    pub async fn boot_with_window(min: &str, max: &str) -> Self {
        Self::boot_with(&[("PROTOCOL_MIN", min), ("PROTOCOL_MAX", max)]).await
    }

    /// Boot with `settings` in the environment, by name.
    pub async fn boot_with(settings: &[(&str, &str)]) -> Self {
        let blob_root = tempfile::tempdir().expect("a temp blob root");
        // Exactly what `serve --memory` reads: the memory profile needs two variables and
        // derives the rest (cursor MAC key, attestation seed) from the signing key.
        let env: BTreeMap<String, String> = settings
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let overrides = Overrides {
            memory: true,
            ..Overrides::default()
        };
        Self::serve(blob_root, env, &overrides).await
    }

    /// Boot the memory profile as a **federating** deployment named `domain`, signing with the
    /// PKCS#8 Ed25519 key `der_base64`.
    ///
    /// `SERVER_DOMAIN` is the identity every capability names and `server-info` publishes;
    /// `FEDERATION_ENABLED` and `FEDERATION_URL` (`https://{domain}`) are what assemble the pull
    /// worker. Nothing spawns its loop: a case drives it a round at a time through
    /// `assembled.pull_worker`, so no case waits on the tick.
    pub async fn boot_federating(domain: &str, der_base64: &str) -> Self {
        let blob_root = tempfile::tempdir().expect("a temp blob root");
        let env: BTreeMap<String, String> = [
            ("SERVER_DOMAIN", domain.to_owned()),
            ("FEDERATION_ENABLED", "true".to_owned()),
            ("FEDERATION_URL", format!("https://{domain}")),
            ("JWT_ED25519_DER", der_base64.to_owned()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        let overrides = Overrides {
            memory: true,
            ..Overrides::default()
        };
        Self::serve(blob_root, env, &overrides).await
    }

    /// Boot the **durable** profile, the one a deployment runs, over `blob_root` and the
    /// Postgres `backends` names.
    ///
    /// `blob_root` is taken rather than created, so a case can boot a second server over a blob
    /// directory it restored from a backup. The database must already carry the server's
    /// schema: `serve` refuses an unmigrated one, and so does this.
    pub async fn boot_durable(blob_root: TempDir, backends: &DurableBackends) -> Self {
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        env.insert("DATABASE_URL".to_owned(), backends.database_url.clone());
        env.insert("QUOTA_HARD_LIMIT".to_owned(), "unlimited".to_owned());
        env.insert(
            "ATTESTATION_KEY_SEED".to_owned(),
            ATTESTATION_KEY_SEED.to_owned(),
        );
        env.insert(
            "ACCOUNT_SECRET_KEY".to_owned(),
            ACCOUNT_SECRET_KEY.to_owned(),
        );
        Self::serve(blob_root, env, &Overrides::default()).await
    }

    /// Assemble the composition root from `env`, plus the blob root and the signing key every
    /// profile needs, and serve it on an ephemeral port.
    async fn serve(
        blob_root: TempDir,
        mut env: BTreeMap<String, String>,
        overrides: &Overrides,
    ) -> Self {
        env.insert(
            "BLOB_ROOT".to_owned(),
            blob_root.path().display().to_string(),
        );
        env.entry("JWT_ED25519_DER".to_owned())
            .or_insert_with(|| JWT_ED25519_DER.to_owned());
        let config = Config::load(&env, overrides, Demands::Serve)
            .expect("the configuration loads from the variables the harness sets");
        let assembled = boot::assemble(&config)
            .await
            .expect("the composition root assembles");
        let service = assembled.service().expect("the router builds");
        let bound = kynos::server::Server::new(service)
            .bind(("127.0.0.1", 0))
            .prepare()
            .await
            .expect("an ephemeral port binds");
        let address = *bound
            .local_addrs()
            .first()
            .expect("a bound server has an address");
        let serve = tokio::spawn(async move {
            let _ = bound.serve().await;
        });
        tracing::info!(%address, "e2e server listening");
        Self {
            base_url: format!("http://{address}"),
            assembled,
            blob_root,
            serve,
        }
    }

    /// Hold `account` to `soft` and `hard` bytes, as `capsule-server quota set-limit` does.
    pub async fn limit_storage(&self, account: Uuid, soft: u64, hard: u64) {
        let quota = &self.assembled.maintenance.quota;
        let own = QuotaLimits::new(soft, hard, quota.limits().grace_window);
        let account = UserId::new(account.to_string());
        quota
            .quotas()
            .set_limits(&account, Some(own), quota.limits(), quota.clock().now())
            .await
            .expect("the ledger takes the limits");
    }

    /// What the server holds of `account`'s recovery backup.
    pub async fn recovery_slot(&self, account: Uuid) -> RootSlot {
        let escrow: EscrowContext = self.assembled.app.provide();
        let account = UserId::new(account.to_string());
        escrow
            .escrows()
            .fetch_root(&account, escrow.clock().now())
            .await
            .expect("the store answers")
            .expect("a backup is stored")
    }

    /// Put `record` in force over a backup of generation `after`, or in an empty slot. No key is
    /// asked for: this is a wait that ran out, or a store put back to an earlier day.
    pub async fn force_recovery(&self, record: RootRecord, after: Option<u64>) {
        let escrow: EscrowContext = self.assembled.app.provide();
        let stored = escrow
            .escrows()
            .store_root(record, after, escrow.clock().now(), None)
            .await
            .expect("the store answers");
        assert!(matches!(stored, RootStored::Stored { .. }), "{stored:?}");
    }

    /// The API root (`http://127.0.0.1:PORT`): what the generated client, the sync consumer,
    /// the recovery client and the upgrade client take.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The plain listener's socket address: what a TLS front forwards to.
    ///
    /// # Panics
    ///
    /// Never for a server this harness bound: its base URL is `http://` and an address.
    #[must_use]
    pub fn address(&self) -> std::net::SocketAddr {
        self.base_url
            .trim_start_matches("http://")
            .parse()
            .expect("the base URL names a socket address")
    }

    /// `{root}/v1`: what the verify transport and the blob source take.
    #[must_use]
    pub fn v1(&self) -> String {
        v1_of(&self.base_url)
    }

    /// `{root}/v1/auth`: what `AuthClient` and the directory publish take.
    #[must_use]
    pub fn auth_base(&self) -> String {
        auth_base_of(&self.base_url)
    }

    /// `{root}/v1/upload`: the upload transport's root.
    #[must_use]
    pub fn upload_base(&self) -> String {
        format!("{}/v1/upload", self.base_url)
    }

    /// `{root}/v1/albums`: the album transport's root.
    #[must_use]
    pub fn albums_base(&self) -> String {
        albums_base_of(&self.base_url)
    }

    /// Where the filesystem blob store files the blob at content address `hex`.
    #[must_use]
    pub fn blob_path(&self, hex: &str) -> PathBuf {
        let address = ContentAddress::parse(hex).expect("a lowercase SHA-256 hex digest");
        blob_path(self.blob_root.path(), &address)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.serve.abort();
    }
}

/// One account on one [`Server`], with its live SDK session and its real library.
///
/// The account's device directory is the library's own, published by the harness (see
/// [`Device::publish_directory`]) under the library's user identity key — the key a recovered
/// device opens from the sealed identity and verifies the published directory under (#550). It
/// names two devices: the library's own, so the manifests it signs satisfy invariant 7, and a
/// standalone *proposer* device the library cross-signs in, whose signing key the harness holds
/// — the `Workspace` keeps its device signing key private, and case 8 needs a key that can sign
/// an `UpgradeIntent`.
pub struct Device {
    /// The registered e-mail.
    pub email: String,
    /// The live SDK session; clone it freely, clones share one token store.
    pub session: Session,
    /// The **server's** id for this account, read from `GET /v1/auth/profile`. The library is
    /// bound to it at registration, so `workspace.user_id()` is the same id.
    pub user_id: Uuid,
    /// The real library.
    pub workspace: Workspace,
    /// The library root.
    pub root: TempDir,
    /// Scratch space for files to import.
    pub staging: TempDir,
    /// A device signing key the harness holds, listed in the directory as `proposer_id`.
    pub proposer: HybridSigningKey,
    /// The proposer device's id.
    pub proposer_id: Uuid,
}

impl Device {
    /// Register a fresh account, create its library, publish its directory and provision its
    /// default album on the server — everything a first upload needs.
    pub async fn register(server: &Server, label: &str) -> Self {
        Self::register_at(server.base_url(), label, FAST_KDF).await
    }

    /// [`Device::register`] against the server answering at `api_root`
    /// (`http://127.0.0.1:PORT`) — a `capsule-server` process as well as an in-process
    /// [`Server`]. The library's passphrase is wrapped at `kdf`: [`SHIPPED_KDF`] when a separate
    /// process opens it.
    pub async fn register_at(api_root: &str, label: &str, kdf: Argon2Params) -> Self {
        let email = format!("{label}-{}@e2e.capsule.test", Uuid::now_v7().simple());
        let auth = AuthClient::new(&auth_base_of(api_root)).expect("the auth base parses");
        let root = tempfile::tempdir().expect("a temp library root");
        let staging = tempfile::tempdir().expect("a temp staging dir");
        let mut workspace =
            Workspace::create_with_params(root.path(), PASSPHRASE, kdf).expect("a library");
        let server_id = auth
            .sign_in_options()
            .await
            .expect("server-info answers")
            .server_id;
        let session = auth
            .register(
                &email,
                PASSWORD,
                &workspace.registration_proof(&server_id, &email),
            )
            .await
            .expect("a fresh account registers");
        let generated =
            AuthenticatedClient::new(api_root, session.clone()).expect("the API root parses");
        let profile = generated
            .get_profile(capsule_sdk::rest::GetProfileParamsRequired {
                x_capsule_protocol: PROTOCOL_VERSION.into(),
            })
            .await
            .expect("the profile answers")
            .into_inner();
        let user_id = Uuid::parse_str(&profile.user_id).expect("the account id is a UUID");

        workspace
            .bind_account_id(user_id)
            .expect("a fresh library adopts the server's account id");
        let default_album = workspace.default_album_id();
        workspace
            .ensure_album(default_album, "Imports")
            .expect("the default album's keys exist");

        let proposer = HybridSigningKey::generate();
        let proposer_id = Uuid::now_v7();
        let library = workspace
            .device_directory()
            .device(&workspace.device_id())
            .cloned()
            .expect("a library lists its own device");
        workspace
            .cross_sign_device(DeviceEntry {
                device_id: proposer_id,
                dsk_public: proposer.verifying_key(),
                dek_public: None,
                added_at: library.added_at,
                revoked_at: None,
                unknown: Default::default(),
            })
            .expect("the proposer device cross-signs into the library's directory");

        let device = Self {
            email,
            session,
            user_id,
            workspace,
            root,
            staging,
            proposer,
            proposer_id,
        };
        device.publish_directory_at(api_root).await;
        let albums = AlbumClient::new(AlbumTransport::with_session(
            device.session.clone(),
            albums_base_of(api_root),
        ));
        push::ensure_album(&albums, default_album, 0)
            .await
            .expect("the default album provisions");
        device
    }

    /// A second live session on the same account — device B in the two-device cases.
    pub async fn login_again(&self, server: &Server) -> Session {
        AuthClient::new(&server.auth_base())
            .expect("the auth base parses")
            .login(&self.email, PASSWORD)
            .await
            .expect("the account signs in again")
            .into_session()
            .expect("the account has no second factor")
    }

    /// The generated REST client over this session.
    #[must_use]
    pub fn generated(&self, server: &Server) -> AuthenticatedClient {
        AuthenticatedClient::new(server.base_url(), self.session.clone())
            .expect("the API root parses")
    }

    /// The upload client over this session, pinned to this build's protocol date.
    #[must_use]
    pub fn upload_client(&self, server: &Server) -> UploadClient {
        UploadClient::new(UploadTransport::with_session(
            self.session.clone(),
            server.upload_base(),
        ))
    }

    /// The library's own entry in its device directory.
    #[must_use]
    pub fn library_device(&self) -> DeviceEntry {
        let id = self.workspace.device_id();
        self.workspace
            .device_directory()
            .device(&id)
            .cloned()
            .expect("a library lists its own device")
    }

    /// The directory the harness publishes for this account: the library's own — the server's
    /// account id, the library's device and the proposer device, signed by the library's user
    /// identity key.
    #[must_use]
    pub fn directory(&self) -> DeviceDirectory {
        self.workspace.device_directory().clone()
    }

    /// The SDK's [`DirectoryClient`] over this session.
    #[must_use]
    pub fn directory_client(&self, server: &Server) -> DirectoryClient {
        DirectoryClient::new(self.session.clone(), &server.auth_base())
    }

    /// Publish [`Device::directory`] through the SDK's [`DirectoryClient`], under the library's
    /// user identity key, returning the version stored.
    pub async fn publish_directory(&self, server: &Server) -> u64 {
        self.publish_directory_at(server.base_url()).await
    }

    /// [`Device::publish_directory`] to the server answering at `api_root`.
    pub async fn publish_directory_at(&self, api_root: &str) -> u64 {
        let directory = self.directory();
        let version = DirectoryClient::new(self.session.clone(), &auth_base_of(api_root))
            .publish(&directory, &self.workspace.user_ik_public())
            .await
            .expect("the directory publish is accepted");
        assert_eq!(version, directory.core.directory_version);
        version
    }

    /// Write the 8×8 synthetic JPEG to staging under `file_name` and import it into the
    /// default album, returning the asset id.
    pub fn import_jpeg(&mut self, file_name: &str) -> Uuid {
        self.import_file(file_name, &fixtures::synthetic_jpeg())
    }

    /// Write `bytes` to staging under `file_name` and import the file into the default album,
    /// returning the asset id.
    pub fn import_file(&mut self, file_name: &str, bytes: &[u8]) -> Uuid {
        let path = self.staging.path().join(file_name);
        std::fs::write(&path, bytes).expect("the fixture writes");
        let album = self.workspace.default_album_id();
        self.workspace
            .import_asset(album, &path)
            .expect("the file imports")
    }

    /// The head of `asset_id`'s provenance chain.
    #[must_use]
    pub fn head_record(&self, asset_id: &Uuid) -> ProvenanceRecord {
        self.workspace
            .asset(asset_id)
            .expect("the asset is in the library")
            .chain
            .records()
            .last()
            .cloned()
            .expect("a chain is never empty")
    }

    /// Everything the feed holds for this account, from the beginning, through the SDK.
    pub async fn feed(&self, server: &Server) -> Vec<FeedEntry> {
        feed_from_start(server, self.session.clone()).await
    }
}

/// Pull the whole feed for `session` from cursor zero through the SDK consumer.
pub async fn feed_from_start(server: &Server, session: Session) -> Vec<FeedEntry> {
    feed_at(server.base_url(), session).await
}

/// [`feed_from_start`] from the server answering at `api_root`.
pub async fn feed_at(api_root: &str, session: Session) -> Vec<FeedEntry> {
    let consumer = SyncConsumer::with_session(api_root, session).expect("the API root parses");
    let mut state = SyncState::new();
    let mut entries = Vec::new();
    loop {
        let page = consumer
            .pull_into(&mut state, PAGE_SIZE)
            .await
            .expect("the feed answers");
        let more = page.has_more;
        entries.extend(page.entries);
        if !more {
            return entries;
        }
    }
}

/// `{root}/v1`: what the verify transport and the blob source take.
#[must_use]
pub fn v1_of(api_root: &str) -> String {
    format!("{api_root}/v1")
}

/// `{root}/v1/auth`: what `AuthClient` and the directory publish take.
#[must_use]
pub fn auth_base_of(api_root: &str) -> String {
    format!("{api_root}/v1/auth")
}

/// `{root}/v1/albums`: the album transport's root.
#[must_use]
pub fn albums_base_of(api_root: &str) -> String {
    format!("{api_root}/v1/albums")
}

/// The feed entry for `asset_id`, if the server publishes it.
#[must_use]
pub fn entry_for<'a>(entries: &'a [FeedEntry], asset_id: &Uuid) -> Option<&'a FeedEntry> {
    let wanted = asset_id.to_string().into_bytes();
    entries.iter().find(|entry| entry.asset_id == wanted)
}

#[cfg(test)]
mod tests;
