//! The CLI's machine contract, snapshotted (testing plan, `capsule-cli` row: "Every
//! subcommand's `--json` output and exit code are a stable contract").
//!
//! Each case spawns the real `capsule` binary in a scratch home, with no server and no network
//! (the `server-info` cases excepted: they talk to a loopback double serving one record),
//! and snapshots one rendering of the run: its exit status, its stdout and its stderr. A change
//! to any of the three is a snapshot diff a reviewer accepts (`cargo insta review`, or
//! `INSTA_UPDATE=always` on the test run) or refuses; CI never writes one. Scratch paths are
//! redacted.
//!
//! Every command has `--json` (`cli::tests` walks the tree); each has its offline cases here, and
//! one that lands joins this file the same way.
//! The commands for recovery, devices, contacts and the end of an account are in
//! `tests/with_server/main.rs`, because they do nothing without a server.
//! What needs a live server (a push or restore that reaches its assets) is the end-to-end
//! suites' to cover.
//!
//! ## Test list
//!
//! - `push_json_on_an_empty_library_prints_the_empty_summary` — exit 0, one JSON document.
//! - `push_json_without_a_session_prints_nothing_on_stdout` — a run-level failure: non-zero
//!   exit, empty stdout, the reason on stderr.
//! - `push_json_without_a_library_is_a_usage_error` — the parser's exit status 2.
//! - `push_json_of_named_assets_without_a_session_prints_nothing_on_stdout` — `--asset` (the
//!   retry of failed assets) is accepted repeatedly and fails the same way without a session.
//! - `push_json_with_a_malformed_asset_id_is_a_usage_error` — the parser's exit status 2.
//! - `restore_json_without_a_session_prints_nothing_on_stdout` — a run-level failure, as for
//!   push: non-zero exit, empty stdout, the reason on stderr, and nothing written to `--out`.
//! - `restore_json_without_an_out_directory_is_a_usage_error` — the parser's exit status 2.
//! - `verify_json_without_a_session_prints_nothing_on_stdout` — a run-level failure, as for
//!   push: non-zero exit, empty stdout, the reason on stderr, and no attestation stored.
//! - `verify_json_without_a_library_is_a_usage_error` — the parser's exit status 2.
//! - `sync_reannounce_json_without_a_session_prints_nothing_on_stdout` — a run-level failure, as
//!   for push: non-zero exit, empty stdout, the reason on stderr.
//! - `sync_reannounce_json_without_a_library_is_a_usage_error` — the parser's exit status 2.
//! - `sync_forget_json_drops_the_named_entry` — exit 0, one JSON document: the entry dropped.
//! - `sync_forget_json_of_an_asset_with_nothing_held_prints_nothing_on_stdout` — a local refusal:
//!   non-zero exit, empty stdout, the reason on stderr.
//! - `import_json_reports_every_file_and_its_deferred_derivatives` — exit 0, one JSON document:
//!   a HEIC, a video, a document and a zero-byte file all imported, with each one's
//!   derivative status and the run's deferred count.
//! - `import_json_reports_an_unreadable_source_when_nothing_is_planned` — exit 0, one JSON
//!   document naming the unreadable source as a failed file and counting it as an error.
//! - `import_json_under_debug_logging_keeps_stdout_one_document` — under `RUST_LOG=debug`,
//!   stdout still parses as one JSON document and the debug events are on stderr.
//! - `imports_json_names_the_asset_of_a_path_and_the_paths_of_an_asset` — exit 0, one JSON document
//!   for each of `list`, `show`, `find` and `paths`, duplicates included; exit 2 for a run there is
//!   not; exit 8 with the document when a newer version wrote a run's record.
//! - `import_json_skips_an_unchanged_file_unread_only_when_told_to` — `--skip-unchanged`.
//! - `import_dry_run_json_says_what_would_become_of_each_file` — exit 0, one JSON document.
//! - `inspect_json_says_what_each_file_is_and_needs_no_library` — exit 0, one JSON document.
//! - `import_json_with_a_pattern_that_is_no_glob_is_a_usage_error` — exit 2, and no library is
//!   opened.
//! - `import_json_with_push_is_a_usage_error` — the parser's exit status 2.
//! - `import_json_of_an_export_does_not_map_its_folders` — the parser's exit status 2.
//! - `cache_budget_json_reports_the_default_plan` — exit 0, one JSON document: the desktop
//!   class (`unmetered`) and the 2 GiB default base budget.
//! - `cache_budget_json_reports_a_stored_setting` — a `--set` base budget persists into a later
//!   run's plan.
//! - `cache_budget_set_and_reset_is_a_usage_error` — the parser's exit status 2.
//! - `cache_sweep_json_on_an_empty_library_evicts_nothing` — exit 0, one JSON document: the plan
//!   and an empty eviction list.
//! - `library_previews_json_reports_what_was_made` — exit 8, one JSON document: the counts of a run
//!   and the photo that does not decode, with the reason.
//! - `cache_sweep_json_without_a_library_is_a_usage_error` — the parser's exit status 2.
//! - `cache_fetch_json_with_every_original_present_asks_nothing` — exit 0 without a session, one
//!   JSON document: nothing fetched and an empty list.
//! - `cache_fetch_json_without_a_session_prints_nothing_on_stdout` — a run-level failure:
//!   non-zero exit, empty stdout, the reason on stderr.
//! - `cache_fetch_json_without_a_library_is_a_usage_error` — the parser's exit status 2.
//! - `sync_json_without_a_session_prints_nothing_on_stdout` — a run-level failure: non-zero
//!   exit, empty stdout, the progress lines and the reason on stderr.
//! - `auth_status_json_without_a_session_reports_signed_out` — exit 0, one JSON document saying
//!   no session is stored.
//! - `auth_logout_json_without_a_session_reports_nothing_signed_out` — exit 0, one JSON document
//!   saying there was no session to sign out.
//! - `auth_reauth_json_without_a_session_prints_nothing_on_stdout` — with a password and with
//!   `--oidc`: refused before either is asked for, non-zero exit, empty stdout.
//! - `auth_login_oidc_json_without_a_server_prints_nothing_on_stdout` — `--oidc --json` parses;
//!   with no server to begin the ceremony: non-zero exit, empty stdout, the progress line and the
//!   reason on stderr.
//! - `auth_login_oidc_device_json_without_a_server_prints_nothing_on_stdout` — the same for
//!   `--oidc --device --json`.
//! - `metadata_time_json_previews_writes_and_undoes_a_batch` — `--dry-run` lists before and after
//!   with a `null` batch, the run names its batch, and `undo` names the batch it undoes: each exit
//!   0, one JSON document.
//! - `metadata_time_shift_json_without_a_selection_is_a_usage_error` — the parser's exit status 2.
//! - `network_set_json_reports_every_rule_and_policy_reads_it_back` — exit 0, one JSON document:
//!   every class's rule on each kind of connection, the changed one marked as such, and the same
//!   document from `network policy` afterwards.
//! - `docs_json_names_this_version` — exit 0, one JSON document: this build's version and the
//!   address of its documentation.
//! - `server_info_json_without_a_server_prints_nothing_on_stdout` — the record cannot be read:
//!   non-zero exit, empty stdout, the reason on stderr.
//! - `server_info_json_reports_a_server_that_refuses_passwords`,
//!   `server_info_json_reports_a_server_that_accepts_passwords` and
//!   `server_info_json_reads_a_record_without_the_switch_as_accepting_passwords` — against a
//!   loopback double serving only the `server-info` record: exit 0, one JSON document with
//!   `password_disabled` `true`, `false`, and `false` for an older server's record without it.
//! - `auth_login_json_on_a_server_refusing_passwords_asks_for_nothing` and
//!   `auth_register_on_a_server_refusing_passwords_asks_for_nothing` — the record says the
//!   server refuses passwords: non-zero exit before the password is read, the
//!   `error.auth.password_disabled` message and `--oidc` on stderr.
//! - `auth_login_json_on_a_server_accepting_passwords_goes_on_to_sign_in`,
//!   `auth_login_json_on_an_older_server_goes_on_to_sign_in` and
//!   `auth_login_json_without_a_server_goes_on_to_sign_in` — a record saying `false`, one
//!   without the switch, and no record at all each let the password sign-in go on to the login
//!   request: the double signs it in (exit 0, the `LoginReport` with `password_disabled:
//!   false`), and with no server the login itself fails.
//! - `share_create_json_over_an_empty_scope_prints_nothing_on_stdout` — a local refusal before
//!   any request: non-zero exit, empty stdout, the reason on stderr.
//! - `share_open_json_of_a_cut_link_prints_nothing_on_stdout` — a URL without its fragment: a local
//!   refusal, no folder made.
//! - `stack_hide_and_share_hidden_json_name_the_links_that_still_show_the_photo` — against a loopback
//!   double that lists two links: each command names the one that has the photo, with exit 0.
//! - `stack_hide_json_without_a_server_hides_and_says_the_links_were_not_checked` — exit 0, the photo
//!   hidden, and `share_links` with the reason.
//! - `share_hidden_json_without_a_session_prints_nothing_on_stdout` — a run-level failure.
//! - `share_revoke_json_with_a_malformed_id_prints_nothing_on_stdout` — a local refusal before
//!   any request, as for create.
//! - `drop_link_create_json_with_a_past_expiry_prints_nothing_on_stdout` and
//!   `drop_link_revoke_json_with_a_malformed_id_prints_nothing_on_stdout` — local refusals before
//!   any request, as for share.
//! - `drop_link_list_json_without_a_session_prints_nothing_on_stdout` — a run-level failure.
//! - `label_add_json_reports_the_assets_labels` — exit 0, one JSON document: the asset and its
//!   labels after the add, the new one trimmed by the label rule.
//! - `label_remove_json_of_a_label_not_carried_changes_nothing` — exit 0, `changed: false`.
//! - `label_add_json_on_an_unknown_album_prints_nothing_on_stdout` — the workspace's refusal:
//!   non-zero exit, empty stdout, the reason on stderr.
//! - `label_add_json_without_a_target_is_a_usage_error` — the parser's exit status 2.
//! - `region_add_json_reports_the_new_region_and_its_labels` — exit 0, one JSON document with
//!   the region id (redacted) and its labels.
//! - `region_add_json_past_the_edge_prints_nothing_on_stdout` — a rectangle past the image
//!   edge is refused and nothing is written.
//! - `region_delete_json_of_an_unknown_region_prints_nothing_on_stdout` — the workspace's
//!   refusal names the region.
//! - `edit_location_json_reports_the_fix_beside_the_imported_none` — exit 0: the manual fix
//!   and the as-imported location, `null` for an original with none.
//! - `edit_capture_time_json_with_a_malformed_time_is_a_usage_error` — the parser's exit
//!   status 2.
//! - `region_label_and_delete_json_round_trip_through_the_region_id` — `region add`, then
//!   `label add --region` on the id it printed, then `region delete` of it: each exit 0 and
//!   naming the region.
//! - `label_add_json_on_a_stack_reports_the_stacks_labels` — `--stack` labels the stack's
//!   record, not an asset.
//! - `edit_capture_time_json_reports_the_correction_beside_the_original` — exit 0: the
//!   instant in UTC and the as-imported one kept.
//! - `edit_location_json_clear_records_no_location` — `--clear`: exit 0, `location: null`.
//! - `show_json_reports_the_sidecar_and_its_history` — exit 0, one JSON document: every sidecar
//!   field (`null` where unset) and the provenance history record by record.
//! - `show_json_of_an_unknown_asset_prints_nothing_on_stdout` — the selector's refusal:
//!   non-zero exit, empty stdout, the reason on stderr.
//! - `album_add_json_puts_a_photo_in_a_second_album_once` — exit 0, one JSON document with each
//!   photo's entry; exit 8 with the same document when one could not be put there.
//! - `album_move_and_default_json_report_where_photos_are_and_go` — exit 0, one JSON document.
//! - `album_move_json_says_that_a_photo_went_to_the_trash_and_what_with_it` — exit 0, one JSON
//!   document with the status `trashed`, the entry the album had, and the fields it does not say.
//! - `stack_json_changes_every_member_and_shows_it_first` — exit 0, one JSON document: a dry run
//!   names both members and changes neither, and the run then changes both.
//! - `trash_json_lists_restores_and_empties_without_a_server` — exit 0, one JSON document for each
//!   of `list`, `restore` and `empty`, with no account signed in; exit 2 and an empty stdout when
//!   `empty` would have to ask and nobody is there.
//! - `trash_json_names_an_asset_whose_files_cannot_be_read` — `list` exits 0 with no size for it;
//!   `empty` exits 8 with its document and deletes nothing of it.
//! - `moderation_block_json_without_a_session_prints_nothing_on_stdout` — a run-level failure, for
//!   `block`, `unblock` and `blocks` alike. What they do is `e2e_case_26`'s to cover.
//! - `moderation_record_json_without_a_session_prints_nothing_on_stdout` — a run-level failure, as
//!   for push. What it reports is `e2e_case_25`'s to cover, over a real server.
//! - `duplicates_json_lists_the_copies_and_what_keeping_one_did` — exit 0, one JSON document.
//! - `places_names_json_names_every_place_and_show_prints_one` — exit 0, one JSON document with the
//!   counts and the dataset, progress on stderr; `show --json` then carries the name, in the
//!   languages asked for only, and a second run finds nothing left.
//! - `places_names_json_of_a_malformed_language_is_a_usage_error` — the parser's exit status 2.
//! - `places_fetch_json_without_yes_is_a_usage_error` — the parser's exit status 2: a script has
//!   to agree to the download.
//! - `places_fetch_json_of_an_unknown_region_prints_nothing_on_stdout` — refused before any
//!   request: non-zero exit, empty stdout, the reason on stderr. A fetch that reaches a mirror is
//!   the SDK's own tests' to cover, over a loopback mirror.
//! - `search_json_finds_suggests_explains_and_remembers` — every `search` verb on one library,
//!   the hidden photo in its view alone.
//! - `export_json_plans_writes_and_exits_by_what_is_left_out` — a dry run writes nothing, a run
//!   prints its report, and a refused photo makes the exit status 1.
//! - `export_json_lists_resumes_and_cancels_a_cut_off_run` — the jobs of runs that stopped.
//! - `export_json_of_an_impossible_option_is_a_usage_error` — the parser's exit status 2.
//! - `peer discover` finds devices only over a real network, so its document is proved in
//!   `peer::discover`'s and the SDK's unit tests.
//! - `peer_discover_json_with_an_unbounded_timeout_is_a_usage_error` — the parser's exit status 2.
//! - `places_credits_json_lists_the_bundled_sources` — exit 0, one JSON document: the credit each
//!   source of the built-in dataset asks for.
//! - `library_list_json_lists_the_timeline` — exit 0, one JSON document: the timeline's assets,
//!   newest first, with their labels.
//! - `library_list_json_lists_the_albums` — `--view albums`: every album with its labels and
//!   its assets.
//! - `library_list_json_lists_a_stack_primary_first` — `--view stacks`: the stack's labels and
//!   its members, the primary first; the timeline lists only the primary.
//! - `library_list_json_lists_only_the_assets_taken_in_a_place` — `--near` and `--bbox`: the
//!   timeline's document with only the assets taken there, or none.
//! - `library_list_json_of_a_malformed_place_is_a_usage_error` — the parser's exit status 2.
//! - `library_list_json_of_the_albums_in_a_place_is_a_usage_error` — exit status 2: the filters
//!   take the timeline view only.
//! - `library_list_json_without_a_library_is_a_usage_error` — the parser's exit status 2.
//! - `library_list_json_of_an_unknown_view_is_a_usage_error` — the parser's exit status 2.
//! - `camera_identity_json_reports_a_renamed_identity_and_keeps_it` — exit 0, one JSON
//!   document: the GUID (redacted) and the name, `created` on the naming run that minted it,
//!   and otherwise identical on a second run.
//! - `camera_import_json_with_a_blank_address_prints_nothing_on_stdout` — a run-level failure
//!   before any library or camera is opened.
//! - `camera_import_json_without_an_address_opens_the_library_before_looking` — no
//!   `--address` is not a usage error: the library is opened first, so a library that does not
//!   open fails the run before the network is browsed. A run that reaches a camera is
//!   `tests/camera_import.rs`'s, against a scripted responder; discovery's window and choice are
//!   `camera_discovery`'s unit tests, against a scripted mDNS responder.
//! - `camera_discover_json_with_an_unbounded_timeout_is_a_usage_error` — the parser's exit
//!   status 2 for a window of 0 s or over 60 s, before the network is browsed.
//! - `federation_subscribe_json_without_a_session_prints_nothing_on_stdout` — the token is read
//!   from stdin, then the run fails without a session: non-zero exit, empty stdout, the reason
//!   on stderr.
//! - `federation_subscribe_json_without_an_issuer_is_a_usage_error` — the parser's exit
//!   status 2.
//! - `federation_list_json_without_a_session_prints_nothing_on_stdout` — a run-level failure.
//! - `federation_unsubscribe_json_without_a_session_prints_nothing_on_stdout` — a run-level
//!   failure.
//! - `federation_unsubscribe_json_without_an_album_is_a_usage_error` — the parser's exit
//!   status 2.
//! - `library_init_info_and_rebuild_json_describe_the_library` — exit 0, one JSON document each.
//! - `list_and_status_json_without_a_session_describe_an_empty_store` — exit 0, one JSON document
//!   each; `status` with a server that does not answer.
//! - `doctor_json_exits_by_what_it_found_and_names_no_file` — exit 0 on a sound library, 3 when the
//!   budget cut the check short or the library is in use, 1 on damage, 2 on a library that is not
//!   there and on a wrong passphrase.
//! - `match_json_reports_the_file` — exit 0, one JSON document; a missing file is exit status 2.
//! - `cull_json_reports_the_flags_and_the_sweep` — exit 0, one JSON document.
//! - `cull_json_marks_what_each_selector_chooses` — by asset, album, search, days and import run,
//!   with each flag: exit 0, and only photos without a flag change.
//! - `cull_json_marks_whole_stacks_and_shows_it_first` — a dry run answers what the run then does.
//! - `cull_json_lets_a_named_photo_go_before_the_selection` — `--reject ID` beside `--flag pick`.
//! - `cull_json_tells_of_a_damaged_import_record` — a damaged line is a remark, and a record that
//!   cannot be read is exit status 1.
//! - `cull_json_refuses_a_selection_that_is_not_what_was_meant` — exit 2, and nothing changes.
//! - `repair_capture_time_json_reports_an_unaffected_library` — exit 0, one JSON document.
//! - `repair_video_info_json_reports_a_library_without_videos` — exit 0, one JSON document.
//! - `demo_json_passes_and_tells_its_steps_on_stderr` — exit 0, one JSON document.
//! - `escrow_and_recover_json_without_a_session_print_nothing_on_stdout` — exit status 5.
//! - `reset_*` — a script gives `--yes`; the directories of the scratch home go, the library
//!   stays, and a directory that cannot be deleted fails the run.
//! - `version_names_the_source_revision` — `capsule --version`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::domain::StackType;
use capsule_core::sidecar::{StackMembership, StackRole};
use capsule_library::lifecycle::Workspace;
use serde_json::{Value, json};

const PASSPHRASE: &str = "json-contract-passphrase";

/// The import tests' fast-cost KDF: seeding the account with it keeps each spawned unlock cheap
/// without changing what the spawned process runs.
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("capsule-cli-json-{}", nanoid::nanoid!()));
        std::fs::create_dir_all(path.join("home")).expect("create scratch home");
        Self(path)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn library(&self) -> PathBuf {
        self.0.join("library")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn path(p: &Path) -> &str {
    p.to_str().expect("scratch paths are UTF-8")
}

/// `text` without its ANSI SGR sequences: a tint is not part of the contract.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Run `capsule` with `args` in `scratch`'s home under the `rust_log` filter, the passphrase on
/// stdin, and return what it exited with and printed.
fn spawn(scratch: &Scratch, args: &[&str], rust_log: &str) -> Output {
    // No server is listening here: a case that reached for the network would fail fast
    // rather than reach a real one.
    spawn_at(scratch, args, rust_log, "http://127.0.0.1:9")
}

/// [`spawn`] against the server at `endpoint`.
fn spawn_at(scratch: &Scratch, args: &[&str], rust_log: &str, endpoint: &str) -> Output {
    let home = scratch.home();
    let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", rust_log)
        .env("RUST_BACKTRACE", "0")
        .env("LC_ALL", "en_US.UTF-8")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("CAPSULE_ENDPOINT", endpoint)
        // Whether the machine has a decoder for HEIC would change what an import reports.
        .env("CAPSULE_HEIC", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn capsule");
    let written = child
        .stdin
        .as_mut()
        .expect("stdin piped")
        .write_all(format!("{PASSPHRASE}\n").as_bytes());
    // A run that exits before reading stdin (a usage error) closes the pipe first: the write
    // then fails with a broken pipe, and the exit status is what the case asserts on.
    if let Err(e) = written {
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::BrokenPipe,
            "write passphrase: {e}"
        );
    }
    child.wait_with_output().expect("wait for capsule")
}

/// Run `capsule` with `args` and logging off, and render the run as the snapshot sees it.
fn run(scratch: &Scratch, args: &[&str]) -> String {
    render(scratch, &spawn(scratch, args, "off"))
}

/// [`run`] against the server at `endpoint`, with the endpoint redacted from what it printed.
fn run_at(scratch: &Scratch, args: &[&str], endpoint: &str) -> String {
    render(scratch, &spawn_at(scratch, args, "off", endpoint)).replace(endpoint, "[SERVER]")
}

/// `stderr` without the path of the run's log, which is another one each time. That a failure names it
/// is `run_log.rs`'s to test.
fn without_log(stderr: &str) -> String {
    let lines = stderr
        .lines()
        .filter(|line| !line.starts_with("The log of this run is "))
        .map(|line| match line.split_once(r#","log":""#) {
            Some((before, after)) => {
                let (_, after) = after.split_once('"').expect("the path ends");
                format!("{before}{after}")
            }
            None => line.to_owned(),
        });
    lines.collect::<Vec<_>>().join("\n").trim_end().to_owned()
}

/// `text` with the name of each report that an import kept redacted, which has the id of its run.
fn without_run_id(text: &str) -> String {
    const FOLDER: &str = "/.library/imports/";
    let mut parts = text.split(FOLDER);
    let mut redacted = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let rest = part
            .split_once(".report.txt")
            .expect("only reports are named")
            .1;
        redacted.push_str(FOLDER);
        redacted.push_str("[RUN].report.txt");
        redacted.push_str(rest);
    }
    redacted
}

/// A finished run as the snapshot sees it: its exit status, stdout and stderr, scratch paths
/// redacted and the log's left out.
fn render(scratch: &Scratch, out: &Output) -> String {
    let redact = |text: &[u8]| {
        let text = strip_ansi(&String::from_utf8_lossy(text));
        without_run_id(&text.replace(path(&scratch.0), "[SCRATCH]"))
    };
    let stderr = without_log(&redact(&out.stderr));
    format!(
        "status: {}\n--- stdout ---\n{}\n--- stderr ---\n{stderr}\n",
        out.status
            .code()
            .map_or_else(|| "signal".to_string(), |c| c.to_string()),
        redact(&out.stdout).trim_end(),
    )
}

/// `capsule library init` plus a fast-cost account, and `count` imported files.
fn library(scratch: &Scratch, count: usize) {
    let library = scratch.library();
    let init = run(
        scratch,
        &["library", "init", path(&library), "--name", "Contract"],
    );
    assert!(init.starts_with("status: 0"), "{init}");
    drop(Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("seed the account"));
    if count == 0 {
        return;
    }
    let source = scratch.0.join("source");
    std::fs::create_dir_all(&source).expect("create source dir");
    for n in 0..count {
        // A JPEG container (SOI, one comment segment, EOI): enough for the importer to store it
        // as an original, and distinct per file.
        let salt = format!("json contract {n}");
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xFE];
        jpeg.extend_from_slice(&u16::try_from(salt.len() + 2).expect("short").to_be_bytes());
        jpeg.extend_from_slice(salt.as_bytes());
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        std::fs::write(source.join(format!("photo-{n}.jpg")), jpeg).expect("write fixture");
    }
    let import = run(
        scratch,
        &[
            "import",
            path(&source),
            "--library",
            path(&library),
            "--passphrase-stdin",
        ],
    );
    assert!(import.starts_with("status: 0"), "{import}");
}

#[test]
fn push_json_on_an_empty_library_prints_the_empty_summary() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "push",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn push_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "push",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn push_json_without_a_library_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["push", "--json"]));
}

#[test]
fn push_json_of_named_assets_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "push",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--asset",
            "0192f1a0-0000-7000-8000-000000000001",
            "--asset",
            "0192f1a0-0000-7000-8000-000000000002",
            "--json",
        ],
    ));
}

#[test]
fn push_json_with_a_malformed_asset_id_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["push", "--library", "lib", "--asset", "nope", "--json"],
    ));
}

#[test]
fn sync_reannounce_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "sync",
            "reannounce",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn sync_reannounce_json_without_a_library_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["sync", "reannounce", "--json"]));
}

#[test]
fn sync_forget_json_drops_the_named_entry() {
    let scratch = Scratch::new();
    let asset = "01234567-89ab-7def-8123-456789abcdef";
    let entry = "0000000000000000000000000000000000000000000000000000000000000000";
    let forget = ["sync", "forget", asset, "--json"];
    // The first run creates the store and finds nothing in it.
    assert!(!spawn(&scratch, &forget, "off").status.success());
    let store = std::fs::read_dir(scratch.home().join("data"))
        .expect("the data directory")
        .flatten()
        .map(|dir| dir.path().join("capsule.sqlite"))
        .find(|path| path.is_file())
        .expect("the store");
    let conn = rusqlite::Connection::open(store).expect("opens");
    let id = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, asset);
    for (seq, record) in [(1, "one"), (2, "two")] {
        conn.execute(
            "INSERT INTO synced_held VALUES (?1, 'YQ==', ?2, 'created', 1, NULL, ?3, 'pending', \
             'newer_version', 'protocol 2999-01-01', NULL, 1, 0, NULL)",
            rusqlite::params![id, seq, record.as_bytes()],
        )
        .expect("writes");
    }
    // Two are held: the run without a name and the one with a wrong one drop neither.
    insta::assert_snapshot!("sync_forget_json_needs_a_name", run(&scratch, &forget));
    let wrong = ["sync", "forget", asset, "--entry", entry, "--json"];
    assert!(!spawn(&scratch, &wrong, "off").status.success());
    let two = capsule_core::crypto::hash::hash_bytes(b"two").to_hex();
    let named = ["sync", "forget", asset, "--entry", &two, "--json"];
    insta::assert_snapshot!(run(&scratch, &named));
    // The last newer version's entry goes, so the photo is open again and the command says so.
    insta::assert_snapshot!(
        "sync_forget_says_that_the_photo_is_open_again",
        run(&scratch, &["sync", "forget", asset])
    );
}

#[test]
fn sync_forget_json_of_an_asset_with_nothing_held_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "sync",
            "forget",
            "01234567-89ab-7def-8123-456789abcdef",
            "--json"
        ],
    ));
}

#[test]
fn restore_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    let out = scratch.0.join("restored");
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "restore",
            "--library",
            path(&scratch.library()),
            "--out",
            path(&out),
            "--passphrase-stdin",
            "--json",
        ],
    ));
    let written = std::fs::read_dir(&out).map_or(0, Iterator::count);
    assert_eq!(written, 0, "a restore that never ran wrote into --out");
}

/// `text` with the value of every `"asset_id"` line replaced: asset ids are minted fresh by
/// each import, so they are not part of the contract.
fn redact_asset_ids(text: &str) -> String {
    text.lines()
        .map(|line| match line.split_once("\"asset_id\": \"") {
            Some((head, _)) => format!("{head}\"asset_id\": \"[ASSET_ID]\","),
            None => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every file is kept whatever the build can decode (issue #695): a HEIC, a video, a document
/// all import, and the report says which arrived without derivatives and why. A zero-byte file is
/// no original, and is listed as what it is (issue #2106).
#[test]
fn import_json_reports_every_file_and_its_deferred_derivatives() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    let source = scratch.0.join("source");
    std::fs::create_dir_all(&source).expect("create source dir");
    let mut heic = vec![0, 0, 0, 0x18];
    heic.extend_from_slice(b"ftypheic\0\0\0\0heicmif1\0\0\0\x0Cmeta\0\0\0\0");
    std::fs::write(source.join("iphone.heic"), heic).expect("write heic");
    let mut mp4 = vec![0, 0, 0, 0x18];
    mp4.extend_from_slice(b"ftypmp42\0\0\0\0mp42isom");
    std::fs::write(source.join("clip.mp4"), mp4).expect("write mp4");
    std::fs::write(source.join("scan.pdf"), b"%PDF-1.4 contract").expect("write pdf");
    std::fs::write(source.join("empty"), b"").expect("write empty");

    insta::assert_snapshot!(redact_asset_ids(&run(
        &scratch,
        &[
            "import",
            path(&source),
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    )));
}

/// A source of which nothing can be read plans nothing, and the report still names the file and counts
/// it as an error rather than claiming an empty success.
#[cfg(unix)]
#[test]
fn import_json_reports_an_unreadable_source_when_nothing_is_planned() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    let source = scratch.0.join("source");
    std::fs::create_dir_all(&source).expect("create source dir");
    std::os::unix::fs::symlink("nothing", source.join("broken.jpg")).expect("link");
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "import",
            path(&source),
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

/// A source that is not there ends the import before the passphrase is read, and the error has each
/// wrong path in fields (issue #2106).
#[test]
fn import_json_names_each_wrong_path_in_fields() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    let missing = scratch.0.join("not-there");
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "import",
            path(&missing),
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

/// Logging never reaches the data channel: with every debug event enabled, stdout is still
/// exactly one JSON document and the log lines are on stderr.
#[test]
fn import_json_under_debug_logging_keeps_stdout_one_document() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    let source = scratch.0.join("source");
    let out = spawn(
        &scratch,
        &[
            "import",
            path(&source),
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
        "debug",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "import failed: {stderr}");
    let document: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}):\n{}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert!(document.is_object(), "stdout is not a report: {document}");
    assert!(
        stderr.contains("DEBUG"),
        "no debug event reached stderr, so the case proved nothing:\n{stderr}"
    );
}

/// Where the library keeps the report of the run `run_id`.
fn report_of(scratch: &Scratch, run_id: &str) -> PathBuf {
    let folder = scratch.library().join(".library/imports");
    folder.join(format!("{run_id}.report.txt"))
}

/// What a run did is asked of a later process: from a path to its asset, from an asset to every
/// path that had its bytes, and by the run's id.
#[test]
fn imports_json_names_the_asset_of_a_path_and_the_paths_of_an_asset() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let photo = scratch.0.join("source/photo-0.jpg");
    let folder = scratch.0.join("Rome 2004");
    std::fs::create_dir_all(&folder).unwrap();
    let copy = folder.join("again.jpg");
    std::fs::copy(&photo, &copy).unwrap();
    run_json(&scratch, &["import", path(&folder)]);
    let asset = only_asset(&scratch);

    let listed = run_json(&scratch, &["imports", "list"]);
    let runs = listed["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0]["counts"], json!({ "imported": 1 }));
    assert_eq!(runs[1]["counts"], json!({ "duplicate": 1 }));
    assert_eq!(runs[1]["state"], "completed");
    assert_eq!(runs[1]["mode"], "copy");
    assert_eq!(listed["unread"], json!([]));

    let second = runs[1]["run_id"].as_str().unwrap();
    let shown = run_json(&scratch, &["imports", "show", second]);
    assert_eq!(shown["run_id"], second);
    assert_eq!(shown["files"][0]["path"], path(&copy));

    // The source may be gone by the time anyone asks.
    std::fs::remove_file(&copy).unwrap();
    // The report is kept too, that of the last run when none is named.
    for named in [&["imports", "report"][..], &["imports", "report", second]] {
        let report = run_json(&scratch, named);
        assert_eq!(report["run_id"], second);
        let text = report["text"].as_str().unwrap();
        assert!(
            text.contains("Every file:") && text.contains(path(&copy)),
            "{text}"
        );
        let file = std::fs::read_to_string(report["file"].as_str().unwrap()).unwrap();
        assert_eq!(file, text);
    }

    // The last run may have none, as after a kill. That is said, and the one before is printed.
    let first = runs[0]["run_id"].as_str().unwrap();
    std::fs::remove_file(report_of(&scratch, second)).unwrap();
    let library = scratch.library();
    let args = [
        "imports",
        "report",
        "--library",
        path(&library),
        "--passphrase-stdin",
    ];
    let out = spawn(&scratch, &args, "off");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(first),
        "{out:?}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(second),
        "{out:?}"
    );

    let found = run_json(&scratch, &["imports", "find", path(&copy)]);
    let files = found["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["asset_id"], asset.as_str());
    assert_eq!(files[0]["asset_state"], "present");
    assert_eq!(files[0]["outcome"], "duplicate");
    assert_eq!(files[0]["run_id"], second);
    assert!(files[0]["size"].as_u64().unwrap() > 0);
    assert!(files[0]["modified"].is_string());

    run_json(&scratch, &["stack", "trash", "--asset", &asset]);
    let named = run_json(&scratch, &["imports", "paths", &asset]);
    let files = named["files"].as_array().unwrap();
    let paths: Vec<_> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(paths, [path(&photo), path(&copy)]);
    assert_eq!(files[0]["asset_state"], "trashed");

    let none = run_json(&scratch, &["imports", "find", "/not/imported.jpg"]);
    assert_eq!(none["files"], json!([]));

    let library = scratch.library();
    let end = ["--library", path(&library), "--passphrase-stdin", "--json"];
    let unknown = "01900000-0000-7000-8000-000000000000";
    let out = spawn(
        &scratch,
        &[&["imports", "show", unknown][..], &end].concat(),
        "off",
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());

    // A record this version cannot read may hold the answer, so the command says so.
    let record = library.join(format!(".library/imports/{unknown}.jsonl"));
    std::fs::write(record, "{\"event\":\"run\",\"format\":99}\n").unwrap();
    let out = spawn(
        &scratch,
        &[&["imports", "find", path(&copy)][..], &end].concat(),
        "off",
    );
    assert_eq!(out.status.code(), Some(8));
    let document: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(document["files"].as_array().unwrap().len(), 1);
    assert_eq!(document["unread"][0]["run_id"], unknown);
}

/// The file has other bytes behind the same size and time, which only a run that reads it sees.
#[test]
fn import_json_skips_an_unchanged_file_unread_only_when_told_to() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let photo = scratch.0.join("source/photo-0.jpg");
    let stamp = std::fs::metadata(&photo).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(&photo).unwrap();
    bytes[8] ^= 1;
    std::fs::write(&photo, bytes).unwrap();
    let file = std::fs::File::options().write(true).open(&photo).unwrap();
    file.set_modified(stamp).unwrap();

    let skipped = run_json(&scratch, &["import", path(&photo), "--skip-unchanged"]);
    assert_eq!(skipped["duplicates"], 1);
    assert_eq!(skipped["imported"], 0);
    let read = run_json(&scratch, &["import", path(&photo)]);
    assert_eq!(read["imported"], 1);
}

/// `tests/import_round_trip.rs` holds the numbers against those of the import.
#[test]
fn import_dry_run_json_says_what_would_become_of_each_file() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let source = scratch.0.join("source");
    std::fs::write(source.join("scan.pdf"), b"%PDF-1.4 contract").expect("write pdf");
    std::fs::write(source.join("clip.MOV"), b"a clip").expect("write mov");
    insta::assert_snapshot!(redact_asset_ids(&run(
        &scratch,
        &[
            "import",
            path(&source),
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--exclude",
            "*.mov",
            "--dry-run",
            "--json",
        ],
    )));
}

#[test]
fn inspect_json_says_what_each_file_is_and_needs_no_library() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    std::fs::create_dir_all(&source).expect("create source");
    for (name, bytes) in [
        ("clip.mp4", &b"\0\0\0\x18ftypisom\0\0\0\0"[..]),
        ("named.jpg", b"not a photo"),
        ("scan.pdf", b"%PDF-1.4 contract"),
        ("start.png", b"\xFF\xD8\xFF\xE0\0\x10JFIF\0"),
        ("start.png.xmp", b"<x/>"),
    ] {
        std::fs::write(source.join(name), bytes).expect("write file");
    }
    insta::assert_snapshot!(run(&scratch, &["inspect", path(&source), "--json"]));
}

#[test]
fn import_json_with_a_pattern_that_is_no_glob_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "import",
            path(&scratch.0),
            "--library",
            path(&scratch.library()),
            "--exclude",
            "[a",
            "--json",
        ],
    ));
}

/// The albums of an export are labels, and its folders are the exporter's.
#[test]
fn import_json_of_an_export_does_not_map_its_folders() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "import",
            path(&scratch.0),
            "--library",
            path(&scratch.library()),
            "--provider",
            "takeout",
            "--folders-as-albums",
            "--json",
        ],
    ));
}

#[test]
fn import_json_with_push_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "import",
            path(&scratch.0),
            "--library",
            path(&scratch.library()),
            "--push",
            "--json",
        ],
    ));
}

#[test]
fn restore_json_without_an_out_directory_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["restore", "--library", path(&scratch.library()), "--json"],
    ));
}

/// Every file under `dir` whose name ends with `suffix`.
fn files_ending_with(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_ending_with(&path, suffix));
        } else if path.to_string_lossy().ends_with(suffix) {
            found.push(path);
        }
    }
    found
}

#[test]
fn verify_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "verify",
            "--library",
            path(&scratch.library()),
            "--signed",
            "--passphrase-stdin",
            "--json",
        ],
    ));
    assert!(
        files_ending_with(&scratch.library(), ".attestations.cbor").is_empty(),
        "a verify that never ran stored an attestation"
    );
}

#[test]
fn verify_json_without_a_library_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["verify", "--signed", "--json"]));
}

#[test]
fn cache_budget_json_reports_the_default_plan() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["cache", "budget", "--json"]));
}

/// The setting is persisted: a later run that does not pass `--set` still reports it.
#[test]
fn cache_budget_json_reports_a_stored_setting() {
    let scratch = Scratch::new();
    let set = run(&scratch, &["cache", "budget", "--set", "1048576"]);
    assert!(set.starts_with("status: 0"), "{set}");
    insta::assert_snapshot!(run(&scratch, &["cache", "budget", "--json"]));
}

#[test]
fn cache_budget_set_and_reset_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["cache", "budget", "--set", "1", "--reset", "--json"]
    ));
}

#[test]
fn cache_sweep_json_on_an_empty_library_evicts_nothing() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "cache",
            "sweep",
            "--library",
            path(&scratch.library()),
            "--json"
        ],
    ));
}

#[test]
fn cache_sweep_json_without_a_library_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["cache", "sweep", "--json"]));
}

/// `capsule cache fetch --json` over the scratch library.
fn cache_fetch(scratch: &Scratch) -> String {
    run(
        scratch,
        &[
            "cache",
            "fetch",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    )
}

#[test]
fn cache_fetch_json_with_every_original_present_asks_nothing() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    insta::assert_snapshot!(cache_fetch(&scratch));
}

#[test]
fn cache_fetch_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    for original in files_ending_with(&scratch.library().join("media"), ".jpg") {
        std::fs::remove_file(original).expect("the original goes");
    }
    insta::assert_snapshot!(cache_fetch(&scratch));
}

#[test]
fn cache_fetch_json_without_a_library_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["cache", "fetch", "--json"]));
}

#[test]
fn sync_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["sync", "--json"]));
}

#[test]
fn auth_status_json_without_a_session_reports_signed_out() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["auth", "status", "--json"]));
}

#[test]
fn auth_logout_json_without_a_session_reports_nothing_signed_out() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["auth", "logout", "--json"]));
}

#[test]
fn auth_reauth_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["auth", "reauth", "--json"]));
    insta::assert_snapshot!(run(
        &scratch,
        &["auth", "reauth", "--oidc", "--no-browser", "--json"]
    ));
}

#[test]
fn auth_login_oidc_json_without_a_server_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["auth", "login", "--oidc", "--no-browser", "--json"]
    ));
}

#[test]
fn auth_login_oidc_device_json_without_a_server_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["auth", "login", "--oidc", "--device", "--json"]
    ));
}

/// A server that answers its `server-info` record with `password_disabled` set to the given
/// value — or, for `None`, left out as a server predating the switch leaves it out — signs in
/// any password login it is sent (it does not refuse one itself, so a refusal in a snapshot is
/// the CLI's), and answers `404` to everything else. It runs on a thread for the life of the test process; its origin is
/// returned.
fn serve_server_info(password_disabled: Option<bool>) -> String {
    serve_with_links(password_disabled, None)
}

/// [`serve_server_info`] that also answers `GET /v1/shares` with `links`, when given.
fn serve_with_links(password_disabled: Option<bool>, links: Option<Value>) -> String {
    use std::io::{BufRead as _, BufReader};
    let mut auth = serde_json::json!({
        "login": "/v1/auth/login",
        "refresh": "/v1/auth/refresh",
        "logout": "/v1/auth/logout",
        "oidc": {
            "authorize": "/v1/auth/oidc/authorize",
            "callback": "/v1/auth/oidc/callback",
        },
    });
    if let Some(flag) = password_disabled {
        auth["password_disabled"] = Value::Bool(flag);
    }
    let record = serde_json::json!({
        "server_id": "https://capsule.example.test",
        "api_base_url": "https://capsule.example.test/v1",
        "auth": auth,
        "protocol_version": { "min": "2025-01-01", "max": "2026-01-01" },
        "signing_key": "AAAA",
        "signing_algorithm": "hybrid-ed25519-mldsa65",
        "deprecations": [],
    })
    .to_string();
    // A password sign-in that reaches the double is signed in: a token pair good for an hour.
    let token = serde_json::json!({
        "access_token": "access",
        "refresh_token": "refresh",
        "token_type": "Bearer",
        "expires_in": 3600,
    })
    .to_string();
    let links = links.map(|links| links.to_string());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let origin = format!("http://{}", listener.local_addr().expect("an address"));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("a second handle"));
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            // Drain the head and the body, so closing the connection resets nothing unread.
            let mut length = 0;
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let mut body = vec![0; length];
            if std::io::Read::read_exact(&mut reader, &mut body).is_err() {
                continue;
            }
            let (status, body) =
                if request_line.starts_with("GET /.well-known/capsule/server-info ") {
                    ("200 OK", record.as_str())
                } else if request_line.starts_with("POST /v1/auth/login ") {
                    ("200 OK", token.as_str())
                } else if let Some(links) = &links
                    && request_line.starts_with("GET /v1/shares ")
                {
                    ("200 OK", links.as_str())
                } else {
                    ("404 Not Found", "")
                };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    origin
}

#[test]
fn metadata_time_json_previews_writes_and_undoes_a_batch() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    let time = |args: &[&str]| {
        let mut all = vec!["metadata", "time"];
        all.extend(args);
        run_json(&scratch, &all)
    };
    let preview = time(&["shift", "-2h", "--from", "1970-01-01", "--dry-run"]);
    assert_eq!(preview["batch_id"], serde_json::Value::Null);
    assert_eq!(preview["changes"].as_array().map(Vec::len), Some(2));

    let run = time(&["zone", "+09:00", "--from", "1970-01-01"]);
    assert_eq!(run["operation"], "zone");
    assert_eq!(
        run["changes"][0]["before"], preview["changes"][0]["before"],
        "the preview wrote nothing"
    );
    let after = run["changes"][0]["after"].as_str().expect("a time");
    assert!(after.ends_with("+09:00"), "{after}");

    let undo = time(&["undo"]);
    assert_eq!(undo["undoes"], run["batch_id"]);
    assert_eq!(undo["changes"][0]["after"], run["changes"][0]["before"]);
}

#[test]
fn metadata_time_shift_json_without_a_selection_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "metadata",
            "time",
            "shift",
            "-2h",
            "--library",
            "x",
            "--json"
        ]
    ));
}

#[test]
fn network_set_json_reports_every_rule_and_policy_reads_it_back() {
    let scratch = Scratch::new();
    let set = run(
        &scratch,
        &["network", "set", "original", "metered", "deny", "--json"],
    );
    insta::assert_snapshot!(set);
    let read = run(&scratch, &["network", "policy", "--json"]);
    assert_eq!(set, read);
}

#[test]
fn docs_json_names_this_version() {
    let scratch = Scratch::new();
    let version = env!("CARGO_PKG_VERSION");
    // Not a snapshot: the version changes with every release.
    let out = run(&scratch, &["docs", "--json"]);
    assert!(
        out.contains(&format!("\"version\": \"{version}\"")),
        "{out}"
    );
    assert!(
        out.contains(&format!("https://capsule.justinchung.net/v/{version}/")),
        "{out}"
    );
}

#[test]
fn server_info_json_without_a_server_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["server-info", "--json"]));
}

#[test]
fn server_info_json_reports_a_server_that_refuses_passwords() {
    let scratch = Scratch::new();
    let server = serve_server_info(Some(true));
    insta::assert_snapshot!(run_at(&scratch, &["server-info", "--json"], &server));
}

#[test]
fn server_info_json_reports_a_server_that_accepts_passwords() {
    let scratch = Scratch::new();
    let server = serve_server_info(Some(false));
    insta::assert_snapshot!(run_at(&scratch, &["server-info", "--json"], &server));
}

#[test]
fn server_info_json_reads_a_record_without_the_switch_as_accepting_passwords() {
    let scratch = Scratch::new();
    let server = serve_server_info(None);
    insta::assert_snapshot!(run_at(&scratch, &["server-info", "--json"], &server));
}

#[test]
fn auth_login_json_on_a_server_refusing_passwords_asks_for_nothing() {
    let scratch = Scratch::new();
    let server = serve_server_info(Some(true));
    insta::assert_snapshot!(run_at(
        &scratch,
        &[
            "auth",
            "login",
            "--email",
            "me@example.test",
            "--password-stdin",
            "--json"
        ],
        &server
    ));
}

#[test]
fn auth_register_on_a_server_refusing_passwords_asks_for_nothing() {
    let scratch = Scratch::new();
    let server = serve_server_info(Some(true));
    insta::assert_snapshot!(run_at(
        &scratch,
        &[
            "auth",
            "register",
            "--email",
            "me@example.test",
            "--password-stdin",
            "--library",
            "unused"
        ],
        &server
    ));
}

#[test]
fn auth_login_json_on_a_server_accepting_passwords_goes_on_to_sign_in() {
    let scratch = Scratch::new();
    let server = serve_server_info(Some(false));
    insta::assert_snapshot!(run_at(
        &scratch,
        &[
            "auth",
            "login",
            "--email",
            "me@example.test",
            "--password-stdin",
            "--json"
        ],
        &server
    ));
}

#[test]
fn auth_login_json_on_an_older_server_goes_on_to_sign_in() {
    let scratch = Scratch::new();
    let server = serve_server_info(None);
    insta::assert_snapshot!(run_at(
        &scratch,
        &[
            "auth",
            "login",
            "--email",
            "me@example.test",
            "--password-stdin",
            "--json"
        ],
        &server
    ));
}

#[test]
fn auth_login_json_without_a_server_goes_on_to_sign_in() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "auth",
            "login",
            "--email",
            "me@example.test",
            "--password-stdin",
            "--json"
        ]
    ));
}

#[test]
fn share_create_json_over_an_empty_scope_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "share",
            "create",
            "--library",
            path(&scratch.library()),
            "--album",
            "0192f1a0-0000-7000-8000-000000000000",
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn share_open_json_of_a_cut_link_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    let out = scratch.library();
    let url = "https://capsule.example/s/0192f1a0000070008000000000000000";
    insta::assert_snapshot!(run(
        &scratch,
        &["share", "open", url, "--out", path(&out), "--json"]
    ));
    assert!(!out.exists());
}

/// Two links of the account are listed, and the one that names the photo is told of when the photo is
/// hidden and when the links are asked about later.
#[test]
fn stack_hide_and_share_hidden_json_name_the_links_that_still_show_the_photo() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    let (hidden, files) = {
        let ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("open the library");
        let address = |id: &uuid::Uuid| {
            let records = ws.asset(id).expect("the asset").chain.records();
            let core = &records.last().expect("a record").manifest.core;
            core.ciphertext_hash.to_hex()
        };
        let ids = ws.asset_ids();
        (ids[0].to_string(), [address(&ids[0]), address(&ids[1])])
    };
    let (with, without) = ("a".repeat(32), "b".repeat(32));
    let endpoint = serve_with_links(
        Some(false),
        Some(json!({ "links": [
            { "opaque_id": with, "files": files, "passphrase_protected": true },
            { "opaque_id": without, "files": [files[1]], "passphrase_protected": false },
        ] })),
    );
    let signed_in = spawn_at(
        &scratch,
        &[
            "auth",
            "login",
            "--email",
            "me@example.test",
            "--password-stdin",
        ],
        "off",
        &endpoint,
    );
    assert!(signed_in.status.success(), "{signed_in:?}");
    let library = scratch.library();
    let ask = |args: &[&str]| {
        let args = [args, &["--library", path(&library), "--passphrase-stdin"]].concat();
        let json = spawn_at(
            &scratch,
            &[&args[..], &["--json"]].concat(),
            "off",
            &endpoint,
        );
        assert!(json.status.success(), "{json:?}");
        let words = spawn_at(&scratch, &args, "off", &endpoint);
        assert!(words.status.success(), "{words:?}");
        let document: Value = serde_json::from_slice(&json.stdout).expect("one document");
        (
            document,
            String::from_utf8_lossy(&words.stdout).into_owned(),
        )
    };
    let link = json!([{
        "opaque_id": with,
        "passphrase_protected": true,
        "expires_at": null,
        "hidden_photos": 1,
        "asset_ids": [hidden],
    }]);

    let (none, words) = ask(&["share", "hidden"]);
    assert_eq!(none["links"], json!([]));
    assert_eq!(none["live_links"], 2);
    assert_eq!(none["server"], endpoint);
    assert!(
        words.contains("No live link shows a hidden photo."),
        "{words}"
    );

    let planned = ask(&["stack", "hide", "--asset", &hidden, "--dry-run"]).0;
    assert!(planned.get("share_links").is_none(), "{planned}");
    // The second run, which hides nothing more, still tells of the link.
    let (done, again) = ask(&["stack", "hide", "--asset", &hidden]);
    assert_eq!(done["assets"][0]["asset_id"], hidden);
    assert_eq!(
        done["share_links"],
        json!({ "checked": true, "links": link, "reason": null })
    );
    assert!(
        again.contains(&with) && !again.contains(&without),
        "{again}"
    );
    assert!(again.contains("capsule share revoke"), "{again}");

    let (found, words) = ask(&["share", "hidden"]);
    assert_eq!(found["links"], link);
    assert!(
        words.contains(&with) && words.contains("another server"),
        "{words}"
    );
}

/// Nobody is signed in, and the photo is hidden all the same.
#[test]
fn stack_hide_json_without_a_server_hides_and_says_the_links_were_not_checked() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let done = run_json(&scratch, &["stack", "hide", "--asset", &asset]);
    assert_eq!(done["applied"], true);
    assert_eq!(done["share_links"]["checked"], false);
    assert_eq!(done["share_links"]["links"], json!([]));
    assert!(done["share_links"]["reason"].is_string(), "{done}");
    let timeline = run_json(&scratch, &["library", "list"]);
    assert_eq!(timeline["assets"], json!([]));
}

#[test]
fn share_hidden_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    let library = scratch.library();
    let args = ["share", "hidden", "--library", path(&library)];
    let out = spawn(
        &scratch,
        &[&args[..], &["--passphrase-stdin", "--json"]].concat(),
        "off",
    );
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "{out:?}");
    let stderr = without_log(&String::from_utf8_lossy(&out.stderr));
    assert!(
        stderr.contains("\"kind\":\"not_authenticated\""),
        "{stderr}"
    );
    assert!(stderr.contains("capsule auth login"), "{stderr}");
}

#[test]
fn share_revoke_json_with_a_malformed_id_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["share", "revoke", "not-an-id", "--json"]));
}

#[test]
fn drop_link_create_json_with_a_past_expiry_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "drop",
            "link",
            "create",
            "--library",
            path(&scratch.library()),
            "--expires-at",
            "2020-01-01T00:00:00Z",
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn drop_link_list_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["drop", "link", "list", "--json"]));
}

#[test]
fn drop_link_revoke_json_with_a_malformed_id_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["drop", "link", "revoke", "not-an-id", "--json"]
    ));
}

#[test]
fn federation_subscribe_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["federation", "subscribe", "--issuer", "home.test", "--json"]
    ));
}

#[test]
fn federation_subscribe_json_without_an_issuer_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["federation", "subscribe", "--json"]));
}

#[test]
fn federation_list_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["federation", "list", "--json"]));
}

#[test]
fn federation_unsubscribe_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "federation",
            "unsubscribe",
            "home.test",
            "album-1",
            "--json"
        ]
    ));
}

#[test]
fn federation_unsubscribe_json_without_an_album_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["federation", "unsubscribe", "home.test", "--json"]
    ));
}

/// The one asset `library(scratch, 1)` imported. Opening the workspace here holds its lock
/// only until the id is read.
fn only_asset(scratch: &Scratch) -> String {
    let ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
        .expect("open the library");
    let ids = ws.asset_ids();
    assert_eq!(ids.len(), 1, "one asset imported");
    ids[0].to_string()
}

/// A photo put in a second album is told apart from one that was there and one that cannot be,
/// `show` names the albums, and the timeline lists the photo once.
#[test]
fn album_add_json_puts_a_photo_in_a_second_album_once() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let created = run_json(&scratch, &["album", "create", "Family"]);
    assert_eq!(created["name"], "Family");
    assert_eq!(created["keep_deleted_days"], 30);
    let longer = ["album", "create", "Archive", "--keep-deleted-days", "90"];
    assert_eq!(run_json(&scratch, &longer)["keep_deleted_days"], 90);
    let album = created["album_id"]
        .as_str()
        .expect("an album id")
        .to_owned();
    let add = ["album", "add", "--album", &album, "--asset", &asset];

    let added = run_json(&scratch, &add);
    assert_eq!(added["failed"], 0);
    assert_eq!(added["assets"][0]["status"], "added");
    let entry = added["assets"][0]["entry"]
        .as_str()
        .expect("an entry")
        .to_owned();
    assert_ne!(entry, asset);
    let again = run_json(&scratch, &add);
    assert_eq!(again["assets"][0]["status"], "already_there");
    assert_eq!(again["assets"][0]["entry"], entry.as_str());

    let shown = run_json(&scratch, &["show", &asset]);
    let sections = shown["info"]["sections"].as_array().expect("sections");
    let rows = sections
        .iter()
        .flat_map(|section| section["rows"].as_array().unwrap());
    let mut also = rows.filter(|row| row["field"] == "other-albums");
    assert_eq!(
        also.next().unwrap()["value"]["texts"],
        serde_json::json!(["Family"])
    );
    let timeline = run_json(&scratch, &["library", "list"]);
    assert_eq!(timeline["assets"].as_array().unwrap().len(), 1);
    let albums = run_json(&scratch, &["library", "list", "--view", "albums"]);
    let albums = albums["albums"].as_array().unwrap();
    let family = albums.iter().find(|of| of["album_id"] == album.as_str());
    assert_eq!(family.unwrap()["assets"], serde_json::json!([entry]));

    let unknown = "01937b7c-0000-7000-8000-0000000000c0";
    let library = scratch.library();
    let failed = spawn(
        &scratch,
        &[
            "album",
            "add",
            "--album",
            &album,
            "--asset",
            unknown,
            "--library",
            path(&library),
            "--passphrase-stdin",
            "--json",
        ],
        "off",
    );
    assert_eq!(failed.status.code(), Some(8));
    let report: Value = serde_json::from_slice(&failed.stdout).expect("one document");
    assert_eq!(report["assets"][0]["kind"], "not_found");
}

/// A move answers with the photo's new place, and asked for again it changes nothing. Where new
/// photos go is reported with whether anybody chose it.
#[test]
fn album_move_and_default_json_report_where_photos_are_and_go() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let default = run_json(&scratch, &["album", "default"]);
    assert_eq!(default["chosen"], false);
    let created = run_json(&scratch, &["album", "create", "Family"]);
    let album = created["album_id"]
        .as_str()
        .expect("an album id")
        .to_owned();
    assert_ne!(default["album_id"], album.as_str());
    let relocate = ["album", "move", "--album", &album, "--asset", &asset];
    let moved = run_json(&scratch, &relocate);
    assert_eq!(moved["assets"][0]["status"], "added");
    assert_eq!(
        run_json(&scratch, &relocate)["assets"][0]["status"],
        "already_there"
    );
    let timeline = run_json(&scratch, &["library", "list"]);
    let listed = timeline["assets"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["album_id"], album.as_str());
}

/// With no change waiting the list is empty, and admitting a photo is a usage error that needs no
/// session.
#[test]
fn album_late_json_lists_what_waits_and_refuses_a_photo_with_nothing_late() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let listed = run_json(&scratch, &["album", "late"]);
    assert_eq!(listed["late"], serde_json::json!([]));
    let library = scratch.library();
    let args = [
        "album",
        "late",
        "--admit",
        &asset,
        "--library",
        path(&library),
        "--passphrase-stdin",
        "--json",
    ];
    let refused = spawn(&scratch, &args, "off");
    assert_eq!(refused.status.code(), Some(2));
    assert!(refused.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    let last: Value = serde_json::from_str(stderr.lines().last().expect("a line")).expect("JSON");
    assert_eq!(last["error"]["kind"], "usage");
}

/// A move to an album that has the photo from elsewhere is told apart from one that changed
/// nothing, and names what was written on the photo that went to the trash and is not in the album.
#[test]
fn album_move_json_says_that_a_photo_went_to_the_trash_and_what_with_it() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let (family, held) = {
        let library = scratch.library();
        let mut ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
        let family = ws.create_album("Family").expect("an album");
        let file = scratch.0.join("source/photo-0.jpg");
        let held = ws.import_asset(family, &file).expect("import it again");
        let id = asset.parse().expect("an id");
        ws.set_caption(&id, "Lake").expect("a caption");
        ws.tag_add(&id, "water").expect("a label");
        ws.set_rating(&id, 4).expect("a rating");
        (family.to_string(), held.to_string())
    };
    let relocate = ["album", "move", "--album", &family, "--asset", &asset];
    assert_eq!(
        run_json(&scratch, &relocate)["assets"],
        serde_json::json!([{
            "asset_id": asset,
            "status": "trashed",
            "entry": held,
            "not_taken": ["caption", "labels", "rating"],
        }])
    );
    let again = run_json(&scratch, &relocate);
    assert_eq!(again["assets"][0]["status"], "already_there");
    assert_eq!(again["assets"][0]["entry"], held.as_str());
}

/// A file imported twice is listed with both its copies, and keeping one leaves it in both albums.
#[test]
fn duplicates_json_lists_the_copies_and_what_keeping_one_did() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let keep = only_asset(&scratch);
    let copy = {
        let library = scratch.library();
        let mut ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
        let family = ws.create_album("Family").expect("an album");
        let file = scratch.0.join("source/photo-0.jpg");
        let copy = ws.import_asset(family, &file).expect("import it again");
        let keep = keep.parse().expect("an id");
        ws.set_caption(&keep, "Lake").expect("a caption");
        ws.set_caption(&copy, "Pond").expect("another caption");
        copy
    };
    let listed = run_json(&scratch, &["duplicates", "list"]);
    assert_eq!(listed["photos"][0]["originals"], 2);
    assert_eq!(listed["photos"][0]["copies"].as_array().unwrap().len(), 2);
    let merged = run_json(&scratch, &["duplicates", "merge", "--keep", &keep]);
    assert_eq!(merged["kept"], keep.as_str());
    assert_eq!(merged["removed"], serde_json::json!([copy]));
    assert_eq!(merged["added"].as_array().unwrap().len(), 1);
    assert_eq!(
        merged["not_taken"],
        serde_json::json!([{ "asset_id": copy, "fields": ["caption"] }])
    );
    let listed = run_json(&scratch, &["duplicates", "list"]);
    assert_eq!(listed["photos"], serde_json::json!([]));
}

#[test]
fn stack_json_changes_every_member_and_shows_it_first() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    let (stack, first) = {
        let library = scratch.library();
        let mut ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
        let stack = uuid::Uuid::now_v7();
        let ids = ws.asset_ids();
        for id in &ids {
            let membership = StackMembership {
                stack_id: stack,
                stack_type: StackType::Burst,
                role: if *id == ids[0] {
                    StackRole::Primary
                } else {
                    StackRole::Member
                },
                member_index: None,
                unknown: Default::default(),
            };
            ws.set_stack_membership(id, Some(membership))
                .expect("stack the asset");
        }
        (stack.to_string(), ids[0].to_string())
    };
    let trash = ["stack", "trash", "--asset", &first];
    let listed = |scratch: &Scratch| {
        let timeline = run_json(scratch, &["library", "list"]);
        timeline["assets"].as_array().unwrap().len()
    };

    let planned = run_json(&scratch, &[&trash[..], &["--dry-run"]].concat());
    assert_eq!(planned["applied"], false);
    let changes = planned["assets"].as_array().unwrap();
    assert_eq!(changes.len(), 2);
    assert!(changes.iter().all(|change| change["stack_id"] == *stack));
    assert_eq!(changes.iter().filter(|c| c["named"] == true).count(), 1);
    assert_eq!(listed(&scratch), 1);

    let done = run_json(&scratch, &trash);
    assert_eq!(done["applied"], true);
    assert_eq!(done["assets"], planned["assets"]);
    assert_eq!(listed(&scratch), 0);
    run_json(&scratch, &["stack", "restore", "--asset", &first]);
    assert_eq!(listed(&scratch), 1);
}

/// The trash of a library that no account is signed in for: listed with sizes, restored from, and
/// emptied, with no server to ask.
#[test]
fn trash_json_lists_restores_and_empties_without_a_server() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    let assets: Vec<String> = {
        let ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("open the library");
        ws.asset_ids().iter().map(ToString::to_string).collect()
    };
    let listed = |scratch: &Scratch| run_json(scratch, &["trash", "list"]);
    let empty = listed(&scratch);
    assert_eq!(empty["bytes"], 0);
    assert_eq!(empty["assets"], serde_json::json!([]));

    let both = ["--asset", &assets[0], "--asset", &assets[1]];
    run_json(&scratch, &[&["stack", "trash"][..], &both].concat());
    let trash = listed(&scratch);
    let entries = trash["assets"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    for entry in entries {
        assert!(entry["bytes"].as_u64().unwrap() > 0);
        assert_eq!(entry["restorable"], true);
        assert_eq!(entry["newer_version"], false);
        assert!(entry["retention_until"].is_string());
        assert!(entry["original_filename"].is_string());
    }

    let restored = run_json(&scratch, &["trash", "restore", "--asset", &assets[0]]);
    assert_eq!(restored["local"], 1);
    assert_eq!(restored["outcomes"][0]["status"], "local");
    let left = listed(&scratch);
    assert_eq!(left["assets"].as_array().unwrap().len(), 1);
    assert_eq!(left["assets"][0]["asset_id"], assets[1].as_str());

    // Nobody can be asked here, so without --yes nothing is deleted.
    let library = scratch.library();
    let run_empty = |flags: &[&str]| {
        let base = ["trash", "empty", "--library", path(&library)];
        let args = [&base[..], &["--passphrase-stdin"], flags].concat();
        spawn(&scratch, &args, "off")
    };
    let refused = run_empty(&["--json"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(refused.stdout.is_empty());
    let planned = run_json(&scratch, &["trash", "empty", "--dry-run"]);
    assert_eq!(planned["applied"], false);
    assert_eq!(planned["count"], 1);
    assert_eq!(planned["bytes"], left["bytes"]);
    assert_eq!(planned["assets"][0]["outcome"], "planned");
    assert_eq!(listed(&scratch), left);
    let told = run_empty(&["--dry-run"]);
    let told = String::from_utf8_lossy(&told.stdout).into_owned();
    assert!(told.contains("1 asset would be deleted for good"), "{told}");
    assert!(
        told.contains("snapshot") && told.contains("cloned"),
        "{told}"
    );

    let done = run_json(&scratch, &["trash", "empty", "--yes"]);
    assert_eq!(done["applied"], true);
    assert_eq!((&done["count"], &done["failed"]), (&1.into(), &0.into()));
    assert_eq!(done["bytes"], planned["bytes"]);
    assert_eq!(done["assets"][0]["outcome"], "purged");
    assert_eq!(done["assets"][0]["asset_id"], assets[1].as_str());
    assert_eq!(listed(&scratch), empty);
    assert_eq!(only_asset(&scratch), assets[0]);
    let again = run_json(&scratch, &["trash", "empty"]);
    assert_eq!(
        (&again["applied"], &again["count"]),
        (&false.into(), &0.into())
    );
}

#[test]
fn trash_json_names_an_asset_whose_files_cannot_be_read() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    run_json(&scratch, &["stack", "trash", "--asset", &asset]);
    let library = scratch.library();
    let original = {
        let ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
        ws.original_path(&asset.parse().expect("an id"))
            .expect("its original")
    };
    // A file in the place of the directory cannot be listed, whoever runs the test.
    let media = library.join("media");
    let month = original
        .parent()
        .and_then(|dir| dir.strip_prefix(media).ok());
    let derivatives = library.join("derivatives").join(month.expect("its month"));
    let _ = std::fs::remove_dir_all(&derivatives);
    std::fs::create_dir_all(derivatives.parent().expect("a year")).expect("make the year");
    std::fs::write(&derivatives, b"").expect("block the directory");

    let listed = run_json(&scratch, &["trash", "list"]);
    assert_eq!(listed["assets"][0]["asset_id"], asset.as_str());
    assert!(listed["assets"][0]["bytes"].is_null());
    assert!(listed["assets"][0]["error"].is_string());

    let args = ["trash", "empty", "--yes", "--library", path(&library)];
    let args = [&args[..], &["--passphrase-stdin", "--json"]].concat();
    let out = spawn(&scratch, &args, "off");
    assert_eq!(out.status.code(), Some(8));
    let report: Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(
        (&report["count"], &report["failed"]),
        (&0.into(), &1.into())
    );
    assert_eq!(report["assets"][0]["asset_id"], asset.as_str());
    assert_eq!(report["assets"][0]["outcome"], "failed");
    assert!(report["assets"][0]["error"].is_string());
    assert!(original.is_file(), "nothing of it went");
}

#[test]
fn moderation_block_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    let somebody = "01937b7c-0000-7000-8000-0000000000b0";
    let commands: [&[&str]; 3] = [
        &["moderation", "block", somebody, "--json"],
        &["moderation", "unblock", somebody, "--json"],
        &["moderation", "blocks", "--json"],
    ];
    for command in commands {
        let out = spawn(&scratch, command, "off");
        assert!(!out.status.success(), "{command:?}");
        assert!(out.stdout.is_empty(), "{command:?}");
        let told = strip_ansi(&String::from_utf8_lossy(&out.stderr));
        assert!(told.contains("not authenticated"), "{command:?}: {told}");
    }
}

#[test]
fn moderation_record_json_without_a_session_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "moderation",
            "record",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

/// `run`, with `asset` and the `region_id` the report names replaced by fixed markers, so a
/// snapshot does not carry ids minted at run time.
fn run_redacted(scratch: &Scratch, args: &[&str], asset: &str) -> String {
    let out = run(scratch, args).replace(asset, "[ASSET]");
    let region = out
        .split("\"region_id\": \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(str::to_owned);
    match region {
        Some(region) => out.replace(&region, "[REGION]"),
        None => out,
    }
}

#[test]
fn label_add_json_reports_the_assets_labels() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let library = scratch.library();
    let first = run(
        &scratch,
        &[
            "label",
            "add",
            "beach",
            "--asset",
            &asset,
            "--library",
            path(&library),
            "--passphrase-stdin",
        ],
    );
    assert!(first.starts_with("status: 0"), "{first}");
    insta::assert_snapshot!(run_redacted(
        &scratch,
        &[
            "label",
            "add",
            " Sunset ",
            "--asset",
            &asset,
            "--library",
            path(&library),
            "--passphrase-stdin",
            "--json",
        ],
        &asset,
    ));
}

#[test]
fn label_remove_json_of_a_label_not_carried_changes_nothing() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    insta::assert_snapshot!(run_redacted(
        &scratch,
        &[
            "label",
            "remove",
            "beach",
            "--asset",
            &asset,
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
        &asset,
    ));
}

#[test]
fn label_add_json_on_an_unknown_album_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "label",
            "add",
            "trip",
            "--album",
            "0192f1a0-0000-7000-8000-000000000009",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn label_add_json_without_a_target_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &["label", "add", "trip", "--library", "lib", "--json"],
    ));
}

#[test]
fn region_add_json_reports_the_new_region_and_its_labels() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    insta::assert_snapshot!(run_redacted(
        &scratch,
        &[
            "region",
            "add",
            "--asset",
            &asset,
            "--rect",
            "0.1,0.2,0.3,0.4",
            "--label",
            "Ada",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
        &asset,
    ));
}

#[test]
fn region_add_json_past_the_edge_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    insta::assert_snapshot!(run_redacted(
        &scratch,
        &[
            "region",
            "add",
            "--asset",
            &asset,
            "--rect",
            "0.9,0.2,0.3,0.4",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
        &asset,
    ));
}

#[test]
fn region_delete_json_of_an_unknown_region_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    insta::assert_snapshot!(run_redacted(
        &scratch,
        &[
            "region",
            "delete",
            "0192f1a0-0000-7000-8000-00000000000e",
            "--asset",
            &asset,
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
        &asset,
    ));
}

#[test]
fn edit_location_json_reports_the_fix_beside_the_imported_none() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    insta::assert_snapshot!(run_redacted(
        &scratch,
        &[
            "edit",
            "location",
            "--asset",
            &asset,
            "--lat",
            "-33.8568",
            "--lon",
            "151.2153",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
        &asset,
    ));
}

/// BD-09 is accepted on entry and never stored: the report names the stored fix, which is the
/// GCJ-02 point the Baidu coordinates name, folded within the documented bound.
#[test]
fn edit_location_json_folds_a_bd09_entry_to_gcj02() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    insta::assert_snapshot!(run_redacted(
        &scratch,
        &[
            "edit",
            "location",
            "--asset",
            &asset,
            "--lat",
            "39.915033233576175",
            "--lon",
            "116.40382302476145",
            "--datum",
            "BD-09",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
        &asset,
    ));
}

#[test]
fn edit_capture_time_json_with_a_malformed_time_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "edit",
            "capture-time",
            "yesterday",
            "--asset",
            "0192f1a0-0000-7000-8000-000000000001",
            "--library",
            "lib",
            "--json",
        ],
    ));
}

/// `args` plus the library flags and `--json`, run to exit 0: the one JSON document printed.
fn run_json(scratch: &Scratch, args: &[&str]) -> Value {
    let library = scratch.library();
    let mut all = args.to_vec();
    all.extend(["--library", path(&library), "--passphrase-stdin", "--json"]);
    let out = spawn(scratch, &all, "off");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let document: Value = serde_json::from_slice(&out.stdout).expect("one JSON document on stdout");
    assert_eq!(document["schema"], 1, "{args:?}: {document}");
    document
}

#[test]
fn region_label_and_delete_json_round_trip_through_the_region_id() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let added = run_json(
        &scratch,
        &[
            "region",
            "add",
            "--asset",
            &asset,
            "--circle",
            "0.5,0.5,0.2",
        ],
    );
    let region = added["region_id"].as_str().expect("a region id").to_owned();

    let labelled = run_json(
        &scratch,
        &[
            "label", "add", "face", "--asset", &asset, "--region", &region,
        ],
    );
    assert_eq!(labelled["edit"], "label-add");
    assert_eq!(labelled["region_id"], region.as_str());
    assert_eq!(labelled["labels"], serde_json::json!(["face"]));

    let deleted = run_json(&scratch, &["region", "delete", &region, "--asset", &asset]);
    assert_eq!(deleted["edit"], "region-delete");
    assert_eq!(deleted["region_id"], region.as_str());
    assert_eq!(deleted["changed"], true);
}

#[test]
fn label_add_json_on_a_stack_reports_the_stacks_labels() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let stack = uuid::Uuid::now_v7();
    {
        let mut ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("open the library");
        ws.set_stack_membership(
            &asset.parse().expect("asset id"),
            Some(StackMembership {
                stack_id: stack,
                stack_type: StackType::Burst,
                role: StackRole::Primary,
                member_index: None,
                unknown: Default::default(),
            }),
        )
        .expect("stack the asset");
    }
    let report = run_json(
        &scratch,
        &["label", "add", "best", "--stack", &stack.to_string()],
    );
    assert_eq!(report["edit"], "label-add");
    assert_eq!(report["stack_id"], stack.to_string());
    assert!(report.get("asset_id").is_none(), "{report}");
    assert_eq!(report["labels"], serde_json::json!(["best"]));
}

#[test]
fn edit_capture_time_json_reports_the_correction_beside_the_original() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let report = run_json(
        &scratch,
        &[
            "edit",
            "capture-time",
            "2021-07-04T18:30:00+02:00",
            "--asset",
            &asset,
        ],
    );
    assert_eq!(report["edit"], "capture-time");
    assert_eq!(report["changed"], true);
    assert_eq!(report["capture_timestamp"], "2021-07-04T16:30:00Z");
    assert!(
        report.get("capture_timestamp_imported").is_some(),
        "{report}"
    );
}

#[test]
fn edit_location_json_clear_records_no_location() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    run_json(
        &scratch,
        &[
            "edit", "location", "--asset", &asset, "--lat", "1.5", "--lon", "2.5",
        ],
    );
    let report = run_json(
        &scratch,
        &["edit", "location", "--asset", &asset, "--clear"],
    );
    assert_eq!(report["edit"], "location-clear");
    assert_eq!(report["changed"], true);
    assert_eq!(report.get("location"), Some(&Value::Null), "{report}");
}

/// `value` with every string under one of `keys` (or in an array under one) replaced by the
/// key's marker, at any depth: ids, instants, the signing device and the build's client version
/// are minted per run or per commit, so they are not part of the contract.
fn redact_keys(value: &mut Value, keys: &[&str]) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map.iter_mut() {
                if keys.contains(&key.as_str()) {
                    let marker = Value::String(format!("[{}]", key.to_ascii_uppercase()));
                    match inner {
                        Value::String(_) => *inner = marker,
                        Value::Array(items) => {
                            for item in items.iter_mut() {
                                if item.is_string() {
                                    *item = marker.clone();
                                } else {
                                    redact_keys(item, keys);
                                }
                            }
                        }
                        _ => redact_keys(inner, keys),
                    }
                } else {
                    redact_keys(inner, keys);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact_keys(item, keys)),
        _ => {}
    }
}

/// The run-time values a `show` or `library list` document carries.
const MINTED: &[&str] = &[
    "dated_by_filesystem",
    "asset_id",
    "album_id",
    "stack_id",
    "assets",
    "capture_timestamp",
    "import_timestamp",
    "timestamp",
    "device",
    "client_version",
    "path",
    "file",
    "origin",
    "at",
    "id",
];

/// The info page of `capsule show --json` as `section: field state` lines: its values repeat the
/// document's own, minted ones included, and their encoding is the core's tests' to cover.
fn outline_info(document: &mut Value) {
    let Some(sections) = document.pointer("/info/sections").and_then(Value::as_array) else {
        return;
    };
    let word = |value: &Value| value.as_str().expect("a name").to_owned();
    let lines: Vec<String> = sections
        .iter()
        .flat_map(|section| {
            let rows = section["rows"].as_array().expect("rows");
            rows.iter().map(move |row| {
                format!(
                    "{}: {} {}",
                    word(&section["id"]),
                    word(&row["field"]),
                    word(&row["state"])
                )
            })
        })
        .collect();
    document["info"] = lines.into();
}

/// `run`, with stdout parsed as one JSON document and its [`MINTED`] values redacted.
fn run_document(scratch: &Scratch, args: &[&str]) -> String {
    let out = run(scratch, args);
    let (head, rest) = out
        .split_once("--- stdout ---\n")
        .expect("a stdout section");
    let (stdout, stderr) = rest
        .split_once("\n--- stderr ---")
        .expect("a stderr section");
    let mut document: Value = serde_json::from_str(stdout).expect("one JSON document on stdout");
    outline_info(&mut document);
    // Not every file system tells when a file was created.
    if let Some(times) = document.get_mut("source_times") {
        assert!(times["modified"].is_string(), "{times}");
        *times = "[SOURCE_TIMES]".into();
    }
    redact_keys(&mut document, MINTED);
    format!(
        "{head}--- stdout ---\n{}\n--- stderr ---{stderr}",
        serde_json::to_string_pretty(&document).expect("render")
    )
}

#[test]
fn show_json_reports_the_sidecar_and_its_history() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let library = scratch.library();
    let labelled = run(
        &scratch,
        &[
            "label",
            "add",
            "beach",
            "--asset",
            &asset,
            "--library",
            path(&library),
            "--passphrase-stdin",
        ],
    );
    assert!(labelled.starts_with("status: 0"), "{labelled}");
    insta::assert_snapshot!(run_document(
        &scratch,
        &[
            "show",
            &asset,
            "--library",
            path(&library),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn show_json_of_an_unknown_asset_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "show",
            "0192f1a0-0000-7000-8000-000000000009",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

/// Golden names: the data release decides them, so a new one shows up here.
#[test]
fn places_names_json_names_every_place_and_show_prints_one() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let library = scratch.library();
    let on = ["--library", path(&library), "--passphrase-stdin"];
    let args = |head: &[&'static str], tail: &[&'static str]| -> Vec<String> {
        [head, tail]
            .concat()
            .iter()
            .map(ToString::to_string)
            .collect()
    };
    let run_on = |words: Vec<String>| {
        let mut words: Vec<&str> = words.iter().map(String::as_str).collect();
        words.extend(on);
        run(&scratch, &words).replace(&asset, "[ASSET]")
    };
    let mut edit = args(
        &["edit", "location", "--lat", "43.6426", "--lon", "-79.3871"],
        &[],
    );
    edit.extend(["--asset".to_owned(), asset.clone()]);
    let edited = run_on(edit);
    assert!(edited.starts_with("status: 0"), "{edited}");
    let place = |tail: &[&'static str]| -> Value {
        let mut show = args(&["show", "--json"], tail);
        show.push(asset.clone());
        let shown = run_on(show);
        let document = shown
            .split("--- stdout ---\n")
            .nth(1)
            .expect("a stdout section");
        let document = document.split("\n--- stderr").next().expect("its end");
        let document: Value = serde_json::from_str(document).expect("one JSON document");
        document["place"].clone()
    };
    assert_eq!(place(&[]), Value::Null);

    insta::assert_snapshot!(
        "places_names_json",
        run_on(args(&["places", "names", "--json"], &[]))
    );
    insta::assert_snapshot!(
        "places_names_json_again",
        run_on(args(&["places", "names", "--json"], &[]))
    );
    assert_eq!(
        place(&["--language", "zh-Hant"]),
        Value::Null,
        "not asked for yet"
    );
    let mut shown = vec![place(&[])];
    for language in ["zh-Hans", "zh-Hant"] {
        let named = run_on(args(&["places", "names", "--language"], &[language]));
        assert!(named.starts_with("status: 0"), "{named}");
        shown.push(place(&["--language", language]));
    }
    insta::assert_snapshot!(
        "show_json_place",
        serde_json::to_string_pretty(&shown).expect("render")
    );
}

#[test]
fn places_fetch_json_without_yes_is_a_usage_error() {
    insta::assert_snapshot!(run(&Scratch::new(), &["places", "fetch", "--json"]));
}

#[test]
fn places_fetch_json_of_an_unknown_region_prints_nothing_on_stdout() {
    insta::assert_snapshot!(run(
        &Scratch::new(),
        &["places", "fetch", "--region", "Canada", "--yes", "--json"],
    ));
}

#[test]
fn places_credits_json_lists_the_bundled_sources() {
    insta::assert_snapshot!(run(&Scratch::new(), &["places", "credits", "--json"]));
}

#[test]
fn places_names_json_of_a_malformed_language_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "places",
            "names",
            "--library",
            path(&scratch.library()),
            "--language",
            "not a language",
            "--json",
        ],
    ));
}

/// `capsule library list` over the scratch library with `extra` arguments and `--json`.
fn library_list(scratch: &Scratch, extra: &[&str]) -> String {
    let library = scratch.library();
    let mut args = vec![
        "library",
        "list",
        "--library",
        path(&library),
        "--passphrase-stdin",
        "--json",
    ];
    args.extend_from_slice(extra);
    run_document(scratch, &args)
}

#[test]
fn library_list_json_lists_the_timeline() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    insta::assert_snapshot!(library_list(&scratch, &[]));
}

/// A damaged sidecar is reported, repaired with `--repair`, and then listed in quarantine. A run
/// that leaves damage exits non-zero with its report on stdout all the same.
#[test]
fn library_check_json_reports_repairs_and_lists_the_quarantine() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let library = scratch.library();
    let sidecar = {
        let ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
        let id = ws.asset_ids()[0];
        let original = ws.original_path(&id).expect("its original");
        original.with_file_name(format!("{}.sidecar.cbor", id.simple()))
    };
    std::fs::write(&sidecar, b"torn").expect("damage it");
    let verb = |verb: &str, extra: &[&str]| {
        let mut args = vec![
            "library",
            verb,
            "--library",
            path(&library),
            "--passphrase-stdin",
            "--json",
        ];
        args.extend_from_slice(extra);
        run_document(&scratch, &args)
    };
    insta::assert_snapshot!("library_check_damaged", verb("check", &[]));
    insta::assert_snapshot!(
        "library_check_repaired",
        verb("check", &["--content", "--repair"])
    );
    insta::assert_snapshot!("library_quarantine", verb("quarantine", &[]));
}

/// Every count of a run, and a photo that could not be done by its reason, which exits 8.
#[test]
fn library_previews_json_reports_what_was_made() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    insta::assert_snapshot!(redact_asset_ids(&run(
        &scratch,
        &[
            "library",
            "previews",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    )));
}

#[test]
fn library_list_json_lists_the_albums() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    insta::assert_snapshot!(library_list(&scratch, &["--view", "albums"]));
}

#[test]
fn library_list_json_lists_a_stack_primary_first() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    let stack = uuid::Uuid::now_v7();
    let (primary, member) = {
        let mut ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("open the library");
        let ids = ws.asset_ids();
        for (id, role) in [(ids[1], StackRole::Member), (ids[0], StackRole::Primary)] {
            ws.set_stack_membership(
                &id,
                Some(StackMembership {
                    stack_id: stack,
                    stack_type: StackType::Burst,
                    role,
                    member_index: None,
                    unknown: Default::default(),
                }),
            )
            .expect("stack the asset");
        }
        ws.add_stack_label(stack, "best").expect("label the stack");
        (ids[0].to_string(), ids[1].to_string())
    };
    let stacks = run_json(&scratch, &["library", "list", "--view", "stacks"]);
    assert_eq!(stacks["view"], "stacks");
    assert_eq!(stacks["stacks"][0]["stack_id"], stack.to_string());
    assert_eq!(stacks["stacks"][0]["labels"], serde_json::json!(["best"]));
    assert_eq!(
        stacks["stacks"][0]["members"],
        serde_json::json!([
            {"asset_id": primary, "role": "primary"},
            {"asset_id": member, "role": "member"},
        ])
    );
    let timeline = run_json(&scratch, &["library", "list"]);
    assert_eq!(timeline["view"], "timeline");
    let listed: Vec<&Value> = timeline["assets"]
        .as_array()
        .expect("an asset list")
        .iter()
        .map(|asset| &asset["asset_id"])
        .collect();
    assert_eq!(
        listed,
        [&Value::String(primary)],
        "only the primary stands for its stack"
    );
    insta::assert_snapshot!(library_list(&scratch, &["--view", "stacks"]));
}

/// `--near` and `--bbox` narrow the timeline and change nothing else about the document.
#[test]
fn library_list_json_lists_only_the_assets_taken_in_a_place() {
    let scratch = Scratch::new();
    library(&scratch, 4);
    let ids: Vec<String> = {
        let mut ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("open the library");
        let mut ids = ws.asset_ids();
        ids.sort();
        // Sydney, then Fiji on either side of the antimeridian; the fourth has no location.
        for (id, (lat, lon)) in
            ids.iter()
                .zip([(-33.8568, 151.2153), (-17.0, 179.9), (-17.0, -179.9)])
        {
            ws.set_location(id, lat, lon, capsule_core::domain::GpsDatum::Wgs84)
                .expect("place the asset");
        }
        ids.iter().map(ToString::to_string).collect()
    };
    let listed = |filter: &[&str]| -> Vec<String> {
        let document = run_json(&scratch, &[&["library", "list"], filter].concat());
        assert_eq!(document["view"], "timeline");
        let mut found: Vec<String> = document["assets"]
            .as_array()
            .expect("an asset list")
            .iter()
            .map(|asset| asset["asset_id"].as_str().expect("an id").to_owned())
            .collect();
        found.sort();
        found
    };
    assert_eq!(listed(&[]), ids);
    assert_eq!(listed(&["--near", "-33.86,151.21,5km"]), ids[..1]);
    assert_eq!(listed(&["--near", "-17,180,11000"]), ids[1..3]);
    assert_eq!(listed(&["--bbox", "-20,170,-10,-170"]), ids[1..3]);
    assert_eq!(
        listed(&[
            "--bbox",
            "-20,170,-10,-170",
            "--near",
            "-17,179.9,1km",
            "--view",
            "timeline"
        ]),
        ids[1..2],
        "both filters must match"
    );
    insta::assert_snapshot!(library_list(&scratch, &["--near", "-33.86,151.21,5km"]));
    insta::assert_snapshot!(library_list(&scratch, &["--near", "0,0,1m"]));
}

#[test]
fn library_list_json_of_a_malformed_place_is_a_usage_error() {
    let scratch = Scratch::new();
    for (flag, value) in [("--near", "48.85,2.35"), ("--bbox", "10,0,5,1")] {
        insta::assert_snapshot!(run(
            &scratch,
            &["library", "list", "--library", "lib", flag, value, "--json"],
        ));
    }
}

#[test]
fn library_list_json_of_the_albums_in_a_place_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "library",
            "list",
            "--library",
            "lib",
            "--view",
            "albums",
            "--near",
            "0,0,5km",
            "--json",
        ],
    ));
}

#[test]
fn library_list_json_without_a_library_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["library", "list", "--json"]));
}

#[test]
fn library_list_json_of_an_unknown_view_is_a_usage_error() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "library",
            "list",
            "--library",
            "lib",
            "--view",
            "faces",
            "--json"
        ],
    ));
}

/// `text` with the value of every `"guid"` line replaced: a camera identity's GUID is minted
/// fresh, so it is not part of the contract.
fn redact_guids(text: &str) -> String {
    text.lines()
        .map(|line| match line.split_once("\"guid\": \"") {
            Some((head, _)) => format!("{head}\"guid\": \"[GUID]\","),
            None => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn camera_identity_json_reports_a_renamed_identity_and_keeps_it() {
    let scratch = Scratch::new();
    let named = run(
        &scratch,
        &["camera", "identity", "--name", "Contract", "--json"],
    );
    let again = run(&scratch, &["camera", "identity", "--json"]);
    assert!(
        named.contains("\"created\": true"),
        "the naming run created the identity:\n{named}"
    );
    assert_eq!(
        named.replace("\"created\": true", "\"created\": false"),
        again,
        "the identity persists between runs"
    );
    insta::assert_snapshot!(redact_guids(&again));
}

#[test]
fn camera_import_json_with_a_blank_address_prints_nothing_on_stdout() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "camera",
            "import",
            "--address",
            " ",
            "--library",
            "lib",
            "--passphrase-stdin",
            "--json"
        ],
    ));
}

#[test]
fn camera_import_json_without_an_address_opens_the_library_before_looking() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "camera",
            "import",
            "--library",
            "lib",
            "--passphrase-stdin",
            "--json"
        ],
    ));
}

#[test]
fn peer_discover_json_with_an_unbounded_timeout_is_a_usage_error() {
    let scratch = Scratch::new();
    let args = ["peer", "discover", "--timeout", "3600", "--json"];
    let done = spawn(&scratch, &args, "off");
    assert_eq!(done.status.code(), Some(2));
    assert!(done.stdout.is_empty());
}

#[test]
fn camera_discover_json_with_an_unbounded_timeout_is_a_usage_error() {
    let scratch = Scratch::new();
    let zero = run(
        &scratch,
        &["camera", "discover", "--timeout", "0", "--json"],
    );
    let over = run(
        &scratch,
        &["camera", "discover", "--timeout", "61", "--json"],
    );
    assert!(over.starts_with("status: 2"), "{over}");
    insta::assert_snapshot!(zero);
}

/// `out`'s one document, without the members a run decides.
fn document(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let document: Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(document["schema"], 1, "{document}");
    document
}

#[test]
fn library_init_info_and_rebuild_json_describe_the_library() {
    let scratch = Scratch::new();
    let library = scratch.library();
    let at = path(&library);
    insta::assert_snapshot!(run(
        &scratch,
        &["library", "init", at, "--name", "Contract", "--json"],
    ));
    let info = document(&spawn(&scratch, &["library", "info", at, "--json"], "off"));
    assert_eq!(info["name"], "Contract");
    assert_eq!(info["unanchored_sidecars"], 0);
    assert!(info["last_opened_at"].is_string(), "{info}");
    insta::assert_snapshot!(run(&scratch, &["library", "rebuild", at, "--json"]));
}

#[test]
fn list_and_status_json_without_a_session_describe_an_empty_store() {
    let scratch = Scratch::new();
    insta::assert_snapshot!(run(&scratch, &["list", "--json"]));
    let status = document(&spawn(&scratch, &["status", "--json"], "off"));
    assert_eq!(status["auth"]["signed_in"], false);
    assert_eq!(status["server"]["connection"], "error");
    assert_eq!(status["sync"]["local_assets"], 0);
}

#[test]
fn match_json_reports_the_file() {
    let scratch = Scratch::new();
    let file = scratch.0.join("note.txt");
    std::fs::write(&file, b"note").expect("write the file");
    let found = document(&spawn(&scratch, &["match", path(&file), "--json"], "off"));
    assert_eq!(found["original_filename"], "note.txt");
    assert_eq!(found["size"], 4);
    insta::assert_snapshot!(run(
        &scratch,
        &["match", path(&scratch.0.join("missing")), "--json"],
    ));
}

#[test]
fn cull_json_reports_the_flags_and_the_sweep() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let library = scratch.library();
    let base = [
        "cull",
        "--library",
        path(&library),
        "--passphrase-stdin",
        "--json",
    ];
    let before = document(&spawn(&scratch, &base, "off"));
    let id = before["neutrals"][0]
        .as_str()
        .expect("one asset")
        .to_owned();
    let swept = [&base[..], &["--reject", &id, "--sweep"]].concat();
    let after = document(&spawn(&scratch, &swept, "off"));
    assert_eq!(after["flagged"], 1);
    assert_eq!(after["rejects"], serde_json::json!([id]));
    assert_eq!(after["swept"], serde_json::json!([id]));
}

/// The assets a `cull` document says were changed.
fn culled(document: &Value) -> Vec<&str> {
    let changes = document["changes"].as_array().expect("changes");
    changes
        .iter()
        .map(|change| change["asset_id"].as_str().expect("an id"))
        .collect()
}

#[test]
fn cull_json_marks_what_each_selector_chooses() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    let first_two = run_json(&scratch, &["cull"])["neutrals"].clone();
    // A second run adds one photo, to an album of its own, and meets one it has.
    let folder = scratch.0.join("second");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("new.jpg"), [0xFF, 0xD8, 0xFF, 0xD9]).unwrap();
    std::fs::copy(
        scratch.0.join("source/photo-0.jpg"),
        folder.join("again.jpg"),
    )
    .unwrap();
    let album = {
        let library = scratch.library();
        let mut ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
        ws.create_album("Second").expect("album").to_string()
    };
    run_json(&scratch, &["import", path(&folder), "--album", &album]);
    let runs = run_json(&scratch, &["imports", "list"]);
    let run = runs["runs"][1]["run_id"].as_str().unwrap();
    let neutrals = run_json(&scratch, &["cull"])["neutrals"].clone();
    let new = neutrals
        .as_array()
        .unwrap()
        .iter()
        .find(|id| !first_two.as_array().unwrap().contains(id))
        .and_then(Value::as_str)
        .expect("one photo is new")
        .to_owned();
    run_json(
        &scratch,
        &[
            "edit",
            "capture-time",
            "2019-07-14T10:00:00Z",
            "--asset",
            &new,
        ],
    );

    let chosen: [&[&str]; 6] = [
        &["--asset", &new],
        &["--album", &album],
        &["--search", "in:Second is:neutral"],
        &["--from", "2019-07-14", "--to", "2019-07-14"],
        &["--to", "2019-12-31"],
        &["--import-run", run],
    ];
    for what in chosen {
        for flag in ["pick", "reject"] {
            let mark = [&["cull", "--flag", flag][..], what].concat();
            let done = run_json(&scratch, &mark);
            assert_eq!(done["applied"], true, "{what:?}");
            assert_eq!(done["flagged"], 1, "{what:?}");
            assert_eq!(culled(&done), [&new], "{what:?}");
            assert_eq!(done["changes"][0]["to"], flag);
            if what[0] != "--search" {
                let again = run_json(&scratch, &mark);
                assert_eq!(
                    (&again["flagged"], &again["already"]),
                    (&0.into(), &1.into())
                );
                let other = if flag == "pick" { "reject" } else { "pick" };
                let kept = run_json(&scratch, &[&["cull", "--flag", other][..], what].concat());
                assert_eq!((&kept["flagged"], &kept["kept"]), (&0.into(), &1.into()));
            }
            let clear = ["cull", "--flag", "neutral", "--overwrite"];
            // What has a flag is not found by a search for what has none.
            let what: &[&str] = if what[0] == "--search" {
                &["--search", "in:Second"]
            } else {
                what
            };
            let cleared = run_json(&scratch, &[&clear[..], what].concat());
            assert_eq!(culled(&cleared), [&new], "{what:?}");
        }
    }
    assert_eq!(
        run_json(&scratch, &["cull"])["neutrals"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn cull_json_marks_whole_stacks_and_shows_it_first() {
    let scratch = Scratch::new();
    library(&scratch, 3);
    let ids: Vec<String> = {
        let library = scratch.library();
        let mut ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
        let mut ids = ws.asset_ids();
        ids.sort();
        let stack_id = uuid::Uuid::now_v7();
        for (id, role) in [(ids[0], StackRole::Primary), (ids[1], StackRole::Member)] {
            let membership = StackMembership {
                stack_id,
                stack_type: StackType::Burst,
                role,
                member_index: None,
                unknown: Default::default(),
            };
            ws.set_stack_membership(&id, Some(membership))
                .expect("stack the asset");
        }
        ids.iter().map(ToString::to_string).collect()
    };
    let mark = ["cull", "--asset", &ids[0], "--flag", "reject", "--sweep"];
    let planned = run_json(&scratch, &[&mark[..], &["--dry-run"]].concat());
    assert_eq!(planned["applied"], false);
    assert_eq!(culled(&planned), [&ids[0], &ids[1]]);
    assert_eq!(planned["swept"], json!([ids[0], ids[1]]));
    let untouched = run_json(&scratch, &["cull"]);
    assert_eq!(untouched["neutrals"], json!(ids));

    let mut done = run_json(&scratch, &mark);
    assert_eq!(done["applied"], true);
    done["applied"] = false.into();
    assert_eq!(done, planned, "the run does what the dry run said");
    let after = run_json(&scratch, &["cull"]);
    assert_eq!(after["neutrals"], json!([ids[2]]));
    assert_eq!(after["rejects"], json!([]));

    // Run again, as after a cut: what is in the trash stays there, and that is no failure.
    let again = run_json(&scratch, &mark);
    assert_eq!(
        (&again["in_trash"], &again["flagged"]),
        (&1.into(), &0.into())
    );
}

/// A photo named with a flag of its own gets it without `--overwrite`, and is counted once.
#[test]
fn cull_json_lets_a_named_photo_go_before_the_selection() {
    let scratch = Scratch::new();
    library(&scratch, 3);
    let neutrals = run_json(&scratch, &["cull"])["neutrals"].clone();
    let ids: Vec<&str> = neutrals
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    let [a, b, c] = ids[..] else {
        panic!("three photos: {neutrals}")
    };
    let every = [
        "cull", "--flag", "pick", "--asset", a, "--asset", b, "--asset", c,
    ];
    run_json(&scratch, &["cull", "--reject", a]);

    let done = run_json(
        &scratch,
        &[&every[..], &["--reject", a, "--neutral", b]].concat(),
    );
    assert_eq!(culled(&done), [c]);
    assert_eq!((&done["already"], &done["kept"]), (&2.into(), &0.into()));
    assert_eq!(done["rejects"], json!([a]));
    assert_eq!(done["neutrals"], json!([b]));

    let done = run_json(&scratch, &[&every[..], &["--reject", c]].concat());
    assert_eq!(
        done["changes"],
        json!([
            { "asset_id": b, "from": "neutral", "to": "pick" },
            { "asset_id": c, "from": "pick", "to": "reject" },
        ])
    );
    assert_eq!((&done["already"], &done["kept"]), (&0.into(), &1.into()));
}

#[test]
fn cull_json_tells_of_a_damaged_import_record() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let library = scratch.library();
    let runs = run_json(&scratch, &["imports", "list"]);
    let run = runs["runs"][0]["run_id"].as_str().unwrap();
    let record = library.join(format!(".library/imports/{run}.jsonl"));
    let mut lines = std::fs::read_to_string(&record).unwrap();
    lines.push_str("{\"event\":\n");
    std::fs::write(&record, lines).unwrap();
    let mark = ["cull", "--flag", "pick", "--import-run", run];
    let done = run_json(&scratch, &mark);
    assert_eq!(done["flagged"], 1);
    let remarks = done["remarks"].as_array().unwrap();
    assert_eq!(remarks.len(), 1, "{done}");
    assert!(remarks[0].as_str().unwrap().starts_with("1 line(s)"));

    std::fs::write(&record, "{\"event\":\"run\",\"format\":99}\n").unwrap();
    let end = ["--library", path(&library), "--passphrase-stdin", "--json"];
    let out = spawn(&scratch, &[&mark[..], &end].concat(), "off");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("newer version") && said.contains(run),
        "{said}"
    );
}

#[test]
fn cull_json_refuses_a_selection_that_is_not_what_was_meant() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let library = scratch.library();
    let base = ["cull", "--library", path(&library), "--passphrase-stdin"];
    let run = "01900000-0000-7000-8000-000000000000";
    let refused: [&[&str]; 9] = [
        &["--flag", "reject", "--search", ""],
        &["--flag", "reject", "--search", "is:blurry"],
        &["--flag", "reject", "--import-run", run],
        &["--flag", "reject", "--album", run],
        &["--flag", "neutral", "--to", "2999-01-01"],
        &["--flag", "reject"],
        &["--to", "2999-01-01"],
        &["--overwrite"],
        &["--flag", "pick", "--to", "2999-01-01", "--search", "x"],
    ];
    for args in refused {
        let out = spawn(&scratch, &[&base[..], args, &["--json"]].concat(), "off");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
    let dry = [
        "cull",
        "--flag",
        "reject",
        "--search",
        "is:blurry",
        "--dry-run",
    ];
    let dry = run_json(&scratch, &dry);
    assert_eq!(dry["remarks"].as_array().unwrap().len(), 1, "{dry}");
    let after = run_json(&scratch, &["cull"]);
    assert_eq!(after["neutrals"].as_array().unwrap().len(), 1);
}

#[test]
fn repair_capture_time_json_reports_an_unaffected_library() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    insta::assert_snapshot!(run_document(
        &scratch,
        &[
            "repair",
            "capture-time",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn repair_video_info_json_reports_a_library_without_videos() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "repair",
            "video-info",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

#[test]
fn demo_json_passes_and_tells_its_steps_on_stderr() {
    let scratch = Scratch::new();
    let workdir = scratch.0.join("demo");
    let out = spawn(
        &scratch,
        &["demo", "--workdir", path(&workdir), "--json"],
        "off",
    );
    assert_eq!(document(&out)["passed"], true);
    assert!(String::from_utf8_lossy(&out.stderr).contains("DONE."));
}

#[test]
fn escrow_and_recover_json_without_a_session_print_nothing_on_stdout() {
    let scratch = Scratch::new();
    library(&scratch, 0);
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "auth",
            "escrow",
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ],
    ));
    // The secret takes the one line of stdin, so the passphrase is missing.
    insta::assert_snapshot!(run(
        &scratch,
        &[
            "auth",
            "recover",
            "--library",
            path(&scratch.0.join("recovered")),
            "--recovery-secret-stdin",
            "--passphrase-stdin",
            "--json",
        ],
    ));
}

/// The scratch home's three directories, each with a file. Only Linux takes them from `XDG_*`.
#[cfg(target_os = "linux")]
fn filled_home(scratch: &Scratch) -> Vec<PathBuf> {
    let dirs = ["config", "data", "cache"].map(|name| scratch.home().join(name).join("capsulecli"));
    for dir in &dirs {
        std::fs::create_dir_all(dir).expect("create the directory");
        std::fs::write(dir.join("file"), b"x").expect("write a file");
    }
    dirs.to_vec()
}

#[cfg(target_os = "linux")]
#[test]
fn reset_yes_json_removes_the_directories_and_not_the_library() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let dirs = filled_home(&scratch);
    insta::assert_snapshot!(run(&scratch, &["reset", "--all", "--yes", "--json"]));
    assert!(dirs.iter().all(|dir| !dir.exists()), "{dirs:?}");
    assert!(scratch.library().exists());
}

#[cfg(target_os = "linux")]
#[test]
fn reset_without_a_terminal_or_yes_removes_nothing() {
    let scratch = Scratch::new();
    let dirs = filled_home(&scratch);
    insta::assert_snapshot!(run(&scratch, &["reset", "--all", "--json"]));
    insta::assert_snapshot!(run(&scratch, &["reset", "--yes", "--json"]));
    assert!(dirs.iter().all(|dir| dir.exists()), "{dirs:?}");
}

/// A directory that cannot be deleted is named and fails the run; the others still go.
#[cfg(target_os = "linux")]
#[test]
fn reset_that_cannot_delete_a_directory_fails() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new();
    let dirs = filled_home(&scratch);
    let locked = |mode| {
        std::fs::set_permissions(&dirs[1], std::fs::Permissions::from_mode(mode))
            .expect("set the mode");
    };
    locked(0o500);
    // Whoever may write anywhere, as root may, cannot be refused.
    let refused = std::fs::write(dirs[1].join("probe"), b"").is_err();
    let out = refused.then(|| spawn(&scratch, &["reset", "--all", "--yes", "--json"], "off"));
    locked(0o700);
    let Some(out) = out else { return };
    assert_eq!(out.status.code(), Some(8));
    let report: Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    let outcomes: Vec<_> = report["directories"]
        .as_array()
        .expect("a list")
        .iter()
        .map(|dir| dir["outcome"].clone())
        .collect();
    assert_eq!(outcomes, ["removed", "failed", "removed"]);
}

#[test]
fn version_names_the_source_revision() {
    let scratch = Scratch::new();
    let out = spawn(&scratch, &["--version"], "off");
    let text = String::from_utf8(out.stdout).expect("UTF-8");
    let (version, commit) = text.trim_end().split_once('+').expect("a revision");
    assert_eq!(version, format!("capsule {}", env!("CARGO_PKG_VERSION")));
    let commit = commit.trim_end_matches(".dirty");
    assert!(commit.len() >= 12 && commit.bytes().all(|b| b.is_ascii_hexdigit()));
}

#[test]
fn a_caption_and_a_rating_are_set_and_shown() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);
    let edit = |args: &[&str]| run_json(&scratch, &[args, &["--asset", &asset]].concat());
    let report = edit(&["edit", "caption", "Low tide"]);
    assert_eq!(report["edit"], "caption");
    assert_eq!(report["caption"], "Low tide");
    assert_eq!(report["asset_id"], asset.as_str());
    let report = edit(&["edit", "rating", "4"]);
    assert_eq!(
        (&report["edit"], &report["rating"]),
        (&"rating".into(), &4.into())
    );
    let shown = run_json(&scratch, &["show", &asset]);
    assert_eq!(shown["caption"], "Low tide", "{shown}");
    assert_eq!(shown["rating"], 4, "{shown}");
    let report = edit(&["edit", "caption", "--clear"]);
    assert_eq!(report["caption"], Value::Null);
}

/// A new album takes an import, and an import into an album the library does not have does nothing.
#[test]
fn an_album_is_created_and_imported_into() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let created = run_json(&scratch, &["album", "create", "Norway"]);
    assert_eq!(created["name"], "Norway");
    let album = created["album_id"].as_str().expect("an id");

    let photo = scratch.0.join("fjord.jpg");
    std::fs::write(&photo, b"\xFF\xD8\xFF\xD9 a fjord").expect("a photo");
    let args = |album: &str| -> Vec<String> {
        [
            "import",
            path(&photo),
            "--album",
            album,
            "--library",
            path(&scratch.library()),
            "--passphrase-stdin",
            "--json",
        ]
        .map(str::to_owned)
        .to_vec()
    };
    let run = |album: &str| {
        let args = args(album);
        spawn(
            &scratch,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            "off",
        )
    };
    let out = run("0192f1a0-0000-7000-8000-000000000001");
    assert_eq!(
        out.status.code(),
        Some(2),
        "an unknown album is a usage error"
    );
    assert!(run(album).status.success());

    let listed = run_json(&scratch, &["library", "list", "--view", "albums"]);
    let albums = listed["albums"].as_array().expect("albums");
    let norway = albums.iter().find(|entry| entry["name"] == "Norway");
    let norway = norway.expect("the new album is listed").to_string();
    assert!(norway.contains(album), "{norway}");
    let photos = run_json(&scratch, &["library", "list"]);
    assert_eq!(
        photos["assets"].as_array().map(Vec::len),
        Some(2),
        "{photos}"
    );
}

/// The developer page as a command: what waits on the given path, and why.
#[test]
fn diagnostics_json_names_what_waits() {
    let scratch = Scratch::new();
    let args = ["diagnostics", "--json", "--path-cost", "metered"];
    let shown = document(&spawn(&scratch, &args, "off"));
    assert_eq!(shown["admission"]["hold"], "cost");
    assert_eq!(
        shown["admission"]["waiting"],
        serde_json::json!(["preview", "original"])
    );
    assert_eq!(shown["servers"], serde_json::json!([]), "nobody was asked");
    assert_eq!(shown["transfers"]["chunks_sent"], 0);
}

#[test]
fn search_json_finds_suggests_explains_and_remembers() {
    let scratch = Scratch::new();
    library(&scratch, 3);
    let ids = {
        let mut ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("open the library");
        let ids = ws.asset_ids();
        ws.tag_add(&ids[0], "Beach").expect("label it");
        ws.set_caption(&ids[1], "On the beach").expect("caption it");
        ws.tag_add(&ids[2], "Beach secret").expect("label it");
        ws.set_hidden(&ids[2], true).expect("hide it");
        ids
    };
    let found = |report: &Value| -> Vec<String> {
        let assets = report["assets"].as_array().expect("a list").iter();
        assets
            .map(|a| a["asset_id"].as_str().expect("an id").to_owned())
            .collect()
    };

    let report = run_json(&scratch, &["search", "query", " BEACH  is:photo "]);
    assert_eq!(report["query"], "BEACH is:photo");
    assert_eq!(found(&report), [ids[0].to_string(), ids[1].to_string()]);
    assert_eq!(report["assets"][0]["matched"], "exact");
    assert_eq!(report["assets"][1]["matched"], "caption");
    assert_eq!(
        report["names"][0],
        json!({"kind": "label", "name": "Beach", "assets": 1})
    );
    assert_eq!(
        (&report["total"], &report["more"]),
        (&json!(2), &json!(false))
    );

    let hidden = run_json(&scratch, &["search", "query", "is:hidden"]);
    assert_eq!(hidden["total"], 0);
    assert_eq!(hidden["diagnostics"][0]["kind"], "hidden_elsewhere");
    let hidden = run_json(&scratch, &["search", "query", "beach", "--view", "hidden"]);
    assert_eq!(found(&hidden), [ids[2].to_string()]);

    // A leading minus is part of the query and not a flag.
    let not = run_json(&scratch, &["search", "query", "-#beach", "--limit", "0"]);
    assert_eq!((&not["total"], &not["assets"]), (&json!(1), &json!([])));

    let suggested = run_json(&scratch, &["search", "suggest", "baech"]);
    let names = json!([{"kind": "label", "name": "Beach", "assets": 1}]);
    assert_eq!(
        (&suggested["names"], &suggested["complete"]),
        (&names, &json!(true))
    );

    let explained = run_json(&scratch, &["search", "explain", "@baech rating:>=4"]);
    assert_eq!(explained["query"], "@baech rating:>=4");
    assert_eq!(
        explained["tree"]["and"][1],
        json!({"atom": {"rating": {"gte": 4}}})
    );
    assert_eq!(explained["diagnostics"][0]["suggestion"], "Beach");
    assert_eq!(
        explained["predicate"]["all"][1],
        json!({"term": {"field": "rating", "match": {"gte": 4}}})
    );

    let recent = run_json(&scratch, &["search", "recent"]);
    assert_eq!(
        recent["recent"],
        json!(["-#beach", "is:hidden", "BEACH is:photo"])
    );
    assert_eq!(run_json(&scratch, &["search", "clear"])["cleared"], 3);
    assert_eq!(
        run_json(&scratch, &["search", "recent"])["recent"],
        json!([])
    );
}

#[test]
fn export_json_plans_writes_and_exits_by_what_is_left_out() {
    let scratch = Scratch::new();
    library(&scratch, 2);
    let ids = {
        let mut ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("open the library");
        let ids = ws.asset_ids();
        ws.set_hidden(&ids[1], true).expect("hide it");
        ids
    };
    let out = scratch.0.join("export");
    let archive = ["--preset", "archive", "--out", path(&out)];

    let dry = run_json(
        &scratch,
        &[&["export", "run", "--dry-run"], &archive[..]].concat(),
    );
    assert_eq!(dry["parts"][0]["name"], "capsule-export.zip");
    assert_eq!(dry["files"], 3);
    assert_eq!(dry["parts"][0]["entries"][1]["role"], "xmp");
    assert_eq!(dry["renamed"], json!([]));
    assert_eq!(dry["xmp_aside"], json!(0));
    assert!(!out.exists(), "a dry run writes nothing");

    let report = run_json(&scratch, &[&["export", "run"], &archive[..]].concat());
    assert_eq!(
        (&report["finished"], &report["files"]),
        (&json!(true), &json!(3))
    );
    assert_eq!(report["renamed"], json!([]));
    assert_eq!(report["xmp_aside"], json!(0));
    assert!(out.join("capsule-export.zip").is_file());

    // One file needs no archive.
    let single = scratch.0.join("single");
    run_json(&scratch, &["export", "run", "--out", path(&single)]);
    assert!(single.join("SHA256SUMS").is_file());

    let library = scratch.library();
    let hidden = ids[1].to_string();
    let refused = scratch.0.join("refused");
    let args = [
        "export",
        "run",
        "--asset",
        &hidden,
        "--asset",
        &ids[0].to_string(),
        "--out",
        path(&refused),
        "--library",
        path(&library),
        "--passphrase-stdin",
        "--json",
    ];
    let done = spawn(&scratch, &args, "off");
    assert_eq!(done.status.code(), Some(8), "part of it was left out");
    let report: Value = serde_json::from_slice(&done.stdout).expect("one JSON document");
    assert_eq!(
        report["refused"],
        json!([{"asset": hidden, "reason": "hidden"}])
    );
    assert_eq!(report["files"], 1);
}

#[test]
fn export_json_lists_resumes_and_cancels_a_cut_off_run() {
    use std::ops::ControlFlow;

    use capsule_library::export::{ExportOptions, OriginalsHere, Selection};

    let scratch = Scratch::new();
    library(&scratch, 2);
    let cut_off = |name: &str| {
        let ws = Workspace::open(&scratch.library(), PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("open the library");
        let languages = capsule_library::places::Languages::new(["en"]).expect("a language");
        let places = capsule_library::lifecycle::Places {
            finder: &(),
            languages: &languages,
        };
        let options = ExportOptions::share(Selection::Library);
        let plan = ws
            .plan_export(options, scratch.0.join(name), places)
            .expect("plan it");
        let report = ws.export(&plan, &mut OriginalsHere, &mut |_| ControlFlow::Break(()));
        assert!(!report.expect("stop it").finished);
        plan.id.to_string()
    };
    let (first, second) = (cut_off("first"), cut_off("second"));
    let list = |scratch: &Scratch| run_json(scratch, &["export", "list"])["jobs"].clone();
    let jobs = list(&scratch);
    assert_eq!(jobs[0]["id"], first.as_str());
    assert_eq!(
        (&jobs[1]["files"], &jobs[1]["finished"]),
        (&json!(2), &json!(0))
    );
    let report = run_json(&scratch, &["export", "resume", &first]);
    assert_eq!(report["finished"], true);
    assert!(scratch.0.join("first/capsule-export.zip").is_file());
    let cancelled = run_json(&scratch, &["export", "cancel", &second]);
    assert_eq!(cancelled["cancelled"], second.as_str());
    assert_eq!(list(&scratch), json!([]));
}

#[test]
fn export_json_of_an_impossible_option_is_a_usage_error() {
    let scratch = Scratch::new();
    for extra in [
        &["--long-edge", "640"][..],
        &["--split", "0GB"],
        &["--search", "a", "--from", "2024-01-01"],
        &["--as", "heic"],
    ] {
        let args = [
            &["export", "run", "--library", "lib", "--out", "o", "--json"],
            extra,
        ]
        .concat();
        let done = spawn(&scratch, &args, "off");
        assert_eq!(done.status.code(), Some(2), "{extra:?}");
        assert!(done.stdout.is_empty());
    }
}

/// `capsule doctor --json` over the scratch library: its exit status and its document.
fn doctor(scratch: &Scratch, extra: &[&str]) -> (Option<i32>, Value) {
    let library = scratch.library();
    let mut args = vec!["doctor", "--library", path(&library)];
    args.extend(["--passphrase-stdin", "--json"]);
    args.extend(extra);
    let out = spawn(scratch, &args, "off");
    let document: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("a document: {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(document["schema"], 1);
    (out.status.code(), document)
}

/// The original of the one asset under `media`.
fn original_under(media: &Path) -> std::path::PathBuf {
    let mut directories = vec![media.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).expect("a readable directory") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jpg") {
                return path;
            }
        }
    }
    panic!("no original under {}", media.display());
}

#[test]
fn doctor_json_exits_by_what_it_found_and_names_no_file() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let asset = only_asset(&scratch);

    let (code, report) = doctor(&scratch, &["--deep"]);
    assert_eq!(code, Some(0), "{report:#}");
    assert_eq!(report["complete"], true);
    let status = |report: &Value, name: &str| {
        let checks = report["checks"].as_array().expect("the checks").clone();
        let check = checks.into_iter().find(|check| check["name"] == name);
        check.unwrap_or_else(|| panic!("{name}: {report:#}"))["status"].clone()
    };
    assert_eq!(status(&report, "account"), "not_applicable");

    // Nothing was found, and nothing says that the original is sound.
    let (code, report) = doctor(&scratch, &["--deep", "--budget", "1"]);
    assert_eq!(code, Some(3), "{report:#}");
    assert_eq!(report["complete"], false);
    assert_eq!(status(&report, "library"), "cut_short");

    let original = original_under(&scratch.library().join("media"));
    // As many bytes as before, which only reading them tells from the original.
    let rot = vec![b'r'; std::fs::read(&original).expect("the original").len()];
    std::fs::write(&original, &rot).expect("damage it");
    let (code, report) = doctor(&scratch, &[]);
    assert_eq!(
        code,
        Some(0),
        "the cheap check reads no original: {report:#}"
    );
    let (code, report) = doctor(&scratch, &["--deep"]);
    assert_eq!(code, Some(1), "{report:#}");
    let found = &report["findings"][0];
    assert_eq!(found["code"], "original_corrupt");
    assert_eq!(found["class"], "at_risk");
    assert_eq!(found["subject"], asset.as_str());
    assert_eq!(found["command"], "capsule library check --content --repair");
    assert!(!report.to_string().contains(".jpg"), "{report:#}");
    assert_eq!(std::fs::read(&original).expect("still there"), rot);

    // Neither of these says anything about a library.
    let nowhere = scratch.0.join("nowhere");
    for args in [
        vec!["doctor", "--library", path(&nowhere), "--passphrase-stdin"],
        vec!["doctor", "--library", path(&nowhere), "--budget", "1"],
    ] {
        let out = spawn(&scratch, &args, "off");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}

/// A join code and what was searched for stay out of the log, whatever level it was kept at. The
/// links' secrets are covered against a real server, in `with_server/drops.rs`.
#[test]
fn a_trace_of_a_command_names_it_without_its_arguments() {
    let scratch = Scratch::new();
    library(&scratch, 1);
    let library = scratch.library();
    let library = path(&library);
    let typed = "zanzibar-7QX2";
    let share = format!("http://127.0.0.1:9/s/{}#{typed}", "0".repeat(32));
    for (named, args) in [
        (
            "device join",
            vec!["device", "join", typed, "--library", library, "--json"],
        ),
        (
            "search query",
            vec!["search", "query", typed, "--library", library, "--json"],
        ),
        ("share open", vec!["share", "open", &share, "--json"]),
        ("share revoke", vec!["share", "revoke", &share, "--json"]),
        (
            "drop link revoke",
            vec!["drop", "link", "revoke", &share, "--json"],
        ),
    ] {
        let out = spawn(&scratch, &args, "trace");
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(log.contains(named), "{named} is traced: {log}");
        assert!(!log.contains(typed), "{named}: {log}");
    }
}
