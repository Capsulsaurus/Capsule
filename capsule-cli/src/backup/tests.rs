use super::*;

/// A photo of a newer version is refused although its file is sound, so the summary of a check does
/// not call it damaged.
#[test]
fn a_check_does_not_call_a_photo_of_a_newer_version_damaged() {
    let asset_id = Uuid::now_v7();
    let reason = "a newer version of Capsule wrote its metadata".to_owned();
    let import = || BackupImport {
        carried: 1,
        refused: vec![capsule_library::lifecycle::RefusedAsset {
            asset_id,
            reason: reason.clone(),
        }],
        verdicts: vec![(
            asset_id,
            RestoreVerdict::Refused {
                reason: reason.clone(),
            },
        )],
        ..BackupImport::default()
    };
    let file = Path::new("backup.tar");

    let check = Checked::new(file, false, import());
    let failure = check.shortfall().expect("a refused photo is a failure");
    assert_eq!(failure.kind, Kind::Integrity);
    assert!(
        failure.message.contains("need a newer version of Capsule"),
        "{}",
        failure.message
    );
    assert_eq!(check.photos[0].outcome, Outcome::Refused);
    assert_eq!(check.photos[0].reason.as_deref(), Some(reason.as_str()));

    let restore = Checked::new(file, true, import());
    let failure = restore.shortfall().expect("a refused photo is a failure");
    assert_eq!(failure.kind, Kind::Partial);
}
