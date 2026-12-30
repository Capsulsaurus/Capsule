# capsule-desktop

The Linux app, on GTK 4 and libadwaita. It creates, opens and unlocks a library on this computer's
disk, imports folders into it, shows its photos in a grid and one at a time, marks which to keep, opens a video in the system's
player, and links the library to a new account on a server. What it may do and why it exists is in
[Clients](../capsule-docs/src/content/docs/design/clients.md#the-linux-app).

The widgets are behind the `gtk` feature, which is off by default. Without it the crate is a library
that needs no system package, so `cargo build --workspace` works anywhere.

## Build it on Fedora

```bash
sudo dnf install gcc gcc-c++ cmake pkgconf-pkg-config gtk4-devel libadwaita-devel
mise run build-desktop
target/debug/capsule-desktop
```

GTK 4.14 and libadwaita 1.5 are the oldest that work. On Ubuntu 24.04 or later the packages are
`libgtk-4-dev`, `libadwaita-1-dev` and, for the tests, `libgtk-4-bin`.

`mise run test-desktop` runs the tests, with the window on a display that is not a screen. What a
screen reader is told is tested in a run of its own, `tests/accessibility.rs`, with `GTK_A11Y=test`.
`mise run lint-check-desktop` and `mise run doc-check-desktop` are the other gates of CI's `desktop`
job.

## Install it on Fedora

There is no package yet. This installs a release build for the current user:

```bash
cargo install --locked --path capsule-desktop --features gtk --root ~/.local
install -Dm644 -t ~/.local/share/applications capsule-desktop/data/com.justin13888.capsule.desktop
install -Dm644 -t ~/.local/share/icons/hicolor/scalable/apps capsule-desktop/data/com.justin13888.capsule.svg
```

`~/.local/bin` is on Fedora's default `PATH`. A desktop that was running may show the icon only after
the next login. To remove the app, delete the three files.

## Run it

`capsule-desktop` asks for a folder. `capsule-desktop FOLDER` opens the library in it, and each
further folder gets a window of its own. The log goes to stderr: warnings in a release build, and
what `RUST_LOG` asks for when it is set.

The list beside the grid has all photos, the albums and the months, and a search field that reads what
`capsule search` does. Press Enter in it to search. Enter or a double click on a photo shows it on its
own:

| Key                | What it does                                     |
| ------------------ | ------------------------------------------------ |
| Right, Left        | The next photo, the previous one                 |
| `Ctrl+1`, `Ctrl+0` | Every pixel of the original, the whole photo     |
| `+`, `-`           | Closer, up to four screen pixels to one, farther |
| `O`                | The video, in the system's default player        |
| Escape             | Back to the grid                                 |

Photos are culled in the grid and one at a time, with the same keys. `Ctrl+?` lists them all:

| Key              | What it does                                                  |
| ---------------- | ------------------------------------------------------------- |
| `P`, `X`, `U`    | Pick, reject, take the flag away, and go on                   |
| `1` to `5`, `0`  | Give stars, take them away, and go on                         |
| `E`, `C`         | Open the stack, close it                                      |
| `Ctrl+Z`         | Take back the last flag or stars, and return to the photo     |
| `Ctrl+Backspace` | List the rejects, and from that list move them to the trash   |

In the grid, a flag or stars go to everything that is selected (`Shift` or `Ctrl` with a click or an
arrow, or `Ctrl+A`). A flag on a closed stack goes to all of its photos, and stars go to its cover.
Filter, above the grid, leaves the photos with a flag, with stars or of a type, within the album,
month or search that is shown. What was swept to the trash is brought back with
`capsule trash restore`.

## Import folders

`Import…`, below the lists, asks for folders, on a mounted network share too, and imports them as
`capsule import` does. Folders can become albums (`--folders-as-albums`), all that is new can get a flag
(`--flag`), and files or folders can be left out by a pattern (`--exclude`). `Check First` is
`--dry-run`: it shows what would be imported by type, by folder and by album, with a button beside each
type and folder that leaves it out. A folder is counted with its subfolders, which are left out with
it. Both lists show the 100 largest and say how many more there are: leave a smaller one out by typing
its pattern. Files without an extension have no button, because no pattern matches them alone. The
check reads every file, so it can take as long as the import. The check and the report of the import say
how many files have no date of their own and get that of the file, or the time of the import.

Photos can be looked through and culled while an import runs. `Show New Photos` adds what came in to the
list that is shown. A stopped import, and one whose source went away, can be continued: files that were
imported before are not read again.

## Edit in another program

`Edit in Another Program…`, below `Import…`, sends photos to a folder and collects what another program made
there, as `capsule edit-folder` does. It sends the photos that are selected, or all that the list shows under
its filter, such as the picks. `Check` shows which file would go to which photo and takes nothing, and
`Collect Edits` takes them. Each result is stacked with its photo, once `Show New Photos` adds it to the list.
Files that match no photo, and those that could not be copied or read, are listed with the reason. A run can
be stopped and repeated.

`Show Photos Still Out` lists the photos that have no result yet. The folder is remembered for each library,
in `edit-folders.json` in the settings folder of the command line.

## Videos, places and servers

`O` opens the selected video from the grid too. The player gets a copy, so nothing it does reaches the
original. On Btrfs, Fedora's default, the copy is there at once and takes no space. On ext4 a large
video takes as long as copying it, and needs as much free space. The copy goes when the next video is
opened or the library is closed, so save what you make of it in another folder than the one it is in.
A video that came through an upload link is not opened.

A search for the name of a place finds the photos whose places the library has named already
(`capsule places names`). The app opens no place data of its own.

How far the link of a library to a server got, and its session, are in the `accounts` folder of the
CLI's configuration, `~/.config/capsulecli/accounts` on Fedora. The CLI signs in for itself. For a
server behind a private CA, set `CAPSULE_CA_FILE` to the PEM file as for the CLI.
