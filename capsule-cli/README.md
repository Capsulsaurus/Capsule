# capsule-cli

`capsule`, the reference client: a scriptable command line and, on a terminal, a full-screen TUI. A feature lands here
first, except the cull screen, which is the Linux app's alone. It is English only.

- On a terminal, `capsule` alone opens the TUI. Everything else is a subcommand.
- Local state is the library (owned by `capsule-library`) plus the CLI's own SQLite store and session file.
- Every network call goes through `capsule-sdk`.

`cargo run -p capsule-cli -- --help` lists the commands, and the
[user guide](../capsule-docs/src/content/docs/guides/user-guide.md) covers the common ones.

Building needs cmake and a C++17 compiler for libjxl. `cargo nextest run -p capsule-cli` runs the tests, which spawn the
real binary. After a change to the command tree, `mise run cli-surface` regenerates `cli-surface.json`.
