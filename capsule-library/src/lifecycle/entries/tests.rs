//! One photo in several albums.

use std::fs;

use capsule_core::crypto::encryption::{BlobHeader, HEADER_LEN, decrypt_asset_vec};
use capsule_core::crypto::provenance::{Action, DerivativeManifest, KeyMode};
use capsule_core::domain::StackType;
use capsule_core::sidecar::RegionShape;
use capsule_core::sidecar::sidecar_v1::{StackMembership, StackRole};
use tempfile::TempDir;

use super::*;
use crate::lifecycle::derivatives::tests::jpeg;
use crate::lifecycle::drops::tests::{adopt_avif, import_avif, was_decoded};
use crate::lifecycle::sync_apply::Adoption;
use crate::lifecycle::sync_apply::tests::{adopted_pair, entry, head_wire};
use crate::lifecycle::{FAST_PARAMS, FeedRecords, fast_workspace};

struct Fixture {
    lib: TempDir,
    _src: TempDir,
    ws: Workspace,
    trip: Uuid,
    family: Uuid,
    asset: Uuid,
}

/// A photo in the album Trip, whose key has been rotated twice before it, beside an album Family
/// at its first epoch.
fn photo() -> Fixture {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let file = src.path().join("harbour.jpg");
    fs::write(&file, jpeg(640, 480, None)).unwrap();
    let mut ws = fast_workspace(lib.path());
    let trip = ws.create_album("Trip").unwrap();
    let family = ws.create_album("Family").unwrap();
    ws.rotate_epoch(trip, &FeedRecords::default()).unwrap();
    ws.rotate_epoch(trip, &FeedRecords::default()).unwrap();
    let asset = ws.import_asset(trip, &file).unwrap();
    Fixture {
        lib,
        _src: src,
        ws,
        trip,
        family,
        asset,
    }
}

fn head(ws: &Workspace, asset: &Uuid) -> ManifestCore {
    let records = ws.asset(asset).unwrap().chain.records().to_vec();
    records.last().unwrap().manifest.core.clone()
}

/// An entry that cannot be written takes back the name it gave the original, and the other stays.
#[test]
fn a_failed_entry_leaves_the_library_as_it_was() {
    use crate::lifecycle::import::{WriteFault, with_write_fault};

    let mut f = photo();
    let files = |lib: &TempDir| -> std::collections::BTreeSet<_> {
        walkdir::WalkDir::new(lib.path().join("media"))
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .collect()
    };
    let before = files(&f.lib);
    with_write_fault(WriteFault::ChainRename, 0, || {
        f.ws.add_to_album(&f.asset, f.family)
    })
    .expect_err("the chain does not land");
    assert_eq!(files(&f.lib), before);
}

/// The second entry names the stored original as it is and opens it with the other album's key,
/// and nothing it signs or seals names the first album.
#[test]
fn a_photo_in_a_second_album_is_the_same_stored_original() {
    let Fixture {
        lib,
        mut ws,
        trip,
        family,
        asset,
        ..
    } = photo();
    let added = ws.add_to_album(&asset, family).unwrap();
    assert!(added.created);
    let first = head(&ws, &asset);
    let second = head(&ws, &added.asset_id);

    assert_ne!(second.file_id, first.file_id);
    assert_eq!(second.album_id, family);
    assert_eq!(second.ciphertext_hash, first.ciphertext_hash);
    assert_eq!(second.key_mode, KeyMode::Wrapped);
    assert_eq!(second.amk_version, AmkVersion(1));
    assert_eq!(second.sealed_epoch, Some(first.amk_version));
    assert_eq!(
        ws.verify(&added.asset_id).unwrap(),
        VerifyOutcome::Accept,
        "the entry verifies as any asset does"
    );

    // The blob the first upload stored is what the second manifest describes and opens.
    let stored = ws.upload_bundle(&asset).unwrap().original.to_vec().unwrap();
    let bundle = ws.upload_bundle(&added.asset_id).unwrap();
    assert_eq!(bundle.original.to_vec().unwrap(), stored);
    BlobHeader::parse(&stored[..HEADER_LEN])
        .unwrap()
        .agrees(&second.described_original())
        .unwrap();
    let key = ws
        .original_file_key(ws.album(&family).unwrap(), &second)
        .unwrap();
    assert_eq!(
        decrypt_asset_vec(&key, &second.stream_id(), &stored).unwrap(),
        ws.read_plaintext(&asset).unwrap()
    );

    // What a member of the second album is given says nothing of the first.
    let sidecar = ws
        .asset(&added.asset_id)
        .unwrap()
        .sidecar
        .to_canonical_vec();
    for given in [&bundle.provenance_blob, &sidecar] {
        for secret in [trip, asset] {
            assert!(!given.windows(16).any(|w| w == secret.as_bytes()));
            let text = secret.to_string();
            assert!(!given.windows(36).any(|w| w == text.as_bytes()));
        }
    }

    let entries = ws.photo_entries(&asset);
    assert_eq!(entries, ws.photo_entries(&added.asset_id));
    assert_eq!(ws.photo_albums(&asset), [trip, family]);
    assert_eq!(ws.one_per_photo(ws.asset_ids()), [asset]);

    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.photo_albums(&asset), [trip, family]);
    assert_eq!(ws.verify(&added.asset_id).unwrap(), VerifyOutcome::Accept);
}

/// Every derivative of an entry is sealed for its own album.
#[test]
fn an_entry_has_derivatives_of_its_own() {
    let Fixture {
        lib: _lib,
        mut ws,
        family,
        asset,
        ..
    } = photo();
    let added = ws.add_to_album(&asset, family).unwrap();
    let first = ws.upload_bundle(&asset).unwrap();
    let second = ws.upload_bundle(&added.asset_id).unwrap();
    assert!(!second.derivatives.is_empty());
    assert_eq!(second.derivatives.len(), first.derivatives.len());
    for blob in &second.derivatives {
        assert!(
            first
                .derivatives
                .iter()
                .all(|other| other.ciphertext_hash != blob.ciphertext_hash)
        );
    }
    for manifest in &second.derivative_manifests {
        let manifest: DerivativeManifest = capsule_core::cbor::from_slice(manifest).unwrap();
        assert_eq!(manifest.core.source_asset_id, added.asset_id);
        assert_eq!(manifest.core.amk_version, Some(AmkVersion(1)));
    }
}

/// An entry starts with what the user wrote, but for the stack, and is then edited alone.
#[test]
fn metadata_starts_the_same_and_is_edited_apart() {
    let Fixture {
        lib: _lib,
        mut ws,
        family,
        asset,
        ..
    } = photo();
    ws.set_caption(&asset, "The harbour").unwrap();
    let stamp = ws.next_stamp(&asset).unwrap();
    ws.append_lifecycle(&asset, Action::MetadataUpdate, None, |s, _| {
        s.rating.set(4, stamp);
    })
    .unwrap();
    ws.tag_add(&asset, "boats").unwrap();
    ws.set_hidden(&asset, true).unwrap();
    let shape = RegionShape::Circle {
        cx: 0.5,
        cy: 0.5,
        r: 0.1,
    };
    let region = ws.add_region(&asset, shape).unwrap();
    ws.add_region_label(&asset, &region, "Mast").unwrap();
    let stack = StackMembership {
        stack_id: Uuid::now_v7(),
        stack_type: capsule_core::domain::StackType::Custom,
        role: StackRole::Primary,
        member_index: None,
        unknown: Default::default(),
    };
    ws.set_stack_membership(&asset, Some(stack)).unwrap();

    let entry = ws.add_to_album(&asset, family).unwrap().asset_id;
    let sidecar = &ws.asset(&entry).unwrap().sidecar;
    assert_eq!(sidecar.caption.get().unwrap(), "The harbour");
    assert_eq!(sidecar.rating.get(), Some(&4));
    assert!(sidecar.tags_user.value().contains("boats"));
    assert_eq!(sidecar.hidden.get(), Some(&true));
    assert_eq!(sidecar.stack_membership.get(), None);
    assert_eq!(sidecar.deepest_write(), 1);
    let regions = ws.regions(&entry);
    assert_eq!(regions.len(), 1);
    assert_ne!(regions[0].0, region);
    assert!(regions[0].1.labels.value().contains("Mast"));

    ws.set_caption(&entry, "Us at the harbour").unwrap();
    assert_eq!(ws.verify(&entry).unwrap(), VerifyOutcome::Accept);
    let caption = |id: &Uuid| {
        ws.asset(id)
            .unwrap()
            .sidecar
            .caption
            .get()
            .cloned()
            .unwrap()
    };
    assert_eq!(caption(&asset), "The harbour");
    assert_eq!(caption(&entry), "Us at the harbour");
}

/// Asking twice makes one entry, and only an entry that is not in the trash counts.
#[test]
fn an_album_has_a_photo_once() {
    let Fixture {
        lib: _lib,
        mut ws,
        trip,
        family,
        asset,
        ..
    } = photo();
    let first = ws.add_to_album(&asset, family).unwrap();
    let again = ws.add_to_album(&asset, family).unwrap();
    assert_eq!(
        again,
        AddedEntry {
            created: false,
            ..first
        }
    );
    // Asked of the new entry, the album it was made from has the photo too.
    assert_eq!(
        ws.add_to_album(&first.asset_id, trip).unwrap().asset_id,
        asset
    );
    ws.soft_delete(&first.asset_id, 30).unwrap();
    assert_eq!(ws.photo_albums(&asset), [trip]);
    let print = ws.create_album("Print").unwrap();
    assert!(matches!(
        ws.add_to_album(&first.asset_id, print),
        Err(LifecycleError::InTrash(id)) if id == first.asset_id
    ));
    assert!(ws.add_to_album(&asset, family).unwrap().created);
}

/// Each entry is deleted alone: purging one, the oldest included, leaves the other's original.
#[test]
fn purging_one_entry_leaves_the_others() {
    let Fixture {
        lib,
        mut ws,
        family,
        asset,
        ..
    } = photo();
    let plaintext = ws.read_plaintext(&asset).unwrap();
    let entry = ws.add_to_album(&asset, family).unwrap().asset_id;
    ws.soft_delete(&asset, 30).unwrap();
    ws.purge(&asset).unwrap();

    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.read_plaintext(&entry).unwrap(), plaintext);
    assert_eq!(ws.verify(&entry).unwrap(), VerifyOutcome::Accept);
    assert_eq!(ws.photo_albums(&entry), [family]);

    // An entry of an entry still names the epoch the original was sealed in.
    let third = ws.create_album("Print").unwrap();
    let third = ws.add_to_album(&entry, third).unwrap().asset_id;
    assert_eq!(head(&ws, &third).sealed_epoch, Some(AmkVersion(3)));
    assert_eq!(ws.verify(&third).unwrap(), VerifyOutcome::Accept);
}

/// The library holds the bytes once where the filesystem can name a file twice.
#[cfg(unix)]
#[test]
fn the_library_stores_the_original_once() {
    use std::os::unix::fs::MetadataExt as _;
    let Fixture {
        lib: _lib,
        mut ws,
        family,
        asset,
        ..
    } = photo();
    let entry = ws.add_to_album(&asset, family).unwrap().asset_id;
    let inode = |id: &Uuid| fs::metadata(ws.original_path(id).unwrap()).unwrap().ino();
    assert_eq!(inode(&asset), inode(&entry));
}

/// An original that is not the signed one any more is not put anywhere else.
#[test]
fn a_changed_original_makes_no_entry() {
    let Fixture {
        lib: _lib,
        mut ws,
        trip,
        family,
        asset,
        ..
    } = photo();
    let mut bytes = ws.read_plaintext(&asset).unwrap();
    bytes[40] ^= 1;
    fs::write(ws.original_path(&asset).unwrap(), bytes).unwrap();
    assert!(matches!(
        ws.add_to_album(&asset, family),
        Err(LifecycleError::CiphertextMismatch(_))
    ));
    fs::remove_file(ws.original_path(&asset).unwrap()).unwrap();
    assert!(matches!(
        ws.add_to_album(&asset, family),
        Err(LifecycleError::OriginalNotHere(_))
    ));
    assert_eq!(ws.photo_albums(&asset), [trip]);
}

/// An entry the server refused, because the album's key moved on, is wrapped again for the new
/// one: the stored original stays as it is.
#[test]
fn a_refused_entry_is_wrapped_again_at_the_new_epoch() {
    let Fixture {
        lib,
        mut ws,
        family,
        asset,
        ..
    } = photo();
    let entry = ws.add_to_album(&asset, family).unwrap().asset_id;
    let before = head(&ws, &entry);
    let epoch = ws.rotate_epoch(family, &FeedRecords::default()).unwrap();
    assert_eq!(ws.reseal_create(&entry).unwrap().to_epoch, epoch);
    let after = head(&ws, &entry);
    assert_eq!(after.amk_version, AmkVersion(epoch));
    assert_eq!(after.ciphertext_hash, before.ciphertext_hash);
    assert_ne!(after.wrapped_file_key, before.wrapped_file_key);
    assert_ne!(after.metadata_blob_hash, before.metadata_blob_hash);

    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.verify(&entry).unwrap(), VerifyOutcome::Accept);
    assert!(!ws.upload_bundle(&entry).unwrap().derivatives.is_empty());
}

/// Another device of the owner that has the photo takes the entry with nothing more to fetch.
#[test]
fn another_device_takes_the_entry_from_the_original_it_has() {
    let (mut pair, _) = adopted_pair();
    let album = pair.a.create_album("Family").unwrap();
    pair.b
        .apply_album_store(&pair.a.album_store_snapshot().unwrap());
    let added = pair.a.add_to_album(&pair.asset, album).unwrap().asset_id;
    let wire = head_wire(&pair.a, added);
    let (outcome, adoption) = pair
        .b
        .adopt_remote_head(entry(album, &wire, None).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Adopted), "{outcome:?}");
    assert_eq!(pair.b.photo_albums(&pair.asset), [pair.album, album]);
    assert_eq!(pair.b.read_plaintext(&added).unwrap(), pair.original);
}

/// A move is an entry in the new album and a signed departure from the old one, which says no
/// more than that the photo left. The stack stays behind, and a move asked for again, or cut off
/// before the departure, ends the same way.
#[test]
fn a_move_leaves_a_signed_departure_that_names_no_album() {
    let Fixture {
        lib: _lib,
        mut ws,
        trip,
        family,
        asset,
        ..
    } = photo();
    ws.set_stack_membership(
        &asset,
        Some(StackMembership {
            stack_id: Uuid::now_v7(),
            stack_type: StackType::Custom,
            role: StackRole::Primary,
            member_index: None,
            unknown: capsule_core::cbor::Unknown::default(),
        }),
    )
    .unwrap();
    // The half of a move a crash can leave.
    let entry = ws.add_to_album(&asset, family).unwrap();

    let moved = ws.move_to_album(&asset, family).unwrap();
    assert_eq!(moved.asset_id, entry.asset_id);
    assert_eq!(ws.photo_albums(&asset), [family]);
    let records = ws.asset(&asset).unwrap().chain.records().to_vec();
    let actions: Vec<Action> = records.iter().map(|r| r.manifest.core.action).collect();
    assert_eq!(
        actions[actions.len() - 2..],
        [Action::MetadataUpdate, Action::Delete]
    );
    let departure = head(&ws, &asset);
    assert_eq!(
        departure.departed,
        Some(capsule_core::sidecar::link(&asset, &entry.asset_id))
    );
    assert_eq!(departure.album_id, trip);
    let signed = departure.signing_bytes();
    for secret in [family, entry.asset_id] {
        assert!(!signed.windows(16).any(|w| w == secret.as_bytes()));
        let text = secret.to_string();
        assert!(!signed.windows(text.len()).any(|w| w == text.as_bytes()));
    }
    for id in [&asset, &entry.asset_id] {
        let sidecar = &ws.asset(id).unwrap().sidecar;
        assert!(sidecar.stack_membership.get().is_none_or(Option::is_none));
    }

    let again = ws.move_to_album(&asset, family).unwrap();
    assert_eq!(
        again,
        MovedEntry {
            asset_id: entry.asset_id,
            created: false,
            trashed: None,
        }
    );
    assert_eq!(
        ws.asset(&asset).unwrap().chain.records().len(),
        records.len()
    );
}

/// What a move left behind is not in the trash a user is shown, until it is the last of the photo.
#[test]
fn a_departed_asset_is_shown_in_the_trash_only_when_it_is_the_last_entry() {
    let Fixture {
        lib: _lib,
        mut ws,
        trip,
        family,
        asset,
        ..
    } = photo();
    let entry = ws.move_to_album(&asset, family).unwrap().asset_id;
    let listed = |ws: &Workspace| {
        let listed = ws.trash_listing();
        listed
            .iter()
            .map(|entry| entry.asset_id)
            .collect::<Vec<_>>()
    };
    assert!(listed(&ws).is_empty());
    assert_eq!(ws.trash().len(), 1, "it expires like any other");
    ws.soft_delete(&entry, 30).unwrap();
    assert_eq!(listed(&ws), [entry]);
    ws.purge(&entry).unwrap();
    assert_eq!(listed(&ws), [asset]);
    ws.restore(&asset).unwrap();
    assert_eq!(ws.photo_albums(&asset), [trip]);
    assert_eq!(head(&ws, &asset).departed, None);
}

/// A move takes write access to the album the photo leaves, also when the other has it already.
#[test]
fn a_move_from_an_album_this_device_cannot_write_to_changes_nothing() {
    let Fixture {
        lib: _lib,
        mut ws,
        trip,
        family,
        asset,
        ..
    } = photo();
    ws.add_to_album(&asset, family).unwrap();
    ws.albums.get_mut(&trip).unwrap().write_tier = None;
    let error = ws.move_to_album(&asset, family).unwrap_err();
    assert!(matches!(error, LifecycleError::AlbumReadOnly(_)), "{error}");
    assert!(!ws.is_trashed(&asset));
}

/// A guest's AVIF is still a guest's in the next album, whether it was added there, moved there or
/// added on from there. The user's own is told from it, though its key is wrapped there too.
#[test]
fn a_guests_avif_reaches_no_platform_decoder_in_another_album() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let [guests, trip, family] =
        ["Guests", "Trip", "Family"].map(|name| ws.create_album(name).unwrap());
    let decoded = !StillFormat::Avif.needs_platform_decoder();

    let photo = adopt_avif(&mut ws, guests);
    let added = ws.add_to_album(&photo, trip).unwrap().asset_id;
    let onward = ws.add_to_album(&added, family).unwrap().asset_id;
    let other = adopt_avif(&mut ws, guests);
    let moved = ws.move_to_album(&other, trip).unwrap().asset_id;
    for entry in [added, onward, moved] {
        assert!(ws.asset(&entry).unwrap().is_from_guest());
        assert_eq!(was_decoded(&ws, &entry), decoded);
        assert_eq!(ws.verify(&entry).unwrap(), VerifyOutcome::Accept);
    }

    let own = import_avif(&mut ws, guests);
    let copy = ws.add_to_album(&own, trip).unwrap().asset_id;
    assert_eq!(head(&ws, &copy).key_mode, KeyMode::Wrapped);
    assert!(!ws.asset(&copy).unwrap().is_from_guest());
    assert!(was_decoded(&ws, &copy));
}

/// The files of an entry are written before its row. An index that refuses the row stops neither the
/// move nor the add, and a second try makes no second entry.
#[test]
fn an_entry_whose_row_is_refused_is_in_its_album_all_the_same() {
    use crate::import::record::tests::{allow_rows, refuse_rows};

    for (is_move, is_mended) in [(true, true), (true, false), (false, true), (false, false)] {
        let case = format!("move: {is_move}, mended: {is_mended}");
        let mut f = photo();
        let put = |ws: &mut Workspace, asset: &Uuid| {
            if is_move {
                ws.move_to_album(asset, f.family)
                    .map(|moved| moved.asset_id)
            } else {
                ws.add_to_album(asset, f.family).map(|added| added.asset_id)
            }
        };
        refuse_rows(&f.ws);
        let entry = put(&mut f.ws, &f.asset).unwrap_or_else(|error| panic!("{case}: {error}"));
        if is_mended {
            allow_rows(&f.ws);
        }
        let again = put(&mut f.ws, &f.asset).unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(again, entry, "{case}");
        if !is_mended {
            allow_rows(&f.ws);
        }
        let albums = if is_move {
            vec![f.family]
        } else {
            vec![f.trip, f.family]
        };
        let check = |ws: &Workspace, when: &str| {
            assert_eq!(ws.asset_ids().len(), 2, "{case}, {when}");
            assert_eq!(ws.photo_albums(&f.asset), albums, "{case}, {when}");
        };
        check(&f.ws, "in the session");
        drop(f.ws);
        let ws = Workspace::open(f.lib.path(), b"passphrase", FAST_PARAMS).unwrap();
        check(&ws, "opened again");
        for id in [f.asset, entry] {
            let row = ws.db().find_by_uuid(&id.to_string()).unwrap().unwrap();
            assert_eq!(row.is_deleted, ws.is_trashed(&id), "{case}");
        }
    }
}
