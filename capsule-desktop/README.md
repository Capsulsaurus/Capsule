# capsule-desktop

The Linux app, on GTK 4 and libadwaita. It creates, opens and unlocks a library on this computer's
disk, and links it to a new account on a server. What it may do and why it exists is in
[Clients](../capsule-docs/src/content/docs/design/clients.md#the-linux-app).

The widgets are behind the `gtk` feature, which is off by default. Without it the crate is a library
that needs no system package, so `cargo build --workspace` works anywhere.

## Build it on Fedora

```bash
sudo dnf install gcc gcc-c++ cmake pkgconf-pkg-config gtk4-devel libadwaita-devel
mise run build-desktop
target/debug/capsule-desktop
```

GTK 4.10 and libadwaita 1.4 are the oldest that work. On Ubuntu 24.04 or later the packages are
`libgtk-4-dev`, `libadwaita-1-dev` and, for the tests, `libgtk-4-bin`.

`mise run test-desktop` runs the tests, with the window on a display that is not a screen.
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

How far the link of a library to a server got, and its session, are in the `accounts` folder of the
CLI's configuration, `~/.config/capsulecli/accounts` on Fedora. The CLI signs in for itself. For a
server behind a private CA, set `CAPSULE_CA_FILE` to the PEM file as for the CLI.
