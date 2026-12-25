//! **E2E case 25** — what an operator does is explained to the account, by entries it can check
//! and keep (issues #1455, #1456).
//!
//! The operator acts through `capsule-server moderation`'s own workers, over the stores the server
//! reads. The client leg is `capsule moderation record`'s, over the session `capsule auth login`
//! persists.

use capsule_cli::moderation;
use capsule_cli::remote::{self, PushOptions, RemoteConfig};
use capsule_cli::session::SessionStore;
use capsule_e2e::fixtures::synthetic_jpeg;
use capsule_e2e::{Device, Server};
use capsule_library::library::moderation_evidence_path;
use capsule_server::gc::Mode;
use capsule_server::index::ServingHold;
use capsule_server::moderation::administration::HoldReport;
use capsule_server::store::{AssetId, UserId};

#[tokio::test]
async fn e2e_case_25_the_operators_acts_are_explained_to_the_account() {
    let server = Server::boot().await;
    let mut device = Device::register(&server, "moderated").await;
    let asset = device.import_file("held.jpg", &synthetic_jpeg());
    let home = tempfile::tempdir().expect("a temp CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let signed_in = device.login_again(&server).await;
    let persisted = signed_in.export().await.expect("a live session exports");
    store.save(&persisted).expect("the session persists");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let options = PushOptions::default();
    let pushed = remote::push(&remote, &store, &mut device.workspace, options).await;
    assert_eq!(pushed.expect("the push completes").verified_assets, 1);

    let untouched = moderation::record(&remote, &store, &device.workspace, true).await;
    let untouched = untouched.expect("the record reads");
    assert_eq!((untouched.entries.len(), untouched.fault), (0, None));
    assert_eq!(untouched.unexplained, []);

    let operator = &server.assembled.maintenance.moderation;
    let user = UserId::new(device.workspace.user_id().to_string());
    let held = AssetId::new(asset.to_string());
    let takedown = Some(ServingHold::Takedown);
    let why = Some("a court order".to_owned());
    let act = operator.hold(&held, takedown, why, Mode::Apply).await;
    assert!(matches!(act, Ok(HoldReport::Applied(_))), "{act:?}");
    let act = operator.suspend(&user, true, None, Mode::Apply).await;
    assert!(act.expect("the account is suspended"));

    let told = moderation::record(&remote, &store, &device.workspace, true).await;
    let told = told.expect("the record reads");
    let acts: Vec<_> = told
        .entries
        .iter()
        .map(|entry| (entry.seq, entry.action.as_str(), entry.assets.clone()))
        .collect();
    assert_eq!(
        acts,
        [
            (1, "taken_down", vec![asset.to_string()]),
            (2, "suspended", vec![])
        ]
    );
    assert_eq!(told.entries[0].reason.as_deref(), Some("a court order"));
    assert!(told.suspended_since.is_some());
    assert_eq!((told.fault, told.unexplained), (None, vec![]));

    // The library kept what it verified.
    assert!(moderation_evidence_path(device.root.path()).is_file());
    assert_eq!(told.entries.len(), 2);
}
