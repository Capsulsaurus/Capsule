//! Signed records read with code of the oracle's own (rule O4): CBOR as values, the signature rule
//! as `design/core/crypto/signature-coverage` states it (N1, N2, N7), and the chains as
//! `design/cryptography/provenance` and `design/filesystem/ledger` do.

use std::collections::{BTreeMap, BTreeSet};

use ciborium::Value;
use ed25519_dalek::{Signature, VerifyingKey};
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as _, SerDes as _, Verifier as _};
use sha2::{Digest as _, Sha256};

/// The kinds of object the oracle verifies, by the context their signature names (N7).
pub const MANIFEST: &str = "capsule/asset-manifest/v1";
/// See [`MANIFEST`].
pub const DERIVATIVE: &str = "capsule/derivative-manifest/v1";
/// See [`MANIFEST`].
pub const DIRECTORY: &str = "capsule/device-directory/v1";
/// See [`MANIFEST`].
pub const RECEIPT: &str = "capsule/custody-receipt/v1";
/// See [`MANIFEST`].
pub const LEDGER: &str = "capsule/ledger-entry/v1";

const ML_PUBLIC: usize = 1952;

/// The SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Decodes one CBOR value that is all of `bytes`.
pub fn decode(bytes: &[u8]) -> Result<Value, String> {
    let mut rest = bytes;
    let value = ciborium::from_reader(&mut rest).map_err(|error| error.to_string())?;
    if rest.is_empty() {
        Ok(value)
    } else {
        Err(format!("{} bytes follow the value", rest.len()))
    }
}

/// `value` as it was: the order of its keys is kept, and every number has one shortest form. A
/// record that was not canonical gives other bytes here, and its signature then fails.
pub fn encode(value: &Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).expect("a value encodes into memory");
    bytes
}

/// The value under `key` of a map.
pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value
        .as_map()?
        .iter()
        .find(|(name, _)| name.as_text() == Some(key))
        .map(|(_, value)| value)
}

/// The text under `key`.
pub fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    get(value, key)?.as_text()
}

/// The bytes under `key`.
pub fn bytes<'a>(value: &'a Value, key: &str) -> Option<&'a [u8]> {
    get(value, key)?.as_bytes().map(Vec::as_slice)
}

/// The number under `key`.
pub fn number(value: &Value, key: &str) -> Option<u64> {
    get(value, key)?.as_integer()?.try_into().ok()
}

/// A public key of two halves, one classical and one post-quantum.
#[derive(Clone)]
pub struct Key {
    classical: VerifyingKey,
    quantum: ml_dsa_65::PublicKey,
}

impl Key {
    /// Reads `classical || ml_dsa_65`. A P-256 key is refused: no build in the sandbox makes one,
    /// and a key the oracle cannot use is reported and never passed over.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let split = bytes
            .len()
            .checked_sub(ML_PUBLIC)
            .ok_or("a public key is too short")?;
        let (classical, quantum) = bytes.split_at(split);
        let classical: [u8; 32] = classical
            .try_into()
            .map_err(|_| format!("a classical half of {split} bytes, which is not Ed25519"))?;
        Ok(Self {
            classical: VerifyingKey::from_bytes(&classical).map_err(|e| e.to_string())?,
            quantum: ml_dsa_65::PublicKey::try_from_bytes(
                quantum.try_into().map_err(|_| "a short ML-DSA key")?,
            )
            .map_err(str::to_owned)?,
        })
    }

    /// Reads the map `{ed, ml}` that a directory holds.
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let half = |name| bytes(value, name).ok_or_else(|| format!("a key has no `{name}`"));
        Self::from_bytes(&[half("ed")?, half("ml")?].concat())
    }

    /// The public half of two 32-byte seeds: a server's attestation key as its operator holds it.
    pub fn from_seeds(seeds: &[u8; 64]) -> Self {
        let (classical, quantum) = seeds.split_at(32);
        let secret = ed25519_dalek::SigningKey::from_bytes(classical.try_into().expect("32"));
        let (quantum, _) = ml_dsa_65::KG::keygen_from_seed(quantum.try_into().expect("32 bytes"));
        Self {
            classical: secret.verifying_key(),
            quantum,
        }
    }

    /// Whether both halves of `signature` cover `context || 0 || signed`.
    pub fn verifies(&self, context: &str, signed: &[u8], signature: &Value) -> bool {
        let message = [context.as_bytes(), &[0], signed].concat();
        let (Some(classical), Some(quantum)) = (bytes(signature, "ed"), bytes(signature, "ml"))
        else {
            return false;
        };
        let classical = Signature::from_slice(classical)
            .is_ok_and(|signature| self.classical.verify_strict(&message, &signature).is_ok());
        let quantum = <&[u8; 3309]>::try_from(quantum)
            .is_ok_and(|signature| self.quantum.verify(&message, signature, &[]));
        classical && quantum
    }
}

/// The devices of every account, each with the key that verifies its signatures.
#[derive(Default)]
pub struct Devices(BTreeMap<(Vec<u8>, Vec<u8>), Key>);

impl Devices {
    /// Takes the devices of a signed directory, once its signature verifies under `identity`.
    pub fn add(&mut self, document: &[u8], identity: &[u8]) -> Result<usize, String> {
        let document = decode(document)?;
        let core = get(&document, "core").ok_or("a directory has no core")?;
        let signature = get(&document, "signature").ok_or("a directory has no signature")?;
        if !Key::from_bytes(identity)?.verifies(DIRECTORY, &encode(core), signature) {
            return Err("a directory's signature does not verify".to_owned());
        }
        let user = bytes(core, "user_id").ok_or("a directory names no account")?;
        let devices = get(core, "devices")
            .and_then(Value::as_array)
            .ok_or("a directory has no devices")?;
        for device in devices {
            let id = bytes(device, "device_id").ok_or("a device has no id")?;
            let key = get(device, "dsk_public").ok_or("a device has no key")?;
            self.0
                .insert((user.to_vec(), id.to_vec()), Key::from_value(key)?);
        }
        Ok(devices.len())
    }

    /// How many devices are known.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether none is.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One link of a photo's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The SHA-256 of the record.
    pub hash: [u8; 32],
    /// The photo.
    pub asset: Vec<u8>,
    /// What was done.
    pub action: String,
    /// The record it follows.
    pub prior: Option<Vec<u8>>,
    /// The records a checkpoint stands for, oldest first, and the one before them.
    pub checkpoint: Option<(Vec<u8>, Vec<Vec<u8>>)>,
    /// The blob that holds the original.
    pub original: Vec<u8>,
    /// The blob that holds the metadata.
    pub metadata: Option<Vec<u8>>,
}

/// Verifies one provenance record: the device's signature, and that both copies of the link agree
/// (C2). The write signature needs an album key, which the oracle does not have; the page says so.
pub fn read_link(record: &[u8], devices: &Devices) -> Result<Link, String> {
    let value = decode(record)?;
    let manifest = get(&value, "manifest").ok_or("a record has no manifest")?;
    let core = get(manifest, "core").ok_or("a manifest has no core")?;
    let field = |name: &str| bytes(core, name).ok_or_else(|| format!("a manifest has no `{name}`"));
    let signer = (
        field("created_by_user")?.to_vec(),
        field("created_by_device")?.to_vec(),
    );
    let key = devices
        .0
        .get(&signer)
        .ok_or("no directory names the device that signed")?;
    let signature = get(manifest, "device_sig").ok_or("a manifest has no device signature")?;
    if !key.verifies(MANIFEST, &encode(core), signature) {
        return Err("the device's signature does not verify".to_owned());
    }
    if get(&value, "prior_provenance_hash") != get(core, "prior_provenance_hash") {
        return Err("the record and its manifest name different predecessors".to_owned());
    }
    let hashes = |value: &Value| -> Option<Vec<Vec<u8>>> {
        value
            .as_array()?
            .iter()
            .map(|h| h.as_bytes().cloned())
            .collect()
    };
    let checkpoint = match get(core, "checkpoint") {
        None => None,
        Some(checkpoint) => Some((
            bytes(checkpoint, "after")
                .ok_or("a checkpoint has no `after`")?
                .to_vec(),
            get(checkpoint, "replaced")
                .and_then(hashes)
                .ok_or("a checkpoint names no records")?,
        )),
    };
    Ok(Link {
        hash: sha256(record),
        asset: bytes(&value, "asset_id")
            .ok_or("a record names no photo")?
            .to_vec(),
        action: text(core, "action")
            .ok_or("a manifest has no action")?
            .to_owned(),
        prior: bytes(core, "prior_provenance_hash").map(<[u8]>::to_vec),
        checkpoint,
        original: field("ciphertext_hash")?.to_vec(),
        metadata: bytes(core, "metadata_blob_hash").map(<[u8]>::to_vec),
    })
}

/// Everything wrong with the history of one photo, given its records in any order: no `create`,
/// two of them, a fork, or a predecessor that is neither held nor stood for by a checkpoint.
pub fn check_chain(links: &[Link]) -> Vec<String> {
    let held: BTreeSet<&[u8]> = links.iter().map(|link| link.hash.as_slice()).collect();
    let released: BTreeSet<&[u8]> = links
        .iter()
        .filter_map(|link| link.checkpoint.as_ref())
        .flat_map(|(_, replaced)| replaced.iter().map(Vec::as_slice))
        .collect();
    let mut faults = Vec::new();
    let creates = links.iter().filter(|link| link.action == "create").count();
    if creates != 1 {
        faults.push(format!("{creates} records create it"));
    }
    let mut followed = BTreeSet::new();
    for link in links {
        let name = hex::encode(&link.hash[..6]);
        match &link.prior {
            None if link.action != "create" => {
                faults.push(format!("{name} is a {} that follows nothing", link.action));
            }
            Some(_) if link.action == "create" => {
                faults.push(format!("{name} is a create that follows something"));
            }
            Some(prior) => {
                if !held.contains(prior.as_slice()) && !released.contains(prior.as_slice()) {
                    faults.push(format!("what {name} follows is missing"));
                }
                if !followed.insert(prior.as_slice()) {
                    faults.push(format!("{name} follows a record that another one follows"));
                }
            }
            None => {}
        }
        if let Some((after, _)) = &link.checkpoint
            && !held.contains(after.as_slice())
        {
            faults.push(format!(
                "the record before what {name} stands for is missing"
            ));
        }
    }
    faults
}

/// What an owner's ledger says, once it has been checked.
#[derive(Debug, Default)]
pub struct Ledger {
    /// Everything wrong with it.
    pub faults: Vec<String>,
    /// How many entries it has.
    pub entries: usize,
    /// How many of them no signature covers yet.
    pub unsigned: usize,
    /// How many receipts it holds.
    pub receipts: usize,
    /// The blobs it took custody of, with the size it recorded.
    pub custody: BTreeMap<Vec<u8>, u64>,
    /// The addresses its receipts name.
    pub received: BTreeSet<Vec<u8>>,
    /// The hash of each directory document it names.
    pub directories: Vec<Vec<u8>>,
    /// The hash of each entry, in order: what the database's anchor is compared with.
    pub hashes: Vec<[u8; 32]>,
    /// The photos it says were purged.
    pub purged: BTreeSet<String>,
}

/// Reads an owner's ledger, its segments joined: frames of a big-endian length and an entry, each
/// linked to the one before (L1), and in them the owner's receipts, which are a chain of their own
/// (durability R2, R3).
pub fn read_ledger(segments: &[u8], key: &Key) -> Ledger {
    let mut ledger = Ledger::default();
    let mut rest = segments;
    let mut last: Option<[u8; 32]> = None;
    let mut last_receipt: Option<(u64, [u8; 32])> = None;
    while !rest.is_empty() {
        let Some((length, after)) = rest.split_first_chunk::<4>() else {
            ledger.faults.push("it ends inside a length".to_owned());
            break;
        };
        let length = u32::from_be_bytes(*length) as usize;
        if length == 0 || length > after.len() {
            ledger
                .faults
                .push(format!("it ends inside entry {}", ledger.entries + 1));
            break;
        }
        let (body, next) = after.split_at(length);
        rest = next;
        ledger.entries += 1;
        let place = ledger.entries;
        let entry = match decode(body) {
            Ok(entry) => entry,
            Err(error) => {
                ledger
                    .faults
                    .push(format!("entry {place} does not decode: {error}"));
                break;
            }
        };
        let Some(core) = get(&entry, "core") else {
            ledger.faults.push(format!("entry {place} has no core"));
            break;
        };
        if number(core, "seq") != Some(place as u64) {
            ledger
                .faults
                .push(format!("entry {place} does not say it is"));
        }
        if bytes(core, "prior_entry_hash") != last.as_ref().map(<[u8; 32]>::as_slice) {
            ledger
                .faults
                .push(format!("entry {place} does not follow the one before it"));
        }
        last = Some(sha256(body));
        ledger.hashes.push(sha256(body));
        ledger.unsigned += 1;
        if let Some(signature) = get(&entry, "server_sig").filter(|value| !value.is_null()) {
            if key.verifies(LEDGER, &encode(core), signature) {
                ledger.unsigned = 0;
            } else {
                ledger
                    .faults
                    .push(format!("entry {place}'s signature does not verify"));
            }
        } else if text(core, "version") == Some("owner-ledger/v1") {
            // Only a later version leaves an entry to the next signature.
            ledger
                .faults
                .push(format!("entry {place} has no signature"));
        }
        if let Some(event) = get(core, "event") {
            read_event(event, key, &mut ledger, &mut last_receipt);
        } else {
            ledger.faults.push(format!("entry {place} says nothing"));
        }
    }
    ledger
}

fn read_event(
    event: &Value,
    key: &Key,
    ledger: &mut Ledger,
    last_receipt: &mut Option<(u64, [u8; 32])>,
) {
    if matches!(text(event, "action"), Some("purge" | "purged"))
        && let Some(asset) = text(event, "asset_id")
    {
        ledger.purged.insert(asset.to_owned());
    }
    if let (Some(address), Some(size), None) = (
        bytes(event, "content_hash"),
        number(event, "size"),
        get(event, "receipt"),
    ) {
        ledger.custody.insert(address.to_vec(), size);
    }
    if let Some(document) = bytes(event, "document_hash") {
        ledger.directories.push(document.to_vec());
    }
    let Some(receipt) = get(event, "receipt").filter(|value| !value.is_null()) else {
        return;
    };
    ledger.receipts += 1;
    match read_receipt(receipt, key) {
        Err(fault) => ledger.faults.push(fault),
        Ok(seen) => {
            let hash = sha256(&encode(receipt));
            let follows = match (*last_receipt, &seen.prior) {
                (None, None) => seen.position == 1,
                (Some((position, last)), Some(prior)) => {
                    seen.position == position + 1 && prior.as_slice() == last
                }
                _ => false,
            };
            // The same receipt twice is a copy, from a retry.
            let again = last_receipt.is_some_and(|(_, last)| last == hash);
            if !follows && !again {
                ledger.faults.push(format!(
                    "receipt {} does not follow the one before it",
                    seen.position
                ));
            }
            if ledger
                .custody
                .get(&seen.address)
                .is_some_and(|size| *size != seen.size)
            {
                ledger.faults.push(format!(
                    "receipt {} gives another size than its custody",
                    seen.position
                ));
            }
            ledger.received.insert(seen.address);
            *last_receipt = Some((seen.position, hash));
        }
    }
}

/// What a verified receipt says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Its place in its owner's chain.
    pub position: u64,
    /// The hash of the receipt before it.
    pub prior: Option<Vec<u8>>,
    /// The blob it is for.
    pub address: Vec<u8>,
    /// That blob's size.
    pub size: u64,
    /// The photo.
    pub asset: String,
    /// What the blob is of it.
    pub role: String,
}

/// Verifies one custody receipt under a server's key.
pub fn read_receipt(receipt: &Value, key: &Key) -> Result<Receipt, String> {
    let core = get(receipt, "core").ok_or("a receipt has no core")?;
    let signature = get(receipt, "server_sig").ok_or("a receipt has no signature")?;
    let position = number(core, "receipt_seq").ok_or("a receipt has no position")?;
    if !key.verifies(RECEIPT, &encode(core), signature) {
        return Err(format!("receipt {position}'s signature does not verify"));
    }
    Ok(Receipt {
        position,
        prior: bytes(core, "prior_receipt_hash").map(<[u8]>::to_vec),
        address: bytes(core, "ciphertext_hash")
            .ok_or("a receipt names no blob")?
            .to_vec(),
        size: number(core, "size").ok_or("a receipt has no size")?,
        asset: text(core, "asset_id")
            .ok_or("a receipt names no photo")?
            .to_owned(),
        role: text(core, "blob_role")
            .ok_or("a receipt does not say what its blob is")?
            .to_owned(),
    })
}

#[cfg(test)]
mod tests;
