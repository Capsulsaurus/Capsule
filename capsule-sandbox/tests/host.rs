//! What the host script does before any container starts: it takes only a directory of its own, and
//! follows no link in it (development/sandbox, rules B4 and I8). It takes one rule out of podman's
//! seccomp profile, and no other, and refuses a host where it cannot before anything is built. These
//! need neither KVM nor podman.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

/// The host script, on a state directory.
fn sandbox(state: &Path) -> Command {
    let mut task = Command::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../mise-tasks/sandbox"
    ));
    task.env("CAPSULE_SANDBOX_DIR", state);
    task
}

/// The exit code and the reason that a command of the host script gives.
fn outcome(task: &mut Command) -> (i32, String) {
    let output = task.output().expect("the task starts");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let reason = document["error"]["reason"].as_str().unwrap_or_default();
    (output.status.code().unwrap_or(-1), reason.to_owned())
}

/// The exit code and the reason of `mise run sandbox -- status` on a state directory.
fn status(state: &Path) -> (i32, String) {
    outcome(sandbox(state).arg("status"))
}

/// Runs a verb where the packaged profile is unfamiliar. It has to say so, and to have called podman
/// for nothing: every build and every start is podman's.
fn is_refused_before_anything_is_built(words: &[&str]) {
    let dir = tempfile::tempdir().expect("a directory for the programs");
    let (bin, state) = (dir.path().join("bin"), dir.path().join("state"));
    fs::create_dir(&bin).expect("the programs' directory is made");
    // Each notes how it was called, and fails.
    for program in ["podman", "python3"] {
        let (stub, calls) = (bin.join(program), dir.path().join(program));
        let text = format!("#!/bin/sh\necho \"$@\" >>'{}'\nexit 1\n", calls.display());
        fs::write(&stub, text).expect("the stub is written");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("it can be run");
    }
    let path = std::env::var("PATH").expect("there is a PATH");
    let mut task = sandbox(&state);
    task.args(words)
        .env("PATH", format!("{}:{path}", bin.display()));

    assert_eq!(outcome(&mut task), (12, "seccomp_unfamiliar".to_owned()));
    let asked = fs::read_to_string(dir.path().join("python3")).expect("python3 was called");
    assert!(asked.contains("/capsule-sandbox/seccomp.py "), "{asked}");
    let podman = fs::read_to_string(dir.path().join("podman")).unwrap_or_default();
    assert_eq!(podman, "", "podman was called");
    let builds = fs::read_dir(state.join("builds")).expect("the state directory was made");
    assert_eq!(builds.count(), 0, "a build was begun");
}

#[test]
fn up_refuses_an_unfamiliar_seccomp_profile_before_anything_is_built() {
    is_refused_before_anything_is_built(&["up"]);
}

#[test]
fn a_scenario_refuses_an_unfamiliar_seccomp_profile_before_its_revision_is_built() {
    is_refused_before_anything_is_built(&["scenario", "hostile-server"]);
}

#[test]
fn a_scenario_refuses_an_unfamiliar_seccomp_profile_before_either_revision_is_built() {
    is_refused_before_anything_is_built(&["scenario", "upgrade", "--previous", "HEAD"]);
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

/// A profile with `vsock` among rules that look like it and must stay.
fn profile(vsock: &[Value]) -> Value {
    let mut rules = vec![
        json!({"names": ["bpf"], "action": "SCMP_ACT_ERRNO", "args": [], "errnoRet": 1}),
        json!({"names": ["personality"], "action": "SCMP_ACT_ERRNO",
            "args": [{"index": 0, "value": 40, "valueTwo": 0, "op": "SCMP_CMP_EQ"}]}),
        // The audit socket: another family, and a second argument.
        json!({"names": ["socket"], "action": "SCMP_ACT_ERRNO", "args": [
            {"index": 0, "value": 0xFFFF_FFFF_u32, "valueTwo": 16, "op": "SCMP_CMP_MASKED_EQ"},
            {"index": 2, "value": 0xFFFF_FFFF_u32, "valueTwo": 9, "op": "SCMP_CMP_MASKED_EQ"}]}),
        json!({"names": ["socket"], "action": "SCMP_ACT_ALLOW",
            "args": [{"index": 0, "value": 40, "valueTwo": 0, "op": "SCMP_CMP_NE"}]}),
    ];
    rules.splice(2..2, vsock.iter().cloned());
    json!({"defaultAction": "SCMP_ACT_ERRNO", "defaultErrnoRet": 38, "syscalls": rules})
}

/// A rule that refuses a socket when `op` holds of its family.
fn refusal(op: &str, value: u64, value_two: u64) -> Value {
    json!({"names": ["socket"], "action": "SCMP_ACT_ERRNO", "errnoRet": 1,
        "args": [{"index": 0, "value": value, "valueTwo": value_two, "op": op}]})
}

/// What the script makes of a packaged profile, or its complaint when it makes nothing.
fn without_vsock_rule(packaged: &Value) -> Result<Value, String> {
    let dir = tempfile::tempdir().expect("a directory for the profiles");
    let (from, to) = (dir.path().join("packaged"), dir.path().join("made"));
    fs::write(&from, packaged.to_string()).expect("the packaged profile is written");
    let output = Command::new("python3")
        .arg("-I")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/seccomp.py"))
        .args([&from, &to])
        .output()
        .expect("python3 starts");
    if output.status.success() {
        let made = fs::read(&to).expect("the profile was written");
        return Ok(serde_json::from_slice(&made).expect("the profile is JSON"));
    }
    assert!(!to.exists(), "a profile was written and refused");
    Err(String::from_utf8_lossy(&output.stderr).into_owned())
}

#[test]
fn the_one_vsock_rule_is_taken_out_in_either_form_and_no_other_rule_is() {
    for rule in [
        refusal("SCMP_CMP_EQ", 40, 0),
        refusal("SCMP_CMP_MASKED_EQ", 0xFFFF_FFFF, 40),
    ] {
        let made = without_vsock_rule(&profile(std::slice::from_ref(&rule)));
        assert_eq!(made, Ok(profile(&[])), "{rule}");
    }
}

#[test]
fn a_profile_without_exactly_one_known_vsock_rule_is_refused() {
    let plain = refusal("SCMP_CMP_EQ", 40, 0);
    let masked = refusal("SCMP_CMP_MASKED_EQ", 0xFFFF_FFFF, 40);
    let mut with_another_call = plain.clone();
    with_another_call["names"] = json!(["socket", "socketpair"]);
    let mut of_the_type = plain.clone();
    of_the_type["args"][0]["index"] = json!(1);
    let mut narrower = plain.clone();
    narrower["args"]
        .as_array_mut()
        .unwrap()
        .push(json!({"index": 1, "value": 1, "valueTwo": 0, "op": "SCMP_CMP_EQ"}));
    for (rules, found) in [
        (vec![], 0),
        (vec![plain.clone(), masked], 2),
        (vec![plain.clone(), plain], 2),
        (vec![with_another_call], 0),
        (vec![of_the_type], 0),
        (vec![narrower], 0),
        // A mask that takes other families in, and comparisons that mean something else.
        (vec![refusal("SCMP_CMP_MASKED_EQ", 0xF8, 40)], 0),
        (vec![refusal("SCMP_CMP_MASKED_EQ", 40, 40)], 0),
        (vec![refusal("SCMP_CMP_GE", 40, 0)], 0),
        (vec![refusal("SCMP_CMP_EQ", 0xFFFF_FFFF, 40)], 0),
    ] {
        let complaint = without_vsock_rule(&profile(&rules)).unwrap_err();
        assert!(
            complaint.contains(&format!("in a known form, found {found}\n")),
            "{rules:?}: {complaint}"
        );
    }
}
