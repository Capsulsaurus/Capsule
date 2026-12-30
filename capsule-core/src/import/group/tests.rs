use super::*;
use crate::domain::{MemberRole, StackType};

fn paths(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

#[test]
fn test_raw_jpeg_pair() {
    let files = paths(&["/photos/img_0001.jpg", "/photos/img_0001.ARW"]);
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 1);
    let c = &candidates[0];
    assert_eq!(c.stack_type, Some(StackType::RawJpeg));
    assert!(c.members.iter().any(|(_, r)| *r == MemberRole::Primary));
    assert!(c.members.iter().any(|(_, r)| *r == MemberRole::Raw));
}

#[test]
fn test_raw_only() {
    let files = paths(&["/photos/img_0002.CR2"]);
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 1);
    assert!(candidates[0].stack_type.is_none());
    assert_eq!(candidates[0].detected_type, AssetType::Photo);
    assert!(
        candidates[0]
            .members
            .iter()
            .any(|(_, r)| *r == MemberRole::Primary)
    );
}

#[test]
fn test_jpeg_only() {
    let files = paths(&["/photos/img_0003.jpg"]);
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 1);
    assert!(candidates[0].stack_type.is_none());
}

#[test]
fn test_xmp_with_raw() {
    let files = paths(&["/photos/img.ARW", "/photos/img.xmp"]);
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 1);
    // RAW-only (xmp pairs as sidecar)
    assert!(
        candidates[0]
            .members
            .iter()
            .any(|(_, r)| *r == MemberRole::Sidecar)
    );
    assert!(
        candidates[0]
            .members
            .iter()
            .any(|(_, r)| *r == MemberRole::Primary)
    );
}

#[test]
fn test_xmp_with_raw_and_jpeg() {
    let files = paths(&["/photos/img.ARW", "/photos/img.jpg", "/photos/img.xmp"]);
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].stack_type, Some(StackType::RawJpeg));
    assert!(
        candidates[0]
            .members
            .iter()
            .any(|(_, r)| *r == MemberRole::Sidecar)
    );
}

#[test]
fn test_xmp_standalone() {
    let files = paths(&["/photos/img.xmp"]);
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].detected_type, AssetType::Sidecar);
}

#[test]
fn test_multiple_independent_files() {
    let files = paths(&["/photos/a.jpg", "/photos/b.jpg"]);
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 2);
}

#[test]
fn test_different_dirs_not_grouped() {
    let files = paths(&["/a/img.jpg", "/b/img.ARW"]);
    let candidates = group_by_stem(&files);
    assert_eq!(
        candidates.len(),
        2,
        "files in different dirs must not be grouped"
    );
}

#[test]
fn test_video_standalone() {
    let files = paths(&["/photos/clip.MOV"]);
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].detected_type, AssetType::Video);
}

/// Every input path appears in exactly one candidate, sorted for comparison.
fn grouped_paths(candidates: &[ImportCandidate]) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = candidates
        .iter()
        .flat_map(|c| c.source_paths.iter().cloned())
        .collect();
    all.sort();
    all
}

/// Issue #695: an unpaired same-stem still and video are two originals. Neither is dropped,
/// whichever still kind (JPEG, RAW, RAW+JPEG) shares the video's stem.
#[test]
fn a_video_beside_a_same_stem_still_is_its_own_candidate() {
    for names in [
        &["/p/IMG_0001.JPG", "/p/IMG_0001.MOV"][..],
        &["/p/IMG_0002.ARW", "/p/IMG_0002.MP4"][..],
        &["/p/IMG_0003.jpg", "/p/IMG_0003.ARW", "/p/IMG_0003.mov"][..],
    ] {
        let files = paths(names);
        let candidates = group_by_stem(&files);
        let mut expected = files.clone();
        expected.sort();
        assert_eq!(grouped_paths(&candidates), expected, "for {names:?}");
        let video = candidates
            .iter()
            .find(|c| c.detected_type == AssetType::Video)
            .expect("the video is a candidate");
        assert_eq!(video.source_paths.len(), 1, "standalone, for {names:?}");
    }
}

/// Issue #788: an XMP beside several unpaired same-stem stills lands in exactly one
/// candidate, the first still in path order, whatever order the files were listed in.
#[test]
fn an_xmp_beside_several_stills_rides_with_the_first_only() {
    for (names, owner) in [
        (
            &["/p/IMG.jpg", "/p/IMG.heic", "/p/IMG.xmp"][..],
            "/p/IMG.heic",
        ),
        (
            &["/p/IMG.xmp", "/p/IMG.heic", "/p/IMG.jpg"][..],
            "/p/IMG.heic",
        ),
        (
            &["/p/IMG.NEF", "/p/IMG.CR2", "/p/IMG.xmp"][..],
            "/p/IMG.CR2",
        ),
    ] {
        let files = paths(names);
        let candidates = group_by_stem(&files);
        let mut expected = files.clone();
        expected.sort();
        assert_eq!(
            grouped_paths(&candidates),
            expected,
            "each file exactly once, for {names:?}"
        );
        let carrying: Vec<&ImportCandidate> = candidates
            .iter()
            .filter(|c| c.source_paths.iter().any(|p| p.ends_with("IMG.xmp")))
            .collect();
        assert_eq!(carrying.len(), 1, "one carrier, for {names:?}");
        assert_eq!(
            carrying[0].primary_path(),
            PathBuf::from(owner).as_path(),
            "for {names:?}"
        );
        assert!(
            carrying[0]
                .members
                .iter()
                .any(|(p, r)| p.ends_with("IMG.xmp") && *r == MemberRole::Sidecar)
        );
    }
}

/// Which photo each sidecar of `names` was put with, by file name; `None` for one on its own.
fn attached(names: &[&str]) -> Vec<(String, Option<String>)> {
    let files = paths(names);
    let candidates = group_by_stem(&files);
    let mut expected = files.clone();
    expected.sort();
    assert_eq!(grouped_paths(&candidates), expected, "each file once");
    let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
    let mut all = Vec::new();
    for candidate in &candidates {
        for (path, role) in &candidate.members {
            if *role == MemberRole::Sidecar {
                all.push((name(path), candidate.photo_of(path).map(|p| name(p))));
            }
        }
    }
    all.sort();
    all
}

fn on(sidecar: &str, photo: &str) -> (String, Option<String>) {
    (sidecar.to_owned(), Some(photo.to_owned()))
}

/// Issue #1904: both forms of the name attach a file of any type, and nothing is dropped.
#[test]
fn a_file_of_any_type_goes_with_the_photo_it_is_named_after() {
    for suffix in [
        "dop",
        "xmp",
        "XMP",
        "pp3",
        "cos",
        "wav",
        "json",
        "unheard-of",
    ] {
        let long = format!("IMG.ARW.{suffix}");
        let short = format!("IMG.{suffix}");
        let files = [
            "/p/IMG.ARW".to_owned(),
            format!("/p/{long}"),
            format!("/p/{short}"),
        ];
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let mut expected = vec![on(&long, "IMG.ARW"), on(&short, "IMG.ARW")];
        expected.sort();
        assert_eq!(attached(&files), expected);
    }
}

/// `name.ext.suffix` names one file. `name.suffix` is of the RAW, then of a still, then of a video.
#[test]
fn of_several_photos_the_name_decides_and_then_the_raw() {
    let files = [
        "/p/IMG.JPG",
        "/p/IMG.ARW",
        "/p/IMG.JPG.dop",
        "/p/IMG.ARW.dop",
        "/p/IMG.dop",
    ];
    assert_eq!(
        attached(&files),
        [
            on("IMG.ARW.dop", "IMG.ARW"),
            on("IMG.JPG.dop", "IMG.JPG"),
            on("IMG.dop", "IMG.ARW"),
        ]
    );
    let still = ["/p/A.MP4", "/p/A.gif", "/p/A.xmp"];
    assert_eq!(attached(&still), [on("A.xmp", "A.gif")]);
    assert_eq!(attached(&["/p/A.MP4", "/p/A.xmp"]), [on("A.xmp", "A.MP4")]);
}

/// Case is ignored, but a name that agrees in it goes first.
#[test]
fn a_name_in_the_same_case_goes_first() {
    let files = ["/p/IMG.jpg", "/p/img.jpg", "/p/img.jpg.dop", "/p/Img.dop"];
    assert_eq!(
        attached(&files),
        [on("Img.dop", "IMG.jpg"), on("img.jpg.dop", "img.jpg")]
    );
}

#[test]
fn a_file_beside_no_photo_of_its_name_is_on_its_own() {
    let files = [
        "/p/IMG.jpg",
        "/q/IMG.dop",
        "/p/IMG_2.dop",
        "/p/IMG.jpg.dop.bak",
        "/p/README",
    ];
    let mut expected: Vec<(String, Option<String>)> =
        ["IMG.dop", "IMG.jpg.dop.bak", "IMG_2.dop", "README"]
            .map(|name| (name.to_owned(), None))
            .to_vec();
    expected.sort();
    assert_eq!(attached(&files), expected);
}

/// A picture this build cannot decode is a photo, not a sidecar of the one beside it.
#[test]
fn a_picture_is_never_a_sidecar() {
    let files = paths(&["/p/IMG.jpg", "/p/IMG.psd", "/p/IMG.IIQ", "/p/IMG.webm"]);
    let more = paths(&["/p/IMG.qt", "/p/IMG.MPO", "/p/IMG.lrv"]);
    let files = [files, more].concat();
    let candidates = group_by_stem(&files);
    assert_eq!(candidates.len(), 7);
    assert!(
        candidates
            .iter()
            .all(|c| c.members[0].1 == MemberRole::Primary)
    );
}

/// `name.ext.N.suffix`, which an export writes when the other names are taken, is of `name.ext`. A
/// photo the whole name fits goes before it, and a number alone names nothing.
#[test]
fn a_numbered_file_goes_with_the_photo_before_the_number() {
    let pair = [
        "/p/a.jpeg",
        "/p/a.arw",
        "/p/a.jpeg.2.xmp",
        "/p/A.ARW.10.xmp",
    ];
    assert_eq!(
        attached(&pair),
        [on("A.ARW.10.xmp", "a.arw"), on("a.jpeg.2.xmp", "a.jpeg")]
    );
    let whole = ["/p/a.arw", "/p/a.arw.2.jpg", "/p/a.arw.2.xmp"];
    assert_eq!(attached(&whole), [on("a.arw.2.xmp", "a.arw.2.jpg")]);
    let alone = ["/p/a.arw", "/p/a.2.xmp", "/p/a.arw.x2.xmp"];
    let unattached = |name: &str| (name.to_owned(), None);
    assert_eq!(
        attached(&alone),
        [unattached("a.2.xmp"), unattached("a.arw.x2.xmp")]
    );
}

/// One still stands for a RAW, and the same one whatever order the files come in.
#[test]
fn one_still_stands_for_a_raw_in_every_order() {
    let mut files = paths(&["/p/IMG.heic", "/p/IMG.arw", "/p/IMG.jpg", "/p/IMG.png"]);
    let expected = [
        ("/p/IMG.jpg", MemberRole::Primary),
        ("/p/IMG.heic", MemberRole::Alternate),
        ("/p/IMG.png", MemberRole::Alternate),
        ("/p/IMG.arw", MemberRole::Raw),
    ]
    .map(|(path, role)| (PathBuf::from(path), role));
    for _ in 0..files.len() {
        files.rotate_left(1);
        for swapped in 1..files.len() {
            let mut files = files.clone();
            files.swap(0, swapped);
            let candidates = group_by_stem(&files);
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].members, expected, "{files:?}");
            assert_eq!(candidates[0].primary_path(), &expected[0].0);
        }
    }
}

/// Of two names that differ in case only, the path decides.
#[test]
fn equal_formats_are_told_apart_by_their_path() {
    for files in [
        ["/p/a.jpg", "/p/a.JPG", "/p/a.arw"],
        ["/p/a.JPG", "/p/a.arw", "/p/a.jpg"],
    ] {
        let candidates = group_by_stem(&paths(&files));
        assert_eq!(candidates[0].primary_path(), Path::new("/p/a.JPG"));
        let roles = candidates[0].members.iter().map(|(_, role)| *role);
        let primaries = roles.filter(|role| *role == MemberRole::Primary);
        assert_eq!(primaries.count(), 1);
    }
}

/// What this build can show comes before what it cannot.
#[cfg(feature = "media")]
#[test]
fn a_still_that_is_decoded_stands_before_one_that_is_not() {
    use crate::media::StillFormat;

    let decoded = PRIMARY_EXTS
        .iter()
        .map(|ext| StillFormat::from_extension(ext).is_some_and(StillFormat::is_decodable));
    assert!(decoded.is_sorted_by_key(|decoded| !decoded));
}
