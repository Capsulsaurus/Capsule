use std::fs;

use tempfile::TempDir;

use super::*;

fn write(dir: &Path, record: Record, id: &Uuid, bytes: &[u8]) {
    fs::create_dir_all(dir).unwrap();
    fs::write(record.path_in(dir, id), bytes).unwrap();
}

#[test]
fn the_records_of_an_asset_are_one_set_for_each_folder() {
    let media = TempDir::new().unwrap();
    let (first, second) = (media.path().join("2020/2020-01"), media.path().join("2021"));
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    for record in [
        Record::Chain,
        Record::Sidecar,
        Record::SealedMetadata,
        Record::Receipts,
    ] {
        write(&first, record, &a, b"a");
    }
    write(&second, Record::Chain, &a, b"a");
    write(&second, Record::Sidecar, &b, b"b");
    fs::write(first.join(format!("{}.jpg", a.simple())), "photo").unwrap();
    fs::create_dir(Record::Chain.path_in(&first, &b)).unwrap();

    let listed = list(media.path(), |_, _| ());

    let found: Vec<_> = (listed.sets.iter())
        .map(|set| {
            let seen = set.seen;
            (
                set.asset_id,
                listed.folders[set.folder].clone(),
                [seen.chain, seen.sidecar, seen.sealed].map(Seen::is_there),
            )
        })
        .collect();
    let mut of_a = vec![
        (a, first, [true, true, true]),
        (a, second.clone(), [true, false, false]),
    ];
    of_a.sort_by_key(|(_, dir, _)| listed.folders.iter().position(|known| known == dir));
    of_a.push((b, second, [false, true, false]));
    assert_eq!(found, of_a);
    assert!(listed.is_whole);
}

#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_listed_is_told() {
    use std::os::unix::fs::PermissionsExt as _;
    let media = TempDir::new().unwrap();
    let dir = media.path().join("2020");
    write(&dir, Record::Chain, &Uuid::from_u128(1), b"a");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let is_root = fs::read_dir(&dir).is_ok();
    let listed = list(media.path(), |_, _| ());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(is_root || !listed.is_whole);
}

#[cfg(unix)]
#[test]
fn what_was_read_is_known_with_its_state_and_what_is_not_there_as_that() {
    let dir = TempDir::new().unwrap();
    let id = Uuid::from_u128(1);
    write(dir.path(), Record::Chain, &id, b"chain");
    let (records, states) = Records::read_known(dir.path(), &id);
    assert_eq!(records.chain.unwrap(), b"chain");
    assert_eq!(records.sidecar.unwrap_err().kind(), ErrorKind::NotFound);
    let states = states.unwrap();
    assert!(states.chain.is_some() && states.sidecar.is_none() && states.sealed.is_none());
    assert!(list(dir.path(), |_, _| ()).sets[0].is_still(&states));

    // A folder under the name of a sidecar opens and does not read.
    fs::create_dir(Record::Sidecar.path_in(dir.path(), &id)).unwrap();
    let (records, states) = Records::read_known(dir.path(), &id);
    assert!(records.sidecar.is_err());
    assert_eq!(states, None);
}
