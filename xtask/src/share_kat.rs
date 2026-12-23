//! Cross-language share-link Known-Answer-Test (KAT) fixture generator.
//!
//! Emits a **deterministic** JSON fixture that the browser share-open path
//! (`capsule-web`'s `share-open` bun test, loading the `capsule-wasm` module) reopens, so the
//! Rust issuer crypto (`capsule_core::sharing`) and the TypeScript/wasm recipient crypto are
//! proven byte-identical: byte-exact plaintext recovery, wrong-passphrase refusal, wrong-fragment
//! refusal, and tampered-ciphertext refusal.
//!
//! Everything is drawn from **fixed** bytes (never the CSPRNG) so the fixture is reproducible and
//! the bun test is a true known-answer test — re-running the generator yields identical output, so
//! `build-wasm`/`test-web` are deterministic and offline.
//!
//! Every link is published through [`publish_share`] and laid out as the server serves it (#614), so
//! the bun test drives the viewer's whole fetch sequence — the metadata record, the sealed blob, the
//! wrapped secret — through the wasm: an asset with and without a passphrase, an album of two, and
//! a record signed by a key the URL does not name (#1364). Every served ciphertext is produced with
//! the real [`encrypt_asset_vec_with_prefix`] STREAM construction the serve path returns verbatim.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::encryption::{NONCE_PREFIX_LEN, encrypt_asset_vec_with_prefix};
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::sharing::{
    LINK_SECRET_LEN, LinkKeys, OPAQUE_ID_LEN, ScopeKind, ScopeMaterial, SharedAsset,
    encapsulate_scope, publish_share,
};
use eyre::{Context, Result};
use serde_json::json;
use uuid::Uuid;

/// The passphrase the passphrase-protected link is sealed under.
const PASSPHRASE: &str = "correct horse battery staple";

/// Small Argon2id params keep the fixture generation and the bun unwrap quick; the cost is
/// self-describing in the wrapped material, so the recipient uses these same params.
const ARGON: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

const OPAQUE_ID: [u8; OPAQUE_ID_LEN] = [0x5E; OPAQUE_ID_LEN];

/// One asset of the fixture, under a key and a nonce prefix of its own.
struct Asset {
    record: SharedAsset,
    file_key: [u8; 32],
    ciphertext: Vec<u8>,
}

impl Asset {
    fn new(asset_id: Uuid, tag: u8, plaintext: &[u8]) -> Self {
        let file_key = [tag; 32];
        let nonce_prefix = [tag; NONCE_PREFIX_LEN];
        let (_, ciphertext) = encrypt_asset_vec_with_prefix(&file_key, nonce_prefix, plaintext);
        Self {
            record: SharedAsset {
                asset_id,
                content_hash: hash_bytes(&ciphertext),
                content_type: "image/png".to_owned(),
                size: plaintext.len() as u64,
                key_epoch: 0,
                nonce_prefix,
                sidecar: None,
            },
            file_key,
            ciphertext,
        }
    }
}

/// What the server serves for one published link (#614), in the server's own wire shapes: the
/// `GET /s/{opaque-id}` body, the octets of every `/s/{opaque-id}/blob/{hash}` the link names, and
/// the `/s/{opaque-id}/wrapped-secret` octets when there is a wrapped secret.
///
/// Built by [`publish_share`], the issuer function a client runs before `POST /v1/shares`, so the
/// bun test drives the viewer's fetch sequence against bytes no different from a real link's.
fn served_link(
    kind: ScopeKind,
    keys: &LinkKeys,
    passphrase: Option<&str>,
    expires_at: Option<&str>,
    assets: &[&Asset],
) -> Result<serde_json::Value> {
    let material = ScopeMaterial {
        kind,
        file_keys: assets
            .iter()
            .map(|asset| (asset.record.asset_id, asset.file_key.into()))
            .collect(),
    };
    let wrapped = encapsulate_scope(&material, &keys.secret, &OPAQUE_ID, passphrase, ARGON)
        .context("seal the scope")?;
    let publication = publish_share(
        &wrapped,
        keys,
        &OPAQUE_ID,
        expires_at.map(str::to_owned),
        assets.iter().map(|asset| asset.record.clone()).collect(),
    )
    .context("publish the share metadata record")?;
    let metadata_hash = publication.metadata_hash.to_hex();
    let mut blobs: serde_json::Map<_, _> = assets
        .iter()
        .map(|asset| {
            (
                asset.record.content_hash.to_hex(),
                json!(BASE64.encode(&asset.ciphertext)),
            )
        })
        .collect();
    blobs.insert(
        metadata_hash.clone(),
        json!(BASE64.encode(&publication.metadata_blob)),
    );
    Ok(json!({
        "metadata": {
            "metadata_hash": metadata_hash,
            "passphrase_protected": publication.wrapped_secret.is_some(),
        },
        "blobs": blobs,
        "wrappedSecretB64": publication.wrapped_secret.map(|bytes| BASE64.encode(bytes)),
    }))
}

/// The keys of a link, from fixed bytes.
fn link_keys(secret: u8, signing: u8) -> LinkKeys {
    LinkKeys {
        secret: [secret; LINK_SECRET_LEN],
        signing: HybridSigningKey::from_seed_bytes(&[signing; 32], &[signing; 32]),
    }
}

/// Generate the KAT fixture and write it to `out` (relative to the repo root).
pub(crate) fn run(root: &Path, out_rel: &str) -> Result<()> {
    // Fixed, non-CSPRNG inputs → a reproducible known-answer fixture.
    let keys = link_keys(0xA1, 0xC3);
    let forger = link_keys(0xA1, 0xD4);

    // The plaintext leads with the 8-byte PNG signature so the browser end-to-end render — decrypt
    // → `Blob([bytes], { type: contentType })` — is a genuine `image/png` payload, then a
    // deterministic filler that exercises multiple STREAM chunks.
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut plaintext: Vec<u8> = PNG_SIGNATURE.to_vec();
    plaintext.extend((0..5000u32).map(|i| (i % 251) as u8));

    let file_id = Uuid::from_u128(0x00E1_1111_2222_3333_4444_5555_6666_7777);
    let single = Asset::new(file_id, 0x42, &plaintext);
    let first = Asset::new(
        Uuid::from_u128(0x00D3_D3D3_D3D3_D3D3_D3D3_D3D3_D3D3_D3D3),
        0x0D,
        &plaintext,
    );
    let second = Asset::new(
        Uuid::from_u128(0x00F7_F7F7_F7F7_F7F7_F7F7_F7F7_F7F7_F7F7),
        0x0F,
        &plaintext,
    );
    let one = |keys, passphrase, expires_at| {
        served_link(ScopeKind::Asset, keys, passphrase, expires_at, &[&single])
    };
    // Sealed again under a fresh salt and nonce: opens like the first, and is not the one the
    // passphrase link's record names.
    let foreign = one(&keys, Some(PASSPHRASE), None)?;

    let fixture = json!({
        "_generated_by": "cargo xtask share-kat — do not edit by hand",
        "opaqueIdHex": hex::encode(OPAQUE_ID),
        "fragmentHex": keys.fragment().to_hex(),
        "wrongFragmentHex": link_keys(0xB2, 0xC3).fragment().to_hex(),
        "fileId": file_id.to_string(),
        "contentType": "image/png",
        "passphrase": PASSPHRASE,
        "wrongPassphrase": "not the passphrase",
        "foreignWrappedSecretB64": foreign["wrappedSecretB64"],
        "plaintextB64": BASE64.encode(&plaintext),
        "served": {
            "linkOnly": one(&keys, None, Some("2030-01-01T00:00:00Z"))?,
            "passphrase": one(&keys, Some(PASSPHRASE), None)?,
            "album": served_link(ScopeKind::Album, &keys, None, None, &[&first, &second])?,
            "forged": one(&forger, None, None)?,
        },
    });

    let path = root.join(out_rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create fixture dir {}", parent.display()))?;
    }
    let mut body = serde_json::to_string_pretty(&fixture).context("serialize fixture JSON")?;
    body.push('\n');
    std::fs::write(&path, body).with_context(|| format!("write fixture {}", path.display()))?;
    eprintln!("wrote share-link KAT fixture to {}", path.display());
    Ok(())
}
