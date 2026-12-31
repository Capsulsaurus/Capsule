# Roadmap

The order Capsule ships in. Work is tracked in GitHub issues; this page holds only the order.

## Now: cryptography and storage

Capsule repeats one [cycle](https://capsule.justinchung.net/development/cycle/) on the core until it stops finding
anything:

1. **Refine** the design of a part, its threat model included.
2. **Build** it, with the tests that would fail if a rule were broken.
3. **Use and attack** the real CLI and server in the
   [sandbox](https://capsule.justinchung.net/development/sandbox/): ordinary tasks, faults, a hostile server.
4. **Upgrade** data written by the previous build, and prove that it opens or is refused without loss.

Everything runs on synthetic data, so it can be repeated as often as needed and risks nobody's photos.

## Alongside: a local library on Linux

A Linux app imports and culls a library on the local disk, with no server. It does not wait for the cycle, because it
changes a library only through the code the CLI uses. The order, and what must pass before a real photo goes in, are in
[#1873](https://github.com/Capsulsaurus/Capsule/issues/1873). Every flow of the app is a CLI command too, except the
cull screen itself.

**The one exception to synthetic data.** The gate for real photos is
[#687](https://github.com/Capsulsaurus/Capsule/issues/687). Before it is passed, real photos may be imported into a
library on the local disk, once the stored formats are approved
([#1919](https://github.com/Capsulsaurus/Capsule/issues/1919)) and while a checked copy of them, on another disk, stays
where Capsule never touches it until a server holds a verified copy. The exception covers no upload.
[The guide](https://capsule.justinchung.net/guides/local-library/) follows it.

## Then

1. **Core and server**: formats frozen, every path that could lose an original closed. Milestone
   [MVP: dogfood](https://github.com/Capsulsaurus/Capsule/milestone/2).
2. **CLI and TUI**: every flow complete, scriptable and robust. Same milestone; the gate is
   [#687](https://github.com/Capsulsaurus/Capsule/issues/687).
3. **macOS**, the first Apple app used daily on real data. Milestone
   [macOS dogfood](https://github.com/Capsulsaurus/Capsule/milestone/3).
4. **iOS and iPadOS**, then **Android**. Milestone
   [v1.0.0](https://github.com/Capsulsaurus/Capsule/milestone/1) and later.
5. **Web and tvOS** serve the core viewing and sharing scenarios only.

Image rendering and polish in the Apple and Android apps, and AI features, wait until the core has been through the
cycle. A change to stored or signed bytes (`format-break`), the wire contract or recovery always comes first, since it costs the most to
validate again.
