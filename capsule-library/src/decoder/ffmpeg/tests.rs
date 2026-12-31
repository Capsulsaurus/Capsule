//! Which FFmpeg library is named when none of a fitting version is there.

use super::*;

#[test]
fn an_ffmpeg_of_another_version_is_found_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let put = |name: &str| fs::write(dir.path().join(name), "").unwrap();
    let folders = [PathBuf::from("/nowhere"), dir.path().to_owned()];
    put("libavcodec.so");
    put("libavutil.so.58");
    put("libavcodec.so.next");
    assert_eq!(unfit(&folders), None);
    put("libavcodec.so.58");
    assert_eq!(unfit(&folders).map(|found| found.version), Some(4));
    put("libavcodec.so.60.31.102");
    put("libavcodec.so.60");
    let found = unfit(&folders).unwrap();
    assert_eq!(found.version, 6);
    assert_eq!(found.library, dir.path().join("libavcodec.so.60"));
}

#[test]
fn the_folders_of_the_system_are_looked_through() {
    assert!(folders().contains(&PathBuf::from("/usr/lib64")));
}
