---
paths:
  - "capsule-cli/**"
---

# capsule-cli

## Rules

- This is the reference client (see the root `AGENTS.md` Workflow section). A new command has `--json`, distinguishes its failures, and runs without a terminal: secrets come from stdin and confirmations have a flag. Commands that do not are tracked as issues. Strings are inline English; see [i18n.md](i18n.md) for the `error.*` codes.
- `capsule-cli/cli-surface.json` is generated from the clap definitions: regenerate with `mise run cli-surface`, checked by `cli-surface-check`.

## Docs

Follow:

- The pages `mise run docs-for -- <changed files>` prints. It reads each page's `governs` list, so nothing here repeats it.
- [Testing](../../capsule-docs/src/content/docs/development/testing.md) — the CLI/TUI test plan, including `tests/json_contract.rs` and `src/tui/`.

Keep current:

- `capsule-cli/cli-surface.json` (`mise run cli-surface`) and the hand-written [CLI reference overview](../../capsule-docs/src/content/docs/reference/cli.md).
- [Getting started](../../capsule-docs/src/content/docs/guides/getting-started.md) and the [User guide](../../capsule-docs/src/content/docs/guides/user-guide.md) — any command or output a user follows.
- [Google Photos migration guide](../../capsule-docs/src/content/docs/guides/google-photos-migration.md) — the takeout import command (`tests/takeout_import.rs`).
- [Troubleshooting](../../capsule-docs/src/content/docs/guides/troubleshooting.md) — the log files and the filter (`run_log.rs`, `capsule-app/src/logging.rs`), `capsule status`, and the recovery commands it names (`push`, `verify`, `repair`, `trash restore`).
