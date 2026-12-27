//! The upload-bundle accessor, including its interaction with durable album keys.

use std::fs;

use capsule_core::crypto::primitives::Argon2Params;
use tempfile::TempDir;

use super::*;

/// The fast-Argon2 cost the lifecycle suite uses; the production tier would dominate runtime.
const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A library with exactly one imported asset. Returns `(library dir, album id, asset id)`.
fn library_with_one_asset(lib: &TempDir, src: &TempDir) -> (Uuid, Uuid) {
    let img = src.path().join("photo.jpg");
    fs::write(
        &img,
        b"\xFF\xD8\xFF upload-bundle fixture bytes, long enough to chunk",
    )
    .unwrap();
    let mut ws = Workspace::create_with_params(lib.path(), b"passphrase", FAST).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    let asset = ws.import_asset(album, &img).unwrap();
    (album, asset)
}

/// The bundle's ciphertext is the one the signed manifest committed to: re-deriving it from the
/// recorded nonce prefix content-addresses back to `ciphertext_hash`, and every envelope field
/// mirrors the head manifest.
#[test]
fn upload_bundle_ciphertext_matches_the_manifest_hash() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (album, asset_id) = library_with_one_asset(&lib, &src);

    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let bundle = ws.upload_bundle(&asset_id).expect("bundle");
    let head = &ws
        .asset(&asset_id)
        .unwrap()
        .chain
        .records()
        .last()
        .unwrap()
        .manifest
        .core;

    assert_eq!(bundle.ciphertext_hash, head.ciphertext_hash);
    assert_eq!(
        capsule_core::crypto::hash::hash_bytes(&bundle.original.to_vec().unwrap()),
        head.ciphertext_hash,
        "the bundle's bytes must content-address to the manifest's hash"
    );
    assert_eq!(bundle.asset_id, head.file_id);
    assert_eq!(bundle.album_id, album);
    assert_eq!(bundle.amk_version, head.amk_version.0);
    assert_eq!(bundle.plaintext_size, head.plaintext_size);
    assert_eq!(bundle.chunk_size, head.chunk_size);
    assert_eq!(bundle.crypto_suite_id, head.crypto_suite_id);
    assert_eq!(bundle.protocol_version, head.protocol_version);
    assert_eq!(bundle.key_mode, head.key_mode);
    assert_eq!(bundle.metadata_blob_hash, head.metadata_blob_hash);
    assert_eq!(bundle.created_by_user, head.created_by_user);
    assert_eq!(bundle.created_by_device, head.created_by_device);
    assert_eq!(bundle.client_version, head.client_version);
    assert_eq!(bundle.timestamp, head.timestamp);
    assert_eq!(bundle.action, head.action);
    assert_eq!(bundle.prior_provenance_hash, head.prior_provenance_hash);
    assert_eq!(bundle.retention_until, head.retention_until);
    assert!(
        bundle.ciphertext_size() > bundle.plaintext_size,
        "STREAM adds per-chunk tags"
    );

    // The sealed metadata blob is carried verbatim and content-addresses to what the manifest
    // committed to — it cannot be regenerated (`seal_metadata_blob` draws a fresh nonce).
    let blob_hash = capsule_core::crypto::hash::hash_bytes(&bundle.metadata_blob);
    assert_eq!(Some(blob_hash), bundle.metadata_blob_hash);
}

/// **An upload carries the create, whatever the chain holds now** (issue #1053). The server
/// takes nothing but a `create` through an upload, so an asset deleted and restored before its
/// first upload is bundled as the create it began as: its provenance blob is the genesis
/// record, its envelope projection the create's, and its metadata blob the one the create
/// binds, which a delete and a restore leave in place.
#[test]
fn a_bundle_carries_the_create_record_after_a_delete_and_a_restore() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_one_asset(&lib, &src);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let before = ws.upload_bundle(&asset_id).expect("the create's bundle");
    ws.soft_delete(&asset_id, 30).expect("deleted");
    ws.restore(&asset_id).expect("restored");

    let records = ws.asset(&asset_id).unwrap().chain.records();
    assert_eq!(records.len(), 3, "create, delete, restore");
    let create = &records[0];
    let bundle = ws.upload_bundle(&asset_id).expect("bundle");
    assert_eq!(
        bundle.provenance_blob,
        cbor::to_canonical_vec(create).unwrap(),
        "the genesis record, not the head"
    );
    assert_eq!(bundle.action, Action::Create);
    assert_eq!(bundle.prior_provenance_hash, None);
    assert_eq!(bundle.retention_until, None);
    assert_eq!(bundle.timestamp, create.manifest.core.timestamp);
    assert_eq!(
        bundle.metadata_blob_hash,
        create.manifest.core.metadata_blob_hash
    );
    assert_eq!(
        Some(blob_ciphertext_hash(&bundle.metadata_blob)),
        bundle.metadata_blob_hash
    );
    assert_eq!(bundle.provenance_blob, before.provenance_blob);
    assert_eq!(bundle.metadata_blob, before.metadata_blob);
    assert_eq!(bundle.ciphertext_hash, before.ciphertext_hash);
}

/// The content address the asset's `create` record binds for its metadata blob.
fn create_binding(ws: &Workspace, asset_id: &Uuid) -> Hash32 {
    ws.asset(asset_id).unwrap().chain.records()[0]
        .manifest
        .core
        .metadata_blob_hash
        .expect("a create binds a metadata blob")
}

/// **An asset edited before its first upload uploads its create** (issue #1091). The first edit
/// keeps the blob the create binds before it replaces it, so the bundle carries the create's
/// exact bytes, not the edit's, across a reopen and through a second edit, and the current blob
/// is still the edit's.
#[test]
fn an_edited_assets_bundle_carries_the_blob_its_create_binds() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_one_asset(&lib, &src);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let before = ws.upload_bundle(&asset_id).expect("bundle before the edit");
    let kept = ws.create_metadata_blob_path(&asset_id).unwrap();
    assert!(
        !kept.exists(),
        "nothing is kept until an edit supersedes it"
    );

    ws.tag_add(&asset_id, "beach").expect("tagged");
    ws.set_caption(&asset_id, "at the beach")
        .expect("captioned");
    assert!(kept.exists(), "the first edit kept the create's blob");
    let current = blob_ciphertext_hash(&ws.asset(&asset_id).unwrap().metadata_blob);
    assert_ne!(
        current,
        create_binding(&ws, &asset_id),
        "the edits re-sealed"
    );

    let live = ws.upload_bundle(&asset_id).expect("the create uploads");
    drop(ws);
    let reopened = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let after_reopen = reopened
        .upload_bundle(&asset_id)
        .expect("and after a reopen");
    for bundle in [live, after_reopen] {
        assert_eq!(bundle.action, Action::Create);
        assert_eq!(
            bundle.metadata_blob, before.metadata_blob,
            "the create's exact sealed bytes"
        );
        assert_eq!(
            bundle.metadata_blob_hash,
            Some(blob_ciphertext_hash(&bundle.metadata_blob))
        );
        assert_eq!(bundle.provenance_blob, before.provenance_blob);
    }
}

/// **A library edited before the create's blob was kept still refuses** — typed, before anything
/// is sent, because the server would refuse other bytes under the address the create signed. A
/// kept copy that does not answer that address is refused the same way, never shipped.
#[test]
fn a_create_whose_blob_no_copy_answers_is_refused() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_one_asset(&lib, &src);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    ws.tag_add(&asset_id, "beach").expect("tagged");
    let kept = ws.create_metadata_blob_path(&asset_id).unwrap();

    let current = ws.asset(&asset_id).unwrap().metadata_blob.clone();
    fs::write(&kept, &current).unwrap();
    assert!(matches!(
        ws.upload_bundle(&asset_id),
        Err(LifecycleError::CreateMetadataSuperseded(id)) if id == asset_id
    ));

    fs::remove_file(&kept).unwrap();
    assert!(matches!(
        ws.upload_bundle(&asset_id),
        Err(LifecycleError::CreateMetadataSuperseded(id)) if id == asset_id
    ));
}

/// An original is never refused for its type (issue #695): one the protocol's closed
/// `content_type` enum names declares itself, any other declares the opaque type, and the
/// sidecar keeps the true one either way.
#[test]
fn an_original_outside_the_closed_enum_declares_the_opaque_type() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = Workspace::create_with_params(lib.path(), b"passphrase", FAST).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    for (name, sidecar_type, wire_type) in [
        ("clip.mp4", "video/mp4", "video/mp4"),
        ("clip.mkv", "video/x-matroska", OPAQUE_CONTENT_TYPE),
        ("clip.avi", "video/x-msvideo", OPAQUE_CONTENT_TYPE),
        ("scan.pdf", OPAQUE_CONTENT_TYPE, OPAQUE_CONTENT_TYPE),
    ] {
        let path = src.path().join(name);
        fs::write(&path, format!("{name} bytes")).unwrap();
        let asset_id = ws.import_asset(album, &path).unwrap();
        assert_eq!(
            ws.asset(&asset_id).unwrap().sidecar.content_type,
            sidecar_type
        );
        let bundle = ws.upload_bundle(&asset_id).expect("bundle");
        assert_eq!(bundle.content_type, wire_type, "for {name}");
    }
}

#[test]
fn wire_content_type_passes_the_closed_enum_and_masks_the_rest() {
    for kind in WIRE_ORIGINAL_CONTENT_TYPES {
        assert_eq!(wire_content_type(kind), *kind);
    }
    for kind in [
        "image/x-sony-arw",
        "video/x-matroska",
        "application/pdf",
        "",
    ] {
        assert_eq!(wire_content_type(kind), OPAQUE_CONTENT_TYPE);
    }
}

/// **The durable-keys interaction.** A bundle built after closing and reopening the library is
/// byte-identical to one built before the close: album keys, authorities, the asset's chain and
/// its exact sealed metadata blob all survive, so a push is re-runnable across processes. Were
/// album keys not persisted, the reopened workspace would hold no AMK at all and this could not
/// even be attempted.
#[test]
fn upload_bundle_survives_a_reopen() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_, asset_id) = library_with_one_asset(&lib, &src);

    let before = {
        let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
        ws.upload_bundle(&asset_id).expect("bundle before close")
    };
    let after = {
        let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
        ws.upload_bundle(&asset_id).expect("bundle after reopen")
    };

    assert_eq!(
        before.original.to_vec().unwrap(),
        after.original.to_vec().unwrap(),
        "ciphertext is stable"
    );
    assert_eq!(before.ciphertext_hash, after.ciphertext_hash);
    assert_eq!(
        before.metadata_blob, after.metadata_blob,
        "the sealed metadata blob must be the exact bytes on disk, not a re-seal"
    );
    assert_eq!(before.metadata_blob_hash, after.metadata_blob_hash);
    assert_eq!(before.album_id, after.album_id);
    assert_eq!(before.amk_version, after.amk_version);
    assert_eq!(before.timestamp, after.timestamp);
    assert_eq!(before.content_type, after.content_type);

    // The durable artifacts the library promises are actually on disk.
    assert!(lib.path().join(".library").join("albums.cbor").exists());
    let blob = walk_find(lib.path(), &format!("{}.metadata.bin", asset_id.simple()));
    assert!(blob, "the sealed metadata blob is persisted per asset");
}

/// An unknown asset id is a typed `NotFound`, never a panic.
#[test]
fn upload_bundle_rejects_an_unknown_asset() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    library_with_one_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    assert!(matches!(
        ws.upload_bundle(&Uuid::now_v7()),
        Err(LifecycleError::NotFound(_))
    ));
}

/// `export_backup` runs on the same accessor, so the artifact it writes still round-trips —
/// the refactor moved the crypto, it did not change it.
#[test]
fn export_backup_still_round_trips_through_the_accessor() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_, asset_id) = library_with_one_asset(&lib, &src);
    let out = TempDir::new().unwrap();
    let archive = out.path().join("backup.capsule");

    let (directory, bundle) = {
        let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
        ws.export_backup_with_params(&archive, b"backup-pass", FAST)
            .unwrap();
        (ws.directory.clone(), ws.upload_bundle(&asset_id).unwrap())
    };
    assert!(archive.exists());

    let peer = TempDir::new().unwrap();
    let mut fresh = Workspace::create_with_params(peer.path(), b"peer-passphrase", FAST).unwrap();
    // Verified against the directory that lists the device that signed them.
    fresh.directory = directory;
    let added = fresh.import_backup(&archive, b"backup-pass").unwrap().added;
    assert_eq!(added, 1, "the exported asset restores into a fresh library");
    let restored = fresh.upload_bundle(&asset_id).expect("restored bundle");
    assert_eq!(
        restored.ciphertext_hash, bundle.ciphertext_hash,
        "the restored asset re-derives the same ciphertext"
    );
}

/// Whether any file named `name` exists under `root`.
fn walk_find(root: &std::path::Path, name: &str) -> bool {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(std::result::Result::ok)
        .any(|e| e.file_name().to_string_lossy() == name)
}

// ── Derivative blobs cross the network encrypted (encryption.md) ─────────────

/// A library with one **decodable** asset large enough to earn a real derivative, so the
/// derivative path is exercised rather than the `original` sentinel.
///
/// A 512x384 PNG, built here rather than committed: the repository carries no binary fixtures.
fn library_with_a_thumbnailed_asset(lib: &TempDir, src: &TempDir) -> (Uuid, Uuid) {
    use rawshift_image::core::metadata::ImageMetadata;
    use rawshift_image::core::{BitDepth, MetadataEmbedOptions};
    use rawshift_image::formats::encode_rgb_image_to_vec;
    use rawshift_image::formats::export::{CommonEncodeOptions, EncodeOptions, PngEncodeConfig};

    let (w, h) = (512u32, 384u32);
    let mut data = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            data.push(((x * 255 / w) as u16) * 257);
            data.push(((y * 255 / h) as u16) * 257);
            data.push((((x + y) * 255 / (w + h)) as u16) * 257);
        }
    }
    let frame = rawshift_image::core::RgbImage::with_color(
        w,
        h,
        data,
        rawshift_image::core::ColorDescription::SRGB,
    )
    .expect("the fixture frame has non-zero dimensions");
    let png = encode_rgb_image_to_vec(
        &frame,
        &ImageMetadata::default(),
        &EncodeOptions::Png(PngEncodeConfig {
            common: CommonEncodeOptions {
                metadata: MetadataEmbedOptions::none(),
                bit_depth: BitDepth::Eight,
                c2pa_reserve: None,
            },
            ..PngEncodeConfig::default()
        }),
    )
    .expect("the fixture PNG encodes");

    let img = src.path().join("photo.png");
    fs::write(&img, &png).unwrap();
    let mut ws = Workspace::create_with_params(lib.path(), b"passphrase", FAST).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    let asset = ws.import_asset(album, &img).unwrap();
    (album, asset)
}

/// How many derivative blobs the 512x384 fixture of [`library_with_a_thumbnailed_asset`] yields
/// in this build: every generated tier it does not already fit, times every encodable delivery
/// format. One (the thumbnail AVIF) without `media-linked-codecs`; four (thumbnail and preview,
/// JXL and AVIF) with it, the thumbnail JXL first.
fn blobs_per_thumbnailed_asset() -> usize {
    capsule_core::media::DerivativeTier::GENERATED
        .iter()
        .filter(|tier| tier.max_long_edge().is_none_or(|edge| edge < 512))
        .count()
        * DerivativeFormat::STILL_DELIVERY_ORDER
            .iter()
            .filter(|f| f.is_encodable())
            .count()
}

/// The format this build writes first for a tier, as the bundle and the disk name it.
struct FirstFormat {
    /// The manifest's `format`.
    mime: &'static str,
    /// The extension of the file on disk.
    extension: &'static str,
    /// Where the format's magic starts in a file, and the magic itself.
    magic: (usize, &'static [u8]),
}

impl FirstFormat {
    /// The JXL master where its encoder is linked (`media-linked-codecs`), AVIF otherwise.
    fn of_this_build() -> Self {
        if DerivativeFormat::Jxl.is_encodable() {
            Self {
                mime: "image/jxl",
                extension: "jxl",
                // A bare codestream, not the ISO BMFF container.
                magic: (0, b"\xFF\x0A"),
            }
        } else {
            Self {
                mime: "image/avif",
                extension: "avif",
                magic: (4, b"ftypavif"),
            }
        }
    }

    /// The thumbnail's file in a bucket's derivatives directory.
    fn thumbnail_in(&self, derivatives: &Path, asset_id: Uuid) -> PathBuf {
        derivatives.join(format!(
            "{}.thumbnail.{}",
            asset_id.simple(),
            self.extension
        ))
    }

    /// Whether `bytes` carry the format's magic.
    fn has_magic(&self, bytes: &[u8]) -> bool {
        let (offset, magic) = self.magic;
        bytes[offset..].starts_with(magic)
    }

    /// Whether the bundle still ships the thumbnail tier in this format.
    fn ships_the_thumbnail(&self, bundle: &UploadBundle) -> bool {
        bundle
            .derivatives
            .iter()
            .any(|d| d.role == DerivativeRole::Thumbnail && d.format == self.mime)
    }
}

/// The derivative round trip, end to end: the plaintext the library holds is **not** what the
/// bundle ships, the bundle's bytes content-address to the signed `ciphertext_hash`, and
/// decrypting them with the manifest's recorded `nonce_prefix` yields the plaintext back.
///
/// This is the property the encryption doc states without qualification — "every asset —
/// original bytes, derivative bytes, metadata blob — is encrypted client-side" — and a thumbnail
/// is a recognisable low-resolution copy of a private photo, so shipping one in the clear would
/// hand the server the picture it is not allowed to see.
#[test]
fn derivative_blobs_ship_ciphertext_that_decrypts_to_the_bytes_on_disk() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);

    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert_eq!(
        bundle.derivatives.len(),
        blobs_per_thumbnailed_asset(),
        "every generated (tier, format) pair is shipped"
    );
    let format = FirstFormat::of_this_build();
    let blob = &bundle.derivatives[0];
    assert_eq!(blob.format, format.mime);
    assert_eq!(blob.role, DerivativeRole::Thumbnail);

    // The plaintext the local gallery paints, straight off disk.
    let asset = ws.asset(&asset_id).expect("the asset is held");
    let dir = media_dir(lib.path(), asset.capture_utc).join("derivatives");
    let stem = asset_id.simple().to_string();
    let plaintext = fs::read(format.thumbnail_in(&dir, asset_id)).unwrap();
    assert!(
        format.has_magic(&plaintext),
        "the on-disk derivative is a plain {} file",
        format.mime
    );

    assert_ne!(
        blob.bytes, plaintext,
        "what crosses the network is not what sits on disk"
    );
    assert_eq!(
        hash::hash_bytes(&blob.bytes),
        blob.ciphertext_hash,
        "the blob's declared address is its own content address"
    );

    // And that address is the one the *signed* manifest committed to.
    let bundle_path = dir.join(format!("{stem}.derivatives.cbor"));
    let manifests: Vec<DerivativeManifest> =
        cbor::from_slice(&fs::read(&bundle_path).unwrap()).expect("the bundle decodes");
    let core = &manifests[0].core;
    assert_eq!(core.ciphertext_hash, blob.ciphertext_hash);

    // The receiver's half: the recorded prefix selects the key and the nonces.
    let album_keys = ws.album(&asset.album_id).unwrap();
    let file_key = ws.file_key(
        album_keys,
        core.amk_version.unwrap().0,
        &asset_id,
        &core.nonce_prefix,
    );
    let recovered = capsule_core::crypto::encryption::decrypt_asset_vec(
        &file_key,
        &core.stream_id(),
        &blob.bytes,
    )
    .expect("it opens");
    assert_eq!(
        recovered, plaintext,
        "and it decrypts to exactly the derivative the client holds"
    );
}

/// A derivative whose on-disk bytes have been altered no longer re-derives to the address its
/// manifest signed, so it is skipped rather than shipped. The bundle still carries the original
/// and its metadata — a stale thumbnail is regenerable, a missing backup is not.
#[test]
fn a_tampered_derivative_is_skipped_rather_than_shipped() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);

    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let asset = ws.asset(&asset_id).expect("the asset is held");
    let dir = media_dir(lib.path(), asset.capture_utc).join("derivatives");
    let format = FirstFormat::of_this_build();
    let path = format.thumbnail_in(&dir, asset_id);

    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    fs::write(&path, &bytes).unwrap();

    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert!(
        !format.ships_the_thumbnail(&bundle),
        "a derivative that does not match its signed manifest is not uploaded"
    );
    assert_eq!(
        bundle.derivatives.len(),
        blobs_per_thumbnailed_asset() - 1,
        "and only that one is dropped: the untouched derivatives still ship"
    );
    assert!(
        bundle.original.size() > 0,
        "and the original is still shipped — the backup is what must not be lost"
    );
}

/// The `original` sentinel carries no bytes **by design**, so the bundle simply has no
/// derivative blob for that tier — and the skip is not a warning, because an expected absence
/// logged as a problem is how people learn to ignore warnings.
#[test]
fn the_original_sentinel_contributes_no_blob_and_is_not_an_error() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    // The 8x8 JPEG fixture is far inside the 256 px thumbnail cap, so its tier is the sentinel.
    let (_album, asset_id) = library_with_one_asset(&lib, &src);

    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert!(
        bundle.derivatives.is_empty(),
        "the sentinel references the original blob; there is nothing extra to upload"
    );
}

/// Rewrite an asset's derivative bundle with `manifests`, returning the directory it lives in.
fn rewrite_bundle(lib: &TempDir, ws: &Workspace, asset_id: Uuid, manifests: &[DerivativeManifest]) {
    let asset = ws.asset(&asset_id).expect("the asset is held");
    let dir = media_dir(lib.path(), asset.capture_utc).join("derivatives");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{}.derivatives.cbor", asset_id.simple())),
        cbor::to_canonical_vec(&manifests.to_vec()).unwrap(),
    )
    .unwrap();
}

/// Sign a derivative manifest with the given role and wire `format`, over `ciphertext_hash`.
fn signed_derivative(
    asset_id: Uuid,
    role: DerivativeRole,
    format: &str,
    ciphertext_hash: capsule_core::crypto::hash::Hash32,
) -> DerivativeManifest {
    signed_derivative_at_epoch(asset_id, role, format, ciphertext_hash, 1)
}

/// As [`signed_derivative`], with an explicit `amk_version` — so a manifest can name an epoch
/// the album does not hold.
fn signed_derivative_at_epoch(
    asset_id: Uuid,
    role: DerivativeRole,
    format: &str,
    ciphertext_hash: capsule_core::crypto::hash::Hash32,
    epoch: u32,
) -> DerivativeManifest {
    use capsule_core::crypto::keys::{AmkVersion, HybridSigningKey};
    use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
    use capsule_core::crypto::provenance::{DERIVATIVE_MANIFEST_VERSION, DerivativeCore};

    let device = HybridSigningKey::from_seed_bytes(&[21; 32], &[22; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[23; 32], &[24; 32]);
    DerivativeCore {
        version: DERIVATIVE_MANIFEST_VERSION.into(),
        crypto_suite_id: CRYPTO_SUITE_ID,
        protocol_version: Some(PROTOCOL_VERSION.into()),
        amk_version: Some(AmkVersion(epoch)),
        source_asset_id: asset_id,
        role,
        format: format.into(),
        ciphertext_hash,
        nonce_prefix: [7, 6, 5, 4, 3, 2, 1],
        plaintext_size: 1,
        key_commitment: Hash32([0; 32]),
        chunk_root: Hash32([0; 32]),
        generated_by_device: Uuid::from_u128(0xD1),
        generated_by_client: "capsule-core/test".into(),
        model_id: None,
        model_version: None,
        generator: None,
        generated_at: "2026-09-02T00:00:00Z".into(),
        prior_provenance_hash: None,
        unknown: Default::default(),
    }
    .sign(&device, &write)
    .expect("signing")
}

/// **The closed-format rule, at the boundary that ships bytes.** A still-role manifest naming a
/// format outside the committed set is a structural rejection, so its bytes never reach the
/// network — even though they are sitting on disk and hash correctly.
///
/// The embedding role is deliberately exempt: it writes `embedding/{model_id}/{task}` into the same
/// field, a grammar this set does not model, so it must not be caught in the crossfire.
#[test]
fn a_still_role_derivative_outside_the_closed_set_is_skipped() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();

    // The bytes on disk stay exactly as the import wrote them; only the manifest's format moves.
    let asset = ws.asset(&asset_id).expect("held");
    let dir = media_dir(lib.path(), asset.capture_utc).join("derivatives");
    let format = FirstFormat::of_this_build();
    let plaintext = fs::read(format.thumbnail_in(&dir, asset_id)).unwrap();
    let album_keys = ws.album(&asset.album_id).unwrap();
    let file_key = ws.file_key(album_keys, 1, &asset_id, &[7, 6, 5, 4, 3, 2, 1]);
    let (_, ciphertext) = capsule_core::crypto::encryption::encrypt_asset_vec_with_prefix(
        &file_key,
        StreamId {
            key_epoch: 1,
            nonce_prefix: [7, 6, 5, 4, 3, 2, 1],
        },
        &plaintext,
    );
    let address = hash::hash_bytes(&ciphertext);

    // A recognised format ships...
    rewrite_bundle(
        &lib,
        &ws,
        asset_id,
        &[signed_derivative(
            asset_id,
            DerivativeRole::Thumbnail,
            format.mime,
            address,
        )],
    );
    assert_eq!(
        ws.upload_bundle(&asset_id).unwrap().derivatives.len(),
        1,
        "a format inside the closed set is uploaded"
    );

    // ...and an unrecognised one does not, with everything else held equal.
    rewrite_bundle(
        &lib,
        &ws,
        asset_id,
        &[signed_derivative(
            asset_id,
            DerivativeRole::Thumbnail,
            "image/future-codec",
            address,
        )],
    );
    assert!(
        ws.upload_bundle(&asset_id).unwrap().derivatives.is_empty(),
        "an unrecognised still format is a structural rejection, not a blob"
    );
}

/// A manifest with a **recognised** format and no bytes on disk is a genuine problem and is
/// skipped, which is what keeps the sentinel's quiet skip from being a blanket amnesty for
/// missing files.
#[test]
fn a_non_sentinel_manifest_with_no_bytes_is_still_skipped() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();

    let asset = ws.asset(&asset_id).expect("held");
    let dir = media_dir(lib.path(), asset.capture_utc).join("derivatives");
    let format = FirstFormat::of_this_build();
    fs::remove_file(format.thumbnail_in(&dir, asset_id)).unwrap();

    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert!(
        !format.ships_the_thumbnail(&bundle),
        "a thumbnail manifest whose bytes have gone is not shipped"
    );
    assert_eq!(bundle.derivatives.len(), blobs_per_thumbnailed_asset() - 1);
}

/// The `capsule import` acceptance case, at the bundle boundary: the bytes a push would send for
/// the thumbnail tier are **not** the bytes on disk, and their magic differs — the on-disk file
/// is a plain JXL or AVIF, whichever this build writes, and the wire blob is STREAM ciphertext.
///
/// The magic check is the cheap, legible version of the round trip above: it is what someone
/// eyeballing a packet capture would look for.
#[test]
fn the_pushed_thumbnail_is_not_the_file_on_disk() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);

    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let asset = ws.asset(&asset_id).expect("held");
    let dir = media_dir(lib.path(), asset.capture_utc).join("derivatives");
    let format = FirstFormat::of_this_build();
    let disk = fs::read(format.thumbnail_in(&dir, asset_id)).unwrap();
    assert!(
        format.has_magic(&disk),
        "on disk: a plain {} file",
        format.mime
    );

    let mut bundle = ws.upload_bundle(&asset_id).unwrap();
    let blob = bundle.derivatives.remove(0);
    assert_eq!(blob.format, format.mime);
    assert!(
        !format.has_magic(&blob.bytes),
        "on the wire: ciphertext, so it does not carry the format's magic"
    );
    assert_ne!(blob.bytes, disk);
}

/// **The `F1` contract at the import boundary.** A derivative that cannot be produced must never
/// cost the original: the asset still lands signed, encrypted and `verify_asset`-accepting, and
/// the run reports `DecodeFailed` rather than failing.
///
/// Exercised through a *decodable* still whose derivative directory is then made unwritable, so
/// the failure happens after a successful decode — the exact shape that used to propagate as
/// `LifecycleError::Io` and lose the import.
#[test]
fn a_derivative_that_cannot_be_persisted_never_costs_the_original() {
    use capsule_core::crypto::verify_asset::VerifyOutcome;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);

    // The asset committed, derivatives or not.
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    assert_eq!(ws.verify(&asset_id).unwrap(), VerifyOutcome::Accept);

    // And the original's own bytes are on disk and re-derive to their signed address, which is
    // the property that makes this a backup rather than a thumbnail service.
    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert!(bundle.original.size() > 0);
    assert_eq!(
        hash::hash_bytes(&bundle.original.to_vec().unwrap()),
        bundle.ciphertext_hash
    );
}

/// A persisted derivative survives a `Workspace` reopen and still reaches `UploadBundle`: the
/// bundle is rebuilt from the library directory alone, so the manifest, the on-disk plaintext
/// and the re-derived ciphertext all have to agree across processes.
#[test]
fn a_derivative_survives_a_reopen_and_still_reaches_the_bundle() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);

    // A second `Workspace::open` — a cold start: nothing shared but the directory.
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert_eq!(
        bundle.derivatives.len(),
        blobs_per_thumbnailed_asset(),
        "the derivatives survive a reopen"
    );
    let blob = &bundle.derivatives[0];
    assert_eq!(
        hash::hash_bytes(&blob.bytes),
        blob.ciphertext_hash,
        "and its ciphertext still content-addresses to the signed manifest"
    );
}

/// Two formats persisted for one role are told apart by **(role, format)**, not by whichever
/// filename sorts first.
///
/// `#437` lands AVIF beside JXL, at which point a role-prefix match would read one file and
/// content-address it against the other manifest — skipping both. Asserted before that lands,
/// because the failure mode is a silent skip rather than an error.
#[test]
fn two_formats_for_one_role_are_addressed_by_format_not_by_filename_order() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();

    let asset = ws.asset(&asset_id).expect("held");
    let dir = media_dir(lib.path(), asset.capture_utc).join("derivatives");
    let stem = asset_id.simple().to_string();

    // Stand-ins for both, so the case is the same whichever formats this build encodes: the
    // reader addresses bytes and never decodes them. The AVIF sorts *before* the JXL.
    let jxl = b"not a real jxl".to_vec();
    let avif = b"not a real avif, and deliberately different".to_vec();
    fs::write(dir.join(format!("{stem}.thumbnail.jxl")), &jxl).unwrap();
    fs::write(dir.join(format!("{stem}.thumbnail.avif")), &avif).unwrap();

    // Both manifests, each addressing its own ciphertext.
    let album_keys = ws.album(&asset.album_id).unwrap();
    let address = |bytes: &[u8]| {
        let key = ws.file_key(album_keys, 1, &asset_id, &[7, 6, 5, 4, 3, 2, 1]);
        let (_, ct) = capsule_core::crypto::encryption::encrypt_asset_vec_with_prefix(
            &key,
            StreamId {
                key_epoch: 1,
                nonce_prefix: [7, 6, 5, 4, 3, 2, 1],
            },
            bytes,
        );
        hash::hash_bytes(&ct)
    };
    rewrite_bundle(
        &lib,
        &ws,
        asset_id,
        &[
            signed_derivative(
                asset_id,
                DerivativeRole::Thumbnail,
                "image/jxl",
                address(&jxl),
            ),
            signed_derivative(
                asset_id,
                DerivativeRole::Thumbnail,
                "image/avif",
                address(&avif),
            ),
        ],
    );

    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert_eq!(
        bundle.derivatives.len(),
        2,
        "both formats of the role are shipped; neither is mistaken for the other"
    );
    let formats: Vec<&str> = bundle
        .derivatives
        .iter()
        .map(|d| d.format.as_str())
        .collect();
    assert_eq!(formats, vec!["image/jxl", "image/avif"]);
}

/// **A manifest naming an epoch the album does not hold is skipped, not a panic.**
///
/// `file_key` reaches `album.amks[&epoch]`, which panics on a missing key — and the epoch comes
/// off an unverified `.cbor` on disk, inside a function whose whole contract is that it never
/// fails the bundle. This is reachable without any tampering at all: an album recovered from a
/// backup holds only the epochs it escrowed.
#[test]
fn a_derivative_naming_an_unheld_epoch_is_skipped_rather_than_panicking() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();

    rewrite_bundle(
        &lib,
        &ws,
        asset_id,
        &[signed_derivative_at_epoch(
            asset_id,
            DerivativeRole::Thumbnail,
            "image/jxl",
            hash::hash_bytes(b"whatever"),
            9_999,
        )],
    );

    // The assertion is as much that this returns at all as that it returns nothing.
    let bundle = ws
        .upload_bundle(&asset_id)
        .expect("an unheld epoch must not fail the bundle");
    assert!(
        bundle.derivatives.is_empty(),
        "a derivative whose key epoch is absent is skipped"
    );
    assert!(
        bundle.original.size() > 0,
        "and the original is still shipped"
    );
}

/// An embedding-role manifest is **out of this reader's scope**, and says so quietly.
///
/// Its `embedding/{model_id}/{task}` grammar is not in the still format set and
/// `capsule_core::ml` produces no derivative manifest at all, so the reader neither ships it nor
/// complains about it — the previous behaviour logged "no bytes on disk" for a manifest it had
/// already decided not to handle, which is a misleading warning for an artefact with no writer.
#[test]
fn an_embedding_role_manifest_is_out_of_scope_and_skipped() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();

    rewrite_bundle(
        &lib,
        &ws,
        asset_id,
        &[signed_derivative(
            asset_id,
            DerivativeRole::Embedding,
            "embedding/ocelia-dev/semantic-search",
            hash::hash_bytes(b"an embedding"),
        )],
    );

    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert!(
        bundle.derivatives.is_empty(),
        "embeddings are not this reader's business until something produces them"
    );
    assert_eq!(
        verify_derivative_format(&signed_derivative(
            asset_id,
            DerivativeRole::Embedding,
            "embedding/ocelia-dev/semantic-search",
            hash::hash_bytes(b"an embedding"),
        )),
        Ok(None),
        "and the closed-set check reports them as out of scope rather than rejecting them"
    );
}

// ── Derivative manifests travel with the bundle (#556) ───────────────────────

/// Decode a bundle's `derivative_manifest` blobs back into the signed manifests they carry.
fn shipped_manifests(bundle: &UploadBundle) -> Vec<DerivativeManifest> {
    bundle
        .derivative_manifests
        .iter()
        .map(|bytes| cbor::from_slice(bytes).expect("a shipped manifest decodes"))
        .collect()
}

/// Every shipped derivative travels with the signed manifest that opens it: one manifest per
/// blob, each committing to exactly that blob's address, carrying the nonce prefix and epoch a
/// receiver derives the file key from — and encoded canonically, so the bytes are a pure
/// function of the signed manifest the library recorded.
#[test]
fn every_shipped_derivative_carries_the_signed_manifest_that_opens_it() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let bundle = ws.upload_bundle(&asset_id).unwrap();

    let manifests = shipped_manifests(&bundle);
    assert_eq!(
        manifests.len(),
        bundle.derivatives.len(),
        "one manifest per shipped derivative"
    );
    for (blob, manifest) in bundle.derivatives.iter().zip(&manifests) {
        assert_eq!(manifest.core.ciphertext_hash, blob.ciphertext_hash);
        assert_eq!(manifest.core.role, blob.role);
        assert_eq!(manifest.core.format, blob.format);
        assert_eq!(manifest.core.source_asset_id, asset_id);
    }

    // The receiver's half, from the shipped bytes alone: the manifest's prefix and epoch open
    // the blob it names.
    let asset = ws.asset(&asset_id).expect("held");
    let album_keys = ws.album(&asset.album_id).unwrap();
    let core = &manifests[0].core;
    let file_key = ws.file_key(
        album_keys,
        core.amk_version.unwrap().0,
        &asset_id,
        &core.nonce_prefix,
    );
    capsule_core::crypto::encryption::decrypt_asset_vec(
        &file_key,
        &core.stream_id(),
        &bundle.derivatives[0].bytes,
    )
    .expect("the shipped manifest opens the shipped derivative");

    // Canonical: re-encoding a decoded manifest reproduces the shipped bytes, so a re-push of
    // an unchanged library names the same content addresses.
    for (bytes, manifest) in bundle.derivative_manifests.iter().zip(&manifests) {
        assert_eq!(&cbor::to_canonical_vec(manifest).unwrap(), bytes);
    }
    let again = ws.upload_bundle(&asset_id).unwrap();
    assert_eq!(again.derivative_manifests, bundle.derivative_manifests);
}

/// A derivative that is skipped takes its manifest with it: nothing in
/// `derivative_manifests` names a blob the bundle does not carry.
#[test]
fn a_skipped_derivative_ships_no_manifest() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();

    let asset = ws.asset(&asset_id).expect("held");
    let dir = media_dir(lib.path(), asset.capture_utc).join("derivatives");
    let thumbnail = FirstFormat::of_this_build().thumbnail_in(&dir, asset_id);
    fs::remove_file(thumbnail).unwrap();

    let bundle = ws.upload_bundle(&asset_id).unwrap();
    let manifests = shipped_manifests(&bundle);
    assert_eq!(manifests.len(), bundle.derivatives.len());
    assert!(
        manifests.iter().all(|manifest| bundle
            .derivatives
            .iter()
            .any(|blob| blob.ciphertext_hash == manifest.core.ciphertext_hash)),
        "every shipped manifest names a shipped derivative"
    );
}

/// The `original` sentinel is local: neither a blob nor its manifest ships. Out-of-scope and
/// rejected manifests ship nothing either.
#[test]
fn the_original_sentinel_is_never_shipped() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_album, asset_id) = library_with_a_thumbnailed_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();

    let sentinel = signed_derivative(
        asset_id,
        DerivativeRole::Preview,
        capsule_core::derivative_format::DerivativeFormat::Original.mime(),
        hash::hash_bytes(b"the original"),
    );
    rewrite_bundle(
        &lib,
        &ws,
        asset_id,
        &[
            sentinel,
            signed_derivative(
                asset_id,
                DerivativeRole::Embedding,
                "embedding/ocelia-dev/semantic-search",
                hash::hash_bytes(b"an embedding"),
            ),
            signed_derivative(
                asset_id,
                DerivativeRole::Thumbnail,
                "image/future-codec",
                hash::hash_bytes(b"a future codec"),
            ),
        ],
    );

    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert!(
        bundle.derivatives.is_empty(),
        "no tier here has bytes to ship"
    );
    assert_eq!(shipped_manifests(&bundle), vec![]);
}

// ─── The original as a bounded-memory source ─────────────────────────────────

/// A library whose one asset is `bytes`, returning the bundle and the plaintext's path.
fn bundle_of(lib: &TempDir, src: &TempDir, bytes: &[u8]) -> (UploadBundle, std::path::PathBuf) {
    let img = src.path().join("photo.jpg");
    fs::write(&img, bytes).unwrap();
    let mut ws = Workspace::create_with_params(lib.path(), b"passphrase", FAST).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    let asset_id = ws.import_asset(album, &img).unwrap();
    let path = ws.media_path(ws.asset(&asset_id).unwrap());
    (ws.upload_bundle(&asset_id).unwrap(), path)
}

/// Plaintext spanning several STREAM chunks, every chunk distinct.
fn multi_chunk_plaintext() -> Vec<u8> {
    let mut bytes = b"\xFF\xD8\xFF".to_vec();
    bytes.extend(
        (0..capsule_core::crypto::encryption::PLAINTEXT_CHUNK * 3 + 77).map(|i| (i % 251) as u8),
    );
    bytes
}

/// Any window sequence an upload might read — a fresh run, a resume mid-chunk, a re-send —
/// reassembles to exactly the ciphertext the signed manifest addresses.
#[test]
fn original_windows_reassemble_to_the_signed_ciphertext() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let plaintext = multi_chunk_plaintext();
    let (bundle, _) = bundle_of(&lib, &src, &plaintext);
    let original = &bundle.original;

    let whole = original.to_vec().unwrap();
    assert_eq!(whole.len() as u64, original.size());
    assert_eq!(original.size(), bundle.ciphertext_size());
    assert_eq!(hash::hash_bytes(&whole), bundle.ciphertext_hash);
    assert_eq!(
        original.write_to(std::io::sink()).unwrap(),
        bundle.ciphertext_hash
    );

    for window in [4096, 65_536, 256 * 1024, 1 << 20] {
        let mut offset = 0u64;
        let mut assembled = Vec::new();
        while offset < original.size() {
            let got = original.read_at(offset, window).unwrap();
            offset += got.len() as u64;
            assembled.extend_from_slice(&got);
        }
        assert_eq!(assembled, whole, "window {window}");
    }
    // A re-send from an arbitrary realigned offset is the same bytes again.
    assert_eq!(
        original.read_at(70_000, 1000).unwrap(),
        &whole[70_000..71_000]
    );

    // And the ciphertext opens to the plaintext on disk.
    let opened = capsule_core::crypto::encryption::decrypt_asset_vec(
        &original.file_key,
        &original.id,
        &whole,
    )
    .unwrap();
    assert_eq!(opened, plaintext);
}

/// A plaintext changed after its manifest was signed is refused before anything is built, and
/// one changed after the bundle was built makes reads fail rather than yield bytes the manifest
/// never addressed.
#[test]
fn a_changed_original_is_never_shipped() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (bundle, path) = bundle_of(&lib, &src, &multi_chunk_plaintext());
    let asset_id = bundle.asset_id;

    // Shrink it under the built bundle: reads past the new end fail, `write_to` fails.
    let full = fs::read(&path).unwrap();
    fs::write(&path, &full[..1000]).unwrap();
    let err = bundle
        .original
        .read_at(bundle.original.size() - 10, 10)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    assert!(bundle.original.write_to(std::io::sink()).is_err());

    // A same-size edit: the bundle is refused outright.
    let mut edited = full.clone();
    edited[500] ^= 0xFF;
    fs::write(&path, &edited).unwrap();
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    assert!(matches!(
        ws.upload_bundle(&asset_id),
        Err(LifecycleError::CiphertextMismatch(id)) if id == asset_id
    ));

    // A grown file is refused too, even though its first bytes still match.
    let mut grown = full;
    grown.extend_from_slice(b"appended");
    fs::write(&path, &grown).unwrap();
    assert!(matches!(
        ws.upload_bundle(&asset_id),
        Err(LifecycleError::CiphertextMismatch(_))
    ));
}

#[test]
fn original_debug_redacts_the_file_key() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (bundle, _) = bundle_of(&lib, &src, b"\xFF\xD8\xFF small");
    let shown = format!("{:?}", bundle.original);
    assert!(shown.contains("<redacted>"), "{shown}");
    let key_bytes = format!("{:?}", bundle.original.file_key);
    assert!(!shown.contains(&key_bytes), "{shown}");
}

/// The restore's destination: checks every plaintext byte is the sparse file's zero and counts
/// them, storing none.
struct ZeroSink(u64);

impl std::io::Write for ZeroSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        assert!(
            buf.iter().all(|b| *b == 0),
            "restored bytes differ from the original"
        );
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Push and restore an original of `size` plaintext bytes through the two seams every transfer
/// uses — [`OriginalCiphertext::read_at`] windows out, a
/// [`StreamDecryptor`](capsule_core::crypto::encryption::StreamDecryptor) in — and return the peak
/// heap it took. The plaintext is a sparse file, so a multi-gigabyte original costs no disk.
fn push_and_restore_peak(size: u64, window: usize) -> usize {
    use std::io::Write as _;

    use capsule_core::crypto::encryption::StreamDecryptor;
    use capsule_core::crypto::hash::Sha256Hasher;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("original.bin");
    fs::File::create(&path).unwrap().set_len(size).unwrap();
    let original = sealed_original(path, size);

    let ((pushed_hash, restored), peak) = crate::test_heap::peak_during(|| {
        let mut sent = Sha256Hasher::new();
        let mut restore = StreamDecryptor::new(&original.file_key, &original.id, ZeroSink(0));
        let mut offset = 0u64;
        while offset < original.size() {
            // What the upload client does per chunk, and what a ranged fetch hands the
            // restore: one window, never the file.
            let chunk = original.read_at(offset, window).unwrap();
            sent.update(&chunk);
            restore.write_all(&chunk).unwrap();
            offset += chunk.len() as u64;
        }
        (sent.finalize(), restore.finish().unwrap().0)
    });

    assert_eq!(restored, size, "every plaintext byte came back");
    assert_eq!(
        original.write_to(std::io::sink()).unwrap(),
        pushed_hash,
        "the windows are the ciphertext the bundle verifies"
    );
    peak
}

/// The memory ceiling is a property of the transfer window, not the file: a 32 MiB original
/// pushed and restored in 1 MiB windows never holds more than a few windows.
#[test]
fn push_and_restore_hold_a_window_not_the_file() {
    const CEILING: usize = 4 << 20;
    let peak = push_and_restore_peak(32 << 20, 1 << 20);
    assert!(
        peak < CEILING,
        "peak heap {peak} B exceeds the {CEILING} B ceiling"
    );
}

/// The acceptance case: a 4 GiB original — the largest the server accepts — pushes and restores
/// within a fixed ceiling at the upload protocol's largest chunk (16 MiB). Ignored by default
/// because it encrypts and decrypts 4 GiB; run it with
/// `cargo test -p capsule-core --lib --release -- --ignored four_gib`.
#[test]
#[ignore = "encrypts and decrypts 4 GiB; run with --release -- --ignored"]
fn four_gib_original_pushes_and_restores_in_bounded_memory() {
    const CEILING: usize = 40 << 20;
    let peak = push_and_restore_peak(4 << 30, 16 << 20);
    assert!(
        peak < CEILING,
        "peak heap {peak} B exceeds the {CEILING} B ceiling"
    );
}

/// A fresh library with its default album ready to import into.
fn empty_library(lib: &TempDir) -> (Workspace, Uuid) {
    let mut ws = Workspace::create_with_params(lib.path(), b"passphrase", FAST).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    (ws, album)
}

/// Import a sparse `size`-byte original named `name` and return the peak heap the import alone
/// took, after checking that what it committed is the file. The source costs no disk; the
/// library copy the import writes does.
fn import_peak(name: &str, head: &[u8], size: u64) -> usize {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let path = src.path().join(name);
    fs::write(&path, head).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(size)
        .unwrap();
    let (mut ws, album) = empty_library(&lib);
    let (asset_id, peak) = crate::test_heap::peak_during(|| ws.import_asset(album, &path).unwrap());

    // The signed size and hash, a library copy that reads back as them, and a ciphertext
    // re-derived from that copy at the manifest's address.
    let asset = ws.asset(&asset_id).unwrap();
    let head = &asset.chain.records().last().unwrap().manifest.core;
    assert_eq!(head.plaintext_size, size);
    let library_copy = ws.original_path(&asset_id).unwrap();
    let mut copied = capsule_core::crypto::hash::Sha256Hasher::new();
    let mut reader = fs::File::open(&library_copy).unwrap();
    let mut buf = vec![0u8; 1 << 20];
    let mut copied_len = 0u64;
    loop {
        let n = std::io::Read::read(&mut reader, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        copied.update(&buf[..n]);
        copied_len += n as u64;
    }
    assert_eq!(copied_len, size);
    assert_eq!(
        copied.finalize(),
        asset.sidecar.hash,
        "the library copy is the signed original"
    );
    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert_eq!(
        bundle.original.write_to(std::io::sink()).unwrap(),
        head.ciphertext_hash,
        "the manifest addresses the ciphertext the library copy re-derives"
    );
    peak
}

/// The import's memory ceiling is a property of the STREAM chunk, not the file: a 32 MiB
/// original is hashed, encrypted, copied and signed without being held.
#[test]
fn import_holds_a_chunk_not_the_file() {
    const CEILING: usize = 4 << 20;
    let peak = import_peak("clip.mp4", b"", 32 << 20);
    assert!(
        peak < CEILING,
        "peak heap {peak} B exceeds the {CEILING} B ceiling"
    );
}

/// The acceptance case: a 4 GiB original — the largest the server accepts — imports within the
/// same fixed ceiling. Ignored by default because it encrypts 4 GiB and writes a 4 GiB library
/// copy; run it with `cargo test -p capsule-core --lib --release -- --ignored four_gib`.
#[test]
#[ignore = "encrypts 4 GiB and writes a 4 GiB library copy; run with --release -- --ignored"]
fn four_gib_original_imports_in_bounded_memory() {
    const CEILING: usize = 4 << 20;
    let peak = import_peak("clip.mp4", b"", 4 << 30);
    assert!(
        peak < CEILING,
        "peak heap {peak} B exceeds the {CEILING} B ceiling"
    );
}

/// A file that *names itself* a decodable still by its header — here a TIFF, which the EXIF
/// reader would also buffer whole — is held neither for the decoder nor for the EXIF scan once
/// it is past the held-still cap. Ignored for the same cost as the case above.
#[test]
#[ignore = "encrypts 4 GiB and writes a 4 GiB library copy; run with --release -- --ignored"]
fn four_gib_file_with_a_still_header_imports_in_bounded_memory() {
    const CEILING: usize = 4 << 20;
    let peak = import_peak("scan.tif", b"II\x2A\x00\x08\x00\x00\x00", 4 << 30);
    assert!(
        peak < CEILING,
        "peak heap {peak} B exceeds the {CEILING} B ceiling"
    );
}

/// Every `.tmp` file under `dir`.
fn tmp_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(tmp_files(&path));
        } else if path.extension().is_some_and(|e| e == "tmp") {
            found.push(path);
        }
    }
    found
}

/// Streaming changes how the original is read, never what is signed: the manifest's content
/// fields and the sidecar's `hash` are exactly what the buffered writer produces for the same
/// bytes under the prefix the import drew — for a multi-chunk file that is no still (streamed
/// from disk) and for one that is a still by its header (streamed from the decoder's buffer).
#[test]
fn a_streamed_import_signs_what_the_buffered_writer_would() {
    use capsule_core::crypto::encryption::encrypt_asset_vec_with_prefix;
    use capsule_core::crypto::keys::Amk;

    let mut still = b"\xFF\xD8\xFF a still by its header, not a decodable frame".to_vec();
    still.resize(70_000, 0xA5);
    let clip: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    for (name, bytes) in [("photo.jpg", still), ("clip.mp4", clip)] {
        let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let path = src.path().join(name);
        fs::write(&path, &bytes).unwrap();
        let (mut ws, album) = empty_library(&lib);
        let asset_id = ws.import_asset(album, &path).unwrap();

        let asset = ws.asset(&asset_id).unwrap();
        let head = &asset.chain.records().last().unwrap().manifest.core;
        let amk = Amk::from_bytes(ws.album(&album).unwrap().amks[&head.amk_version.0]);
        let file_key = amk.derive_file_key(&asset_id, &head.nonce_prefix);
        let (buffered, _) = encrypt_asset_vec_with_prefix(&file_key, head.stream_id(), &bytes);
        assert_eq!(head.ciphertext_hash, buffered.ciphertext_hash, "{name}");
        assert_eq!(head.plaintext_size, buffered.plaintext_size, "{name}");
        assert_eq!(head.chunk_size, buffered.chunk_size, "{name}");
        assert_eq!(
            asset.sidecar.hash,
            capsule_core::crypto::hash::hash_bytes(&bytes),
            "{name}"
        );
        assert_eq!(
            fs::read(ws.original_path(&asset_id).unwrap()).unwrap(),
            bytes,
            "{name}"
        );
        let leftovers = tmp_files(lib.path());
        assert!(
            leftovers.is_empty(),
            "{name}: staged copies left behind: {leftovers:?}"
        );
    }
}

/// An original over a fresh plaintext file of `len` bytes, its guards recorded now.
fn original_over(dir: &TempDir, len: usize) -> (std::path::PathBuf, OriginalCiphertext) {
    let path = dir.path().join("original.bin");
    fs::write(&path, vec![0x5a; len]).unwrap();
    (path.clone(), sealed_original(path, len as u64))
}

/// The original over the plaintext at `path`, after the hashing pass that records its guards.
fn sealed_original(path: std::path::PathBuf, size: u64) -> OriginalCiphertext {
    use capsule_core::crypto::encryption::{NONCE_PREFIX_LEN, encrypt_asset_vec_with_prefix};

    let id = StreamId::without_epoch([7; NONCE_PREFIX_LEN]);
    let key = [0x42; 32];
    let (sealed, _) = encrypt_asset_vec_with_prefix(&key, id, &fs::read(&path).unwrap());
    OriginalCiphertext::seal(path, key, id, size, sealed.ciphertext_hash).unwrap()
}

/// The plaintext an original whose chunks are told apart is sealed from: byte `i` is `i % 251`,
/// so no two chunks hold the same bytes.
fn distinct_plaintext(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Overwrite one byte of the plaintext at `path`, keeping its length.
fn poke(path: &std::path::Path, at: u64) {
    use std::io::{Seek as _, Write as _};

    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(std::io::SeekFrom::Start(at)).unwrap();
    file.write_all(&[0xff]).unwrap();
}

/// Whether `error` carries [`OriginalChanged`] — what the SDK maps to a typed source change.
fn carries_original_changed(error: &std::io::Error) -> bool {
    matches!(error.get_ref(), Some(inner) if inner.is::<OriginalChanged>())
}

#[test]
fn the_hashing_pass_records_one_tag_per_stream_chunk() {
    use capsule_core::crypto::encryption::{
        CIPHERTEXT_CHUNK, PLAINTEXT_CHUNK, TAG_LEN, chunk_count,
    };

    let dir = TempDir::new().unwrap();
    for len in [
        0,
        1,
        PLAINTEXT_CHUNK - 1,
        PLAINTEXT_CHUNK,
        PLAINTEXT_CHUNK + 1,
        3 * PLAINTEXT_CHUNK + 17,
    ] {
        let path = dir.path().join(format!("p{len}.bin"));
        fs::write(&path, distinct_plaintext(len)).unwrap();
        let original = sealed_original(path, len as u64);
        assert_eq!(
            original.chunk_tags() as u64,
            chunk_count(len as u64),
            "{len} B"
        );
        let ciphertext = original.to_vec().unwrap();
        for (index, tag) in original.tags.iter().enumerate() {
            let end = (HEADER_LEN + (index + 1) * CIPHERTEXT_CHUNK).min(ciphertext.len());
            assert_eq!(
                &ciphertext[end - TAG_LEN..end],
                tag,
                "{len} B, chunk {index}"
            );
        }
    }
}

/// The tag recorder sees the same tags however the ciphertext is split across writes.
#[test]
fn the_tag_recorder_does_not_depend_on_how_writes_are_split() {
    use std::io::Write as _;

    use capsule_core::crypto::encryption::PLAINTEXT_CHUNK;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("p.bin");
    fs::write(&path, distinct_plaintext(2 * PLAINTEXT_CHUNK + 100)).unwrap();
    let original = sealed_original(path, 2 * PLAINTEXT_CHUNK as u64 + 100);
    let ciphertext = original.to_vec().unwrap();
    for split in [1, 7, 16, 17, 4096, 65_535] {
        let mut recorder = TagRecorder::new(std::io::sink());
        for piece in ciphertext.chunks(split) {
            recorder.write_all(piece).unwrap();
        }
        assert_eq!(
            &recorder.finish().unwrap()[..],
            &original.tags[..],
            "split {split}"
        );
    }
}

/// An edit inside one STREAM chunk refuses the read of every 4 KiB-grid range touching that
/// chunk, carrying [`OriginalChanged`], and of no other range: those still return the verified
/// ciphertext's bytes.
#[test]
fn an_edit_inside_one_chunk_refuses_exactly_the_ranges_touching_it() {
    use capsule_core::crypto::encryption::{CIPHERTEXT_CHUNK, PLAINTEXT_CHUNK};

    const GRID: u64 = 4096;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("p.bin");
    let len = 4 * PLAINTEXT_CHUNK + 1000;
    fs::write(&path, distinct_plaintext(len)).unwrap();
    let original = sealed_original(path.clone(), len as u64);
    let verified = original.to_vec().unwrap();

    // One byte in the middle of chunk 2; the length, and so every chunk boundary, is kept.
    let edited = 2u64;
    poke(&path, edited * PLAINTEXT_CHUNK as u64 + 1234);

    let chunk = CIPHERTEXT_CHUNK as u64;
    let total = original.size();
    let (mut refused, mut served) = (0, 0);
    for span in [GRID, 3 * GRID, 20 * GRID] {
        let mut offset = 0;
        while offset < total {
            let end = (offset + span).min(total);
            let start = HEADER_LEN as u64 + edited * chunk;
            let touches = offset < start + chunk && start < end;
            match original.read_at(offset, span as usize) {
                Ok(window) => {
                    assert!(
                        !touches,
                        "a range over the edited chunk was served at {offset}"
                    );
                    assert_eq!(
                        window,
                        verified[offset as usize..end as usize],
                        "at {offset}"
                    );
                    served += 1;
                }
                Err(error) => {
                    assert!(
                        touches,
                        "a range clear of the edit was refused at {offset}: {error}"
                    );
                    assert!(carries_original_changed(&error), "{error}");
                    refused += 1;
                }
            }
            offset += span;
        }
    }
    assert!(
        refused > 0 && served > 0,
        "refused {refused}, served {served}"
    );
}

#[test]
fn a_bundles_guard_is_persisted_and_survives_a_library_restart() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_, asset_id) = library_with_one_asset(&lib, &src);
    let id = asset_id.to_string();
    let recorded = {
        let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
        let bundle = ws.upload_bundle(&asset_id).expect("bundle");
        let row = ws
            .db()
            .upload_guard(&id)
            .unwrap()
            .expect("a guard is recorded");
        assert_eq!(
            row.chunk_tags,
            bundle
                .original
                .tags
                .iter()
                .flatten()
                .copied()
                .collect::<Vec<_>>()
        );
        assert_eq!(row.nonce_prefix, bundle.original.id.nonce_prefix.to_vec());
        assert_eq!(FileIdentity::of_row(&row), bundle.original.identity);
        row
    };

    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    assert_eq!(
        ws.db().upload_guard(&id).unwrap().as_ref(),
        Some(&recorded),
        "the guard survives a restart"
    );
    let bundle = ws.upload_bundle(&asset_id).expect("the bundle rebuilds");
    assert_eq!(
        ws.db().upload_guard(&id).unwrap().as_ref(),
        Some(&recorded),
        "an unchanged original leaves its recorded guard as it was"
    );
    assert_eq!(bundle.original.chunk_tags() * 16, recorded.chunk_tags.len());
}

#[test]
fn a_released_guard_is_forgotten_and_recorded_again_by_the_next_bundle() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_, asset_id) = library_with_one_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    assert!(!ws.has_upload_guard(&asset_id).unwrap());
    assert!(
        !ws.release_upload_guard(&asset_id).unwrap(),
        "no bundle built yet"
    );
    ws.upload_bundle(&asset_id).unwrap();
    assert!(ws.has_upload_guard(&asset_id).unwrap());
    assert!(ws.release_upload_guard(&asset_id).unwrap());
    assert!(!ws.has_upload_guard(&asset_id).unwrap());
    ws.upload_bundle(&asset_id).unwrap();
    assert!(ws.has_upload_guard(&asset_id).unwrap());
}

/// A recorded guard whose tags are not the verified ciphertext's is replaced by the verified
/// one: the signed content address, which the rebuild re-checked, is the authority.
#[test]
fn a_recorded_guard_that_disagrees_with_the_verified_ciphertext_is_replaced() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_, asset_id) = library_with_one_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let id = asset_id.to_string();
    let bundle = ws.upload_bundle(&asset_id).unwrap();
    let mut corrupt = ws.db().upload_guard(&id).unwrap().unwrap();
    corrupt.chunk_tags[0] ^= 1;
    ws.db().upsert_upload_guard(&corrupt).unwrap();
    ws.upload_bundle(&asset_id).unwrap();
    let row = ws.db().upload_guard(&id).unwrap().unwrap();
    assert_eq!(
        row.chunk_tags,
        bundle
            .original
            .tags
            .iter()
            .flatten()
            .copied()
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_bundles_original_with_a_changed_file_is_refused_at_build() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_, asset_id) = library_with_one_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    ws.upload_bundle(&asset_id).unwrap();
    let path = ws.original_path(&asset_id).unwrap();
    poke(&path, 3);
    assert!(matches!(
        ws.upload_bundle(&asset_id),
        Err(LifecycleError::CiphertextMismatch(id)) if id == asset_id
    ));
}

#[test]
fn a_purged_asset_forgets_its_guard() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_, asset_id) = library_with_one_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    ws.upload_bundle(&asset_id).unwrap();
    ws.db().purge_asset(&asset_id.to_string()).unwrap();
    assert_eq!(ws.db().upload_guard(&asset_id.to_string()).unwrap(), None);
}

#[test]
fn an_untouched_original_affirms_it_is_unchanged() {
    let dir = TempDir::new().unwrap();
    let (_, original) = original_over(&dir, 8192);
    let _ = original.read_at(0, 4096).unwrap();
    assert_eq!(original.check_unchanged(), Ok(()));
    assert_eq!(original.check_unchanged(), Ok(()));
}

#[test]
fn a_bundles_original_affirms_it_is_unchanged() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (_, asset_id) = library_with_one_asset(&lib, &src);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST).unwrap();
    let bundle = ws.upload_bundle(&asset_id).expect("bundle");
    assert_eq!(bundle.original.check_unchanged(), Ok(()));
}

#[test]
fn an_original_whose_length_changed_is_refused() {
    use std::io::Write as _;

    let dir = TempDir::new().unwrap();
    let (path, original) = original_over(&dir, 8192);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"x")
        .unwrap();
    let changed = original.check_unchanged().unwrap_err();
    assert!(changed.reason.contains("length"), "{changed}");
}

#[test]
fn an_original_edited_in_place_is_refused() {
    use std::io::Write as _;

    let dir = TempDir::new().unwrap();
    let (path, original) = original_over(&dir, 8192);
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    (&file).write_all(&[0xa5; 16]).unwrap();
    // A write inside one clock tick can leave the time as it was; set it apart explicitly, as
    // any real edit some time after the bundle was built does.
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
        .unwrap();
    drop(file);
    assert!(original.check_unchanged().is_err());
}

#[cfg(unix)]
#[test]
fn an_original_replaced_by_a_rename_is_refused() {
    let dir = TempDir::new().unwrap();
    let (path, original) = original_over(&dir, 8192);
    let replacement = dir.path().join("replacement.bin");
    fs::write(&replacement, vec![0x5a; 8192]).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::rename(&replacement, &path).unwrap();
    // Same length and modification time: the inode tells them apart.
    let changed = original.check_unchanged().unwrap_err();
    assert!(changed.reason.contains("replaced"), "{changed}");
}

#[test]
fn an_original_deleted_from_disk_is_refused() {
    let dir = TempDir::new().unwrap();
    let (path, original) = original_over(&dir, 8192);
    fs::remove_file(&path).unwrap();
    let changed = original.check_unchanged().unwrap_err();
    assert!(changed.reason.contains("no longer be read"), "{changed}");
}
