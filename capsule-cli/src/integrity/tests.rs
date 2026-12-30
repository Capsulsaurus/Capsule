use super::*;

const EVERY: [Damage; 14] = [
    Damage::OriginalWithoutRecord,
    Damage::SidecarUnreadable,
    Damage::SidecarRefused,
    Damage::ChainMissing,
    Damage::ChainUnreadable,
    Damage::ChainRefused,
    Damage::MetadataLost,
    Damage::OriginalCorrupt,
    Damage::OriginalMissing,
    Damage::OriginalUnreadable,
    Damage::RecordUnreadable,
    Damage::Misplaced,
    Damage::FilesTwice,
    Damage::FilesMissing,
];

fn shown(damage: Damage, repair: bool) -> String {
    let elsewhere = matches!(damage, Damage::Misplaced | Damage::FilesTwice);
    let report = CheckReport {
        assets: 1,
        originals_hashed: 1,
        findings: vec![CheckedFinding {
            asset_id: Uuid::nil(),
            path: "/my photos/media/2020/2020-12/file".into(),
            damage,
            server_copy: false,
            file_name: Some("holiday.jpg".to_owned()),
            found_at: elsewhere.then(|| "/my photos/media/other".into()),
            records: Vec::new(),
            longer_history: None,
            shares_folder: false,
            hidden: false,
            repaired: false,
            reason: None,
        }],
        ..CheckReport::default()
    };
    render(&report, repair, Path::new("/my photos"))
}

/// Whoever reads the report may just have lost photos. Each finding says what to do next in everyday
/// words, before a repair and after one that did not help.
#[test]
fn every_problem_says_what_to_do_in_everyday_words() {
    for damage in EVERY {
        for repair in [false, true] {
            let shown = shown(damage, repair);
            println!("--- {damage:?}, repair: {repair}\n{shown}");
            let steps = [
                "To put back",
                "Do these in order",
                "opy it to a folder",
                "put that folder",
                "Put this one file back",
                "put this one file back",
                "put them back",
                "Move ",
            ];
            assert!(steps.iter().any(|step| shown.contains(step)), "{shown}");
            for word in [
                "sidecar",
                "provenance",
                "asset",
                "sealed",
                "record",
                "digest",
            ] {
                assert!(!shown.contains(word), "{word} in: {shown}");
            }
            assert!(shown.contains("deleted nothing") || shown.contains("changed nothing"));
        }
    }
}

/// A command in the report runs as it is copied, and reads every photo again only if this check did.
#[test]
fn a_command_in_the_report_can_be_copied() {
    let shown = shown(Damage::OriginalMissing, false);
    let command = "    capsule library check --library '/my photos' --content --repair";
    assert!(shown.contains(&format!("{command}\n")), "{shown}");
    assert!(shown.contains(&format!("{command} --from <FOLDER>\n")));
    let commands = Commands {
        library: Path::new("/it's here"),
        content: false,
    };
    assert_eq!(
        commands.repair(),
        r"capsule library check --library '/it'\''s here' --repair"
    );
}

/// A folder in which other photos are in their place is never to be moved: the files are named.
#[test]
fn a_folder_that_others_belong_in_is_not_to_be_moved() {
    let found = |shares_folder| CheckedFinding {
        asset_id: Uuid::nil(),
        path: "/l/media/2020/2020-12".into(),
        damage: Damage::Misplaced,
        server_copy: false,
        file_name: Some("holiday.jpg".to_owned()),
        found_at: Some("/l/media/2011/2011-07".into()),
        records: ["a", "b", "c"].map(str::to_owned).to_vec(),
        longer_history: None,
        shares_folder,
        hidden: false,
        repaired: false,
        reason: None,
    };
    let shown = |shares_folder| {
        let report = CheckReport {
            findings: vec![found(shares_folder)],
            ..CheckReport::default()
        };
        render(&report, false, Path::new("/l"))
    };
    let shared = shown(true);
    assert!(shared.contains("Do not move or rename that folder"));
    assert!(shared.contains(&Uuid::nil().simple().to_string()));
    assert!(!shared.contains("Move or rename the folder back"));
    assert!(shown(false).contains("Move or rename the folder back"));
}
