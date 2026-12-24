//! **E2E case 26** — a user blocks a person they share an album with (issue #1457), over the booted
//! server and the commands' own flows.
#![cfg(test)]

use capsule_cli::moderation;
use capsule_cli::remote::RemoteConfig;
use capsule_cli::session::SessionStore;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::membership::{AlbumRoster, MemberRole, RosterMember, SignedAlbumRoster};
use capsule_e2e::push::push_asset;
use capsule_e2e::{Device, Server};
use capsule_sdk::albums::{AlbumClient, AlbumError, AlbumTransport};
use capsule_sdk::directory::DirectoryError;

/// Alice's roster at `version`, listing `members`.
fn roster(alice: &Device, version: u32, members: &[&Device]) -> SignedAlbumRoster {
    let roster = AlbumRoster {
        album_id: alice.workspace.default_album_id(),
        roster_version: u64::from(version),
        amk_epoch: AmkVersion(version),
        attested_by_user: alice.user_id,
        attested_by_device: alice.proposer_id,
        attested_at: jiff::Timestamp::now().to_string(),
        members: members
            .iter()
            .map(|member| RosterMember {
                user_id: member.user_id,
                role: MemberRole::Reader,
                unknown: Default::default(),
            })
            .collect(),
        unknown: Default::default(),
    };
    SignedAlbumRoster::sign(roster, &alice.proposer).expect("the roster signs")
}

#[tokio::test]
async fn e2e_case_26_a_blocked_person_is_shut_out_until_the_block_is_lifted() {
    let server = Box::pin(Server::boot()).await;
    let mut alice = Box::pin(Device::register(&server, "alice")).await;
    let bob = Box::pin(Device::register(&server, "bob")).await;
    let home = tempfile::tempdir().expect("the CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let session = alice.session.export().await.expect("a live session");
    store.save(&session).expect("the session persists");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let asset = alice.import_jpeg("shared.jpg");
    Box::pin(push_asset(&alice, &server, &asset)).await;
    let albums = AlbumTransport::with_session(alice.session.clone(), server.albums_base());
    let albums = AlbumClient::new(albums);
    let shared = albums.publish_roster(&roster(&alice, 1, &[&bob])).await;
    shared.expect("the roster is accepted");

    // What the server lets Bob see of Alice stands for the album: he is a member of it or he is not.
    let sees = async || {
        let directory = bob.directory_client(&server);
        directory.fetch_author(alice.user_id).await
    };
    sees().await.expect("they share an album");

    let block = moderation::block(&remote, &store, bob.user_id).await;
    let block = block.expect("he is blocked");
    let listed = moderation::blocks(&remote, &store).await;
    assert_eq!(listed.expect("the list reads"), [block]);
    let refused = sees().await;
    assert!(
        matches!(refused, Err(DirectoryError::NotPublished)),
        "{refused:?}"
    );
    let left_out = albums.publish_roster(&roster(&alice, 2, &[])).await;
    left_out.expect("a removal is accepted");
    let again = roster(&alice, 3, &[&bob]);
    let refused = albums.publish_roster(&again).await;
    let Err(AlbumError::Status { code, .. }) = refused else {
        panic!("adding him again is refused: {refused:?}")
    };
    assert_eq!(code.as_deref(), Some("error.moderation.member_blocked"));

    let lifted = moderation::unblock(&remote, &store, bob.user_id).await;
    lifted.expect("the block is lifted");
    let shared = albums.publish_roster(&again).await;
    shared.expect("the roster is accepted");
    sees().await.expect("they share an album again");
}
