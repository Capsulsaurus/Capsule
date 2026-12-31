---
title: CLI
description: What the capsule command line is for, how to install it, and what its terminal UI looks like
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:d4b142f50e105733d12b3faee3518357c58565f1bbcc5e3c749d17a422fc9de6
---

`capsule` is the command line for a Capsule library. It performs the whole
data plane end to end: it scans and imports files, seals them locally, opens upload sessions,
drains the sync feed and rebuilds an index from what is on disk. That is why the examples in this
documentation are commands rather than HTTP requests. The server never sees a key, so a request
transcript would show ciphertext going in and coming out; a transcript of `capsule` shows the
operation.

[](/reference/cli/commands/) lists every command, argument and option, generated from the `clap`
definitions the binary parses with and verified in CI.

## Install

<!-- pre-release-only -->

There is no stable release yet. An alpha for Linux, for use without a server, is installed as
[](/guides/local-library/) says. From a checkout, `cargo run -p capsule-cli --` runs the binary
against the working tree and `mise run install-cli` installs it.

## Documentation for your version

`capsule docs` prints the address of the documentation for the version you run; `--json` prints the
version and the address as one document. It contacts nothing.

## The two things it holds

A `capsule` invocation reads at most two pieces of durable state.

- **A library:** a directory named by `--library`, holding the original files and their sidecar
  metadata in plaintext, and a SQLite index migrated forward in place. `capsule library rebuild` repairs
  it from the sidecars, which restores the asset facts and stacks but not index-only state such as cache
  bookkeeping. Every offline command operates on one.
- **A session:** the token pair `capsule auth login` persists, owner-readable, under the user's
  configuration directory. Every networked command reads it, and `capsule reset` removes it.

A command that unseals a library asks for its passphrase, or reads it as one line from stdin with
`--passphrase-stdin`; [](/reference/cli/commands/) shows which commands take it. A library that was
never opened has no passphrase yet: the first such command has you choose one and type it twice. `capsule library info`,
`capsule library rebuild` and `capsule library repair-config` read nothing sealed and need none.

## In a script

Every command runs without a terminal. A secret comes from stdin, one line for each `--…-stdin` flag in
the order the command's help gives. A command that asks before it goes on takes `--yes`, and without it
or a terminal it stops before it changes anything.

Every command has `--json`. It then prints one JSON object on stdout; progress goes to stderr. A command
that talks with its caller (`capsule device add` and `join`, `capsule auth escrow`,
`capsule auth two-factor enable`) prints one object per line instead, each named by its `event`, and reads
the answer from stdin.

Each object has a `schema` number, 1 today, the same for every command. A new member does not change it, so
ignore members you do not know. Removing one, renaming one or changing what one means raises it.

A failure prints its sentence on stderr. With `--json` the last line of stderr is an object instead, and
a command that did part of its work has printed its document before:

```json
{
    "error": {
        "code": null,
        "exit_status": 5,
        "kind": "not_authenticated",
        "log": "/home/ada/.local/state/capsule/logs/cli/2026-12/cli-20261230T101530Z-019b6e5a-6c1e-7d3a-9a40-3f1c2b7d8e90.jsonl",
        "message": "Not authenticated. Run 'capsule auth login' first."
    },
    "schema": 1
}
```

`log` is the file with the log of that run ([](/guides/troubleshooting/#logs)). It is missing when the command line was wrong or the
file could not be written.

An import, its dry run, `library check`, `library rebuild` and `library previews` take `--progress json`. Then stderr has
a line such as this every second and when a new `phase` is seen, beside any warnings:

```json
{
    "bytes_per_second": 268435456,
    "current": "/photos/2024/IMG_0042.HEIC",
    "done": { "bytes": 2684354560, "files": 1297 },
    "event": "progress",
    "phase": "checking",
    "seconds_left": 30,
    "total": { "bytes": 10737418240, "files": 5188 }
}
```

A phase that ends within a tenth of a second may have no line, and the last line of a phase may come before it is complete: that a run ended, its report and its exit status say. `total` is null while the files are still being listed, and the speed and the time left until they can be told. `bytes` is 0 in a total that has no size. A new phase may be added within this `schema`. `export --progress json` prints the events of the export
instead ([](/design/export/)).

Some failures add `details`, an object with what the message says as fields. When a path given to
`capsule import` is wrong, `details.paths` has each such path with what it was taken as (`given_as`:
`source` or `library`), what is wrong (`problem`) and why (`reason`), beside all `sources`, the `library`
and the `next_step`.

`code` is the server's stable code when it gave one. `kind` and the exit status say what to do next. The
list is closed for this `schema`:

| Exit status | `kind`              | Meaning                                                                        |
| ----------- | ------------------- | ------------------------------------------------------------------------------ |
| 1           | `failed`            | A failure with no class of its own                                             |
| 1           | `findings`          | A check found something to act on                                              |
| 2           | `usage`             | The command was given wrongly, and nothing was done                            |
| 3           | `unchecked`         | Nothing was found, but a check could not run                                   |
| 4           | `refused`           | The server answered and refused                                                |
| 5           | `not_authenticated` | There is no session, or it has ended                                           |
| 6           | `integrity`         | Bytes, a signature or a history did not verify                                 |
| 7           | `unreachable`       | The server or camera was not reached or unable to answer; try again later      |
| 8           | `partial`           | The command ran to its end and part of it failed; the document names the parts |
| 9           | `attention`         | The command did its work, and something needs your attention                   |

A run is `partial` when something it was asked to do was not done: a file a camera would not hand over,
an original that could not be read, an upload the server refused, a source that `import --move --push`
kept because the server does not hold it yet, a file that `import` could not put with the photo it belongs to and that is shown by itself (`not_joined`), a file that `import` left because it is an empty photo or video, or has only zero bytes (`empty`), a file whose photo the library has lost and could not take back from it (`original_lost`), a file that `import --relocate` could not move, one that a cut `import --relocate` left in the library, or an original that `import --stream` could not release.
Without `--push`, `--move` asks no server, so it keeps every source and exits 0. What a command leaves alone on
purpose, such as a duplicate, is in its document and is no failure. An import that stopped early is
`partial` too. Its document says why under `stopped`, whose `kind` is `cancelled` after a Ctrl-C,
`source_gone` when the source went away or its disk failed, with a file at or near which it went away under `file`, `no_space` when the library's volume is
full and `library_gone` when the library can no longer be read or written, and counts the files left under `not_reached`; with `--stream` the reason is under `paused`. An export or import
that a second Ctrl-C cuts off before it can stop is also `partial`, without its document; its message
says how to go on with it.

`capsule import` without `--provider` exits 2 and imports nothing when a source holds a Google Takeout export.
The message names its folders. `--as-files` reads them as ordinary files.

A command that sends files waits when the server cannot take them for now, for example because its disk
is full or it limits requests. It says so on stderr as the wait begins, with the server, the reason and
the time the wait ends, and then goes on by itself. The document of `capsule push` adds the waits up by
reason under `server_waits`.

`capsule status --library PATH` is the command to run from a timer. It exits 9 when changes have waited
two weeks for a sync, a check of the recovery secret is due, storage fills up, something is in
quarantine, or a guest's file waits. Under `alerts.unchecked` it names what it could not check, for
example because no library was named, no `capsule sync` has ended on this device yet, or the server did
not answer.

`capsule doctor --library PATH` goes further: it looks for damage and for what a sync left unsettled,
and names the command that resolves each finding. It exits 1 on a finding, and 3 when nothing was
found but a check could not run or its `--budget` was spent.

`capsule trash list`, `restore` and `empty` work on a library that has no server. `empty` deletes for
good, so it asks first: where there is no terminal to ask at it exits 2 and deletes nothing, unless
`--yes` is given. It exits 8 when an asset could not be deleted. One whose files cannot be read is left
whole, and `list` shows it without a size. One that a newer version of Capsule wrote is kept, which is
no failure.

`capsule imports` answers from the record the library keeps of its imports. `find` and `paths` exit 0
with an empty list when there is nothing, and `show` exits 2 when there is no such run. `list`, `find` and
`paths` exit 8 when the record of a run could not be read, because what they print may be incomplete.

`capsule imports report` prints the report that an import kept, of the last run or of the one named, and
exits 2 when there is none.

`capsule --version` prints the version and the source commit it was built from.

## Bare `capsule`

With no command while stdin and stdout are both terminals, `capsule` opens a full-screen TUI
(`q` or Ctrl-C leaves it, `?` lists its keys); anywhere else it prints the help on stderr and exits 2.

<!-- screenshots:start -->
<!-- Generated by `mise run screenshot-cli` (xtask screenshot-tui); do not edit by hand. -->

Captured from commit [`2fafb7100132`](https://github.com/Capsulsaurus/Capsule/tree/2fafb71001321b2cc2ea8870e2a91e9afc392efc).

<figure>
  <img src="/images/cli/home.svg" alt="The Capsule TUI home screen listing the screens it leads to, with the session signed out." width="924" />
  <figcaption>The home screen, signed out: every other screen is one key away.</figcaption>
</figure>

<figure>
  <img src="/images/cli/help.svg" alt="The TUI help screen listing every key binding and the screen it applies to." width="924" />
  <figcaption>The key bindings, drawn from the same table the keys are read with.</figcaption>
</figure>

<figure>
  <img src="/images/cli/library.svg" alt="The library browser: a timeline of photos on the left, the selected photo&#39;s metadata and signed history on the right." width="924" />
  <figcaption>The library browser on its timeline, with the selected asset's metadata and provenance history.</figcaption>
</figure>

<figure>
  <img src="/images/cli/labels.svg" alt="The label editor listing an asset&#39;s labels and regions beside a half-block preview with the regions outlined." width="924" />
  <figcaption>The label editor: the asset's labels and labelled regions, drawn over its preview in half blocks.</figcaption>
</figure>

<figure>
  <img src="/images/cli/import.svg" alt="The import screen after a run over two sources, with its counts and the one file that failed." width="924" />
  <figcaption>An import run over two sources: what was imported, what the library already held, and what failed.</figcaption>
</figure>

<figure>
  <img src="/images/cli/sync.svg" alt="The sync screen after a run, saying how many changes it read across how many albums and how many photos came into the library." width="924" />
  <figcaption>A sync that brought another device's photos into the library.</figcaption>
</figure>

<figure>
  <img src="/images/cli/transfers.svg" alt="The transfer screen showing per-blob chunk grids, throughput, a checksum-refused chunk and a verified upload." width="924" />
  <figcaption>Uploads and a fetch in real time: each blob's chunks, a refused chunk resent, and custody receipts.</figcaption>
</figure>

<figure>
  <img src="/images/cli/share.svg" alt="The share-links screen showing a newly issued link&#39;s URL, expiry and revocation id." width="924" />
  <figcaption>A passphrase-protected share link issued over an album, with the id that revokes it.</figcaption>
</figure>

<!-- screenshots:end -->
