use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::moderation_record::{MODERATION_ENTRY_VERSION, ModerationEntryCore};
use capsule_core::crypto::signed_kind::SignedKind;

use super::*;
use crate::verify::{AssetVerifyOutcome, AssetVerifyStatus, BlobVerifyOutcome};

fn entry(seq: u64, action: &str, assets: &[&str]) -> ModerationEntry {
    let core = ModerationEntryCore {
        version: MODERATION_ENTRY_VERSION.to_owned(),
        server_id: "capsule.example".to_owned(),
        server_key_id: Hash32([1; 32]),
        account: "ada".to_owned(),
        seq,
        prior_entry_hash: None,
        action: action.to_owned(),
        assets: assets.iter().map(|&asset| asset.to_owned()).collect(),
        reason: None,
        recorded_at: "2026-12-24T00:00:00Z".to_owned(),
        unknown: std::collections::BTreeMap::new(),
    };
    let key = HybridSigningKey::from_seed64(&[1; 64]);
    ModerationEntry {
        server_sig: key.sign(SignedKind::ModerationEntry, &core.signing_bytes()),
        core,
    }
}

/// A verify run in which the server has every file of `assets` and serves none of them.
fn withholding(assets: &[&str]) -> VerifySummary {
    VerifySummary {
        outcomes: assets
            .iter()
            .map(|&asset| AssetVerifyOutcome {
                asset_id: asset.to_owned(),
                status: AssetVerifyStatus::NotDurable,
                checked_at: None,
                blobs: vec![BlobVerifyOutcome {
                    hash: "00".to_owned(),
                    role: "original",
                    stored: true,
                    indexed: true,
                    retrievable: false,
                    deep: None,
                }],
                attestation_stored: false,
                error: None,
            })
            .collect(),
        ..VerifySummary::default()
    }
}

fn served(suspended: bool, unsigned: usize) -> ServedRecord {
    ServedRecord {
        suspended_since: suspended.then(|| "2026-12-24T00:00:00Z".to_owned()),
        entries: Vec::new(),
        unsigned,
    }
}

#[test]
fn an_effect_with_an_entry_is_explained() {
    let kept = [
        entry(1, "suspended", &[]),
        entry(2, "taken_down", &["held"]),
    ];
    let report = judge(
        &served(true, 0),
        Ok(()),
        &kept,
        Some(&withholding(&["held"])),
    );
    assert_eq!(report.unexplained, []);
    assert_eq!(report.fault, None);
    let actions: Vec<_> = report.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["suspended", "taken_down"]);
}

#[test]
fn an_effect_without_an_entry_is_reported() {
    let kept = [
        entry(1, "taken_down", &["released"]),
        entry(2, "hold_lifted", &["released"]),
    ];
    let withheld = withholding(&["never-named", "released"]);
    let report = judge(&served(true, 3), Ok(()), &kept, Some(&withheld));
    let photo = |asset: &str| Unexplained::WithheldPhoto {
        asset_id: asset.to_owned(),
    };
    assert_eq!(
        report.unexplained,
        [
            Unexplained::Suspension,
            Unexplained::UnsignedActions { count: 3 },
            photo("never-named"),
            photo("released"),
        ]
    );
}

#[test]
fn a_record_cut_short_is_a_fault_that_still_shows_what_was_kept() {
    let kept = [entry(1, "suspended", &[])];
    let fault = Err(RecordFault::Gap { seq: 1 });
    let report = judge(&served(false, 0), fault, &kept, None);
    assert_eq!(
        report.fault.as_deref(),
        Some("entry 1 is missing from the record")
    );
    assert_eq!(report.entries.len(), 1);
}
