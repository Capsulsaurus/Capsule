use super::*;

#[test]
fn stale_free_counts_are_no_damage_and_everything_else_is() {
    let report = "data: recovering journal\nPass 1: Checking inodes, blocks, and sizes\n\
        Inode 12, i_blocks is 8, should be 16.  Fix? yes\n\
        Pass 5: Checking group summary information\n\
        Free blocks count wrong (1933052, counted=1909410).\nFix? yes\n\n\
        Free inodes count wrong (524277, counted=524100).\nFix? yes\n\n\
        Block bitmap differences:  +34\nFix? yes\n";
    assert_eq!(
        repairs(report),
        [
            "Inode 12, i_blocks is 8, should be 16.  Fix? yes",
            "Block bitmap differences:  +34"
        ]
    );
}

#[test]
fn a_copy_has_no_link_that_a_guest_made_and_the_key_is_all_that_is_read_of_its_settings() {
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("server"), dir.path().join("copy"));
    fs::create_dir_all(from.join("pg/pg_notify")).unwrap();
    fs::write(from.join("pg/PG_VERSION"), "18").unwrap();
    std::os::unix::fs::symlink("/etc", from.join("pg/pg_tblspc")).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", from.join("pg/pg_hba.conf")).unwrap();
    copy_plain(&from, &to).unwrap();
    assert!(to.join("pg/PG_VERSION").is_file() && to.join("pg/pg_notify").is_dir());
    for link in ["pg/pg_tblspc", "pg/pg_hba.conf"] {
        assert!(fs::symlink_metadata(to.join(link)).is_err(), "{link}");
    }

    let seed = STANDARD.encode([7; 64]);
    let settings = format!("LD_PRELOAD=/tmp/x.so\nATTESTATION_KEY_SEED={seed}\n");
    fs::write(from.join("server.env"), settings).unwrap();
    assert_eq!(attestation_seed(&from).unwrap(), [7; 64]);
    fs::write(from.join("server.env"), "ATTESTATION_KEY_SEED=short\n").unwrap();
    assert_eq!(
        attestation_seed(&from).unwrap_err().reason,
        Reason::Unchecked
    );
}
