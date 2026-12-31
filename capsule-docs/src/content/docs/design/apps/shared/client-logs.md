---
title: Client Logs
description: What a client writes down about each run, where it keeps it and for how long, and what never goes into it
audit: none
governs:
  - capsule-app/src/logging.rs
  - capsule-cli/src/run_log.rs
  - capsule-cli/src/main.rs
  - capsule-cli/src/output.rs
  - capsule-cli/src/crash.rs
  - capsule-desktop/src/main.rs
---

A photo that is missing today may have been lost by an import eleven months ago. Nobody saw it happen, and the only witness is what the program wrote down. So each client keeps an account of each run, on the device, long enough to be read when the question comes up.

That account is written for whoever looks for a fault. What a command prints is written for the person who ran it. They are two things, and they never share a stream.

## Risk

A log can do harm in three ways. It can hold what the encryption is there to protect. It can fill the disk, or fail and take the work down with it. And it can be missing on the day it is needed, because a later run wrote over it.

## One File for Each Run

Each start of a client opens a file of its own, in a folder of its own:

| Client                     | Folder on Linux                       |
| -------------------------- | ------------------------------------- |
| `capsule` and a command    | `~/.local/state/capsule/logs/cli`     |
| `capsule` with its screens | `~/.local/state/capsule/logs/tui`     |
| The Linux app              | `~/.local/state/capsule/logs/desktop` |

In each there is a folder for each month, such as `2026-12`. `XDG_STATE_HOME` moves them. On macOS they are under `~/Library/Logs/Capsule`. A name says which client ran, when it started and which run it was: `cli-20261230T101530Z-019b6e5a-….jsonl`. The id is a UUIDv7, so names sort by time.

:::rules[The file]{open="the Android and Apple apps"}

L1. Each run of a client writes a log file of its own, which is made for it and opened by no other run. Files are never combined, appended to by a later run, or written over. So two runs at once cannot mix, and a long search reads the runs apart.

L2. A file is JSON lines: one object for each event, with its time, level, place in the code, fields and the spans it happened in. The first line names the client, its version and commit, the command and the run id. The line `the run ended` has the exit status, and a file without it is of a run that was killed.

L3. A file holds every `tracing` event of `INFO` and above, whatever `RUST_LOG` says. `RUST_LOG` only adds to it. What a dependency writes to the older `log` interface is not taken.

L4. An event is written when it happens and not held in memory, so a killed process loses none.

L5. A file is kept for 365 days. Once a day, a start deletes the files whose run started, and that were last written to, longer ago. When every earlier file is that old it deletes none, because a wrong clock is more likely than a year without a run. This gives a day to set the clock right: the next look finds the files of the day before, and deletes. It deletes by the exact form of our own names, in our own folders, and follows no link.

L6. Only the owner can read a log: the folders are 0700 and the files 0600.

L7. A log never stops or fails the work. When its file cannot be opened or written, the client says so once and goes on. After a full disk has room again, later events are written on lines of their own.

L8 (planned #2116). The Android and Apple apps follow the same rules, with the core's events and the app's own in one file, in the app's private storage and out of the system's backups.

:::

The web client has no log file. A page can keep nothing that the browser may not throw away, so it logs to the browser's console alone.

A command makes one file, of a kilobyte or a few. A script that runs a hundred thousand commands leaves as many files. So they lie in a folder for each month, and the search for old ones is made once a day and reads only the months that can have one.

## What Goes In

`INFO` is what recovery needs: what a run was asked for, what it decided, what it left undone, and each file it could not import, with the reason. A duplicate is in the import record ([](/design/import/pipeline/#import-record)), not here. `DEBUG` is each step. An import of a whole archive has hundreds of thousands of files, so an event for each file that went well is `DEBUG`.

:::rules[Content]{complete}

C1. No log holds a key, a passphrase, a token, a recovery code, or the text of a caption or label, at any level. A type that carries one has a `Debug` that hides it, and the text of a panic is logged only when it is a constant of the source.

C2. The command line is never logged as it was typed, only the names of the command. An argument can be a link with its secret, a join code or a search. A command may log an argument that it knows to be a path or a flag.

C3. A dependency that sees secrets or messages on the wire is capped at a level at which it writes none, whatever `RUST_LOG` asks for.

C4. File paths, file names, ids, server addresses and counts are logged. A log that does not name the file is no help in finding it. The log stays on the device, and no client sends it anywhere by itself.

C5. An event for each file that an import handles as asked is below `INFO`.

:::

So a log tells whoever reads it which files a person has and where. It lies beside a library whose originals are plaintext too ([](/design/filesystem/client/)), and has the same protection: the account of the operating system, and its disk encryption. Someone who passes a log on should read it first ([](/guides/troubleshooting/#logs)).

## What the Terminal Shows

:::rules[The terminal]{open="the commands that still print by themselves (#2115), and those that show no progress yet (#2125)"}

T1. A command shows no log line unless it is asked to, in a debug build too. `--verbose` or a `RUST_LOG` that is set brings the log to stderr, beside the file. The TUI never shows it, because it would be drawn over the screen.

T2. Results go to stdout. Progress, warnings and failures go to stderr, with `--json` and without.

T3. A command that fails names its log file: on the last line, or as `log` in the JSON object ([](/reference/cli/#in-a-script)).

T4. A command prints through one module, `output`, which knows the streams. A test counts the calls that still go around it, and refuses a new one.

T5. A file that an import leaves out, or takes only in part, is in the command's own report, and never in the log alone. The log is for whoever looks for the cause.

T6. A fault of the program itself is told in one sentence, with its place in the source and the path of the log. A crash is told as any failure is, and one that was caught is told at the end of a run that succeeds. The text of the panic is not shown, unless `RUST_BACKTRACE` is set.

T7. A command that can take longer than about a second says from its start what it does and how far it is: the files and bytes done of all of them, the speed, the time left once it can be told, and the file in hand. While the total is not known it counts what it found. The bytes move while one large file is read. What an import reads ahead counts when the file has its turn, because its other work is still to come.

T8. Progress is one live line on a terminal. It fits the window, stays below what is printed meanwhile, and is gone when the command ends or Ctrl-C stops it. A reader that does not take the output does not keep Ctrl-C from ending the command. Without a terminal, or with the log on it, it is a sentence after a few seconds and then now and then. With `--progress json` it is one event per line.

:::

## Failure Handling

| What happens                            | What the client does                                              |
| --------------------------------------- | ----------------------------------------------------------------- |
| The folder cannot be made or written to | Says once that this run writes no log, and works                  |
| The disk is full                        | Says once that the log is incomplete, and keeps trying each event |
| `RUST_LOG` does not read                | Says so, and logs as if it was not set                            |
| The process is killed                   | The file ends at the last event                                   |
| A thread panics                         | The place, the thread and a backtrace are logged first            |
| Another run deletes the same old file   | Nothing: it is gone, as it should be                              |

## Validation

- The file: :rule[L1]: `capsule-app/src/logging/tests.rs::runs_that_start_together_have_a_file_each`, `capsule-app/src/logging/tests.rs::a_file_that_is_there_is_never_opened_again`. :rule[L2]: `capsule-app/src/logging/tests.rs::a_line_says_when_where_and_within_what`, `capsule-cli/tests/run_log.rs::a_run_shows_its_output_and_logs_to_a_file_of_its_own`. :rule[L3]: `capsule-app/src/logging/tests.rs::the_file_holds_info_whatever_is_asked_for`. :rule[L5]: `capsule-app/src/logging/tests.rs::a_log_is_deleted_after_365_days_and_nothing_else_is`, `capsule-app/src/logging/tests.rs::a_clock_that_jumped_ahead_deletes_nothing`, `capsule-app/src/logging/tests.rs::old_logs_are_looked_for_once_a_day`, `capsule-app/src/logging/tests.rs::whole_months_are_deleted_with_their_folders_and_links_are_left`. :rule[L6]: `capsule-app/src/logging/tests.rs::only_the_owner_reads_a_log`. :rule[L7]: `capsule-app/src/logging/tests.rs::a_full_disk_is_told_once_and_the_next_line_is_whole`, `capsule-app/src/logging/tests.rs::a_log_that_cannot_be_written_is_told_once_and_stops_nothing`, `capsule-cli/tests/run_log.rs::a_run_that_cannot_log_says_so_once_and_does_its_work`, `capsule-cli/tests/run_log.rs::a_closed_stderr_and_no_file_stop_nothing`.
- :rule[L4]: `capsule-app/src/logging/tests.rs::an_event_is_in_the_file_as_soon_as_it_is_logged`.
- Content: :rule[C1]: `capsule-app/src/logging/tests.rs::a_panic_is_logged_without_a_text_that_was_made_at_run_time`, `capsule-cli/src/crash/tests.rs::a_task_that_panicked_is_told_without_its_text`, `capsule-cli/tests/run_log.rs::no_secret_and_no_caption_is_logged`, `capsule-cli/tests/with_server/main.rs::escrow_and_two_factor_run_without_a_terminal`. :rule[C2]: `capsule-cli/tests/run_log.rs::no_secret_and_no_caption_is_logged`, whose search and caption are arguments. :rule[C3]: `capsule-app/src/logging/tests.rs::a_dependency_that_sees_secrets_is_capped_whatever_is_asked_for`. :rule[C4]: `capsule-cli/tests/run_log.rs::a_file_that_is_not_imported_is_named_in_the_log`. :rule[C5]: `capsule-cli/tests/run_log.rs::the_log_of_an_import_does_not_grow_with_the_files_that_went_well`.
- The terminal: :rule[T1]: `capsule-app/src/logging/tests.rs::the_terminal_shows_what_is_asked_for_and_never_draws_over_a_screen`, `capsule-cli/tests/run_log.rs::verbose_and_rust_log_show_the_log_on_stderr`. :rule[T2]: `capsule-cli/tests/run_log.rs::a_run_shows_its_output_and_logs_to_a_file_of_its_own`. :rule[T3]: `capsule-cli/tests/run_log.rs::a_failure_names_its_log`. :rule[T7]: `capsule-cli/tests/live_progress.rs::a_dry_run_shows_how_far_it_is_and_leaves_nothing_of_it`, `capsule-library/src/progress/tests.rs::what_is_read_ahead_counts_when_the_file_has_its_turn`. :rule[T8]: `capsule-cli/tests/live_progress.rs::an_import_goes_on_showing_it_below_what_it_prints`, `capsule-cli/tests/live_progress.rs::a_narrow_window_gets_lines_that_fit`, `capsule-cli/tests/live_progress.rs::an_interrupt_takes_the_line_away`, `capsule-cli/tests/live_progress.rs::an_interrupt_ends_a_command_whose_output_nobody_reads`, `capsule-cli/tests/live_progress.rs::without_a_terminal_nothing_is_drawn_and_events_come_when_asked_for`. :rule[T4]: `capsule-cli/src/output/tests.rs::a_command_prints_through_this_module`. :rule[T5]: `capsule-cli/tests/run_log.rs::a_file_that_stays_behind_is_in_the_report_and_no_warning_is_shown`, `capsule-library/src/lifecycle/import/tests.rs::the_end_of_a_long_exporter_caption_is_told_as_left_out`. :rule[T6]: `capsule-cli/src/crash/tests.rs::a_crash_is_one_sentence_without_the_text_of_the_panic`, `capsule-cli/src/crash/tests.rs::a_panic_that_was_caught_is_told_at_the_end_of_the_run`.
- Not tested: that no secret is logged by a path these tests do not take, and the folder on macOS.

## Gaps

Commands and actions of the desktop app that show no progress yet [#2125](https://github.com/Capsulsaurus/Capsule/issues/2125), the Android and Apple apps [#2116](https://github.com/Capsulsaurus/Capsule/issues/2116), commands that print by themselves [#2115](https://github.com/Capsulsaurus/Capsule/issues/2115), facts that only the log has and crashes without a word [#2129](https://github.com/Capsulsaurus/Capsule/issues/2129).
