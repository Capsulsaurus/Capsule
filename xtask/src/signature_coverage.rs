//! The registry of signed objects: who signs each, what is signed, who checks it.
//!
//! [Signature coverage] is the page. Its tables are written from [`CLIENT`] and [`SERVER`]
//! through [`doc_tables`](crate::doc_tables). An object under a hybrid key names its
//! [`SignedKind`], and the page shows the context that kind has in the code.
//!
//! The kinds come from the code twice. Every kind of the closed enum has one row, and every kind
//! that production code signs is one of them: a kind nothing signs is a fault, because its row
//! would describe a signature that does not exist.
//!
//! What this cannot see is an object with no kind: MLS and what is planned. Those rows are kept by hand, and so are the words in every row.
//!
//! [Signature coverage]: https://docs/design/core/crypto/signature-coverage/

use std::collections::BTreeSet;
use std::path::Path;

use capsule_core::crypto::signed_kind::SignedKind;
use eyre::{Context, Result, bail};
use regex::Regex;
use tracing::debug;

use crate::doc_tables::{Table, markdown};
use crate::rust_sources::production_sources;

/// Repo-relative path of the page.
pub(crate) const PAGE: &str =
    "capsule-docs/src/content/docs/design/core/crypto/signature-coverage.md";

/// One signed object, whose table has `N` columns after the object and its context.
struct Row<const N: usize> {
    object: &'static str,
    /// The kinds it is signed as. Empty for one that no hybrid key signs yet.
    kinds: &'static [SignedKind],
    cells: &'static [&'static str; N],
}

const CLIENT_COLUMNS: [&str; 5] = [
    "Signer",
    "Signed bytes",
    "Client checks",
    "Server checks",
    "Status",
];

/// `Client-Signed Objects` on the page.
const CLIENT: &[Row<5>] = &[
    Row {
        object: "Asset manifest",
        kinds: &[SignedKind::AssetManifest],
        cells: &[
            "Sealing device **and** epoch write key",
            "Core",
            "Both",
            "Device, at finalize, canonical bytes",
            "Built",
        ],
    },
    Row {
        object: "Provenance record",
        kinds: &[],
        cells: &[
            "Its manifest",
            "The link, mirrored in the manifest",
            "Mirror and chain",
            "Mirror and advance",
            "Built",
        ],
    },
    Row {
        object: "Derivative manifest",
        kinds: &[SignedKind::DerivativeManifest],
        cells: &[
            "Generating device **and** epoch write key",
            "Core",
            "Both",
            "Device signature, directory, revocation, and envelope agreement (:rule[C8])",
            "Built",
        ],
    },
    Row {
        object: "Sidecar",
        kinds: &[SignedKind::Sidecar],
        cells: &[
            "The writing device, which it names",
            "Map without `signature`",
            "The named device in the account's directory, the manifest's creator and hash",
            "Sealed",
            "Built",
        ],
    },
    Row {
        object: "Album and stack documents",
        kinds: &[SignedKind::AlbumDoc, SignedKind::StackDoc],
        cells: &[
            "The writing device, which it names",
            "Map without `signature`",
            "The named device in the account's directory",
            "Sealed",
            "Built",
        ],
    },
    Row {
        object: "Album-group assertion",
        kinds: &[SignedKind::GroupAssertion],
        cells: &[
            "The writing device, which it names",
            "Map without `signature`, with the carrying album's id",
            "The named device in the directory held of the album's owner, at the open and at the merge",
            "Sealed",
            "Built in the library",
        ],
    },
    Row {
        object: "Device directory",
        kinds: &[SignedKind::DeviceDirectory],
        cells: &[
            "User IK",
            "Core",
            "IK, or a rotation the pinned recovery key signed. Version floor kept across restarts",
            "IK anchor, version advance of at most 65,536",
            "Built",
        ],
    },
    Row {
        object: "Revoke-all proof",
        kinds: &[SignedKind::RevokeAll],
        cells: &["User IK", "The challenge", "", "IK anchor", "Built"],
    },
    Row {
        object: "Album roster",
        kinds: &[SignedKind::AlbumRoster],
        cells: &[
            "An owner's device",
            "`AlbumRoster`",
            "None",
            "Device, unrevoked, version step",
            "Built on the server",
        ],
    },
    Row {
        object: "Upgrade intent",
        kinds: &[SignedKind::UpgradeIntent],
        cells: &[
            "Proposing device",
            "`UpgradeIntent`, `album_id` included",
            "Device, unrevoked, this album, the proposer's own leaf",
            "Device, unrevoked, this album",
            "Built in core",
        ],
    },
    Row {
        object: "MLS leaf",
        kinds: &[SignedKind::LeafNode],
        cells: &[
            "Device, beside the message that brings the leaf",
            "The whole leaf node",
            "Every member at the commit and every joiner at the Welcome, under a verified directory",
            "",
            "Built in core",
        ],
    },
    Row {
        object: "MLS KeyPackage",
        kinds: &[SignedKind::KeyPackage],
        cells: &[
            "Device",
            "The whole KeyPackage",
            "The device that adds it, before it uses a key in it",
            "",
            "Built in core",
        ],
    },
    Row {
        object: "MLS commits, messages, GroupInfo",
        kinds: &[],
        cells: &[
            "Leaf key, Ed25519",
            "As MLS defines",
            "OpenMLS",
            "",
            "Built in core",
        ],
    },
    Row {
        object: "Epoch attestation",
        kinds: &[SignedKind::EpochAttestation],
        cells: &[
            "Album admin key",
            "Album, epoch and write-tier public key",
            "Whole ledger, on load and on each verification",
            "",
            "Built",
        ],
    },
    Row {
        object: "Backup manifest",
        kinds: &[SignedKind::BackupManifest],
        cells: &[
            "Exporting device",
            "Core, also under an HMAC ([](/design/backup-recovery/#container-format))",
            "On restore, under the account's directory",
            "",
            "Built",
        ],
    },
    Row {
        object: "Share record",
        kinds: &[SignedKind::ShareRecord],
        cells: &[
            "A key made for the one link",
            "The record as sealed, with the scope or its hash in it",
            "Against the key's hash, which the URL carries",
            "Sealed",
            "Built",
        ],
    },
    Row {
        object: "Peering hello",
        kinds: &[SignedKind::PeeringHello],
        cells: &["Device", "Role and TLS exporter", "Both peers", "", "Built"],
    },
    Row {
        object: "Delegation hand-off",
        kinds: &[],
        cells: &[
            "None of its own",
            "The sealed bundle's manifests",
            "Every member against the signed manifest",
            "As the manifest",
            "Built",
        ],
    },
    Row {
        object: "Hand-off registration and withdrawal",
        kinds: &[
            SignedKind::HandOffRegistration,
            SignedKind::HandOffWithdrawal,
        ],
        cells: &[
            "The origin device, which it names",
            "The statement",
            "",
            "The named device in the account's directory, unrevoked",
            "Built",
        ],
    },
    Row {
        object: "Hand-off start",
        kinds: &[SignedKind::HandOffStart],
        cells: &[
            "The courier device, which it names",
            "The statement",
            "",
            "The named device in the account's directory, unrevoked, as registered",
            "Built",
        ],
    },
    Row {
        object: "Registration proof",
        kinds: &[SignedKind::Registration],
        cells: &[
            "User IK",
            "The address and the server's published id",
            "",
            "Proof of possession, before the account is created",
            "Built",
        ],
    },
    Row {
        object: "Identity rotation",
        kinds: &[SignedKind::IdentityRotation],
        cells: &[
            "Recovery key in force",
            "The account, both identity keys and the directory version that first carries the change",
            "",
            "Server, and every reader that pinned the recovery key",
            "Built",
        ],
    },
    Row {
        object: "Recovery-key change",
        kinds: &[SignedKind::RecoveryKeyChange],
        cells: &[
            "Recovery key in force",
            "The account, both recovery keys and the directory version that first carries the change",
            "",
            "Every reader that pinned the recovery key",
            "Built",
        ],
    },
    Row {
        object: "Escrow write",
        kinds: &[SignedKind::EscrowWrite],
        cells: &[
            "Root slot: the new recovery key, and the one in force or the User IK. Album slot: a device",
            "The account, the slot, the blob's hash and the generation; for the root slot the recovery key and which key authorizes",
            "",
            "Server, and the device that recovers",
            "Built",
        ],
    },
    Row {
        object: "Account id change",
        kinds: &[SignedKind::AccountId],
        cells: &[
            "User IK",
            "The account's present id, the id asked for and the server's published id",
            "",
            "Server, for an account that holds nothing, once",
            "Built",
        ],
    },
    Row {
        object: "Account revocation certificate",
        kinds: &[SignedKind::AccountRevocation],
        cells: &[
            "User IK",
            "The account and the time",
            "The key pinned for the account",
            "IK anchor, once",
            "Built",
        ],
    },
    Row {
        object: "Moderation appeal",
        kinds: &[],
        cells: &[
            "User IK",
            "",
            "",
            "",
            "Planned [#1612](https://github.com/Capsulsaurus/Capsule/issues/1612)",
        ],
    },
    Row {
        object: "Sponsorship record",
        kinds: &[SignedKind::SponsorshipRecord],
        cells: &[
            "Sponsor IK",
            ":rule[design/protocol/identity/sponsored-accounts#F8]",
            "The chain it has",
            "",
            "Records only",
        ],
    },
    Row {
        object: "Release request",
        kinds: &[SignedKind::ReleaseRequest],
        cells: &[
            "New IK and device key",
            ":rule[design/protocol/identity/sponsored-accounts#F4]",
            "The hash the release names",
            "",
            "Records only",
        ],
    },
    Row {
        object: "Admission of a late record",
        kinds: &[SignedKind::LateCreateAdmission],
        cells: &[
            "Admitting device **and** current epoch's write key",
            "Album, asset id, statement hash, epoch, account and device",
            "Both, the epoch current and the device unrevoked",
            "Not sent",
            "Built on clients",
        ],
    },
    Row {
        object: "Album activity",
        kinds: &[],
        cells: &[
            "Leaf key",
            "The MLS message",
            "The group",
            "",
            "Planned [#1295](https://github.com/Capsulsaurus/Capsule/issues/1295)",
        ],
    },
    Row {
        object: "Library-settings operation",
        kinds: &[],
        cells: &[
            "Device",
            "[](/design/metadata/#the-library-settings-document)",
            "",
            "Sealed",
            "Planned [#1454](https://github.com/Capsulsaurus/Capsule/issues/1454)",
        ],
    },
];

const SERVER_COLUMNS: [&str; 4] = ["Signer", "Signed bytes", "Verifier", "Status"];

/// `Server-Signed Objects` on the page.
const SERVER: &[Row<4>] = &[
    Row {
        object: "Custody receipt",
        kinds: &[SignedKind::CustodyReceipt],
        cells: &[
            "Attestation key, hybrid",
            "Core",
            "Client, pinned key",
            "Built; `custody-receipt/v2` since version 1's server-wide chain",
        ],
    },
    Row {
        object: "Storage attestation",
        kinds: &[SignedKind::StorageAttestation],
        cells: &[
            "Attestation key, hybrid",
            "Core, with the client's nonce",
            "Client, pinned key",
            "Built",
        ],
    },
    Row {
        object: "Owner-ledger entry",
        kinds: &[SignedKind::LedgerEntry],
        cells: &[
            "Attestation key, hybrid",
            "Core, and through the chain every entry before it",
            "Server",
            "Built",
        ],
    },
    Row {
        object: "Attestation-key succession",
        kinds: &[SignedKind::AttestationKeySuccession],
        cells: &[
            "The attestation key before it, hybrid",
            "Schema version, server origin, the new key and its id, and its start time",
            "Client",
            "Built",
        ],
    },
    Row {
        object: "Federation requests, hints and reports",
        kinds: &[
            SignedKind::FederationRequest,
            SignedKind::FederationHint,
            SignedKind::FederationReport,
        ],
        cells: &[
            "Operational key, hybrid",
            "Context and claims",
            "Peer server, pinned key",
            "Built, off by default",
        ],
    },
    Row {
        object: "Federation capability",
        kinds: &[SignedKind::FederationCapability],
        cells: &[
            "Operational key, hybrid",
            "Header and claims",
            "Issuing server; the peer, pinned key",
            "Built, off by default",
        ],
    },
    Row {
        object: "Session token",
        kinds: &[SignedKind::SessionToken],
        cells: &[
            "Operational key, hybrid",
            "Header and claims",
            "Server",
            "Built",
        ],
    },
    Row {
        object: "Moderation entry",
        kinds: &[SignedKind::ModerationEntry],
        cells: &[
            "Server attestation key, hybrid",
            "The entry: account, number, the entry before it, action, assets, reason and time",
            "Client, against the entries it kept",
            "Built",
        ],
    },
    Row {
        object: "Relay wake (`capsule/relay-wake/v1`)",
        kinds: &[],
        cells: &[
            "Server",
            "Relay origin, handle and time",
            "Push relay",
            "Planned [#1618](https://github.com/Capsulsaurus/Capsule/issues/1618)",
        ],
    },
];

/// The tables of the page, after proving them complete against the sources under `root`.
pub(crate) fn tables(root: &Path) -> Result<Vec<Table>> {
    let rows: Vec<SignedKind> = CLIENT
        .iter()
        .flat_map(|row| row.kinds)
        .chain(SERVER.iter().flat_map(|row| row.kinds))
        .copied()
        .collect();
    let mut signed = BTreeSet::new();
    for (file, source) in production_sources(root)? {
        for kind in kinds_signed(&source)? {
            debug!(kind, file, "found a signing call");
            signed.insert(kind);
        }
    }
    let faults = faults(&rows, &signed);
    if !faults.is_empty() {
        bail!(
            "the registry of signed objects (xtask/src/signature_coverage.rs) does not match the \
             code:\n  {}",
            faults.join("\n  ")
        );
    }
    Ok(vec![
        Table {
            name: "client-signed",
            markdown: render(CLIENT_COLUMNS, CLIENT),
        },
        Table {
            name: "server-signed",
            markdown: render(SERVER_COLUMNS, SERVER),
        },
    ])
}

fn render<const N: usize>(columns: [&str; N], rows: &[Row<N>]) -> String {
    let header: Vec<&str> = ["Object", "Context"].into_iter().chain(columns).collect();
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let contexts: Vec<String> = row
                .kinds
                .iter()
                .map(|kind| format!("`{}`", kind.context()))
                .collect();
            [row.object.to_string(), contexts.join("<br/>")]
                .into_iter()
                .chain(row.cells.iter().map(ToString::to_string))
                .collect()
        })
        .collect();
    markdown(&header, &cells)
}

/// Everything wrong between the kinds that have a row, the closed enum, and the kinds the code
/// signs.
fn faults(rows: &[SignedKind], signed: &BTreeSet<String>) -> Vec<String> {
    let mut faults = Vec::new();
    for kind in SignedKind::ALL {
        match rows.iter().filter(|row| *row == kind).count() {
            0 => faults.push(format!("{kind:?} has no row")),
            1 => {}
            _ => faults.push(format!("{kind:?} has more than one row")),
        }
        if !signed.contains(&format!("{kind:?}")) {
            faults.push(format!("no production code signs {kind:?}"));
        }
    }
    faults
}

/// The names of the kinds `source` passes to a `sign` or `sign_token` call, or gives a statement
/// as its `KIND`, which one generic call signs.
fn kinds_signed(source: &str) -> Result<Vec<String>> {
    let call =
        Regex::new(r"(?:\bsign(?:_token)?\(\s*|\bKIND: SignedKind = )(?:\w+::)*SignedKind::(\w+)")
            .context("the pattern compiles")?;
    Ok(call
        .captures_iter(source)
        .map(|found| found[1].to_string())
        .collect())
}

#[cfg(test)]
mod tests;
