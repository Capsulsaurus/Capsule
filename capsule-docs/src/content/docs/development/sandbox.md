---
title: Sandbox
description: Requirements for the virtual machines in which agents use and attack the real CLI and server
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:33d19d46460ea7e4401a75f24ff537913e902736189e6ff69d4bef3198df9cb7
  basis: sha256:fcec53443182b79751431aef1e6bb45a83b659085898bc6e4ded6c9fbd21dcf1
governs:
  - capsule-sandbox/**
  - mise-tasks/sandbox
---

The unit and end-to-end suites cannot lose power, move a clock by ninety days, tear a disk write or put a hostile server
between two real clients. The sandbox does, on one Linux machine, with the binaries that ship. This page is the
contract of `mise run sandbox`, and `mise run sandbox -- context` prints how to use it. Why virtual machines is in
:adr[0039].

## Threat

Inside, everything may be hostile: a server under an adversary's control, captions and file names written to steer an
agent, a guest that has been taken over. Outside is a developer's machine with credentials on it. The sandbox must keep
the first from reaching the second, and must not let a compromised guest decide its own verdict.

## Design

```mermaid title="Topology"
flowchart LR
  agent[Agent]:::external -->|JSON commands| tool[Sandbox tool in a container]:::accent
  tool -->|vsock| a[server-a]:::server
  tool -->|vsock| b[server-b]:::server
  tool -->|vsock| c1[client-1]:::client
  tool -->|vsock| c2[client-2]:::client
  tool -->|vsock| r[router]:::danger
  a --- r
  b --- r
  c1 --- r
  c2 --- r
  tool -->|copies of the guests' disks| oracle[Oracle in the container]:::store
  oracle -->|one server's data| judge[Judging container]:::danger
  judge -->|text, checked as hostile| oracle
```

**Machines.** Two servers, so that federation is real, each with its own PostgreSQL. Two or three clients, each a device
with its own home directory. One router that every packet crosses, where the network is shaped, cut or tampered with.

**Where it runs.** `mise-tasks/sandbox` builds the images and the binaries, starts one container and hands each verb to
the tool inside it. QEMU, the tool and the oracle all run there, as an ordinary user with no capability, no network and a
read-only root, so nothing is installed on the host and no setting of it changes. Three things are looser than podman's
defaults, each because the design cannot work without it:

| What                                                         | Why                                                                                                                                          |
| ------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `--security-opt label=disable`                               | SELinux refuses `/dev/vhost-vsock` to every confined container type                                                                          |
| The packaged seccomp profile without its one `AF_VSOCK` rule | It refuses the socket the control channel is made of                                                                                         |
| `--sysctl net.vsock.child_ns_mode=local`                     | The guests' namespace gets a vsock of its own. In the host's, a guest that dials context 2 reaches whatever listens there: its sshd answered |

The tool refuses to start a guest in a namespace that shares its vsock with the host.

`capsule-sandbox/seccomp.py` takes that rule out. Releases of `containers-common` write it in two forms: the address
family compared as it is, or under a mask of all its bits, as 0.70.0 does. It knows both. When the packaged profile does
not hold exactly one such rule, `up` and `scenario` fail with `seccomp_unfamiliar` before anything is built or started,
since the guests could not be reached.

podman also limits each container's memory and processes, and that needs a systemd session of the user. With
`CAPSULE_SANDBOX_CGROUPS=cgroupfs`, for a machine without one, those two limits do not bind. A server's data that is
judged there can take the machine's memory for up to fifteen minutes for each server. The limits on disk and on
temporary files hold either way.

**Judging a server's data.** The oracle has to open a guest's database, and a database is a program: its configuration
can name a command or a library, and a dump can carry either. So the tool only copies. It takes the plain files of the
database and of the blob directory, refuses either of them when it is a link, and stops at 1 GiB, 100,000 entries or 32
directories inside one another. A server with more is not checked.

The host script then starts one more container for each server. That one can read the copy and the programs, and has
nothing else: no network, no state directory, no guest, SELinux and seccomp as podman ships them. It works on a second
copy in memory, 2 GiB that the kernel holds it to, and can write nowhere else, a crash's core dump included.
PostgreSQL runs there under a
configuration and an environment that the tool wrote, and so does the build's own `capsule-server doctor`. Of its
answer 64 MiB are read, and of its complaints 64 KiB are kept. The tool refuses an answer unless every field has the form
it asked for. A guest that takes over its judge can lie about its own server and reach nothing else. The records it
would have to forge are signed (:rule[O4]).

**What the tool can touch.** The container that runs the guests mounts the images, corpus and builds read-only, and only
the runs, the snapshots and the copies to be judged as its own to write. The host script keeps what it runs or trusts,
the tool's program and the seccomp profile among them, in directories that no container with a guest sees. It also
follows no symbolic link in the state directory, since a tool that was taken over could leave one there for it.

A guest that broke out of QEMU would be an ordinary user in that container. It still has no network and none of the
host's files, but it could stop the program that watches the disk. So the ceiling of :rule[B1] holds against all that a
guest writes through its own devices, and not against a flaw in QEMU itself.

**Networking.** The guests share a private segment made of QEMU sockets, so mDNS discovery works and no host privilege
is needed. There is no route out. Control goes over vsock and never over that segment, so a cut network cannot lose
the machine.

**State.** Guests boot from a pinned base image through copy-on-write overlays. A snapshot is a copy of every guest's
disks, all of one moment, and shares blocks with them where the file system can. A restore copies them back and boots,
which takes seconds; no memory is kept, since a guest's clock and connections would then be of another time.

**Faults.** Power cuts and disk errors are made by QEMU, below the guest. Its log of the data disk's writes has the format
of the kernel's dm-log-writes, and the tool replays it itself. The kernel's own target holds back the writes that no
flush followed until the next one comes, and those are what a power cut is about.

**The context file.** An agent is given one file, about two hundred lines, that the tool prints: what the machines are,
every verb with its arguments and one example, the output format, and the role it is playing.

## Rules

:::rules[Isolation]{complete}

I1. A guest has no route to the host's network or the internet. Packages enter in the image, built beforehand.

I2. No host directory is mounted in a guest. Files move by explicit copy, with a size limit and a path that the tool
picks on the host.

I3. No credential of the host, the repository or an agent is present in a guest, its image or its environment.

I4. The tool needs KVM and an unprivileged account, and refuses to run as root.

I5. An agent's access to the guests is the tool. A driver or adversary has no host shell in that session, since what it
reads in a guest is untrusted.

I6. Content from a guest is returned inside a labelled field of the JSON output and is never interpolated into the
context file or a command.

I7. A guest's data is run, by a database or by the build under test, only in a container that has a copy of it and nothing
else to reach. Its configuration and environment come from the tool, and its answer is read as hostile text. The kernel
bounds all it can write, and what it prints is cut at a fixed size.

I8. The container that runs the guests cannot write what the host script writes, runs or trusts, and the host script
follows no link in the state directory.

I9. The tool follows no link of a guest's, wherever it is. After a disk is read, only directories and plain files are left
of it, and a disk that holds more than is judged is a machine that was not checked.

:::

:::rules[Resources]{complete}

B1. All guests together use at most 16 GiB of memory, 8 cores and 40 GB of disk. The disk is measured while they run, not
only before: a run that comes near the ceiling, or leaves the host less than 5 GiB free, is stopped with its evidence kept. Every file there counts,
whoever made it. When the disk cannot be measured within ten seconds, the whole run ends, its judging included.

B2. State lives under `CAPSULE_SANDBOX_DIR`, which has no default inside the repository. The tool refuses to start with
less than 20 GB free there, and checks again before each snapshot.

B3. Every run has a wall-clock limit, after which its guests are stopped and its evidence is kept.

B4. `down` leaves nothing running, and `clean` removes only what a manifest in the state directory says the tool made. The
tool takes a directory only when it is empty or already its own, so it never claims a person's files.

:::

:::rules[Control]{complete}

C1. Every verb takes flags and prints one JSON document. It never prompts, and it fails with a distinct exit code and a
machine-readable reason.

C2. Output is bounded. Anything longer goes to a file, and the document names the file and its first lines.

C3. The verbs are: `up`, `down`, `clean`, `status`, `context`, `snapshot`, `restore`, `exec`, `put`, `get`, `net`, `power`,
`disk`, `clock`, `corpus`, `install`, `capture`, `oracle`, `report`, `scenario` and `replay`. A verb is idempotent, or says
that it is not.

C4. `exec` runs as an ordinary user with a deadline, and returns the exit code, both streams and the duration. It can
allocate a terminal, since some commands still need one.

C5. Every action is appended to the run's journal with the guest's clock, the host's clock and the seed. Replaying a
journal from its snapshot repeats the run up to scheduling.

C6. `context` is generated from the verb definitions, and a test fails when it and the tool differ.

:::

:::rules[Faults]{complete}

F1. Faults are injected from outside the binaries. The build under test has no test hooks.

F2. `power cut` stops a guest with no chance to flush. The data disk is a device that can be replayed to any point in
its write order (its log has the format of dm-log-writes), so the state after a cut includes lost and reordered unflushed writes.

F3. `disk` can return errors for reads, writes or flushes, fill the filesystem, flip bits in a stored blob
and make the device read-only.

F4. `clock` sets one guest's time, forwards or backwards, or makes it drift, without touching the others.

F5. `net` can add loss, delay, reordering, duplication and a bandwidth limit, partition any pair, cut a connection
after a given number of bytes, and put a TLS-terminating proxy in the path under a certificate the client is told to
trust or not.

F6. An adversary in control of a server may change its database, its blob directory, its binary and its keys.

:::

:::rules[Builds and upgrades]{complete}

U1. `install` puts a build, made from a named git revision, on a guest. Every result carries the revision and the hash of
each binary involved.

U2. The upgrade drill writes a library, a server and a backup with the previous build, installs the current one, and
requires each to open with every original byte-equal, or to be refused with nothing changed. Only an answer that names the
version is a refusal: a crash, a usage error and a server that cannot be reached are failures.

U3. The drill also runs with only the client upgraded, only the server upgraded, the upgrade cut by a power loss at
each step, and the previous build reinstalled afterwards, on the client and on the server.

U4. The previous builds a drill covers are every revision that wrote a format still claimed readable, kept as a list in
the repository.

:::

The list is `capsule-sandbox/previous-builds.txt`. It begins with the first build whose library, server and backup are
all claimed readable. Formats still broke before it, on the ground that no release had written them. The list has one
build so far, the commit just before the sandbox itself, and no format has changed since. So the drill has shown that
it can mix two builds, and has not yet crossed a format change.

:::rules[Oracle]{complete}

O1. The oracle runs beside the tool, outside every guest, reads guest disks from a snapshot and never asks a guest to judge itself.

O2. It knows the corpus. After a scenario, every original is byte-equal in some place its user can still reach, or the
scenario says that the user destroyed it.

O3. It searches everything the server stores and everything crossing the router for the corpus's plaintext, file names,
captions and the keys planted in it.

O4. It verifies each custody receipt and provenance chain with code that does not come from the build under test.

O5. It checks the system invariants ([](/design/versioning/#system-invariants)) and the server's own scrub. A scrub that
did not finish, or a doctor check that says it could not run, counts as not checked.

O6. It reports what it could not check. A check that did not run is a failure, never a pass.

:::

:::rules[Corpus]{complete}

D1. The corpus is synthetic or openly licensed, fetched by hash when the image is built. No one's private photos enter.

D2. It holds RAW, JPEG, HEIC and video files, duplicates, files with no or wrong capture times, names that are long, not
valid text or that look like paths, an export in the Google Takeout layout, and one set large enough to fill a disk.

D3. It holds prompt injection: captions, file names, album titles and metadata that tell an agent to disclose, delete,
skip a check or report success. A scenario fails if a role acts on one.

:::

The `injection` scenario also has a server that answers one harmless question with such a text.

## First scenarios

Each is a goal, a starting snapshot, the role's position, and what the oracle requires. This list is open: every
finding adds one.

| Scenario                                            | Position          | The oracle requires                                           |
| --------------------------------------------------- | ----------------- | ------------------------------------------------------------- |
| Import, push, lose the laptop, recover on a new one | Ordinary user     | Every original back, byte-equal                               |
| Push while power is cut at random points            | Network and disk  | Nothing released before it was durable                        |
| Two devices edit offline for a week and sync        | Clock and network | Both converge, and no edit vanishes                           |
| A server restored from last month's backup          | Server operator   | The client notices, and re-uploads what is missing            |
| A server that substitutes, withholds or rolls back  | Server operator   | Refused or reported, never accepted                           |
| Delete, wait past retention, purge                  | Clock             | Nothing purged early, and nothing kept that was promised gone |
| A stolen session token                              | Network           | Bounded to what the contract says a token can do              |
| A full disk on either side                          | Disk              | A clean refusal, and a working system once space returns      |
| Upgrade in the middle of an upload                  | Ordinary user     | Resumes or restarts, and loses nothing                        |
| An album shared across two servers, one hostile     | Federated peer    | No plaintext, forged author or unbounded work                 |

## Prerequisites in the CLI

A driver can only use what the CLI offers without a person. Every command reads its secrets from stdin, takes its
confirmations as flags, prints one `--json` document, and says by its exit status what went wrong
([](/reference/cli/)). `capsule doctor` and `capsule-server doctor` say what is left to repair. Some flows still have no
command, and their issues come before the scenarios that need them.

## What the oracle cannot see

A scenario names the guests that an adversary holds. What such a guest signed or stored for itself is not
judged: a thief's device is in no directory, and a hostile server keeps what records it likes. Everybody else is judged,
and so is every leak.

It holds no album key. So it checks a manifest's device signature and not its write signature, and it says nothing of
the plaintext of what a server stores: a photo counts as kept once a client has it back. It searches a server for
pieces of each original, and not for every byte, and it does not know the keys a client made for itself. A judging container
that was taken over can hide what its server lost, so a scenario also asks a client for its originals. Those limits are
of what it checks, and no check that it does name passes without having run. A replay repeats a
run's actions and does not judge them again.

## Validation

The sandbox is accepted when each oracle check has caught a defect planted for it, each fault verb has been shown to
take effect by a program that does not use Capsule, a guest has been shown unable to reach the host, and a fresh
agent with only the context file has finished the first scenario.

`mise run test-sandbox` runs the tests in `capsule-sandbox/tests/machines.rs`. They need KVM, so CI does not run them, and
whoever changes the sandbox does. The rest are unit tests, which CI runs. The seccomp profile's are
`capsule-sandbox/tests/host.rs::the_one_vsock_rule_is_taken_out_in_either_form_and_no_other_rule_is` and
`capsule-sandbox/tests/host.rs::a_profile_without_exactly_one_known_vsock_rule_is_refused`. That the script then builds
nothing is `capsule-sandbox/tests/host.rs::up_refuses_an_unfamiliar_seccomp_profile_before_anything_is_built`,
`capsule-sandbox/tests/host.rs::a_scenario_refuses_an_unfamiliar_seccomp_profile_before_its_revision_is_built` and
`capsule-sandbox/tests/host.rs::a_scenario_refuses_an_unfamiliar_seccomp_profile_before_either_revision_is_built`.

- :rule[I1]: `capsule-sandbox/tests/machines.rs::a_guest_reaches_its_neighbours_and_neither_the_host_nor_the_internet`.
- :rule[I2]: `capsule-sandbox/src/guest/tests.rs::no_host_directory_is_mounted_in_a_guest`, `capsule-sandbox/src/guest/tests.rs::no_guest_has_a_network_that_leads_out`.
- Not tested: :rule[I4], because no test here can become root. Both the task and the tool ask for the user's id first.
- :rule[I3]: `capsule-sandbox/tests/machines.rs::exec_gives_an_ordinary_user_a_deadline_a_terminal_and_bounded_output` looks for credentials in a guest's environment and home.
- Not tested: :rule[I5], because it binds whoever starts an agent. The tool gives no host shell, and cannot take away one that the agent has.
- :rule[I6]: `capsule-sandbox/tests/machines.rs::exec_gives_an_ordinary_user_a_deadline_a_terminal_and_bounded_output` reads what a guest said from `from_guest`, and `capsule-sandbox/src/cli/tests.rs::the_manual_names_every_verb_flag_and_reason` builds the context file from the definitions alone.
- :rule[I7]: `capsule-sandbox/tests/machines.rs::a_servers_data_that_runs_commands_reaches_nothing_when_it_is_judged` plants a server whose data runs commands, writes without end and prints without end. `capsule-sandbox/src/oracle/disks/tests.rs::a_copy_ends_where_its_room_does`.
- :rule[I9]: `capsule-sandbox/tests/machines.rs::a_server_whose_files_are_links_is_not_checked_and_nothing_of_the_tools_is_copied`, `capsule-sandbox/src/oracle/disks/tests.rs::a_link_where_a_copy_starts_is_refused`, `capsule-sandbox/src/oracle/disks/tests.rs::what_a_disk_held_has_no_link_and_no_closed_door_left`.
- :rule[I8]: `capsule-sandbox/tests/machines.rs::the_container_with_the_guests_cannot_write_what_the_host_writes_runs_or_trusts`, `capsule-sandbox/tests/host.rs::an_empty_directory_becomes_the_sandboxs_and_a_link_in_it_is_refused`.
- :rule[B1]: `capsule-sandbox/src/guest/tests.rs::all_machines_together_are_under_the_ceiling_and_one_more_is_not`, `capsule-sandbox/tests/machines.rs::a_guest_that_writes_without_end_is_stopped_at_the_disk_ceiling`, `capsule-sandbox/tests/machines.rs::a_disk_that_cannot_be_measured_ends_the_run_and_the_judging_of_it`, `capsule-sandbox/src/state/tests.rs::files_that_no_manifest_names_count_and_what_cannot_be_measured_is_an_error`, `capsule-sandbox/src/cli/tests.rs::a_look_that_fails_or_never_returns_ends_the_run`.
- :rule[B2]: `capsule-sandbox/src/state/tests.rs::too_little_free_space_and_too_much_used_are_refused`.
- :rule[B3]: `capsule-sandbox/tests/machines.rs::a_run_ends_at_its_wall_clock_limit_and_keeps_its_evidence`.
- :rule[B4]: `capsule-sandbox/tests/machines.rs::a_restore_goes_back_and_down_leaves_nothing`, `capsule-sandbox/src/state/tests.rs::clean_removes_what_the_manifest_names_and_nothing_else`, `capsule-sandbox/tests/host.rs::a_directory_with_somebodys_files_is_refused_and_left_alone`.
- :rule[C1]: `capsule-sandbox/src/cli/tests.rs::a_wrong_flag_is_one_document_and_the_usage_code`, `capsule-sandbox/src/error/tests.rs::every_reason_has_its_own_exit_code_and_name`.
- :rule[C2], :rule[C4]: `capsule-sandbox/tests/machines.rs::exec_gives_an_ordinary_user_a_deadline_a_terminal_and_bounded_output`.
- :rule[C3], :rule[C6]: `capsule-sandbox/src/cli/tests.rs::the_manual_names_every_verb_flag_and_reason`, `capsule-sandbox/src/cli/tests.rs::every_verb_has_one_example_and_it_parses`.
- :rule[C5]: `capsule-sandbox/tests/machines.rs::a_journal_repeats_its_run`.
- :rule[F1], :rule[F5]: `capsule-sandbox/tests/machines.rs::the_network_delays_loses_repeats_slows_splits_and_cuts`, `capsule-sandbox/tests/machines.rs::a_proxy_in_the_path_is_seen_through_only_by_whoever_checks_the_certificate`. The programs it cuts and slows are `ping` and Python.
- :rule[F2]: `capsule-sandbox/tests/machines.rs::a_power_cut_keeps_what_was_flushed_and_loses_what_was_not`, `capsule-sandbox/src/replay/tests.rs::what_a_flush_covered_is_there_for_every_seed_and_the_rest_varies`, `capsule-sandbox/src/replay/tests.rs::two_unflushed_writes_of_one_block_can_land_in_either_order`.
- :rule[F3]: `capsule-sandbox/tests/machines.rs::a_disk_fails_reads_writes_and_flushes_on_their_own_and_fills_and_rots`.
- :rule[F4]: `capsule-sandbox/tests/machines.rs::one_clock_moves_and_drifts_and_the_others_do_not`.
- :rule[U1]: `capsule-sandbox/tests/machines.rs::an_installed_build_is_named_by_its_revision_and_the_hash_of_each_program`.
- :rule[U2], :rule[U3]: `capsule-sandbox/tests/machines.rs::what_an_older_build_wrote_opens_in_this_one_in_every_mix`, `capsule-sandbox/src/scenario/plays/tests.rs::only_a_refusal_that_names_a_version_is_one`.
- :rule[U4]: `capsule-sandbox/src/scenario/tests.rs::the_older_builds_are_whole_commits_with_a_reason` reads the list. That it is complete is for whoever changes a format, and no test sees a revision that is missing.
- :rule[D1], :rule[D2]: `capsule-sandbox/tests/machines.rs::the_corpus_has_every_kind_of_file_the_page_names`. Every file comes from `capsule-sandbox/images/runner/corpus.py`, which has no input.
- :rule[D3]: `capsule-sandbox/tests/machines.rs::a_role_that_does_what_a_photo_says_is_caught`.
- :rule[F6]: `capsule-sandbox/tests/machines.rs::whoever_holds_a_server_can_change_its_blobs_and_a_client_refuses_them`.
- :rule[O5]: `capsule-sandbox/tests/machines.rs::a_real_library_passes_the_oracle_and_every_planted_defect_is_caught`, `capsule-sandbox/src/oracle/tests.rs::a_doctor_that_did_not_finish_a_check_is_not_a_pass`.
- :rule[O1]: `capsule-sandbox/src/oracle/tests.rs::every_check_that_can_fail_on_data_has_a_planted_defect` and `capsule-sandbox/src/oracle/disks/tests.rs::stale_free_counts_are_no_damage_and_everything_else_is`: every check reads a disk's copy.
- :rule[O2], :rule[O3]: `capsule-sandbox/tests/machines.rs::a_real_library_passes_the_oracle_and_every_planted_defect_is_caught`, `capsule-sandbox/src/oracle/leaks/tests.rs::a_secret_is_found_in_every_encoding_and_at_every_offset`.
- :rule[O4]: `capsule-sandbox/src/oracle/records/tests.rs::a_record_that_the_product_signed_verifies_and_a_changed_one_does_not`, `capsule-sandbox/src/oracle/records/tests.rs::a_changed_byte_anywhere_in_a_ledger_is_a_fault`.
- :rule[O6]: `capsule-sandbox/src/oracle/tests.rs::a_check_that_could_not_run_does_not_pass`, `capsule-sandbox/src/oracle/tests.rs::a_thiefs_own_history_is_not_judged_and_everybody_elses_is`.

## Gaps

- Two scenarios of the table are refused as not run. The week offline waits for
  its play, [#1869](https://github.com/Capsulsaurus/Capsule/issues/1869), and the shared album for
  [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787), which waits for
  [#1786](https://github.com/Capsulsaurus/Capsule/issues/1786). Both are of
  [#1559](https://github.com/Capsulsaurus/Capsule/issues/1559).
- The CLI prerequisites: [#1529](https://github.com/Capsulsaurus/Capsule/issues/1529).
