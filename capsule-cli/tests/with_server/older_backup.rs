//! `capsule auth recovery --restore` on a server that went back to the recovery backup from before
//! the secret was replaced, by the real binary.

use capsule_e2e::fixtures::synthetic_jpeg;

use super::*;

/// How a recovery secret is replaced.
#[derive(Debug, Clone, Copy)]
enum Replaced {
    /// With the one before, which takes effect at once.
    AtOnce,
    /// With the account's identity key alone, and the wait for it ran out.
    AfterItsWait,
}

/// A library that has a copy of the last backup, signed in to a server that has the first one.
struct WentBack {
    _scratch: TempDir,
    machine: Machine,
    root: TempDir,
    server: Server,
    account: uuid::Uuid,
}

const RESTORE: [&str; 3] = ["auth", "recovery", "--restore"];
const RESTORED: [&str; 3] = ["backup", "backup_effective_in", "albums"];
const WAIT_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Set recovery up and replace its secret as `replaced` says. Then a new server has the account's
/// newest directory, which names the key of the last backup, beside the first backup.
async fn went_back(name: &str, replaced: &[Replaced]) -> WentBack {
    let before = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let mut owner = Box::pin(Device::register_at(before.base_url(), name, SHIPPED_KDF)).await;
    // A library with a photo in it keeps its account id on another server.
    owner.import_file("home.jpg", &synthetic_jpeg());
    let mut machine = Machine::new(&scratch, "home", &before);
    machine.sign_in(&owner.email).await;
    let Device {
        workspace,
        root,
        email,
        ..
    } = owner;
    let account = workspace.user_id();
    drop(workspace);

    let at = root.path().to_owned();
    let on = machine.clone();
    let mut secret = off_the_runtime(move || set_up_recovery(&on, &at)).await;
    let first = before.recovery_slot(account).await.current;
    for how in replaced {
        let (on, at, how) = (machine.clone(), root.path().to_owned(), *how);
        let current = secret.clone();
        secret = off_the_runtime(move || {
            let mut command = vec!["auth", "escrow", "--replace"];
            let mut answers = PASS.to_owned();
            if matches!(how, Replaced::AtOnce) {
                command.push("--current-secret-stdin");
                answers = format!("{PASS}{current}\n");
            }
            new_secret(&on, &at, &command, &answers)
        })
        .await;
        let slot = before.recovery_slot(account).await;
        assert_eq!(
            slot.pending.is_some(),
            matches!(how, Replaced::AfterItsWait)
        );
        if let Some(waited) = slot.pending {
            let after = Some(slot.current.generation);
            before.force_recovery(waited.record, after).await;
        }
        // The device names the key in force and keeps its copy.
        let (on, at) = (machine.clone(), root.path().to_owned());
        off_the_runtime(move || {
            let shown = on.run(&with_library(&["auth", "recovery"], &at), PASS);
            assert!(shown.status.success(), "{shown:?}");
        })
        .await;
    }
    drop(before);

    let server = Box::pin(Server::boot()).await;
    machine.endpoint = server.base_url().to_owned();
    let (on, at) = (machine.clone(), root.path().to_owned());
    off_the_runtime(move || {
        let register = ["auth", "register", "--email", &email, "--password-stdin"];
        let answers = format!("{PASSWORD}\n{PASS}");
        let made = on.run(&with_library(&register, &at), &answers);
        assert!(made.status.success(), "{made:?}");
        // It gives the account its id and its directory, and then finds that the backup is lost.
        let set_up = with_library(&["auth", "escrow"], &at);
        on.refuses(
            &set_up,
            PASS,
            "The server lost this account's recovery backup",
        );
    })
    .await;
    server.force_recovery(first, None).await;
    WentBack {
        _scratch: scratch,
        machine,
        root,
        server,
        account,
    }
}

/// The copy follows the older backup at once when that one's key signed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_the_older_key_signed_is_in_force_at_once() {
    let back = Box::pin(went_back("older-at-once", &[Replaced::AtOnce])).await;
    let (machine, at) = (back.machine.clone(), back.root.path().to_owned());
    off_the_runtime(move || {
        let restored = machine.document(&with_library(&RESTORE, &at), PASS, &RESTORED);
        assert_eq!(restored["backup"], true, "{restored}");
        assert_eq!(restored["backup_effective_in"], Value::Null, "{restored}");
    })
    .await;
    let slot = back.server.recovery_slot(back.account).await;
    assert_eq!(slot.current.generation, 2);
}

/// A copy that only the identity key signed waits, and the command says so in both its forms. A
/// second run does not start the wait again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_the_identity_key_signed_waits_and_the_command_says_so() {
    let back = Box::pin(went_back("older-waits", &[Replaced::AfterItsWait])).await;
    let (machine, at) = (back.machine.clone(), back.root.path().to_owned());
    off_the_runtime(move || {
        let restored = machine.document(&with_library(&RESTORE, &at), PASS, &RESTORED);
        assert_eq!(restored["backup"], true, "{restored}");
        assert_eq!(restored["backup_effective_in"], WAIT_SECONDS, "{restored}");
    })
    .await;
    let slot = back.server.recovery_slot(back.account).await;
    assert_eq!(slot.current.generation, 1, "the older one is in force");
    let waits = slot.pending.expect("ours waits");
    assert_eq!(waits.record.generation, 2);

    let (machine, at) = (back.machine.clone(), back.root.path().to_owned());
    off_the_runtime(move || {
        let again = machine.document(&with_library(&RESTORE, &at), PASS, &RESTORED);
        assert_eq!(again["backup"], false, "{again}");
        assert!(again["backup_effective_in"].is_u64(), "{again}");
        let args = [
            &RESTORE[..],
            &["--library", text(&at), "--passphrase-stdin"],
        ]
        .concat();
        let spoken = machine.run(&args, PASS);
        assert!(spoken.status.success(), "{spoken:?}");
        let spoken = String::from_utf8_lossy(&spoken.stdout).into_owned();
        assert!(spoken.contains("takes effect in 7 days"), "{spoken}");
    })
    .await;
    let slot = back.server.recovery_slot(back.account).await;
    assert_eq!(slot.pending, Some(waits), "the wait runs on");
}

/// A copy two generations above the older backup does not follow it. It is refused with the reason,
/// and the server keeps what it had.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_further_above_the_older_backup_is_refused() {
    let replaced = [Replaced::AtOnce, Replaced::AtOnce];
    let back = Box::pin(went_back("older-too-far", &replaced)).await;
    let before = back.server.recovery_slot(back.account).await;
    let (machine, at) = (back.machine.clone(), back.root.path().to_owned());
    off_the_runtime(move || {
        let args = with_library(&RESTORE, &at);
        machine.refuses(&args, PASS, "The backup was not stored");
        let said = machine.run(&args, PASS);
        let said = String::from_utf8_lossy(&said.stderr).into_owned();
        let code = "error.escrow.generation_conflict";
        assert!(said.contains(code), "{said}");
    })
    .await;
    let after = back.server.recovery_slot(back.account).await;
    assert_eq!(after, before);
}
