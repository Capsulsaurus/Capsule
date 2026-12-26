//! `capsule status` as a script asks it what needs attention: every alert class fires, by the real
//! binary, from the condition a user would be in.

use capsule_e2e::fixtures::synthetic_jpeg;
use serde_json::json;

use super::*;

/// The classes `capsule status` raises, and the ones it could not judge. Exit 9 exactly when it
/// raises one, with the document on stdout all the same.
fn status(machine: &Machine, root: Option<&Path>) -> (Vec<String>, Vec<String>) {
    let args = match root {
        Some(root) => with_library(&["status"], root),
        None => vec!["status", "--json"],
    };
    let out = machine.run(&args, PASS);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let document: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("a document on stdout: {stderr}"));
    let fields = ["auth", "local", "server", "sync", "alerts"];
    assert_fields(&document, &fields);
    let alerts = &document["alerts"];
    assert_members(alerts, &["raised", "unchecked"]);
    let raised: Vec<_> = alerts["raised"]
        .as_array()
        .expect("alerts")
        .iter()
        .map(|alert| {
            assert_members(alert, &["class", "severity", "deadline", "params"]);
            alert["class"].as_str().expect("a class").to_owned()
        })
        .collect();
    let expected = if raised.is_empty() { 0 } else { 9 };
    assert_eq!(out.status.code(), Some(expected), "{raised:?} {stderr}");
    for class in &raised {
        assert!(
            stderr.contains(class.as_str()),
            "{class} on stderr: {stderr}"
        );
    }
    let unchecked = serde_json::from_value(alerts["unchecked"].clone()).expect("classes");
    (raised, unchecked)
}

fn succeeds(machine: &Machine, args: &[&str], stdin: &str) {
    let out = machine.run(args, stdin);
    assert!(
        out.status.success(),
        "capsule {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The codes `capsule doctor` finds, which exits 1 exactly when it finds one.
fn diagnosed(machine: &Machine, root: &Path) -> Vec<String> {
    let out = machine.run(&with_library(&["doctor"], root), PASS);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let report: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("a document on stdout: {stderr}"));
    assert_fields(&report, &["complete", "checks", "counts", "findings"]);
    assert_eq!(report["complete"], true, "{report:#}");
    let codes: Vec<String> = report["counts"]
        .as_array()
        .expect("counts")
        .iter()
        .map(|count| count["code"].as_str().expect("a code").to_owned())
        .collect();
    let expected = i32::from(!codes.is_empty());
    assert_eq!(out.status.code(), Some(expected), "{codes:?} {stderr}");
    codes
}

/// Move the last completed sync `days` into the past.
fn age_the_last_sync(machine: &Machine, days: i64) {
    let out = machine.run(&["status", "--json"], "");
    let shown: Value = serde_json::from_slice(&out.stdout).expect("the status");
    let folder = shown["local"]["data_dir"].as_str().expect("a folder");
    let database = Path::new(folder).join("capsule.sqlite");
    let conn = rusqlite::Connection::open(database).expect("the store");
    let moved = conn
        .execute(
            "UPDATE sync_completed SET at = at - ?1",
            [days * 24 * 60 * 60],
        )
        .expect("the update");
    assert_eq!(moved, 1, "a sync was recorded");
}

/// Make the next check of the recovery secret due long ago.
fn age_the_recovery_check(root: &Path) {
    let file = root.join(".library/recovery-check.json");
    let mut checks: Value =
        serde_json::from_slice(&std::fs::read(&file).expect("the schedule")).expect("JSON");
    checks["cadence"]["next_due"] = json!("2026-01-01T00:00:00Z");
    std::fs::write(&file, checks.to_string()).expect("write it back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_raises_each_condition_and_exits_nine() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "json-alerts",
        SHIPPED_KDF,
    ))
    .await;
    let machine = Machine::new(&scratch, "home", &server);
    let guest = Machine::new(&scratch, "guest", &server);
    machine.sign_in(&owner.email).await;
    let Device {
        workspace,
        root,
        user_id,
        ..
    } = owner;
    drop(workspace);
    let photo = scratch.path().join("beach.jpg");
    std::fs::write(&photo, synthetic_jpeg()).expect("a photo");
    server.limit_storage(user_id, 1, 1 << 40).await;

    let later = machine.clone();
    off_the_runtime(move || {
        let root = root.path();
        let raised = || status(&machine, Some(root)).0;

        // Nobody is signed in and no library is named, so nothing can be said, and it says so.
        let (nothing, unchecked) = status(&guest, None);
        assert_eq!(nothing, <[&str; 0]>::default());
        assert_eq!(unchecked.len(), 6, "{unchecked:?}");

        set_up_recovery(&machine, root);
        // Before the first sync nothing says how long the changes have waited, which is no all-clear.
        let (nothing, unchecked) = status(&machine, Some(root));
        assert_eq!(nothing, <[&str; 0]>::default());
        assert_eq!(unchecked, ["sync_stale"]);
        let out = machine.run(&with_library(&["doctor"], root), PASS);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        succeeds(&machine, &with_library(&["sync"], root), PASS);
        let (quiet, unchecked) = status(&machine, Some(root));
        assert_eq!(quiet, <[&str; 0]>::default());
        assert_eq!(unchecked, <[&str; 0]>::default());
        assert_eq!(diagnosed(&machine, root), <[&str; 0]>::default());

        // A change the server does not have is nothing to warn about until two weeks have passed.
        succeeds(
            &machine,
            &with_library(&["import", text(&photo)], root),
            PASS,
        );
        age_the_last_sync(&machine, 13);
        assert_eq!(raised(), <[&str; 0]>::default());
        age_the_last_sync(&machine, 1);
        assert_eq!(raised(), ["sync_stale"]);
        // Pushed, nothing waits any more, and the account's bytes pass its soft limit.
        succeeds(&machine, &with_library(&["push"], root), PASS);
        assert_eq!(raised(), ["quota_soft"]);

        age_the_recovery_check(root);
        assert_eq!(raised(), ["recovery_check_due", "quota_soft"]);
        // A sync says so as well.
        let out = machine.run(&with_library(&["sync"], root), PASS);
        let synced: Value = serde_json::from_slice(&out.stdout).expect("the sync's document");
        assert_eq!(synced["recovery"]["checks"]["secret"], "due", "{synced}");

        let list = with_library(&["library", "list"], root);
        let out = machine.run(&list, PASS);
        assert!(out.status.success());
        let sidecar = sidecar_under(&root.join("media")).expect("the asset's sidecar");
        std::fs::write(&sidecar, b"torn").expect("damage it");
        let repair = with_library(&["library", "check", "--content", "--repair"], root);
        machine.run(&repair, PASS);
        let damaged = ["recovery_check_due", "quota_soft", "quarantine_pending"];
        assert_eq!(raised(), damaged);
        let found = ["quota_low", "quarantine_pending", "recovery_check_due"];
        assert_eq!(diagnosed(&machine, root), found);

        let create = with_library(&["drop", "link", "create"], root);
        let fields = ["opaque_id", "url", "passphrase_protected", "limits"];
        let link = machine.document(&create, PASS, &fields);
        let url = link["url"].as_str().expect("a URL");
        succeeds(&guest, &["drop", "send", url, text(&photo), "--json"], "");
        let all = [
            "recovery_check_due",
            "quota_soft",
            "quarantine_pending",
            "drop_pending",
        ];
        assert_eq!(raised(), all);
        // What only the server knows needs no library.
        let (without, unchecked) = status(&machine, None);
        assert_eq!(without, ["quota_soft", "drop_pending"]);
        assert_eq!(
            unchecked,
            ["sync_stale", "recovery_check_due", "quarantine_pending"]
        );
    })
    .await;

    server.limit_storage(user_id, 1, 1).await;
    let full = off_the_runtime(move || status(&later, None).0).await;
    assert_eq!(full, ["quota_grace_expiring", "drop_pending"]);
}

/// The metadata file of the one asset below `folder`.
fn sidecar_under(folder: &Path) -> Option<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(folder)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    entries.sort();
    entries.into_iter().find_map(|path| {
        if path.is_dir() {
            return sidecar_under(&path);
        }
        let name = path.file_name()?.to_str()?;
        let stem = name.strip_suffix(".cbor")?;
        (!stem.contains('.')).then(|| path.clone())
    })
}
