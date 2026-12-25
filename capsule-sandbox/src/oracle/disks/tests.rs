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
