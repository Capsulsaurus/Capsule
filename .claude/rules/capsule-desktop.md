---
paths:
  - "capsule-desktop/**"
---

# capsule-desktop

## Rules

- What decides anything is in a module beside `window.rs` or in `capsule-app`, builds without the `gtk` feature, and has unit tests. `window.rs` and the modules under it draw it. GTK and libadwaita are named only behind that feature.
- The disk and the passphrase derivation never run on the thread that draws: use `off_thread`. A closure of a widget holds the window weakly, or the window and the open library never go away.
- A new screen is walked in `tests/smoke.rs`, by what is written on it. The workspace gates do not build the widgets, so run `mise run lint-check-desktop`, `test-desktop` and `doc-check-desktop`.
- A control has a role and a name for a screen reader, and is in a table of `tests/accessibility.rs`, which is compared as a whole.
- Every string is a catalog key, read through `Strings`; see [i18n.md](i18n.md). No guard scans this crate for literals.
- A folder's or a file's name goes into a label as text, never as markup.
- A picture is asked of `Pictures` and drawn when it comes: it is decoded on its threads, within its cache. Whatever holds the session has to let it go when the window closes.
- GTK is given no encoded photo and no video ([Clients, G3 and G4](../../capsule-docs/src/content/docs/design/clients.md#the-linux-app)).

## Docs

Follow:

- The pages `mise run docs-for -- <changed files>` prints. It reads each page's `governs` list, so nothing here repeats it.

Keep current:

- [`capsule-desktop/README.md`](../../capsule-desktop/README.md) — how to build and install the app, when a system library, its oldest version or an installed file changes.
