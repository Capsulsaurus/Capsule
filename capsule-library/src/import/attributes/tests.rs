use super::*;

#[test]
fn a_file_without_attributes_and_one_that_is_not_there_have_none() {
    let scratch = tempfile::TempDir::new().unwrap();
    let file = scratch.path().join("photo.jpg");
    std::fs::write(&file, b"photo").unwrap();
    assert_eq!(names_at(&file), Vec::<String>::new());
    assert_eq!(names_at(&file.join("in-an-archive")), Vec::<String>::new());
}

#[cfg(target_os = "linux")]
#[test]
fn only_the_names_that_somebody_put_there_are_told() {
    let scratch = tempfile::TempDir::new().unwrap();
    let file = scratch.path().join("photo.jpg");
    std::fs::write(&file, b"photo").unwrap();
    for name in ["user.xdg.tags", "user.baloo.rating"] {
        rustix::fs::setxattr(&file, name, b"8", rustix::fs::XattrFlags::empty())
            .expect("the scratch file system keeps extended attributes");
    }
    assert_eq!(names_at(&file), ["user.baloo.rating", "user.xdg.tags"]);
    for system in ["security.selinux", "system.posix_acl_access"] {
        assert!(!is_kept_by_somebody(system));
    }
}
