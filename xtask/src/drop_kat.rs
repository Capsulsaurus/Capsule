//! Cross-language **guest-drop** Known-Answer-Test (KAT) fixture generator.
//!
//! The reverse of the share-link KAT: here the **browser seals** and **Rust adopts**. This emits a
//! deterministic JSON fixture the `capsule-web` `drop-seal` bun test loads to prove the browser
//! (WASM) seal is byte-identical to `capsule_core::drop::seal_drop_derand`:
//!
//! - `sealDropDerand(plaintext, dropPubkey, opaqueId, contentType, filename, randomness)` in the
//!   browser must reproduce the exact `descriptor` + `ciphertext` bytes computed here in Rust.
//!
//! The passphrase proof is not here: its vector is committed, at
//! `capsule-core/tests/vectors/drop-proof.json`, because the server's tests read it too.
//!
//! The Rust **adoption** half — decapsulate the very bytes the browser reproduces, rewrap under an
//! album AMK, sign a `create` manifest, and assert `verify_asset` accepts — lives in
//! `capsule-core/tests/drop_adopt_kat.rs`, keyed on the **same fixed inputs** as this generator so
//! the drop the browser reproduces is exactly the drop Rust adopts (E2E case 13's browser half at
//! the level the repo runs locally; a live-browser run is still owed).
//!
//! Everything is drawn from **fixed** bytes (never the CSPRNG), so the fixture is reproducible and
//! the bun test is a true known-answer test — `build-wasm` / `drop-kat` stay deterministic and
//! offline. The values here are the single source of truth; the Rust adoption test mirrors them.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::keys::DekKeypair;
use capsule_core::drop::{DropRandomness, UploadLinkId, seal_drop_derand};
use eyre::{Context, Result};
use serde_json::json;

/// The content type the fixed drop is sealed under (in the drop protocol's closed enum).
const CONTENT_TYPE: &str = "image/jpeg";
/// The name of the fixed drop's file, which only its adopter reads.
const FILENAME: &str = "Été à la plage.jpg";
/// The link the fixed drop goes through.
const LINK: UploadLinkId = UploadLinkId([0xA5; 16]);

/// Generate the guest-drop KAT fixture and write it to `out` (relative to the repo root). The
/// fixed inputs below are mirrored by `capsule-core/tests/drop_adopt_kat.rs`.
pub(crate) fn run(root: &Path, out_rel: &str) -> Result<()> {
    // Fixed, non-CSPRNG seal inputs → a reproducible known-answer fixture.
    let drop_seed = [0x5Du8; 32];
    let randomness = DropRandomness {
        k: [0x11; 32],
        nonce_prefix: [0x22; 7],
        eseed: [0x33; 64],
        envelope_nonce: [0x44; 12],
    };

    // The Drop Key: its public half is what the browser seals to (from the URL fragment); its
    // private half (reconstructed from the seed) is what the Rust adopter decapsulates with.
    let drop_key = DekKeypair::from_seed(&drop_seed);
    let drop_pubkey = drop_key.public_bytes();

    // A plaintext large enough to span multiple STREAM chunks — the same shape a real guest photo
    // takes on the wire.
    let plaintext: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();

    // The expected sealed drop, computed by the Rust core the browser must match byte-for-byte.
    let sealed = seal_drop_derand(
        &plaintext,
        &drop_pubkey,
        LINK,
        CONTENT_TYPE,
        Some(FILENAME),
        &randomness,
    )
    .context("seal the deterministic guest drop")?;
    let d = &sealed.descriptor;
    let randomness = [
        &randomness.k[..],
        &randomness.nonce_prefix,
        &randomness.eseed,
        &randomness.envelope_nonce,
    ]
    .concat();

    let fixture = json!({
        "_generated_by": "cargo xtask drop-kat — do not edit by hand",
        // ── Fixed seal inputs the browser feeds sealDropDerand ──
        "dropSeedHex": hex::encode(drop_seed),
        "dropPubkeyB64": BASE64.encode(&drop_pubkey),
        "opaqueId": LINK.to_hex(),
        "contentType": CONTENT_TYPE,
        "filename": FILENAME,
        "plaintextB64": BASE64.encode(&plaintext),
        "randomnessHex": hex::encode(randomness),
        // ── Expected sealed output (the browser must reproduce these byte-for-byte) ──
        "descriptor": {
            "contentType": d.content_type,
            "plaintextSize": d.plaintext_size,
            "chunkSize": d.chunk_size,
            "noncePrefixB64": BASE64.encode(d.nonce_prefix),
            "ciphertextHashHex": d.ciphertext_hash.to_hex(),
            "kemCtB64": BASE64.encode(&d.kem_ct),
        },
        "ciphertextB64": BASE64.encode(&sealed.ciphertext),
    });

    let path = root.join(out_rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create fixture dir {}", parent.display()))?;
    }
    let mut body = serde_json::to_string_pretty(&fixture).context("serialize fixture JSON")?;
    body.push('\n');
    std::fs::write(&path, body).with_context(|| format!("write fixture {}", path.display()))?;
    eprintln!("wrote guest-drop KAT fixture to {}", path.display());
    Ok(())
}
