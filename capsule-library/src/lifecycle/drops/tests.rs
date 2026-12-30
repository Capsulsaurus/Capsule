use capsule_core::crypto::encryption::{StreamId, decrypt_asset_vec};
use capsule_core::crypto::hash;
use jiff::Timestamp;
use tempfile::TempDir;

use super::super::fast_workspace;
use super::*;
use crate::lifecycle::import::{WriteFault, with_write_fault};

/// The full guest-drop path through the `Workspace` — issue an upload link, seal a
/// drop to its Drop Key (the WASM/browser half), stage it, and adopt it into an album.
/// The adopting `create` manifest is `key_mode = wrapped`, self-verifies, and a second
/// member (holding the same AMK) unwraps `wrapped_file_key` and decrypts the unchanged
/// ciphertext. Also covers revocation, the passphrase verifier, and discard.
#[test]
fn upload_link_seal_stage_and_adopt() {
    use capsule_core::crypto::encryption::unseal_file_key;
    use capsule_core::drop::{DropAdopter, UploadLinkIssuer, seal_drop};

    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Guest contributions").unwrap();

    // Provision an upload link with a passphrase abuse gate.
    let caps = LinkCaps {
        max_file_count: Some(10),
        single_use: false,
        ..Default::default()
    };
    let link = UploadLinkIssuer::create_link(&mut ws, caps, Some("open sesame")).unwrap();
    assert_eq!(
        link.drop_pubkey.len(),
        capsule_core::crypto::keys::DEK_PUBLIC_LEN
    );
    assert!(ws.upload_link_created_at(&link.link_id).is_some());
    assert_eq!(
        ws.upload_link_passphrase(&link.link_id),
        link.passphrase.as_ref()
    );
    assert!(link.passphrase.is_some());
    // The link has no expiry, so it is live at any time until it is revoked.
    let any_time = Timestamp::UNIX_EPOCH;
    assert!(ws.upload_link_is_live(&link.link_id, any_time));

    // A guest seals an asset to the link's Drop Key public half (no account, no album key).
    let plaintext = b"\xFF\xD8\xFF a guest-uploaded photo, sealed in the browser";
    let sealed = seal_drop(
        plaintext,
        &link.drop_pubkey,
        link.link_id,
        "image/jpeg",
        None,
    )
    .unwrap();
    let ciphertext = sealed.ciphertext.clone();

    // The server stages it into the owner's inbox; the owner sees it awaiting review.
    let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
    assert_eq!(DropAdopter::list_inbox(&ws).unwrap().len(), 1);

    // The owner adopts it into the album on their trusted device.
    let adopted = DropAdopter::adopt(&mut ws, drop_id, album).unwrap();
    let manifest = &adopted.manifest;
    assert_eq!(manifest.core.key_mode, KeyMode::Wrapped);
    assert!(manifest.core.wrapped_file_key.is_some());
    assert_eq!(manifest.core.album_id, album);
    // The bytes stayed put: the manifest references the drop's ciphertext hash unchanged.
    assert_eq!(manifest.core.ciphertext_hash, hash::hash_bytes(&ciphertext));
    // Adoption emptied the inbox.
    assert!(DropAdopter::list_inbox(&ws).unwrap().is_empty());

    // The drop is now a library asset, registered as an import registers one: its
    // plaintext is readable, it re-verifies from that plaintext through the wrapped key,
    // its chain is the one `create` record handed back, and it has an index row.
    let asset_id = adopted.asset_id();
    assert_eq!(asset_id, manifest.core.file_id);
    assert!(ws.asset_ids().contains(&asset_id));
    assert_eq!(ws.read_plaintext(&asset_id).unwrap(), plaintext);
    assert_eq!(ws.verify(&asset_id).unwrap(), VerifyOutcome::Accept);
    assert_eq!(adopted.record.asset_id, asset_id);
    assert_eq!(adopted.record.manifest, *manifest);
    assert_eq!(adopted.record.prior_provenance_hash, None);
    let state = &ws.assets[&asset_id];
    assert_eq!(state.chain.records(), std::slice::from_ref(&adopted.record));
    assert_eq!(
        ws.sealed_metadata(&asset_id).unwrap(),
        adopted.metadata_blob
    );
    assert_eq!(
        state.ext, "bin",
        "the guest named no file, so the fallback applies"
    );
    assert!(
        ws.db()
            .find_by_uuid(&asset_id.to_string())
            .unwrap()
            .is_some(),
        "the adopted asset has a queryable index row"
    );
    // The handed-back metadata blob is the one the manifest commits to.
    assert_eq!(
        manifest.core.metadata_blob_hash,
        Some(blob_ciphertext_hash(&adopted.metadata_blob))
    );
    // A push bundle builds for it: the regenerated ciphertext is the guest's, byte for byte,
    // and the index tier is the blob and record adoption returned.
    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert_eq!(bundle.original.to_vec().unwrap(), ciphertext);
    assert_eq!(bundle.key_mode, KeyMode::Wrapped);
    assert_eq!(bundle.metadata_blob, adopted.metadata_blob);
    assert_eq!(
        bundle.provenance_blob,
        capsule_core::cbor::to_canonical_vec(&adopted.record).unwrap()
    );
    // Adopting the same drop again is NotFound: the inbox row is gone.
    assert!(matches!(
        DropAdopter::adopt(&mut ws, drop_id, album),
        Err(DropError::NotFound)
    ));

    // A second album member unwraps K under the AMK and decrypts the unchanged ciphertext.
    let epoch = manifest.core.amk_version.0;
    let amk = Amk::from_bytes(ws.album(&album).unwrap().amks[&epoch]);
    let k = unseal_file_key(
        &amk,
        &manifest.core.file_id,
        &manifest.core.wrapped_file_key.as_ref().unwrap().0,
    )
    .unwrap();
    assert_eq!(
        decrypt_asset_vec(&k, &manifest.core.stream_id(), &ciphertext).unwrap(),
        plaintext,
    );

    // Revocation makes the link non-live and refuses further drops.
    UploadLinkIssuer::revoke_link(&mut ws, link.link_id).unwrap();
    assert!(!ws.upload_link_is_live(&link.link_id, any_time));
    let sealed2 = seal_drop(
        b"late drop",
        &link.drop_pubkey,
        link.link_id,
        "image/jpeg",
        None,
    )
    .unwrap();
    assert!(matches!(
        ws.receive_drop(link.link_id, sealed2),
        Err(DropError::LinkRefused(_))
    ));
    // Revoking an unknown link is NotFound; re-revocation is idempotent.
    assert!(matches!(
        UploadLinkIssuer::revoke_link(&mut ws, UploadLinkId([0; 16])),
        Err(DropError::NotFound)
    ));
    UploadLinkIssuer::revoke_link(&mut ws, link.link_id).unwrap();
}

/// An adopted drop is durable library state, not an in-memory record: it survives a
/// close and reopen with its chain, its sealed metadata blob, and a `verify` that
/// regenerates the guest's ciphertext through the wrapped key — and a later metadata edit
/// chains onto the adopting `create` like any other asset's.
#[test]
fn an_adopted_drop_survives_reopen_and_takes_edits() {
    use capsule_core::drop::{DropAdopter, UploadLinkIssuer, seal_drop};

    let lib = TempDir::new().unwrap();
    let plaintext = b"\xFF\xD8\xFF a guest photo that outlives the session";
    let (asset_id, adopted) = {
        let mut ws = fast_workspace(lib.path());
        let album = ws.create_album("Guests").unwrap();
        let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
        let sealed = seal_drop(
            plaintext,
            &link.drop_pubkey,
            link.link_id,
            "image/jpeg",
            Some("Beach.JPG"),
        )
        .unwrap();
        let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
        assert_eq!(
            DropAdopter::list_inbox(&ws).unwrap()[0].filename.as_deref(),
            Some("Beach.JPG"),
            "the owner reads the name the server never saw"
        );
        let adopted = DropAdopter::adopt(&mut ws, drop_id, album).unwrap();
        assert_eq!(ws.assets[&adopted.asset_id()].ext, "jpg");
        (adopted.asset_id(), adopted)
    };

    let mut ws2 = Workspace::open(lib.path(), b"passphrase", super::super::FAST_PARAMS).unwrap();
    let restored = ws2
        .asset(&asset_id)
        .expect("the adopted asset is restored from disk");
    assert_eq!(
        restored.chain.records(),
        std::slice::from_ref(&adopted.record)
    );
    assert_eq!(
        ws2.sealed_metadata(&asset_id).unwrap(),
        adopted.metadata_blob
    );
    assert_eq!(
        restored.sidecar.original_filename.as_deref(),
        Some("Beach.JPG"),
        "the name sealed with the drop is in the signed sidecar"
    );
    assert_eq!(restored.sidecar.source_times, None);
    assert_eq!(ws2.read_plaintext(&asset_id).unwrap(), plaintext);
    assert_eq!(ws2.verify(&asset_id).unwrap(), VerifyOutcome::Accept);

    ws2.tag_add(&asset_id, "guest").unwrap();
    let chain = ws2.asset(&asset_id).unwrap().chain.records();
    assert_eq!(chain.len(), 2);
    assert_eq!(
        chain[1].manifest.core.prior_provenance_hash,
        Some(adopted.record.record_hash())
    );
    assert_eq!(ws2.verify(&asset_id).unwrap(), VerifyOutcome::Accept);
}

/// A tampered head on an adopted asset — a `wrapped_file_key` that no longer opens, or a
/// `wrapped` head stripped of its key — is a `verify` reject, not an error: the unverified
/// key fields never short-circuit `verify_asset` (web-upload.md, "Forged
/// `wrapped_file_key`").
#[test]
fn a_tampered_wrapped_file_key_is_a_verify_reject() {
    use capsule_core::crypto::verify_asset::RejectReason;
    use capsule_core::drop::{DropAdopter, UploadLinkIssuer, seal_drop};

    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Guests").unwrap();
    let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
    let sealed = seal_drop(
        b"a guest photo",
        &link.drop_pubkey,
        link.link_id,
        "image/jpeg",
        None,
    )
    .unwrap();
    let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
    let adopted = DropAdopter::adopt(&mut ws, drop_id, album).unwrap();
    let asset_id = adopted.asset_id();
    assert_eq!(ws.verify(&asset_id).unwrap(), VerifyOutcome::Accept);

    let flipped = |m: &mut capsule_core::crypto::provenance::AssetManifest| {
        let key = m.core.wrapped_file_key.as_mut().unwrap();
        let last = key.0.len() - 1;
        key.0[last] ^= 0x01;
    };
    let stripped = |m: &mut capsule_core::crypto::provenance::AssetManifest| {
        m.core.wrapped_file_key = None;
    };
    // A key that does not open leaves nothing to regenerate, so the content check rejects;
    // a `wrapped` head without a key breaks the structural key-mode coupling first.
    type Tamper<'a> = &'a dyn Fn(&mut capsule_core::crypto::provenance::AssetManifest);
    let tampers: [(Tamper<'_>, _); 2] = [
        (&flipped, RejectReason::CiphertextHashMismatch),
        (&stripped, RejectReason::Structural),
    ];
    for (tamper, reason) in tampers {
        let mut record = adopted.record.clone();
        tamper(&mut record.manifest);
        let mut chain = ProvenanceChain::new();
        chain.append(record).unwrap();
        ws.assets.get_mut(&asset_id).unwrap().chain = chain;
        assert_eq!(
            ws.verify(&asset_id).unwrap(),
            VerifyOutcome::TerminalReject(reason)
        );
    }
}

/// The guest-named extension is admitted only as a short ASCII-alphanumeric suffix.
#[test]
fn adopted_extension_admits_only_a_short_alphanumeric_suffix() {
    assert_eq!(adopted_extension(Some("IMG_0001.JPG")), "jpg");
    assert_eq!(adopted_extension(Some("clip.tar.mp4")), "mp4");
    assert_eq!(adopted_extension(None), "bin");
    assert_eq!(adopted_extension(Some("no-extension")), "bin");
    assert_eq!(adopted_extension(Some("trailing.")), "bin");
    assert_eq!(adopted_extension(Some("evil.jpg/../x")), "bin");
    assert_eq!(adopted_extension(Some("a.j-g")), "bin");
    assert_eq!(adopted_extension(Some("a.abcdefghijklmnopq")), "bin");
    assert_eq!(adopted_extension(Some("a.ünï")), "bin");
}

/// A drop whose staged bytes decrypt but are not the canonical re-encryption of their
/// plaintext — here, a chunk-multiple plaintext sealed with a trailing empty last chunk,
/// which STREAM decryption accepts — is refused before anything is registered, and the
/// drop stays in the inbox; so is a drop whose descriptor misstates `plaintext_size`.
#[test]
fn a_non_canonical_drop_is_refused_and_stays_in_the_inbox() {
    use aead_stream::EncryptorBE32;
    use aes_gcm::Aes256Gcm;
    use aes_gcm::aead::{KeyInit, Payload};
    use capsule_core::crypto::encryption::{HEADER_LEN, PLAINTEXT_CHUNK};
    use capsule_core::crypto::kdf::derive_key32;
    use capsule_core::crypto::keys::ESEED_LEN;
    use capsule_core::crypto::label::Label;
    use capsule_core::drop::{
        DropAdopter, DropRandomness, UploadLinkIssuer, seal_drop_derand, seal_drop_key,
    };

    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Guests").unwrap();
    let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
    let k = [0x42; 32];
    let nonce_prefix = [0x07; 7];
    let randomness = DropRandomness {
        k,
        nonce_prefix,
        eseed: [0x11; ESEED_LEN],
        envelope_nonce: [0x22; 12],
    };
    let seal = |plaintext: &[u8]| {
        seal_drop_derand(
            plaintext,
            &link.drop_pubkey,
            link.link_id,
            "image/jpeg",
            None,
            &randomness,
        )
        .unwrap()
    };
    // The guest itself is the one lying, so the wrap binds what the descriptor now says.
    let rewrap = |sealed: &mut SealedDrop| {
        seal_drop_key(
            &mut sealed.descriptor,
            &link.drop_pubkey,
            link.link_id,
            None,
            &randomness,
        )
        .unwrap();
    };

    // A one-chunk plaintext, re-sealed as a full chunk followed by an empty last chunk.
    let plaintext = vec![0xAB; PLAINTEXT_CHUNK];
    let mut trailing = seal(&plaintext);
    let header = trailing.ciphertext[..HEADER_LEN].to_vec();
    let aead_key = derive_key32(&k, &header[..24], Label::BlobAead);
    let cipher = Aes256Gcm::new(&aead_key.into());
    let sealed = |msg| Payload { msg, aad: &header };
    let mut enc = EncryptorBE32::<Aes256Gcm>::from_aead(cipher, &nonce_prefix.into());
    let mut bytes = header.clone();
    bytes.extend(enc.encrypt_next(sealed(&plaintext)).unwrap());
    bytes.extend(enc.encrypt_last(sealed(&[])).unwrap());
    assert_eq!(
        decrypt_asset_vec(&k, &StreamId::without_epoch(nonce_prefix), &bytes).unwrap(),
        plaintext,
        "STREAM decryption accepts the trailing empty chunk"
    );
    assert_ne!(bytes, trailing.ciphertext);
    trailing.descriptor.ciphertext_hash = hash::hash_bytes(&bytes);
    trailing.ciphertext = bytes;
    rewrap(&mut trailing);

    // A canonical ciphertext whose descriptor overstates the plaintext size.
    let mut misstated = seal(b"a short guest photo");
    misstated.descriptor.plaintext_size += 1;
    rewrap(&mut misstated);

    for sealed in [trailing, misstated] {
        let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
        assert!(matches!(
            DropAdopter::adopt(&mut ws, drop_id, album),
            Err(DropError::Crypto(
                "staged drop is not the canonical encryption of its plaintext"
            ))
        ));
        assert!(
            DropAdopter::list_inbox(&ws)
                .unwrap()
                .iter()
                .any(|p| p.drop_id == drop_id),
            "a refused drop stays adoptable-or-discardable in the inbox"
        );
    }
    assert!(ws.asset_ids().is_empty(), "nothing was registered");
}

/// A rejected drop is discarded — removed from the inbox with no library trace.
#[test]
fn discarded_drop_leaves_no_trace() {
    use capsule_core::drop::{DropAdopter, UploadLinkIssuer, seal_drop};

    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
    let sealed = seal_drop(
        b"unwanted",
        &link.drop_pubkey,
        link.link_id,
        "image/jpeg",
        None,
    )
    .unwrap();
    let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();

    assert_eq!(DropAdopter::list_inbox(&ws).unwrap().len(), 1);
    DropAdopter::discard(&mut ws, drop_id).unwrap();
    assert!(DropAdopter::list_inbox(&ws).unwrap().is_empty());
    // Discarding again (or an unknown drop) is NotFound.
    assert!(matches!(
        DropAdopter::discard(&mut ws, drop_id),
        Err(DropError::NotFound)
    ));
}

/// Another link's sealed key, which a server could return in place of the right one, is not this
/// link's, whatever its label says.
#[test]
fn a_drop_key_opens_only_as_its_own_links() {
    use capsule_core::drop::UploadLinkIssuer;
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
    let other = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
    assert!(ws.drop_keypair(&link.link_id).is_ok());
    assert!(matches!(
        ws.restore_upload_link(
            link.link_id,
            other.sealed_drop_key,
            LinkCaps::default(),
            now_rfc3339(),
            None,
        ),
        Err(DropError::Crypto(_))
    ));
    assert!(ws.drop_keypair(&link.link_id).is_ok(), "nothing replaced");
}

/// A session that did not issue a link opens what arrived through it, from the sealed key the
/// server kept. Before the server kept it, closing the workspace lost the key and every drop with
/// it (#1473).
#[test]
fn a_later_session_adopts_through_a_link_it_restored() {
    use capsule_core::crypto::keys::SealedSecret;
    use capsule_core::drop::{DropAdopter, UploadLinkIssuer, seal_drop};

    let lib = TempDir::new().unwrap();
    let plaintext = b"\xFF\xD8\xFF a photo that arrived while the library was closed";
    let link = {
        let mut ws = fast_workspace(lib.path());
        UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap()
    };
    let sealed = seal_drop(
        plaintext,
        &link.drop_pubkey,
        link.link_id,
        "image/jpeg",
        None,
    )
    .unwrap();
    let kept = SealedSecret::from_bytes(&link.sealed_drop_key.to_bytes()).unwrap();

    let mut ws = Workspace::open(lib.path(), b"passphrase", super::super::FAST_PARAMS).unwrap();
    assert!(matches!(
        ws.receive_drop(link.link_id, sealed.clone()),
        Err(DropError::NotFound)
    ));
    ws.restore_upload_link(link.link_id, kept, link.caps, now_rfc3339(), None)
        .unwrap();
    assert_eq!(
        ws.upload_link_pubkey(&link.link_id),
        Some(link.drop_pubkey.as_slice())
    );
    let album = ws.create_album("Guests").unwrap();
    let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
    let adopted = DropAdopter::adopt(&mut ws, drop_id, album).unwrap();
    assert_eq!(ws.read_plaintext(&adopted.asset_id()).unwrap(), plaintext);
}

/// Every file under `dir`, at any depth, whose bytes contain `needle`.
fn holding(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(holding(&path, needle));
        } else if fs::read(&path)
            .unwrap()
            .windows(needle.len())
            .any(|window| window == needle)
        {
            found.push(path);
        }
    }
    found
}

/// The files in the library's staging directory.
fn staged(ws: &Workspace) -> usize {
    fs::read_dir(ws.root().join(".library").join("staging")).map_or(0, Iterator::count)
}

/// A2: adoption's memory is a few STREAM chunks, whatever the drop's size, and receiving a drop
/// that is read rather than held is as bounded.
#[test]
fn adoption_holds_a_chunk_not_the_drop() {
    use capsule_core::drop::{DropAdopter, UploadLinkIssuer, seal_drop};

    const LEN: usize = 12 << 20;
    const CEILING: usize = 4 << 20;
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Guests").unwrap();
    let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
    let sealed = seal_drop(
        &vec![0x5A; LEN],
        &link.drop_pubkey,
        link.link_id,
        "video/mp4",
        Some("clip.mp4"),
    )
    .unwrap();

    let (adopted, peak) = crate::test_heap::peak_during(|| {
        let drop_id = ws
            .receive_drop_from(
                link.link_id,
                sealed.descriptor,
                &mut sealed.ciphertext.as_slice(),
            )
            .unwrap();
        DropAdopter::adopt(&mut ws, drop_id, album).unwrap()
    });
    assert!(peak < CEILING, "the adoption held {peak} bytes");
    let id = adopted.asset_id();
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
    assert_eq!(
        fs::metadata(ws.original_path(&id).unwrap()).unwrap().len(),
        LEN as u64
    );
    assert_eq!(
        staged(&ws),
        0,
        "the staged ciphertext went with the inbox row"
    );
}

/// An adoption that fails, in the pass or after the original was renamed into place, leaves no
/// plaintext in the library, and the drop is still there to adopt.
#[test]
fn a_failed_adoption_leaves_no_plaintext() {
    use capsule_core::drop::{DropAdopter, UploadLinkIssuer, seal_drop};

    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Guests").unwrap();
    let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
    // Two chunks, the second damaged on disk: the first decrypts and is staged before it fails.
    let needle = b"what only the owner may read";
    let mut plaintext = needle.to_vec();
    plaintext.resize(100_000, 0x5A);
    let sealed = seal_drop(
        &plaintext,
        &link.drop_pubkey,
        link.link_id,
        "video/mp4",
        None,
    )
    .unwrap();

    let damaged = ws.receive_drop(link.link_id, sealed.clone()).unwrap();
    let path = ws.inbox[&damaged].ciphertext.0.clone();
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, bytes).unwrap();
    assert!(matches!(
        DropAdopter::adopt(&mut ws, damaged, album),
        Err(DropError::Crypto(
            "staged drop ciphertext failed to decrypt"
        ))
    ));
    assert_eq!(holding(lib.path(), needle), Vec::<PathBuf>::new());
    DropAdopter::discard(&mut ws, damaged).unwrap();
    assert!(!path.exists());

    let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
    let failed = with_write_fault(WriteFault::ChainRename, 0, || {
        DropAdopter::adopt(&mut ws, drop_id, album)
    });
    assert!(matches!(failed, Err(DropError::Register(_))));
    assert_eq!(holding(lib.path(), needle), Vec::<PathBuf>::new());
    assert!(ws.asset_ids().is_empty());

    let adopted = DropAdopter::adopt(&mut ws, drop_id, album).unwrap();
    assert_eq!(ws.read_plaintext(&adopted.asset_id()).unwrap(), plaintext);
}

/// An AVIF of a picture this high, wide enough that its thumbnail is another file.
fn avif(height: u32) -> Vec<u8> {
    use capsule_core::derivative_format::DerivativeFormat;
    use capsule_core::media::{
        DerivativeTier, RawshiftDecoder, decode_guarded, encode_still_derivatives,
    };

    let picture = crate::lifecycle::derivatives::tests::jpeg(3200, height, None);
    let decoded = decode_guarded(&RawshiftDecoder, &picture, "jpg").unwrap();
    let (tier, format) = (DerivativeTier::Preview, DerivativeFormat::Avif);
    let encoded = encode_still_derivatives(&decoded, &[(tier, format)]).unwrap();
    let bytes = encoded.bytes(tier, format);
    bytes.expect("every build makes AVIF").to_vec()
}

/// Put an AVIF into `album` through an upload link.
pub(in crate::lifecycle) fn adopt_avif(ws: &mut Workspace, album: Uuid) -> Uuid {
    adopt_avif_as(ws, album, "harbour.avif", 64)
}

/// [`adopt_avif`] `height` pixels high, under the `name` the guest gave the file.
fn adopt_avif_as(ws: &mut Workspace, album: Uuid, name: &str, height: u32) -> Uuid {
    use capsule_core::drop::{DropAdopter, UploadLinkIssuer, seal_drop};

    let link = UploadLinkIssuer::create_link(ws, LinkCaps::default(), None).unwrap();
    let (key, name) = (&link.drop_pubkey, Some(name));
    let sealed = seal_drop(&avif(height), key, link.link_id, "image/avif", name).unwrap();
    let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
    DropAdopter::adopt(ws, drop_id, album).unwrap().asset_id()
}

/// Import an AVIF of other bytes into `album` as the user's own.
pub(in crate::lifecycle) fn import_avif(ws: &mut Workspace, album: Uuid) -> Uuid {
    let source = TempDir::new().unwrap();
    let file = source.path().join("harbour.avif");
    std::fs::write(&file, avif(96)).unwrap();
    ws.import_asset(album, &file).unwrap()
}

/// Whether `asset` has a thumbnail. An AVIF offered to the platform's decoder gets one, from that or
/// from the software behind it, so one that has none was not offered.
pub(in crate::lifecycle) fn was_decoded(ws: &Workspace, asset: &Uuid) -> bool {
    use capsule_core::crypto::provenance::DerivativeRole;

    let stored = ws.stored_derivative(asset, DerivativeRole::Thumbnail);
    stored.unwrap().is_some()
}

/// A guest's AVIF is adopted undecoded where the platform's decoder would read it.
#[test]
fn an_adopted_avif_reaches_no_platform_decoder() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Guests").unwrap();
    let guests = adopt_avif(&mut ws, album);
    assert!(ws.asset(&guests).unwrap().is_from_guest());
    assert_eq!(
        was_decoded(&ws, &guests),
        !StillFormat::Avif.needs_platform_decoder()
    );
    let own = import_avif(&mut ws, album);
    assert!(!ws.asset(&own).unwrap().is_from_guest());
    assert!(was_decoded(&ws, &own));
}

/// An export converts a guest's AVIF only where no platform decoder would read it, whatever the guest
/// called it and whatever the plan says. The user's own is converted in every build, and the guest's
/// always leaves as it is.
#[test]
fn an_exported_avif_of_a_guest_reaches_no_platform_decoder() {
    use std::collections::BTreeSet;
    use std::ops::ControlFlow;

    use capsule_core::media::RenditionFormat;

    use crate::export::{
        Container, ExportOptions, Kind, OriginalsHere, Plan, RefusalReason, Role, Selection,
    };
    use crate::lifecycle::Places;
    use crate::places::Languages;

    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Guests").unwrap();
    let named = adopt_avif(&mut ws, album);
    // Of other bytes, because a file that is there twice is written once.
    let misnamed = adopt_avif_as(&mut ws, album, "harbour.jpg", 80);
    let own = import_avif(&mut ws, album);
    let languages = Languages::new(["en"]).unwrap();
    let out = TempDir::new().unwrap();
    let plan = |kind: Kind, to: &str| {
        let mut options = ExportOptions::share(Selection::Library);
        options.kind = kind;
        options.container = Container::Folder;
        let places = Places {
            finder: &(),
            languages: &languages,
        };
        ws.plan_export(options, out.path().join(to), places)
            .unwrap()
    };
    let run = |plan: &Plan| {
        let go_on = &mut |_: crate::export::Event<'_>| ControlFlow::Continue(());
        ws.export(plan, &mut OriginalsHere, go_on).unwrap()
    };
    let guests = BTreeSet::from([named, misnamed]);
    let withheld = StillFormat::Avif.needs_platform_decoder();
    let left_out = if withheld { guests } else { BTreeSet::new() };

    for (kind, to) in [(Kind::Jpeg, "jpeg"), (Kind::Png, "png"), (Kind::Jxl, "jxl")] {
        // Only a build with `media-linked-codecs` writes JPEG XL.
        let jxl = RenditionFormat::Jxl { quality: 90 };
        if kind == Kind::Jxl && !jxl.is_available() {
            continue;
        }
        let planned = plan(kind, to);
        assert!(planned.entries().any(|entry| entry.asset == own));
        let report = run(&planned);
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(report.files, 3 - left_out.len());
        let refused = report.refused.iter();
        assert!(
            refused
                .clone()
                .all(|r| r.reason == RefusalReason::FromGuest)
        );
        assert_eq!(refused.map(|r| r.asset).collect::<BTreeSet<_>>(), left_out);
    }

    let originals = plan(Kind::Original, "original");
    let report = run(&originals);
    assert!(report.is_complete());
    assert_eq!(report.files, 3);

    // A plan that asks for the guest's files all the same, as one of an older version can.
    let mut older = plan(Kind::Original, "older");
    older.options.kind = Kind::Png;
    for entry in older.parts.iter_mut().flat_map(|part| &mut part.entries) {
        entry.role = Role::Rendition;
    }
    let report = run(&older);
    assert_eq!(report.files, 3 - left_out.len());
    let reason = RefusalReason::FromGuest.to_string();
    assert!(report.failed.iter().all(|f| f.reason == reason));
    let failed: BTreeSet<_> = report.failed.iter().map(|f| f.asset).collect();
    assert_eq!(failed, left_out);
}
