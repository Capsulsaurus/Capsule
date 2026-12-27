# ADR-0058 — A Linux app on GTK 4 carries the cull screen, and links GTK under the LGPL

- **Status:** accepted
- **Date:** 2026-12-27
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Clients — The Linux App](../capsule-docs/src/content/docs/design/clients.md#the-linux-app),
  [Licensing — Linkage](../capsule-docs/src/content/docs/design/licensing.md#linkage)
- **Issues:** #1909, #1882

## Context

The first real use of Capsule is a local one: import a large collection on a Linux workstation, choose what to keep,
and edit some of it. The plan had a cull screen in the TUI (#1882). A terminal draws photos only where it has a
graphics protocol, and few do it well.

Linux apps were deferred, behind macOS, iOS and Android. [ADR-0013](0013-clients-are-native-not-compose-multiplatform.md)
left their toolkit open. The licence policy refused every LGPL component, and the native toolkit of a GNOME desktop is
LGPL.

## Decision

`capsule-desktop` is a Linux app in Rust on GTK 4 and libadwaita, and the cull screen is there and not in the TUI. It
is built now, ahead of the other apps. It links GTK, libadwaita and what they load as shared libraries of the user's
system. That is the one LGPL exception, and it covers this app alone. Every flow of the app is also a CLI command,
except the cull screen. The core decodes what the app draws, and a video opens in the system's player.

## Considered and rejected

- **The cull screen in the TUI.** It works over SSH and needs no new licence, and it shows the pictures too poorly to
  judge them.
- **iced.** It is written in Rust under the MIT licence, so no exception would be needed. It draws its own widgets,
  which is the third house style the design language rules out.
- **Allowing `LGPL-*` in `deny.toml`.** The bindings are MIT, so GTK does not need it, and it would let an LGPL crate
  into the statically linked CLI and iOS library.
- **Shipping GTK with the app**, in an AppImage for example. Capsule would then distribute the libraries, and owe their
  source with every release.

## Consequences

- The licence check cannot see a system library behind an MIT binding. `deny.toml` therefore refuses the GTK 4 and
  libadwaita bindings to every crate but the app. The names it allows match nothing until the app exists, and
  `mise run deny-check` warns about that.
- GTK loads the system's image and media libraries. The app must not hand it an encoded photo, or a hostile file would
  meet codecs that the core does not control.
- HEIC photos cannot be seen in the app until rawshift decodes them.
- GTK has assertions for accessibility and no audit. The culling rule that asks for an audit is met by tests on Linux.
- The app has to be built where GTK 4 and libadwaita are installed. Other builds of the workspace must not need them.
