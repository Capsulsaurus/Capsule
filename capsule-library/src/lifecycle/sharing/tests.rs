use std::fs;

use capsule_core::crypto::encryption::decrypt_asset_vec;
use jiff::Timestamp;
use tempfile::TempDir;

use super::super::fast_workspace;
use super::*;
use crate::lifecycle::FeedRecords;

fn imported_asset(ws: &mut Workspace, bytes: &[u8]) -> (Uuid, Uuid) {
    let src = TempDir::new().unwrap();
    let img = src.path().join("photo.jpg");
    fs::write(&img, bytes).unwrap();
    let album = ws.create_album("Shared").unwrap();
    let asset = ws.import_asset(album, &img).unwrap();
    // Keep the tempdir alive only until import copies the bytes in; return ids.
    (album, asset)
}

/// The encapsulated scope key genuinely grants the recipient decryption: a client with
/// only the URL recovers the exact file key the asset was encrypted under.
#[test]
fn share_link_asset_scope_grants_decryption() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album_id, asset_id) =
        imported_asset(&mut ws, b"\xFF\xD8\xFF shared-asset plaintext bytes");

    let link = ws
        .create_link(
            ShareScope::Asset(asset_id),
            HiddenAssets::LeftOut,
            None,
            None,
        )
        .unwrap();
    // Opaque id is a full 128 bits; the fragment secret is ≥128 bits; neither is empty.
    assert_eq!(link.opaque_id.len(), 16);
    assert_eq!(link.fragment_hex().len(), 128);
    assert!(!link.is_passphrase_protected());

    // Recipient side: open with only the URL material.
    let material = capsule_core::sharing::open_scope(
        &link.wrapped_scope,
        &link.opaque_id,
        &link.keys.secret,
        None,
    )
    .unwrap();

    let head = head_core(&ws, &asset_id);
    let expected = ws.file_key(
        ws.album(&album_id).unwrap(),
        head.amk_version.0,
        &asset_id,
        &head.nonce_prefix,
    );
    assert_eq!(
        *material.file_key(&asset_id).unwrap(),
        expected,
        "recipient recovers the true file key"
    );
}

/// #1365: an album link holds one file key for each asset the album held when it was issued. An
/// asset added later under the same album key is not among them, and no album key is.
#[test]
fn an_album_link_does_not_open_an_asset_added_later() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album_id, first) = imported_asset(&mut ws, b"\xFF\xD8\xFF there from the start");
    let link = ws
        .create_link(
            ShareScope::Album(album_id),
            HiddenAssets::LeftOut,
            None,
            None,
        )
        .unwrap();

    let src = TempDir::new().unwrap();
    let path = src.path().join("later.jpg");
    fs::write(&path, b"\xFF\xD8\xFF added later").unwrap();
    let later = ws.import_asset(album_id, &path).unwrap();
    assert_eq!(
        head_core(&ws, &later).amk_version,
        head_core(&ws, &first).amk_version,
        "one album key covers both"
    );

    let material = capsule_core::sharing::open_scope(
        &link.wrapped_scope,
        &link.opaque_id,
        &link.keys.secret,
        None,
    )
    .unwrap();
    assert!(material.file_key(&first).is_ok());
    assert_eq!(
        material.file_key(&later),
        Err(SharingError::ScopeUnavailable)
    );
    let held: Vec<_> = material.file_keys.values().map(|key| **key).collect();
    let amks = &ws.album(&album_id).unwrap().amks;
    assert!(
        amks.values().all(|amk| !held.contains(amk)),
        "no album key is in the link"
    );
}

/// Stage and adopt a guest drop into a fresh album; returns `(album, asset, ciphertext)`.
fn adopted_drop(ws: &mut Workspace, plaintext: &[u8]) -> (Uuid, Uuid, Vec<u8>) {
    use capsule_core::drop::{DropAdopter, LinkCaps, UploadLinkIssuer, seal_drop};
    let album = ws.create_album("Guests").unwrap();
    let link = UploadLinkIssuer::create_link(ws, LinkCaps::default(), None).unwrap();
    let sealed = seal_drop(
        plaintext,
        &link.drop_pubkey,
        link.link_id,
        "image/jpeg",
        None,
    )
    .unwrap();
    let ciphertext = sealed.ciphertext.clone();
    let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
    let adopted = DropAdopter::adopt(ws, drop_id, album).unwrap();
    assert_eq!(
        adopted.manifest.core.key_mode,
        capsule_core::crypto::provenance::KeyMode::Wrapped
    );
    (album, adopted.asset_id(), ciphertext)
}

fn head_core(ws: &Workspace, asset_id: &Uuid) -> capsule_core::crypto::provenance::ManifestCore {
    ws.asset(asset_id)
        .unwrap()
        .chain
        .records()
        .last()
        .unwrap()
        .manifest
        .core
        .clone()
}

/// #551: an asset-scoped link to an adopted drop carries the guest's key — unwrapped
/// from `wrapped_file_key`, not re-derived — so the recipient decrypts the unchanged
/// guest ciphertext.
#[test]
fn share_link_asset_scope_grants_an_adopted_drop() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let plaintext = b"\xFF\xD8\xFF an adopted guest photo, shared";
    let (_, asset_id, ciphertext) = adopted_drop(&mut ws, plaintext);

    let link = ws
        .create_link(
            ShareScope::Asset(asset_id),
            HiddenAssets::LeftOut,
            None,
            None,
        )
        .unwrap();
    let material = capsule_core::sharing::open_scope(
        &link.wrapped_scope,
        &link.opaque_id,
        &link.keys.secret,
        None,
    )
    .unwrap();
    let head = head_core(&ws, &asset_id);
    let key = material.file_key(&asset_id).unwrap();
    assert_eq!(
        decrypt_asset_vec(&key, &head.stream_id(), &ciphertext).unwrap(),
        plaintext
    );
}

/// A record signed after a rotation names the album's new epoch. The link has to name the one the
/// file's key comes from, for a photo and for an adopted drop.
#[test]
fn a_link_opens_a_file_whose_record_is_of_a_later_epoch() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album, dropped, _) = adopted_drop(&mut ws, b"\xFF\xD8\xFF a guest's photo");
    let photo = src.path().join("photo.jpg");
    std::fs::write(&photo, b"\xFF\xD8\xFF a photo of the album").unwrap();
    let own = ws.import_asset(album, &photo).unwrap();
    ws.rotate_epoch(album, &FeedRecords::default()).unwrap();
    for asset in [dropped, own] {
        ws.tag_add(&asset, "dusk").unwrap();
    }
    for scope in [
        ShareScope::Album(album),
        ShareScope::Asset(own),
        ShareScope::Asset(dropped),
    ] {
        let material = ws.scope_material(scope, HiddenAssets::LeftOut).unwrap();
        for asset in ws
            .shared_assets(scope, HiddenAssets::LeftOut, ExportPrivacy::default())
            .unwrap()
        {
            let key = material.file_key(&asset.asset_id).unwrap();
            let served = ws
                .upload_bundle(&asset.asset_id)
                .unwrap()
                .original
                .to_vec()
                .unwrap();
            decrypt_asset_vec(&key, &asset.stream_id(), &served).unwrap();
        }
    }
}

/// A tampered `wrapped` manifest in the shared album: its key sealed under another AMK,
/// or missing altogether. Each one fails closed with a `Crypto` error and yields no key.
fn tampered_wrapped_keys(
    core: &capsule_core::crypto::provenance::ManifestCore,
) -> [Option<capsule_core::crypto::provenance::WrappedFileKey>; 2] {
    let foreign_amk = capsule_core::crypto::keys::Amk::from_bytes([0x99; 32]);
    [
        Some(capsule_core::crypto::provenance::WrappedFileKey(
            capsule_core::crypto::encryption::seal_file_key(
                &foreign_amk,
                &core.file_id,
                &[0x77; 32],
            ),
        )),
        None,
    ]
}

/// Issue fails closed for an asset and for its album, minting no link, when the head's wrapped key
/// does not open under the album's AMK.
#[test]
fn issue_with_a_wrapped_key_that_does_not_open_fails_closed() {
    use capsule_core::crypto::provenance::ProvenanceChain;
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album_id, asset_id, _) = adopted_drop(&mut ws, b"\xFF\xD8\xFF tampered drop");
    let record = ws
        .asset(&asset_id)
        .unwrap()
        .chain
        .records()
        .last()
        .unwrap()
        .clone();
    for wrapped in tampered_wrapped_keys(&record.manifest.core) {
        let mut tampered = record.clone();
        tampered.manifest.core.wrapped_file_key = wrapped;
        let mut chain = ProvenanceChain::new();
        chain.append(tampered).unwrap();
        ws.assets.get_mut(&asset_id).unwrap().chain = chain;
        let issued = ws.share_links.len();
        for scope in [ShareScope::Asset(asset_id), ShareScope::Album(album_id)] {
            assert_eq!(
                ws.create_link(scope, HiddenAssets::LeftOut, None, None)
                    .map(|_| ()),
                Err(SharingError::Crypto("asset file key recovery failed"))
            );
        }
        assert_eq!(ws.share_links.len(), issued, "no link is recorded");
    }
}

/// Revocation & expiry: the issuer's record drives the serve-path liveness predicate.
#[test]
fn share_link_revocation_and_expiry() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album_id, _) = imported_asset(&mut ws, b"\xFF\xD8\xFF revoke me");
    let now: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();

    // A future-expiry link is live; a past-expiry link is not (fail-closed on expiry).
    let future = (now + jiff::SignedDuration::from_hours(24)).to_string();
    let live = ws
        .create_link(
            ShareScope::Album(album_id),
            HiddenAssets::LeftOut,
            Some(future),
            None,
        )
        .unwrap();
    assert!(ws.share_link(&live.link_id).unwrap().is_live_at(now));

    let past = (now - jiff::SignedDuration::from_hours(24)).to_string();
    let expired = ws
        .create_link(
            ShareScope::Album(album_id),
            HiddenAssets::LeftOut,
            Some(past),
            None,
        )
        .unwrap();
    assert!(!ws.share_link(&expired.link_id).unwrap().is_live_at(now));

    // Revoke the live link → its record is no longer live and carries a revocation record.
    ws.revoke_link(live.link_id).unwrap();
    let rec = ws.share_link(&live.link_id).unwrap();
    assert!(!rec.is_live_at(now));
    let revoked_at = rec.revocation.as_ref().unwrap().revoked_at.clone();

    // Re-revocation is idempotent; the original timestamp is kept.
    ws.revoke_link(live.link_id).unwrap();
    assert_eq!(
        ws.share_link(&live.link_id)
            .unwrap()
            .revocation
            .as_ref()
            .unwrap()
            .revoked_at,
        revoked_at,
    );

    // Revoking an unknown link is NotFound.
    assert_eq!(
        ws.revoke_link(ShareLinkId(Uuid::now_v7())),
        Err(SharingError::NotFound),
    );
}

/// The record of `publication`, opened with nothing but the URL's fragment.
fn open_record(
    link: &ShareLink,
    publication: &SharePublication,
) -> capsule_core::sharing::ShareReader {
    let fragment = capsule_core::sharing::LinkFragment::from_hex(&link.fragment_hex()).unwrap();
    capsule_core::sharing::ShareReader::open(&publication.metadata_blob, link.opaque_id, fragment)
        .unwrap()
}

/// Open what `publish_link` produced the way a viewer does, with nothing but the URL (and the
/// passphrase): the sealed record, then the scope from the record or from the wrapped secret,
/// then every covered asset's ciphertext as the server would serve it. Returns each asset's
/// decrypted plaintext keyed by asset id.
fn open_as_viewer(
    ws: &Workspace,
    link: &ShareLink,
    publication: &SharePublication,
    passphrase: Option<&str>,
) -> Vec<(Uuid, Vec<u8>)> {
    let reader = open_record(link, publication);
    let record = reader.record();
    assert_eq!(record.expires_at, link.expires_at);
    assert_eq!(
        reader.needs_passphrase(),
        publication.wrapped_secret.is_some(),
        "the scope travels in exactly one place"
    );
    let share = reader
        .unlock(publication.wrapped_secret.as_deref(), passphrase)
        .expect("the scope opens");

    record
        .assets
        .iter()
        .map(|asset| {
            let served = ws
                .upload_bundle(&asset.asset_id)
                .unwrap()
                .original
                .to_vec()
                .unwrap();
            assert_eq!(
                capsule_core::crypto::hash::hash_bytes(&served),
                asset.content_hash,
                "the record names the original the push uploads"
            );
            assert!(publication.serves.contains(&asset.content_hash));
            let plaintext = share.decrypt(&asset.asset_id, &served).unwrap();
            (asset.asset_id, plaintext)
        })
        .collect()
}

/// #622: an album link published from the workspace opens with the URL alone and decrypts
/// every covered asset — one derived import written before an epoch rotation, one written
/// after it, and one adopted guest drop in `wrapped` mode — and leaves out an asset in trash.
#[test]
fn a_published_album_link_opens_every_covered_asset() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album_id, adopted, _) = adopted_drop(&mut ws, b"\xFF\xD8\xFF guest photo");

    let src = TempDir::new().unwrap();
    let import = |ws: &mut Workspace, name: &str, bytes: &[u8]| {
        let path = src.path().join(name);
        fs::write(&path, bytes).unwrap();
        ws.import_asset(album_id, &path).unwrap()
    };
    let before = import(&mut ws, "before.jpg", b"\xFF\xD8\xFF before rotation");
    ws.rotate_epoch(album_id, &FeedRecords::default()).unwrap();
    let after = import(&mut ws, "after.jpg", b"\xFF\xD8\xFF after rotation");
    let trashed = import(&mut ws, "trashed.jpg", b"\xFF\xD8\xFF in trash");
    ws.soft_delete(&trashed, 30).unwrap();

    let expiry = "2100-01-01T00:00:00Z".to_owned();
    let link = ws
        .create_link(
            ShareScope::Album(album_id),
            HiddenAssets::LeftOut,
            Some(expiry),
            None,
        )
        .unwrap();
    let publication = ws.publish_link(&link, ExportPrivacy::default()).unwrap();
    assert_eq!(
        publication.wrapped_secret, None,
        "no passphrase, no wrapped secret"
    );
    assert_eq!(
        publication.serves[0], publication.metadata_hash,
        "the record leads the serves set"
    );
    assert_eq!(
        publication.metadata_hash,
        capsule_core::crypto::hash::hash_bytes(&publication.metadata_blob)
    );

    let mut expected = vec![
        (adopted, b"\xFF\xD8\xFF guest photo".to_vec()),
        (before, b"\xFF\xD8\xFF before rotation".to_vec()),
        (after, b"\xFF\xD8\xFF after rotation".to_vec()),
    ];
    expected.sort_by_key(|(id, _)| *id);
    assert_eq!(open_as_viewer(&ws, &link, &publication, None), expected);
    assert_eq!(publication.serves.len(), 1 + expected.len());

    let records = ws
        .shared_assets(
            ShareScope::Album(album_id),
            HiddenAssets::LeftOut,
            ExportPrivacy::default(),
        )
        .unwrap();
    let guest = records.iter().find(|a| a.asset_id == adopted).unwrap();
    assert_eq!(guest.key_epoch, 0, "a guest's key came from no album key");
    let epochs: Vec<u32> = [before, after]
        .iter()
        .map(|id| {
            records
                .iter()
                .find(|a| a.asset_id == *id)
                .unwrap()
                .key_epoch
        })
        .collect();
    assert_ne!(epochs[0], epochs[1], "each asset keeps its own epoch");
}

/// #622: an asset link behind a passphrase carries its scope only in the wrapped secret, and
/// opens an adopted drop like any other asset.
#[test]
fn a_published_asset_link_opens_behind_its_passphrase() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let plaintext = b"\xFF\xD8\xFF a single adopted photo";
    let (_, asset_id, _) = adopted_drop(&mut ws, plaintext);

    let link = ws
        .create_link(
            ShareScope::Asset(asset_id),
            HiddenAssets::LeftOut,
            None,
            Some("hunter2"),
        )
        .unwrap();
    let publication = ws.publish_link(&link, ExportPrivacy::default()).unwrap();
    assert!(publication.wrapped_secret.is_some());
    assert_eq!(publication.serves.len(), 2);

    assert_eq!(
        open_as_viewer(&ws, &link, &publication, Some("hunter2")),
        vec![(asset_id, plaintext.to_vec())]
    );
}

/// An asset in trash cannot be shared on its own, and a scope the workspace does not manage
/// publishes nothing.
#[test]
fn publishing_refuses_a_trashed_asset_and_an_unknown_scope() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (_, asset_id) = imported_asset(&mut ws, b"\xFF\xD8\xFF trash me");
    ws.soft_delete(&asset_id, 30).unwrap();
    assert_eq!(
        ws.shared_assets(
            ShareScope::Asset(asset_id),
            HiddenAssets::LeftOut,
            ExportPrivacy::default()
        ),
        Err(SharingError::ScopeUnavailable)
    );
    assert_eq!(
        ws.shared_assets(
            ShareScope::Album(Uuid::now_v7()),
            HiddenAssets::LeftOut,
            ExportPrivacy::default()
        ),
        Err(SharingError::ScopeUnavailable)
    );
    assert_eq!(
        ws.shared_assets(
            ShareScope::Asset(Uuid::now_v7()),
            HiddenAssets::LeftOut,
            ExportPrivacy::default()
        ),
        Err(SharingError::ScopeUnavailable)
    );
}

const SERIAL: &str = "SN-0042-SECRET";
const FACE: &str = "Alice Example";

/// An imported asset whose sidecar carries a value for every row of the privacy table: the
/// importing device and session ids (from the import itself), a camera serial, a
/// full-precision user location, a caption stamped by this device, and a named face.
fn asset_with_every_stripped_field(ws: &mut Workspace) -> (Uuid, Uuid) {
    let (album_id, asset_id) = imported_asset(ws, b"\xFF\xD8\xFF a private photo");
    ws.set_location(
        &asset_id,
        48.858_370,
        2.294_481,
        capsule_core::domain::GpsDatum::Wgs84,
    )
    .unwrap();
    ws.set_caption(&asset_id, "at the tower").unwrap();
    let region = ws
        .add_region(
            &asset_id,
            capsule_core::sidecar::RegionShape::Rect {
                x: 0.1,
                y: 0.1,
                w: 0.2,
                h: 0.3,
            },
        )
        .unwrap();
    ws.add_region_label(&asset_id, &region, FACE).unwrap();
    ws.assets.get_mut(&asset_id).unwrap().sidecar.camera_id =
        Some(capsule_core::sidecar::CameraId {
            model: "Example X100".into(),
            serial: SERIAL.into(),
            unknown: Default::default(),
        });
    (album_id, asset_id)
}

/// Open `publication` as a share recipient and decode the one export sidecar it carries.
fn recipient_sidecar(
    link: &ShareLink,
    publication: &SharePublication,
) -> capsule_core::sidecar::SidecarV1 {
    let reader = open_record(link, publication);
    let record = reader.record();
    assert_eq!(record.assets.len(), 1);
    record.assets[0]
        .exported_sidecar()
        .unwrap()
        .expect("every shared asset carries its export sidecar")
}

/// Whether `bytes` carries `id` in either of the forms a UUID serializes to.
fn carries_id(bytes: &[u8], id: Uuid) -> bool {
    let text = id.hyphenated().to_string();
    let forms: [&[u8]; 2] = [id.as_bytes(), text.as_bytes()];
    forms
        .iter()
        .any(|form| bytes.windows(form.len()).any(|w| w == *form))
}

/// Whether `bytes` contains `needle`.
fn carries_text(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// #432: a share issued through the workspace carries no field of the privacy table: the
/// recipient-opened sidecar has no device, session or camera serial, no named face, and only a
/// rounded location, while the library's own sidecar keeps every one of them.
#[test]
fn a_published_link_carries_no_stripped_field_and_leaves_the_library_sidecar_intact() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (_, asset_id) = asset_with_every_stripped_field(&mut ws);
    let library = ws.asset(&asset_id).unwrap().sidecar.clone();
    let library_bytes = library.to_canonical_vec();
    assert_ne!(library.device_id, Uuid::nil());
    assert_ne!(library.session_id, Uuid::nil());

    let link = ws
        .create_link(
            ShareScope::Asset(asset_id),
            HiddenAssets::LeftOut,
            None,
            None,
        )
        .unwrap();
    let publication = ws.publish_link(&link, ExportPrivacy::default()).unwrap();
    let seen = recipient_sidecar(&link, &publication);
    let seen_bytes = seen.to_canonical_vec();

    for id in [library.device_id, library.session_id, ws.device_id()] {
        assert!(
            !carries_id(&seen_bytes, id),
            "{id} does not reach the recipient"
        );
    }
    assert!(!carries_text(&seen_bytes, SERIAL), "no camera serial");
    assert!(!carries_text(&seen_bytes, FACE), "no personal contact tag");
    assert!(seen.regions.is_empty());
    let location = seen
        .effective_gps()
        .expect("the location is rounded, not removed");
    let kept = library.effective_gps().unwrap();
    assert_ne!((location.lat, location.lon), (kept.lat, kept.lon));
    assert_eq!(
        (location.lat, location.lon),
        (48.860_110_616_484_555, 2.296_488_750_026_385_5),
        "the centre of its cell on the export grid"
    );
    assert_eq!(
        seen.caption.current.as_ref().map(|c| c.value.as_str()),
        Some("at the tower"),
        "what may cross the boundary still does"
    );
    assert_eq!(
        seen.camera_id.as_ref().map(|c| c.model.as_str()),
        Some("Example X100")
    );

    // The library keeps every stripped field: the strip worked on a copy.
    let after = &ws.asset(&asset_id).unwrap().sidecar;
    assert_eq!(after.to_canonical_vec(), library_bytes);
    assert!(carries_text(&library_bytes, SERIAL));
    assert!(carries_text(&library_bytes, FACE));
}

/// #432: the retention opt-in is a per-export value: an issuer that opts in for one link hands
/// that recipient the full values, and the next link it issues without one is stripped again.
#[test]
fn the_retention_opt_in_applies_to_one_link_only() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (_, asset_id) = asset_with_every_stripped_field(&mut ws);
    let library = ws.asset(&asset_id).unwrap().sidecar.clone();
    assert!(library.source_times.is_some());

    let kept = ws
        .create_link(
            ShareScope::Asset(asset_id),
            HiddenAssets::LeftOut,
            None,
            None,
        )
        .unwrap();
    let publication = ws.publish_link(&kept, ExportPrivacy::RETAIN_ALL).unwrap();
    let seen = recipient_sidecar(&kept, &publication);
    let mut expected = library.clone();
    expected.unknown.clear();
    if expected != library {
        expected.signature = None;
    }
    assert_eq!(seen, expected, "every opted-in row reaches the recipient");

    let strict = ws
        .create_link(
            ShareScope::Asset(asset_id),
            HiddenAssets::LeftOut,
            None,
            None,
        )
        .unwrap();
    let publication = ws.publish_link(&strict, ExportPrivacy::default()).unwrap();
    let seen = recipient_sidecar(&strict, &publication);
    assert_eq!(seen.device_id, Uuid::nil(), "the opt-in was not stored");
    assert_eq!(seen.source_times, None);
    assert!(seen.regions.is_empty());
}

/// A scope the workspace does not manage cannot be shared.
#[test]
fn share_link_unknown_scope_is_unavailable() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    assert_eq!(
        ws.create_link(
            ShareScope::Album(Uuid::now_v7()),
            HiddenAssets::LeftOut,
            None,
            None
        )
        .unwrap_err(),
        SharingError::ScopeUnavailable,
    );
    assert_eq!(
        ws.create_link(
            ShareScope::Asset(Uuid::now_v7()),
            HiddenAssets::LeftOut,
            None,
            None
        )
        .unwrap_err(),
        SharingError::ScopeUnavailable,
    );
}

#[test]
fn a_link_tells_beforehand_that_it_gives_out_a_hidden_photo() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album, asset) = imported_asset(&mut ws, b"\xFF\xD8\xFF hide me");
    let scopes = [ShareScope::Album(album), ShareScope::Asset(asset)];
    assert!(
        !scopes
            .iter()
            .any(|&scope| ws.shares_hidden(scope, HiddenAssets::Included))
    );
    ws.set_hidden(&asset, true).unwrap();
    assert!(
        scopes
            .iter()
            .all(|&scope| ws.shares_hidden(scope, HiddenAssets::Included))
    );
    // So does a link to a file that is attached to the hidden photo.
    let path = lib.path().with_extension("edit.jpg");
    fs::write(&path, b"\xFF\xD8\xFF an edit").unwrap();
    let file = ws.import_asset(album, &path).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(!ws.shares_hidden(ShareScope::Asset(file), HiddenAssets::LeftOut));
    ws.set_attachment(&file, Some(asset)).unwrap();
    assert!(
        !ws.is_hidden(&file) && ws.shares_hidden(ShareScope::Asset(file), HiddenAssets::LeftOut)
    );
    ws.soft_delete(&file, 30).unwrap();
    // A link covers nothing in the trash.
    ws.soft_delete(&asset, 30).unwrap();
    assert!(
        !scopes
            .iter()
            .any(|&scope| ws.shares_hidden(scope, HiddenAssets::Included))
    );
}

/// #2126: a link to an album carries neither the key nor the address of a hidden photo, unless the
/// issuer asked for it for this one link.
#[test]
fn an_album_link_leaves_hidden_photos_out_unless_asked() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album, shown) = imported_asset(&mut ws, b"\xFF\xD8\xFF shown");
    let src = TempDir::new().unwrap();
    let mut import = |name: &str, bytes: &[u8]| {
        let path = src.path().join(name);
        fs::write(&path, bytes).unwrap();
        ws.import_asset(album, &path).unwrap()
    };
    let hidden = import("hidden.jpg", b"\xFF\xD8\xFF hidden");
    let file = import("file.jpg", b"\xFF\xD8\xFF attached to the hidden one");
    let raw = import("hidden.arw", b"the RAW of the hidden one, without the mark");
    ws.set_attachment(&file, Some(hidden)).unwrap();
    let stack_id = Uuid::now_v7();
    for id in [hidden, raw] {
        let membership = capsule_core::sidecar::sidecar_v1::StackMembership {
            stack_id,
            stack_type: capsule_core::domain::StackType::RawJpeg,
            role: capsule_core::sidecar::sidecar_v1::StackRole::Member,
            member_index: None,
            unknown: Default::default(),
        };
        ws.set_stack_membership(&id, Some(membership)).unwrap();
    }
    ws.set_hidden(&hidden, true).unwrap();
    assert_eq!(ws.asset(&raw).unwrap().sidecar.hidden.get(), None);
    let scope = ShareScope::Album(album);

    for (choice, covered, left_out) in [
        (HiddenAssets::LeftOut, vec![shown], 1),
        (HiddenAssets::Included, vec![shown, hidden, file, raw], 0),
    ] {
        assert_eq!(ws.hidden_left_out(scope, choice), Ok(left_out));
        assert_eq!(ws.shares_hidden(scope, choice), left_out == 0);
        let link = ws.create_link(scope, choice, None, None).unwrap();
        let material = capsule_core::sharing::open_scope(
            &link.wrapped_scope,
            &link.opaque_id,
            &link.keys.secret,
            None,
        )
        .unwrap();
        let publication = ws.publish_link(&link, ExportPrivacy::default()).unwrap();
        let reader = open_record(&link, &publication);
        let listed: Vec<Uuid> = reader.record().assets.iter().map(|a| a.asset_id).collect();
        assert_eq!(listed.len(), covered.len());
        for asset in [shown, hidden, file, raw] {
            let expected = covered.contains(&asset);
            let address = head_core(&ws, &asset).ciphertext_hash;
            assert_eq!(material.file_key(&asset).is_ok(), expected, "its key");
            assert_eq!(listed.contains(&asset), expected, "its entry");
            assert_eq!(publication.serves.contains(&address), expected, "its bytes");
        }
    }

    assert!(ws.shares_hidden(ShareScope::Asset(raw), HiddenAssets::LeftOut));

    // A hidden photo that is named by its id is shared.
    let one = ShareScope::Asset(hidden);
    assert_eq!(ws.hidden_left_out(one, HiddenAssets::LeftOut), Ok(0));
    let link = ws
        .create_link(one, HiddenAssets::LeftOut, None, None)
        .unwrap();
    let publication = ws.publish_link(&link, ExportPrivacy::default()).unwrap();
    assert_eq!(open_as_viewer(&ws, &link, &publication, None).len(), 1);
}

/// #2164: what a link names is told apart from what it names of a hidden photo, for a link made
/// before the photo was hidden, and with the whole stack and the files attached to it.
#[test]
fn the_addresses_of_hidden_photos_are_those_an_earlier_link_names() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (album, shown) = imported_asset(&mut ws, b"\xFF\xD8\xFF shown");
    let src = TempDir::new().unwrap();
    let mut import = |name: &str| {
        let path = src.path().join(name);
        fs::write(&path, name).unwrap();
        ws.import_asset(album, &path).unwrap()
    };
    let (photo, raw, file) = (import("a.jpg"), import("a.arw"), import("a.dop"));
    let other = import("b.jpg");
    ws.set_attachment(&file, Some(photo)).unwrap();
    let stack_id = Uuid::now_v7();
    for id in [photo, raw] {
        let membership = capsule_core::sidecar::sidecar_v1::StackMembership {
            stack_id,
            stack_type: capsule_core::domain::StackType::RawJpeg,
            role: capsule_core::sidecar::sidecar_v1::StackRole::Member,
            member_index: None,
            unknown: Default::default(),
        };
        ws.set_stack_membership(&id, Some(membership)).unwrap();
    }
    let scope = ShareScope::Album(album);
    let link = ws
        .create_link(scope, HiddenAssets::LeftOut, None, None)
        .unwrap();
    let publication = ws.publish_link(&link, ExportPrivacy::default()).unwrap();
    assert!(ws.hidden_files(None).is_empty(), "nothing is hidden yet");

    ws.set_hidden(&photo, true).unwrap();
    ws.set_hidden(&other, true).unwrap();
    // What the link gives out of them, as the asset and what it counts as.
    let given_out = |ws: &Workspace, photos: Option<&[Uuid]>| {
        let hidden = ws.hidden_files(photos);
        let named = publication.serves.iter().filter_map(|at| hidden.get(at));
        named.flatten().map(|(a, b)| (*a, *b)).collect::<Vec<_>>()
    };
    let sorted = |mut pairs: Vec<(Uuid, Uuid)>| {
        pairs.sort_unstable();
        pairs
    };
    let stack = vec![(photo, stack_id), (raw, stack_id), (file, stack_id)];
    let everything = [stack.clone(), vec![(other, other)]].concat();
    assert_eq!(sorted(given_out(&ws, None)), sorted(everything.clone()));
    // Any file of the stack stands for all of it, and a photo that is shown for nothing.
    for named in [photo, raw, file] {
        assert_eq!(
            sorted(given_out(&ws, Some(&[named]))),
            sorted(stack.clone())
        );
    }
    assert!(given_out(&ws, Some(&[shown])).is_empty());

    // The link serves a photo in the trash for as long as it can be restored, and no longer.
    ws.soft_delete(&other, 30).unwrap();
    assert_eq!(sorted(given_out(&ws, None)), sorted(everything));
    ws.restore(&other).unwrap();
    ws.soft_delete(&other, 0).unwrap();
    assert_eq!(sorted(given_out(&ws, None)), sorted(stack));
}

/// A photo whose original was replaced has an address for each original. A link made before the
/// replacement names the first, and one made after it the second.
#[test]
fn a_hidden_photo_with_a_replaced_original_has_the_addresses_of_both() {
    use super::super::sync_apply::tests::{adopted_pair, entry, replacement};

    let (mut pair, _) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);
    let first = head_core(&pair.a, &asset).ciphertext_hash;
    let edited = b"\xFF\xD8\xFF the original as edited elsewhere";
    let wire = replacement(&mut pair, edited);
    let head = pair.a.asset(&asset).unwrap().chain.head();
    let plaintext = pair.staging.path().join("edited");
    fs::write(&plaintext, edited).unwrap();
    pair.a
        .adopt_remote_original(entry(album, &wire, head).head(), &plaintext)
        .unwrap();
    let second = head_core(&pair.a, &asset).ciphertext_hash;
    assert_ne!(first, second);

    pair.a.set_hidden(&asset, true).unwrap();
    let hidden = pair.a.hidden_files(None);
    let only = BTreeMap::from([(asset, asset)]);
    assert_eq!(
        hidden,
        BTreeMap::from([(first, only.clone()), (second, only)])
    );
}

/// A photo that was moved to another album is judged by its mark there. The one it left behind stays
/// marked and is nobody's to show again.
#[test]
fn a_hidden_photo_that_moved_is_judged_where_it_went() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let (_, asset) = imported_asset(&mut ws, b"\xFF\xD8\xFF moves");
    let address = head_core(&ws, &asset).ciphertext_hash;
    ws.set_hidden(&asset, true).unwrap();
    let to = ws.create_album("Elsewhere").unwrap();
    let moved = ws.move_to_album(&asset, to).unwrap().asset_id;

    let hidden = ws.hidden_files(None);
    assert_eq!(hidden.len(), 1, "one photo has one address in every album");
    assert!(hidden[&address].keys().eq([&moved]));
    ws.set_hidden(&moved, false).unwrap();
    assert!(ws.hidden_files(None).is_empty());
}
