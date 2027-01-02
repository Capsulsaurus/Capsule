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
mise run install-desktop
```

It writes three files under `~/.local`: `bin/capsule-desktop`,
`share/applications/com.justin13888.capsule.desktop` and
`share/icons/hicolor/scalable/apps/com.justin13888.capsule.svg`.

`~/.local/bin` is on Fedora's default `PATH`. A desktop that was running may show the icon only after
the next login. To remove the app, delete the three files.

## Run it

`capsule-desktop` shows the libraries that were opened before, and asks for a folder for another one.
`capsule-desktop FOLDER` opens the library in it, and each further folder gets a window of its own. Each start writes a log file under
`~/.local/state/capsule/logs/desktop`, and what `RUST_LOG` asks for goes to stderr too when it is set.

The list beside the grid has all photos, the albums and the months. Photos and videos that do not say when
they were taken are at its end, under `Unknown Date`, and at the end of each list. There is also a search field that reads what
`capsule search` does. Press Enter in it to search. Enter or a double click on a photo shows it on its
own:

| Key                | What it does                                     |
| ------------------ | ------------------------------------------------ |
| Right, Left        | The next photo, the previous one                 |
| `Ctrl+1`, `Ctrl+0` | Every pixel of the original, the whole photo     |
| `+`, `-`           | A step closer, a step farther                    |
| `O`                | The video, in the system's default player        |
| `I`                | Show or hide the details                         |
| Escape             | Back to the grid                                 |

The mouse wheel zooms around the pointer. So do a pinch and, on a touchpad, two fingers with Ctrl held down. A double
click goes to every pixel of the original and back. Drag a photo that is larger than the window, or move it with two
fingers. Swipe to the side for the next photo while this one is shown whole.

Escape goes back one level everywhere, as the button at the top left does: also from a search, from the
rejects, and from several selected photos to one. `Details` shows the date and where that is from, the
camera, the lens and the exposure, the place, the file and the album. `capsule show` tells more.

Photos are culled in the grid and one at a time, with the same keys. `Ctrl+?` lists them all:

| Key              | What it does                                                  |
| ---------------- | ------------------------------------------------------------- |
| `P`, `X`, `U`    | Pick, reject, take the flag away, and go on                   |
| `1` to `5`, `0`  | Give stars, take them away, and go on                         |
| `E`, `C`         | Show the versions of a photo (a RAW and its JPEG), hide them  |
| `Ctrl+Z`         | Take back the last flag or stars, and return to the photo     |
| `Ctrl+Backspace` | Show the rejects, and from there move them to the trash       |

In the grid, a flag or stars go to everything that is selected (`Shift` or `Ctrl` with a click or an
arrow, or `Ctrl+A`). A flag on a closed stack goes to all of its photos, and stars go to its cover.
Filter, above the grid, leaves the photos with a flag, with stars or of a type, within the album,
month or search that is shown. `Review Rejects` shows the rejects of the list on a page of their own. Nothing
goes to the trash before `Move to Trash` there. What was swept to the trash is brought back with
`capsule trash restore`.

## Missing previews

A photo without a stored picture is decoded from its original, which takes a moment each time. So the app makes the missing
thumbnails and previews once the library is open, as `capsule library previews` does. How far it is stands below the lists, with
a button that stops it. An import goes first. Where nothing on the computer reads a phone's HEIC photos, the app says what is
missing and how to get it.

## Close the library

One program at a time can have a library open. `Close Library`, above the grid and in the menu, or
`Ctrl+W` closes it and leaves the window open, so that the command line can use the library. Closing the
window closes the library too. A command that finds the library in use says which program has it.

`Only on this computer`, below the grid, means that the library has no account on a server. For a linked
library the app does not say yet which photos are only here.

## Remember a library

`Remember on This Computer`, where the passphrase is asked for, keeps what opens the library in the key
store of the desktop, such as GNOME Keyring. The library then opens without the passphrase, in the app and
for the command line. Any program you run on this computer, and anyone who can sign in as you, could
then open it too. `Forget on This Computer`, in the menu, ends that. Where no key store answers, the app
does not offer it.

The passphrase is asked for only when the key store has answered and nothing in it opens the library. When
that takes longer than half a second, the app says what it waits for. `Enter Passphrase Instead` and `Back`
end the wait. A library that does not open for another reason, such as another program that has it open, says so
on the first page.

## Open a library again

The first page lists the libraries that were opened before, the last one first. A click opens one. One that is
not in its folder now stays in the list and says so, and another library in its place is not opened. `Open the Last
Library at Start` is off until you turn it on, and does not apply when a folder is given. Together with
`Remember on This Computer`, the app then starts in the library without a question.

The list is `recent-libraries.json` in the data folder of the command line, `~/.local/share/capsulecli` on Fedora. Only
your user can read it. It has the folder and the id of each library. `Clear List` empties it, and turning off
`List Opened Libraries` clears it and keeps none. `capsule library recent` shows and changes the same list.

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

Both say from the start what they do: they list the folders, read the files and their dates, and an import
then copies them. While the folders are listed, the number of files so far is shown, since nobody knows
yet how many there are. Then a bar shows the files and the amount of data that are done, with the
speed, the time left and the current file. `Stop Checking` leads back to the choice at once. Folders that
are being listed are listed to the end first, unseen.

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
