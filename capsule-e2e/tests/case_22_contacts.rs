//! **E2E case 22**: two people who share an album make sure of each other's keys (#1581), and one of them
//! ends an account whose keys were stolen (#1584), over the booted
//! server and the commands' own flows.
#![cfg(test)]

use capsule_cli::remote::contacts::{self, Contact};
use capsule_cli::remote::{
    self, PushOptions, RemoteConfig, RemoteError, TrashAction, TrashRequest,
};
use capsule_cli::session::SessionStore;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::membership::{AlbumRoster, MemberRole, RosterMember, SignedAlbumRoster};
use capsule_e2e::push::push_asset;
use capsule_e2e::{Device, Server};
use capsule_library::lifecycle::{ContactStanding, LifecycleError};
use capsule_sdk::albums::{AlbumClient, AlbumTransport};
use capsule_sdk::directory::DirectoryError;
use tempfile::TempDir;

/// One person's machine.
struct Person {
    device: Device,
    store: SessionStore,
    _home: TempDir,
}

impl Person {
    async fn new(server: &Server, name: &str) -> Self {
        let device = Box::pin(Device::register(server, name)).await;
        let home = tempfile::tempdir().expect("the CLI home");
        let store = SessionStore::new(home.path().join("session.json"));
        let session = device.session.export().await.expect("a live session");
        store.save(&session).expect("the session persists");
        Self {
            device,
            store,
            _home: home,
        }
    }

    async fn look_up(
        &mut self,
        remote: &RemoteConfig,
        other: &Self,
        number: Option<&str>,
    ) -> Result<Contact, RemoteError> {
        let id = other.device.user_id;
        contacts::contact(remote, &self.store, &mut self.device.workspace, id, number).await
    }
}

fn config(server: &Server) -> RemoteConfig {
    RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    }
}

/// Alice shares her default album with Bob.
async fn share(server: &Server, alice: &mut Device, bob: &Device) {
    let asset = alice.import_jpeg("shared.jpg");
    Box::pin(push_asset(alice, server, &asset)).await;
    let roster = AlbumRoster {
        album_id: alice.workspace.default_album_id(),
        roster_version: 1,
        amk_epoch: AmkVersion(1),
        attested_by_user: alice.user_id,
        attested_by_device: alice.proposer_id,
        attested_at: jiff::Timestamp::now().to_string(),
        members: vec![RosterMember {
            user_id: bob.user_id,
            role: MemberRole::Reader,
            unknown: Default::default(),
        }],
        unknown: Default::default(),
    };
    let signed = SignedAlbumRoster::sign(roster, &alice.proposer).expect("the roster signs");
    let albums = AlbumTransport::with_session(alice.session.clone(), server.albums_base());
    AlbumClient::new(albums)
        .publish_roster(&signed)
        .await
        .expect("the roster is accepted");
}

#[tokio::test]
async fn e2e_case_22_two_people_compare_one_number() {
    let server = Box::pin(Server::boot()).await;
    let remote = config(&server);
    let mut alice = Box::pin(Person::new(&server, "alice")).await;
    let mut bob = Box::pin(Person::new(&server, "bob")).await;
    let stranger = bob.look_up(&remote, &alice, None).await;
    assert!(
        matches!(
            stranger,
            Err(RemoteError::Directory(DirectoryError::NotPublished))
        ),
        "nothing is shared yet: {stranger:?}"
    );
    Box::pin(share(&server, &mut alice.device, &bob.device)).await;

    let seen_by_bob = bob.look_up(&remote, &alice, None).await.expect("Alice");
    let seen_by_alice = alice.look_up(&remote, &bob, None).await.expect("Bob");
    assert_eq!(seen_by_bob.safety_number, seen_by_alice.safety_number);
    assert_eq!(seen_by_bob.standing, ContactStanding::Unknown);

    let wrong = bob.look_up(&remote, &alice, Some("12345 12345")).await;
    assert!(matches!(
        wrong,
        Err(RemoteError::Lifecycle(LifecycleError::SafetyNumberDiffers))
    ));
    let read_out = seen_by_alice.safety_number.replace(' ', "");
    let compared = bob
        .look_up(&remote, &alice, Some(&read_out))
        .await
        .expect("the numbers are the same");
    assert_eq!(compared.standing, ContactStanding::Verified);
    let again = bob.look_up(&remote, &alice, None).await.expect("Alice");
    assert_eq!(again.standing, ContactStanding::Verified);
}

/// Bob compares the number with Alice only after she ended her account: the certificate counts from
/// the moment her key is confirmed.
#[tokio::test]
async fn e2e_case_22_a_number_compared_after_the_end_shows_the_end() {
    let server = Box::pin(Server::boot()).await;
    let remote = config(&server);
    let mut alice = Box::pin(Person::new(&server, "alice")).await;
    let mut bob = Box::pin(Person::new(&server, "bob")).await;
    Box::pin(share(&server, &mut alice.device, &bob.device)).await;
    contacts::end_account(&remote, &alice.store, &alice.device.workspace)
        .await
        .expect("the account is ended");
    let seen = bob.look_up(&remote, &alice, None).await.expect("Alice");
    let compared = bob
        .look_up(&remote, &alice, Some(&seen.safety_number))
        .await
        .expect("the numbers are the same");
    assert_eq!(compared.standing, ContactStanding::Ended);
}

/// Bob, who knew Alice, takes nothing new from her account, and her server no upload.
#[tokio::test]
async fn e2e_case_22_an_ended_account_is_ended_for_contacts_and_for_the_server() {
    let server = Box::pin(Server::boot()).await;
    let remote = config(&server);
    let mut alice = Box::pin(Person::new(&server, "alice")).await;
    let mut bob = Box::pin(Person::new(&server, "bob")).await;
    Box::pin(share(&server, &mut alice.device, &bob.device)).await;
    let number = bob
        .look_up(&remote, &alice, None)
        .await
        .expect("Alice")
        .safety_number;
    bob.look_up(&remote, &alice, Some(&number))
        .await
        .expect("the numbers are the same");

    let trashed = alice.device.import_jpeg("trashed.jpg");
    let first = remote::push(
        &remote,
        &alice.store,
        &mut alice.device.workspace,
        PushOptions::default(),
    )
    .await
    .expect("the photo is pushed");
    assert_eq!(first.failed_assets, 0, "{first:#?}");
    for _ in 0..2 {
        contacts::end_account(&remote, &alice.store, &alice.device.workspace)
            .await
            .expect("the account is ended, and ending it again is no error");
    }
    let ended = bob.look_up(&remote, &alice, None).await.expect("Alice");
    assert_eq!(ended.standing, ContactStanding::Ended);

    // The owner still deletes what the server has, and that alone.
    let delete = TrashRequest {
        action: TrashAction::Delete,
        assets: vec![trashed],
        retain_days: Some(30),
    };
    let deleted = remote::trash(&remote, &alice.store, &mut alice.device.workspace, &delete)
        .await
        .expect("the run");
    assert_eq!(deleted.applied, 1, "{deleted:#?}");

    alice.device.import_jpeg("after.jpg");
    let pushed = remote::push(
        &remote,
        &alice.store,
        &mut alice.device.workspace,
        PushOptions::default(),
    )
    .await;
    let nothing_landed = pushed
        .as_ref()
        .map_or(true, |summary| summary.uploaded_blobs == 0);
    assert!(nothing_landed, "{pushed:#?}");
}
