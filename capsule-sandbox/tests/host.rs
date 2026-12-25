//! What the host script does before any container starts: it takes only a directory of its own, and
//! follows no link in it (development/sandbox, rules B4 and I8). These need neither KVM nor podman.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

/// The exit code and the reason of `mise run sandbox -- status` on a state directory.
fn status(state: &Path) -> (i32, String) {
    let output = Command::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../mise-tasks/sandbox"
    ))
    .arg("status")
    .env("CAPSULE_SANDBOX_DIR", state)
    .output()
    .expect("the task starts");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let reason = document["error"]["reason"].as_str().unwrap_or_default();
    (output.status.code().unwrap_or(-1), reason.to_owned())
}

#[test]
fn a_directory_with_somebodys_files_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    // The names the tool uses do not make it the tool's.
    fs::create_dir(dir.path().join("corpus")).unwrap();
    for name in ["corpus/holiday.jpg", "manifest"] {
        fs::write(dir.path().join(name), "corpus/holiday.jpg\n").unwrap();
    }
    assert_eq!(status(dir.path()), (11, "not_our_directory".to_owned()));
    let mut left: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["corpus", "manifest"]);
    assert!(dir.path().join("corpus/holiday.jpg").exists());
}

#[test]
fn an_empty_directory_becomes_the_sandboxs_and_a_link_in_it_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    // Whether there is a KVM here or not, the directory was taken first.
    assert_ne!(status(&state).0, 11);
    assert_ne!(status(&state).0, 11, "and again");

    let theirs = dir.path().join("a-persons-file");
    fs::write(&theirs, "precious").unwrap();
    for name in [
        "build/last.log",
        "build/judge.log",
        "build/seccomp.json",
        "build/guest.tar",
        "tool",
        "build",
        "judge-server-a",
        "runs",
    ] {
        let place = state.join(name);
        let aside = dir.path().join("aside");
        let was_there = fs::rename(&place, &aside).is_ok();
        symlink(&theirs, &place).unwrap();
        assert_eq!(status(&state), (11, "linked_state".to_owned()), "{name}");
        fs::remove_file(&place).unwrap();
        if was_there {
            fs::rename(&aside, &place).unwrap();
        }
    }
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "precious");
    assert_ne!(status(&state).0, 11);
}
