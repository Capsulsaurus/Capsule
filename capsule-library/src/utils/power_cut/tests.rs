use super::*;

/// The usual way to replace a file, stopped after each of its steps.
#[test]
fn a_cut_leaves_what_was_flushed_and_maybe_more() {
    let path = PathBuf::from("/l/a");
    let tmp = PathBuf::from("/l/a.tmp");
    let before = Disk(BTreeMap::from([(path.clone(), b"old".to_vec())]));
    let steps = [
        Step::Write(tmp.clone(), b"new".to_vec()),
        Step::Flush(tmp.clone()),
        Step::Rename(tmp, path.clone()),
        Step::FlushFolder("/l".into()),
    ];
    let held = |steps: &[Step], kept| before.after(steps, kept).0[&path].clone();
    for cut in 0..3 {
        assert_eq!(held(&steps[..cut], Kept::Flushed), b"old");
        assert_eq!(held(&steps[..cut], Kept::Names), b"old");
    }
    assert_eq!(held(&steps[..3], Kept::Flushed), b"old");
    assert_eq!(held(&steps[..3], Kept::Names), b"new");
    assert_eq!(held(&steps, Kept::Flushed), b"new");

    let hasty = [steps[0].clone(), steps[2].clone(), steps[3].clone()];
    assert_eq!(held(&hasty, Kept::Flushed), b"", "a name for no bytes");
    assert_eq!(held(&hasty, Kept::All), b"new");

    // The name of a second folder may be kept where that of the first is lost.
    let moved = [Step::Remove(path.clone()), Step::Remove("/m/b".into())];
    assert!(before.after(&moved, Kept::LastFolder).0.contains_key(&path));
    assert!(!before.after(&moved, Kept::Names).0.contains_key(&path));
}
