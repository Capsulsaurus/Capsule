use capsule_core::crypto::hash::hash_bytes;
use capsule_core::domain::StackType;
use capsule_core::import::group::group_by_stem;

use super::*;
use crate::import::archive::SourceStat;

/// What was seen of a file with `bytes`.
fn seen(bytes: &[u8]) -> SeenSource {
    let (hash, only_zeros) = hash_and_watch(bytes).unwrap();
    assert_eq!(hash, hash_bytes(bytes));
    SeenSource {
        stat: Some(SourceStat {
            len: bytes.len() as u64,
            modified: None,
        }),
        hash: Some(hash),
        only_zeros,
        damage: None,
    }
}

fn said(why: &ImportOutcome) -> String {
    match why {
        ImportOutcome::Empty(why) => why.to_string(),
        ImportOutcome::Damaged(why) => why.to_string(),
        other => panic!("{other:?}"),
    }
}

type Left = Vec<(String, MemberRole)>;

/// The names left of the one candidate that `files` make, whether it is a stack, and the names taken
/// out with the reason.
fn left_of(files: &[(&str, &[u8])]) -> (Left, bool, Vec<(String, String)>) {
    let paths: Vec<PathBuf> = files.iter().map(|(name, _)| PathBuf::from(name)).collect();
    let candidates = group_by_stem(&paths);
    let [candidate] = &candidates[..] else {
        panic!("one candidate, not {candidates:?}");
    };
    let bytes = |path: &PathBuf| {
        files
            .iter()
            .find(|(name, _)| path.ends_with(name))
            .unwrap()
            .1
    };
    let read: Vec<(PathBuf, SeenSource)> = candidate
        .members
        .iter()
        .map(|(path, _)| (path.clone(), seen(bytes(path))))
        .collect();
    let filled = without_unfit(candidate, read, |(_, seen)| Some(*seen), |_| false);
    let empty = filled.unfit.iter();
    let empty = empty.map(|(path, why)| (path.display().to_string(), said(why)));
    let empty = empty.collect();
    let Some(left) = filled.candidate else {
        assert!(filled.files.is_empty());
        return (Vec::new(), false, empty);
    };
    let read: Vec<&PathBuf> = filled.files.iter().map(|(path, _)| path).collect();
    assert_eq!(read, left.source_paths.iter().collect::<Vec<_>>());
    let members = left.members.iter();
    let members = members.map(|(path, role)| (path.display().to_string(), *role));
    (members.collect(), left.stack_type.is_some(), empty)
}

const EMPTY: &str = "empty (0 bytes), probably a failed copy";

#[test]
fn only_a_file_whose_bytes_are_all_zero_is_only_zeros() {
    let zeros = vec![0; 200_000];
    let mut last = zeros.clone();
    *last.last_mut().unwrap() = 1;
    assert!(seen(&zeros).only_zeros);
    assert!(seen(&[0]).only_zeros);
    assert!(!seen(&last).only_zeros);
    assert!(!seen(b"").only_zeros, "an empty file is told by its length");
}

#[test]
fn a_candidate_of_whole_files_is_left_as_it_is() {
    let (left, is_stack, empty) = left_of(&[("a.jpg", b"jpeg"), ("a.arw", b"raw"), ("a.xmp", b"")]);
    assert_eq!((left.len(), is_stack), (3, true));
    assert_eq!(empty, [], "a sidecar may be empty on purpose");
}

#[test]
fn an_empty_photo_is_taken_out_and_the_next_stands_in_its_place() {
    let named = |name: &str, role| (name.to_owned(), role);
    for bytes in [&b""[..], &[0; 9_000]] {
        let (left, is_stack, empty) =
            left_of(&[("a.jpg", bytes), ("a.arw", b"raw"), ("a.xmp", b"<x/>")]);
        assert_eq!(
            left,
            [
                named("a.arw", MemberRole::Primary),
                named("a.xmp", MemberRole::Sidecar)
            ]
        );
        assert!(!is_stack);
        let zeros = "all of its 9000 bytes are zero, probably a failed copy";
        let why = if bytes.is_empty() { EMPTY } else { zeros };
        assert_eq!(empty, [("a.jpg".to_owned(), why.to_owned())]);
    }
    // Two of three stay a stack.
    let (left, is_stack, _) = left_of(&[("a.jpg", b"jpeg"), ("a.heic", b"heic"), ("a.arw", b"")]);
    assert_eq!((left.len(), is_stack), (2, true));
}

/// A sidecar with no photo to go with waits for its own, so that a relocation does not part them.
#[test]
fn a_sidecar_waits_for_its_empty_photo() {
    let beside = "it belongs to a.jpg, which is empty, and stays beside it";
    let (left, _, empty) = left_of(&[("a.jpg", b""), ("a.xmp", b"<x/>")]);
    assert_eq!(left, []);
    let told = |name: &str, why: &str| (name.to_owned(), why.to_owned());
    assert_eq!(empty, [told("a.jpg", EMPTY), told("a.xmp", beside)]);

    // One named after the empty file is not given to the file beside it.
    let files: [(&str, &[u8]); 3] = [("a.jpg", b""), ("a.arw", b"raw"), ("a.jpg.xmp", b"<x/>")];
    let (left, _, empty) = left_of(&files);
    assert_eq!(left, [("a.arw".to_owned(), MemberRole::Primary)]);
    assert_eq!(empty, [told("a.jpg", EMPTY), told("a.jpg.xmp", beside)]);
}

#[test]
fn only_an_empty_photo_or_video_is_called_a_failed_copy() {
    let other = "empty (0 bytes), and by its name no photo or video";
    let names = [
        ("clip.MP4", EMPTY),
        ("a.dng", EMPTY),
        ("a.webp", EMPTY),
        ("notes.txt", other),
        ("Icon", other),
        (".nomedia", other),
    ];
    for (name, why) in names {
        let (left, _, empty) = left_of(&[(name, b"")]);
        assert_eq!(left, []);
        assert_eq!(empty, [(name.to_owned(), why.to_owned())]);
    }
    // A name says nothing of a file that has a size.
    let (_, _, empty) = left_of(&[("notes.txt", &[0; 3])]);
    assert_eq!(
        empty[0].1,
        "all of its 3 bytes are zero, probably a failed copy"
    );
}

/// What an earlier run took is in the library, whatever its bytes are, and what could not be read is
/// not known to be empty.
#[test]
fn a_held_or_unread_file_is_not_empty() {
    let candidates = group_by_stem(&["a.jpg".into(), "a.arw".into()]);
    let candidate = &candidates[0];
    assert_eq!(candidate.stack_type, Some(StackType::RawJpeg));
    let read = || vec![Some(seen(b"")), None];
    let filled = without_unfit(
        candidate,
        read(),
        |seen| *seen,
        |path| path.ends_with("a.jpg"),
    );
    assert_eq!((filled.files.len(), filled.unfit.len()), (2, 0));
    let filled = without_unfit(candidate, read(), |seen| *seen, |_| false);
    assert_eq!((filled.files.len(), filled.unfit.len()), (1, 1));
}
