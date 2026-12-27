use capsule_sdk::recovery::{MintedSecret, RecoveryError};

use super::{after_recovery, describe_escrow_error, typed_back_matches};
use crate::i18n::{error_codes, error_message};
use crate::remote::RemoteError;

/// The hex the user was shown passes, in either case and with the newline a terminal adds.
#[test]
fn the_type_back_gate_accepts_the_shown_hex() {
    let secret = MintedSecret::generate();
    let hex = secret.to_hex();
    assert!(typed_back_matches(&secret, &hex));
    assert!(typed_back_matches(
        &secret,
        &format!("  {}\n", hex.to_uppercase())
    ));
}

/// Another secret, a truncated copy, and text that is not hex all fail the gate.
#[test]
fn the_type_back_gate_refuses_anything_else() {
    let secret = MintedSecret::generate();
    let hex = secret.to_hex();
    assert!(!typed_back_matches(
        &secret,
        &MintedSecret::generate().to_hex()
    ));
    assert!(!typed_back_matches(&secret, &hex[..62]));
    assert!(!typed_back_matches(&secret, ""));
    assert!(!typed_back_matches(&secret, &"z".repeat(64)));
}

/// Each refusal the command names renders its own line.
#[test]
fn each_named_refusal_has_its_own_line() {
    let already = describe_escrow_error(&RemoteError::EscrowAlreadyStored);
    let mismatch = describe_escrow_error(&RemoteError::RecoverySecretNotConfirmed);
    assert!(already.contains("--replace"), "{already}");
    assert!(mismatch.contains("does not match"), "{mismatch}");
    let lost = describe_escrow_error(&RemoteError::RecoveryBackupLost);
    assert!(lost.contains("--restore"), "{lost}");
    for line in [&already, &mismatch, &lost] {
        assert!(!line.starts_with("Recovery setup failed"), "{line}");
    }
}

/// An account and a library that do not fit together: the line says which command settles it.
#[test]
fn a_refused_pair_of_account_and_library_says_what_to_do() {
    let refused = |code: &str| {
        describe_escrow_error(&RemoteError::Recovery(RecoveryError::Unauthorized {
            code: Some(code.to_owned()),
            detail: String::new(),
        }))
    };
    for (code, command) in [
        (error_codes::AUTH_ACCOUNT_IN_USE, "capsule auth register"),
        (error_codes::AUTH_ACCOUNT_ID_USED, "capsule auth login"),
        (
            error_codes::DIRECTORY_IDENTITY_MISMATCH,
            "capsule auth register",
        ),
        (
            error_codes::DIRECTORY_UNTRUSTED_SIGNATURE,
            "capsule auth register",
        ),
    ] {
        let line = refused(code);
        assert!(line.contains(&error_message(code)), "{line}");
        assert!(line.contains(command), "{line}");
    }
}

/// Each step of a recovery names the command before it and the one after it, in its help.
#[test]
fn each_step_of_recovery_names_its_neighbours() {
    let tree = crate::cli::command_tree();
    let help = |path: &[&str]| {
        let command = path.iter().fold(&tree, |command, name| {
            let commands = command["subcommands"].as_array().expect("subcommands");
            let found = commands.iter().find(|command| command["name"] == *name);
            found.unwrap_or_else(|| panic!("no command {path:?}"))
        });
        let text = |field: &str| command[field].as_str().unwrap_or_default().to_owned();
        (text("about"), text("long_about"))
    };
    for (path, neighbours) in [
        (
            &["auth", "register"][..],
            &["capsule library init", "capsule auth escrow"][..],
        ),
        (
            &["auth", "escrow"],
            &[
                "capsule auth register",
                "capsule push",
                "capsule auth recover",
            ],
        ),
        (
            &["auth", "recover"],
            &["capsule auth login", "capsule sync", "capsule restore"],
        ),
        (
            &["restore"],
            &["capsule auth login", "capsule auth recover", "capsule sync"],
        ),
        (&["library", "init"], &["capsule import", "passphrase"]),
    ] {
        let long = help(path).1.replace('\n', " ");
        for neighbour in neighbours {
            assert!(long.contains(neighbour), "{path:?}, {neighbour}: {long}");
        }
    }
    let first = help(&["auth", "escrow"]).0;
    assert!(first.contains("already holds photos"), "{first}");
    let next = after_recovery("./new");
    assert!(next.contains("capsule sync --library ./new"), "{next}");
    assert!(next.contains("capsule restore --library ./new"), "{next}");
}

/// A session too old to store a backup names the command that proves a credential again.
#[test]
fn a_stale_credential_names_reauth() {
    let line = describe_escrow_error(&RemoteError::Recovery(RecoveryError::Unauthorized {
        code: Some(error_codes::AUTH_CREDENTIAL_STALE.to_owned()),
        detail: String::new(),
    }));
    assert!(line.contains("capsule auth reauth"), "{line}");
}

/// Any other failure is wrapped in the generic line, carrying the English catalog
/// message for its code when it has one.
#[test]
fn other_failures_are_wrapped_in_the_failed_line() {
    let line = describe_escrow_error(&RemoteError::Recovery(RecoveryError::NotEnrolled));
    assert_eq!(
        line,
        format!(
            "Recovery setup failed: {}",
            error_message(error_codes::ESCROW_NOT_STORED)
        )
    );
}
