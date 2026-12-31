---
title: Troubleshooting
description: Collect the version and logs a report needs, and fix the common problems with a Capsule server, an import or a library.
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:96d4f3dff41c6b382667eff788c1a8752ac2f14bf619406bc704ef2498e535ef
---

Start here when something goes wrong. If nothing below fixes it, [](/support/) says where to ask,
and the diagnostics in the first section are what a bug report needs.

## Collect diagnostics

### Version

<!-- pre-release-only -->

There is no stable release, and the version number does not tell builds apart, those of an alpha
included. So report the commit too: `capsule --version` prints it after the `+`.
`capsule-server --version` prints only the crate version, which every build shares, so for the server
give the output of `git rev-parse --short HEAD` in the checkout it was built from.

### Logs

Each run of `capsule`, and each start of the Linux app, writes a log file of its own. A command that fails
prints the path of its file last. All of them are kept for a year, so the log of an import from last spring
is still there:

```sh
ls ~/.local/state/capsule/logs/cli        # the commands
ls ~/.local/state/capsule/logs/tui        # the screens of a bare `capsule`
ls ~/.local/state/capsule/logs/desktop    # the Linux app
```

On macOS they are in `~/Library/Logs/Capsule`. `capsule status` prints the folder as its Log Directory. A
name has the start time, in UTC, and there is a folder for each month. Each line is a JSON object, which `jq` reads. This prints what went wrong in one run:

```sh
jq 'select(.level == "WARN" or .level == "ERROR")' ~/.local/state/capsule/logs/cli/2026-12/cli-20261230T101530Z-*.jsonl
```

And this finds the runs that had trouble with one photo. `capsule imports find` says which run imported it.

```sh
grep -rl 'IMG_2041' ~/.local/state/capsule/logs/cli
```

- The terminal shows what a command says, and no log. `--verbose` shows the log on stderr as well.
- The file always has the main steps, a few kilobytes for an import of any size. `RUST_LOG=debug` in front
  of a command adds each small one, and shows them on stderr too. Use it when you reproduce a problem. It
  takes about 6 KB for each photo that is imported, which is 2 GB for 300,000. Use `RUST_LOG=trace` only
  when asked.
- "This run writes no log" and "The log of this run is incomplete" mean that the folder could not be
  written to, or that its disk is full. The command does its work all the same.
- "Capsule stopped because of a fault of its own" is a bug and not your mistake. Please report it with the
  log. "Capsule had a fault of its own, and went on" is one too: the rest of the work was done.
- You can delete any of these files: no client reads them. `capsule reset` leaves them.
- The server logs to **stderr**, at `info` in a release build and at `debug` in a debug build.
  `LOG_FORMAT` sets its format: `pretty` by default in debug builds, `json` in release builds
  ([](/development/local-development/#logs)).
- `--json` output is the most precise record of what a command did, because it reports each asset's
  outcome. Attach it when a command reports failures. The exit status and the last line of stderr
  say what kind of failure it was ([](/reference/cli/#in-a-script)).

`capsule status --library ~/Photos.capsule` says whether anything needs you: a sync that is overdue, a
check of your recovery secret, storage that is filling up, a quarantine, or files that guests sent. It
names the command that settles each one.

A transfer that says `Waiting for` a server is not stuck. The server answered that it cannot take
files for now, the line says why and until when, and the transfer goes on by itself.

`capsule diagnostics --ask-server` prints what the client sees of your connection, which uploads wait on
it and why, and which protocol versions your server takes. In the TUI, F12 shows the same page live. It
names your server and no photo.

**Redact before you share.** A log has the paths and names of your files, the ids of your photos and the
address of your server. It has no key, passphrase, token or caption. Remove server addresses and personal
file paths, and look for passphrases, recovery secrets, tokens and keys in what you copied from the
terminal. Never paste a library passphrase or a recovery secret anywhere, including a private report.

## The server

### It refuses to start

- **Exit status 2, naming variables.** A durable server needs `DATABASE_URL`, `BLOB_ROOT`,
  `JWT_ED25519_DER`, `ATTESTATION_KEY_SEED`, `ACCOUNT_SECRET_KEY` and `QUOTA_HARD_LIMIT`, and names every missing one at once. See
  [](/guides/self-hosting/#configure).
- **The database schema is older than the binary.** `serve` never migrates. Run
  `capsule-server-migration up` on every upgrade, before `serve`
  ([](/guides/self-hosting/#migrate-then-start)).
- **Another process owns the blob root.** One `serve` runs per blob directory, and
  `rebuild --apply` counts as one. Stop the other process. The lock ends with the process that held
  it, so there is no file to delete.
- **The filesystem is refused.** The directory is on a kind of filesystem that breaks renames, flushes
  or locks. Move it to one of the supported ones ([](/guides/self-hosting/#blob-directory)).
- **The clock is behind what was recorded.** The message names the clock and the newest recorded
  instant. Correct the clock. If it is right, an earlier wrong clock stamped the record: start once with
  `CLOCK_ACKNOWLEDGE_RECORDED` set to exactly the recorded instant, then remove it.
- **A trusted-proxy setting is refused.** `TRUSTED_PROXIES` refuses a `/0` network, and
  `TRUSTED_PROXY_HEADER` accepts only `x-forwarded-for` or `forwarded`.

A server that is running prints `listening on <url>` to stdout.

### Clients can't sign in or connect

- `capsule server-info` shows how the server signs people in: whether it has an identity provider
  and whether it refuses passwords. A password sign-in to a server with passwords disabled fails by
  design.
- **The CLI connects to `127.0.0.1`.** Set `CAPSULE_ENDPOINT` to your server's address
  ([](/guides/user-guide/#set-up)).
- **Receipts do not verify after the server changed its key.** `capsule server-keys --library PATH`
  lists the server's keys and which ones your library trusts. Compare the id of the new key with the
  one the operator gives you, and only then pass it to `--trust`.
- **The server asks for a recent sign-in.** Adding a device and replacing the recovery backup want a credential from the
  last five minutes. Run `capsule auth reauth`, or `capsule auth reauth --oidc` for single sign-on, then try again.
- **Single sign-on says the redirect is not allowed.** The server admits none until the operator sets
  `OIDC_ALLOW_LOOPBACK_REDIRECT` or `OIDC_REDIRECT_URL` ([](/guides/self-hosting/#single-sign-on)).
- **Too many attempts.** After several wrong passwords for one address, a device that has not signed in to it before
  waits before each new try, from one second up to 15 minutes, whoever typed them. A device that has signed in before
  does not wait, and no account is ever locked.
- Behind a reverse proxy, every client shares the proxy's limits on registration, share links and
  guest uploads, and on password sign-ins, until the proxy is named in `TRUSTED_PROXIES` or `TRUSTED_PROXY_HOPS`. Limits on
  single sign-on are for the whole server, and naming the proxy does not change them ([](/guides/self-hosting/#configure)).

### Every upload fails after a disk error

A log line at `ERROR` saying a flush of the blob root failed means the disk could not store what it
was given. The server then refuses new uploads (`503 error.upload.unavailable`) and keeps serving
reads until it restarts. Check the disk and the kernel log and replace the disk if it is failing,
then restart the server and run `capsule-server scrub`. Clients send the interrupted files again.

### Find out what is wrong with a server

`capsule-server doctor` runs every cheap check, changes nothing, and prints for each finding whether
it heals by itself, who has to act, and the command to run. Its codes are explained in the
[](/design/server/storage/failure-matrix/). Add `--deep` to read stored bytes back too.

### The index and the blob store disagree

`capsule-server scrub` is a read-only integrity check, and it exits non-zero on any finding. After
you restore a backup or lose the database, `capsule-server rebuild` compares the index with the
owner ledgers. It changes nothing until you stop `serve` and run `capsule-server rebuild --apply`
([](/guides/self-hosting/#maintenance)).

## Find out what is wrong with a library

`capsule doctor --library PATH` checks the library's files, its sync, its quarantine and the account,
repairs nothing, and prints the command that resolves each finding. With `--deep` it also hashes the
originals, up to `--budget` bytes. Exit status 3 means that nothing was found but not everything
could be checked.

## Imports and uploads

- **A `push` stopped partway.** Run it again. Uploads resume where they stopped, so re-running is
  always safe. `push` exits non-zero when any asset failed, and `--json` lists each asset's outcome
  ([](/guides/user-guide/#import-and-back-up)).
- **Keep your originals until custody is verified.** Don't delete a source file until `push`
  reports its asset verified, or use `import --move --push`, which deletes each source only after
  its asset is verified.
- **Every upload fails with `error.upload.device_not_authorized`.** The library was never tied to your
  account. `capsule auth escrow` does that ([](/guides/user-guide/#set-up)). A library that already holds
  photos needs an account that holds nothing yet: register one for it with `capsule auth register`.
- **A sync says that the recovery secret is about to change.** If you did not ask for that, someone has
  a copy of one of your devices. Run `capsule auth recovery --library PATH --cancel` with your
  current recovery secret, and set up a new account if you no longer have it.
- **A command says the server's list of your devices is older than one this library has seen.** Either the
  server was restored from an old backup, or it is showing you a device you removed. Ask who runs it. If it
  was restored, run `capsule push` from the library you used last.
- **Somebody's identity key changed since you compared their safety number.** They may have replaced their
  keys, or somebody may be between you. Ask them outside Capsule, and compare the new number
  ([](/guides/user-guide/#check-who-you-share-with)).
- **The server no longer has your recovery backup.** Sign in again, then run
  `capsule auth recovery --library PATH --restore`. It stores this library's copy.
- **A sync holds a photo as `not_admitted`.** A device you removed since signed it, and it came after the
  album had moved on to new keys. `capsule album late --library PATH` shows who signed it and when, and
  `--admit <asset-id>` lets it in.
- **A sync says it cannot tell which changes came late.** This library was recovered, and some of what an
  album held back then is gone for good. Nothing of yours is lost. An edit signed by a device you removed
  is not held for those earlier keys.
- **An album can be read and takes no edits.** Capsule does not trust the album's list of keys, and the log
  says why.
  - The list ends at an earlier epoch than this library has seen: the keys file was put back from an older
    copy. Run `capsule sync --library PATH`, and your account's own copy of the album's keys puts it right.
  - The list does not verify, or is signed under another key: the keys file was damaged or somebody replaced
    it, and no sync repairs that. Stop using this copy and keep it as it is. Set up a new library from your account on a device you trust
    ([](/guides/user-guide/#sync-another-machine)).
  - What this library remembers of its albums could not be read: `.library/albums.seen.cbor` is damaged, and
    every album is affected. If nobody else had access to the library, move that file out of it. The next
    command takes each album's list of keys as it finds it, so run `capsule sync --library PATH` after that.
- **A device was stolen or copied.** Run `capsule auth rotate-keys` on one you trust
  ([](/guides/user-guide/#sync-another-machine)). What the thief already has stays readable to the thief.
- **A Google Photos export looks incomplete.** Check that every part of the Takeout export was
  downloaded and extracted, and read what the importer cannot guarantee
  ([](/guides/google-photos-migration/#what-the-importer-cannot-guarantee)).
- **Capture times are wrong.** `capsule repair capture-time` reports every asset whose signed
  capture time disagrees with the original's EXIF, and `--apply` corrects them. Each correction is
  a permanent signed record, so run it without `--apply` first.

### HEIC photos have no pictures

A phone's HEIC photos are HEVC video frames, and Capsule has no decoder for those. On Linux it uses one of your system: the
graphics card's, or the library of FFmpeg 7, 8 or 9. Without one the originals are imported whole, and have no thumbnail and
no preview. Ask what is there:

```sh
capsule decoders              # says what it found, and where it looked
capsule decoders IMG_0001.HEIC   # also reads one photo, and needs no library
```

Run it where Capsule runs. **A toolbox or another container has libraries of its own**, so what is installed on the computer
does not count inside, and the other way round. The library is what counts, not the program: a single `ffmpeg` file that lists
an HEVC decoder is of no use here.

- **Fedora Workstation.** Fedora's own FFmpeg leaves HEVC out. Add [RPM Fusion](https://rpmfusion.org/Configuration), then
  its library:

  ```sh
  sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
  sudo dnf install libavcodec-freeworld
  ```

- **A Fedora toolbox**, on Silverblue too. Do the same inside the toolbox, and run Capsule there. Nothing needs a restart.
- **Fedora Silverblue, outside a toolbox.** The system is an image. `rpm-ostree install` adds the same two packages, and they
  count after a restart. Until then, run Capsule in a toolbox.
- **Debian 13, Ubuntu 25.10 and later, Arch.** The system's own FFmpeg has HEVC. Install the package `ffmpeg`.
- **Ubuntu 24.04** has FFmpeg 6, which is too old for Capsule. Run Capsule in a container of a newer system, or wait for
  [#2119](https://github.com/Capsulsaurus/Capsule/issues/2119). The photos themselves are imported safely meanwhile.
- **An FFmpeg in a folder of its own.** Set `CAPSULE_FFMPEG_DIR` to the folder that has its `libavcodec.so` and
  `libavutil.so`.

Then start the app again. It shows the photos and makes the missing pictures while you use it. Or make them with a command.
Nothing is imported again:

```sh
capsule library previews --library ~/Photos.capsule
```

Each photo is read in a process of its own. One that crashes the decoder, or that it does not finish in 30 seconds, stays
without a picture and is named. `CAPSULE_HEIC=off` keeps Capsule from using any decoder of the system.

## Check a library's integrity

If photos look missing or damaged, **stop and don't delete anything** while you find out:
deleting can remove the context you need to recover.

1. `capsule verify --library <path>` asks the server whether it durably holds each original.
   `--deep` has the server re-hash the stored bytes instead of only checking they are present, and
   `--signed` keeps the server's signed verdict in the library.
   If the server lost or damaged a photo this library still holds, `capsule push` uploads it again.
2. Trashed assets stay recoverable for their retention window:
   `capsule trash list --library <path>` shows them, and
   `capsule trash restore --library <path> --asset <id>` brings one back, with or without a server
   ([](/guides/user-guide/#delete-safely)).
3. If a command says that `.library/account.cbor` or `.library/albums.cbor` is missing, put that file back
   from a copy of the library ([](/guides/user-guide/#what-to-copy-elsewhere)). Nothing was changed, and Capsule makes no new one, because new keys
   can't open what is there. The photos in `media/` are ordinary files and stay readable without it.
   Without a backup, and with a server account, recover the account into a new library as step 7 says.
4. A photo that was renamed, moved or damaged in the library's folder can often be put back without a server:
   [](/guides/user-guide/#something-is-missing-or-renamed).
5. If a command says that `.library/config.cbor` is missing or damaged, run
   `capsule library repair-config <path> --name "Photos"`. That file holds only the library's name and two dates.
6. If a command says that the creation of the library was cut off, remove the folder it names and run
   `capsule library init` again. Nothing had been imported into it.
   If a command says that `.library/version.cbor` is missing, delete nothing: put that file back from a copy of the
   library. The photos in `media/` are ordinary files and stay readable without it.
7. A lost device or key has its own procedures: [](/design/backup-recovery/#recovery-paths).

If data is lost or corrupted, report it as a bug with the output of each step. Losing or
corrupting data is a defect, whatever its cause.

## Still stuck

[](/support/) lists where to ask a question and how to file a bug report that can be acted on.
