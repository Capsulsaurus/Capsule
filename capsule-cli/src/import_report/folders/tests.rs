use std::collections::HashMap;

use capsule_core::domain::MemberRole;
use capsule_core::import::scan::ImportCandidate;
use capsule_core::metadata::AssetType;
use capsule_library::import::{ImportActionPlan, ImportDecision, PlanCounts};

use super::*;

const LOOSE: Uuid = Uuid::from_u128(1);
const HELD: Uuid = Uuid::from_u128(2);

fn candidate(path: &str) -> ImportCandidate {
    ImportCandidate {
        source_paths: vec![path.into()],
        detected_type: AssetType::Photo,
        stack_type: None,
        detection_method: None,
        detection_key: None,
        members: vec![(path.into(), MemberRole::Primary)],
    }
}

/// The report of `files` below `/s` and `/t`, where the library has the album `a`.
fn report(files: &[(&str, Filed)], albums_of: impl Fn(&Uuid) -> Vec<Uuid>) -> FolderReport {
    let candidates: Vec<_> = files.iter().map(|(path, _)| candidate(path)).collect();
    let scan = ScanResult {
        candidates: candidates.clone(),
        ..ScanResult::default()
    };
    let sources = ["/s".into(), "/t".into()];
    let folders = FolderAlbums::new(&scan, &sources, &[(HELD, "a".to_owned())]).unwrap();
    let plan = ImportActionPlan {
        actions: candidates
            .into_iter()
            .map(|candidate| (candidate, ImportDecision::Import))
            .collect(),
        counts: PlanCounts::default(),
        unfit: vec![],
        suspects: std::collections::BTreeMap::new(),
        lost: Default::default(),
        looked: HashMap::new(),
        notes: Vec::new(),
        seen: HashMap::new(),
        streaming_recommended: None,
        album: None,
        roots: Vec::new(),
        unread: std::collections::BTreeMap::new(),
    };
    let loose = AlbumRef {
        id: Some(LOOSE),
        name: "Imports".to_owned(),
    };
    let files = files
        .iter()
        .map(|(path, filed)| ((*path).to_owned(), filed.clone()));
    FolderReport::new(&folders, &plan, &loose, files, |_| None, albums_of)
}

#[test]
fn a_person_reads_where_each_folder_goes_and_what_stays_elsewhere() {
    let first = || Filed::CopyOf("/s/b/1.jpg".to_owned());
    let files = [
        ("/s/a/1.jpg", Filed::Imported),
        ("/s/b/1.jpg", Filed::Imported),
        // The same new album, so the photo is where it belongs.
        ("/t/b/2.jpg", first()),
        ("/s/a/2.jpg", first()),
        ("/s/3.jpg", first()),
    ];
    assert_eq!(
        report(&files, |_| Vec::new()).lines(),
        [
            "By album:",
            "  /s/a -> a: 1 file(s)",
            "  /s/b -> b (new): 1 file(s)",
            "  /t/b -> b: 0 file(s)",
            "  (in no folder) -> Imports: 0 file(s)",
            "1 duplicate(s) of a photo that is not in the album of their folder. The photo stays \
             where it is; `capsule album add` puts it in another album as well.",
        ]
    );
}

#[test]
fn a_photo_that_is_in_the_folders_album_as_well_is_not_elsewhere() {
    let files = [("/s/a/1.jpg", Filed::HeldBy(Uuid::from_u128(9)))];
    assert_eq!(report(&files, |_| vec![LOOSE, HELD]).in_other_album, 0);
    assert_eq!(report(&files, |_| vec![LOOSE]).in_other_album, 1);
    // One in the trash is in no album.
    assert_eq!(report(&files, |_| Vec::new()).in_other_album, 1);
}
