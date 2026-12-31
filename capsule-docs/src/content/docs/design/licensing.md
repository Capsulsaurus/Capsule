---
title: Licensing
description: Capsule's outbound licence, the inbound dependency-licence policy, and the linkage rules that keep both enforceable
audit: none
governs:
  - deny.toml
  - NOTICE
  - LICENSE
  - CLA.md
  - CCLA.md
  - .github/cla/signatures.md
  - .github/workflows/cla.yml
  - scripts/cla-check.sh
---

Capsule is AGPL software that its owner also wants to ship through app stores. Apple's terms add restrictions that the
AGPL does not let a distributor add. So the owner needs a right to ship that does not come from the AGPL: over their own
code by owning it, over contributions by an agreement, and over dependencies by their licences. This page fixes what
keeps that right, and is where a licence not yet permitted is argued for before `deny.toml` admits it.

This is the project's own reading and not legal advice. No court has ruled on the question below.

## Risk

A merged dependency bump could end app-store distribution without anyone noticing: one LGPL crate, statically linked
into a signed iOS binary that no user can relink. The same loss can arrive as a contribution without a relicensing grant, a
binding crate that is MIT itself and vendors a GPL library, or a model weight trained on non-commercial data. Each rule
below closes one of those doors.

## Outbound

### Does the AGPL forbid an app store?

| Store       | The conflict                                                                                              |
| ----------- | --------------------------------------------------------------------------------------------------------- |
| Apple       | Likely. The AGPL bars further restrictions, and Apple's terms impose some.                                |
| Google Play | None established. Its terms let a developer supply the licence, and Android also installs from elsewhere. |

Section 10 of the [AGPL](https://www.gnu.org/licenses/agpl-3.0.html) says: "You may not impose any further restrictions
on the exercise of the rights granted or affirmed under this License." Apple's side says otherwise in two places:

- The [Media Services Terms](https://www.apple.com/legal/internet-services/itunes/us/terms.html), which bind the user:
  "You may not transfer, redistribute or sublicense the Licensed Application except as expressly permitted in this
  Agreement". They make an exception for open-source components, and whether it reaches this sentence is unclear.
- The [minimum terms](https://www.apple.com/legal/internet-services/itunes/dev/minterms/) every custom licence must
  carry: it "must be limited to a non-transferable license to use the Licensed Application on any Apple-branded
  Products" the user owns or controls.

The Free Software Foundation read Apple's 2010 terms this way in
[its enforcement notice](https://www.fsf.org/blogs/licensing/more-about-the-app-store-gpl-enforcement), and said the
problem "would apply to all versions of the GNU GPL and AGPL". VLC left the store over it and
[came back under the MPL](https://images.videolan.org/press/ios2out.html). For Google, see the
[Play terms](https://play.google.com/intl/en_us/about/play-terms/index.html) and the
[distribution agreement](https://play.google.com/about/developer-distribution-agreement.html).

A copyright holder is not bound by the licence they give others. The conflict therefore stops someone who has only the
AGPL to rely on, and not the owner of the code. Apple asks a developer only to comply with the licences of what they ship
([program agreement](https://developer.apple.com/support/terms/apple-developer-program-license-agreement/), 3.3.4).

### How others do it

| Project   | Licence            | What lets it ship on the App Store                                                                                                     |
| --------- | ------------------ | -------------------------------------------------------------------------------------------------------------------------------------- |
| Signal    | AGPL-3.0           | [A contributor licence agreement](https://signal.org/cla/) (CLA)                                                                       |
| Element X | AGPL or commercial | [A CLA](https://element.io/blog/sustainable-licensing-at-element-with-agpl)                                                            |
| Mastodon  | GPL-3.0            | [A CLA](https://github.com/mastodon/mastodon-ios#license), and a second licence to Apple                                               |
| Nextcloud | GPL-3.0-or-later   | No CLA: [a published promise](https://raw.githubusercontent.com/nextcloud/ios/master/COPYING.iOS) not to enforce the conflicting terms |
| Immich    | AGPL-3.0           | Nothing found. It ships without a CLA                                                                                                  |

That an app is in the store shows that nobody objected, not that its licence was satisfied.

### Why a CLA

| Way                         | Lets the owner ship | Lets a fork ship | What it costs                                                                               |
| --------------------------- | ------------------- | ---------------- | ------------------------------------------------------------------------------------------- |
| CLA (chosen)                | Yes                 | No               | Contributors sign, and trust the owner with a right they do not get back                    |
| AGPL section 7 exception    | Yes                 | Yes              | Every contributor must grant it, and it cannot cover someone else's copyleft code           |
| Developer certificate (DCO) | No                  | No               | Nothing. It certifies where code came from and grants no right beyond the project's licence |
| A permissive licence        | Yes                 | Yes              | Anyone may run a closed Capsule server                                                      |

The CLA is a licence and not an assignment. A contributor keeps their copyright, and grants the right to distribute
their work under other terms, app-store terms included. In return every public source release that carries it stays
under an open-source licence ([CLA](https://github.com/Capsulsaurus/Capsule/blob/master/CLA.md), section 4). Versions
already released stay AGPL irrevocably.

**The CLA's text grants more than this page needs.** Sections 2 and 3 grant the licence "to Us and to recipients of software
distributed by Us". That wording comes from the Apache agreement, where it is harmless. Here it can be read as giving
every recipient of Capsule the contributed code on the CLA's terms, outside the AGPL. The code the owner wrote is not
affected. A lawyer should settle it before anyone else's contribution is merged ([#1719](https://github.com/Capsulsaurus/Capsule/issues/1719)).

**A fork has no app-store permission.** The owner's right does not pass on with the AGPL, so whoever ships a modified
Capsule on the App Store does it on their own reading of the question above.

:::rules[Outbound]{complete}

O1. The licence is `AGPL-3.0-only`, never `-or-later`. The root `[workspace.package]` states it once and every member
inherits it; `package.json` and the crates outside the workspace repeat it.

O2. Every line of Capsule is the owner's copyright or came with a grant that lets the owner relicense it. The owner is
Justin Chung. Contributors keep the copyright in what they contribute.

O3. Every contribution arrives under [`CLA.md`](https://github.com/Capsulsaurus/Capsule/blob/master/CLA.md) or
[`CCLA.md`](https://github.com/Capsulsaurus/Capsule/blob/master/CCLA.md), whose relicensing clause keeps the
app-store grant possible.

O4. The `CLA` check passes a pull request once `master` holds its author's signature: one dated line in the signature
file, added by a commit of the author's own that GitHub shows as verified and whose message agrees on the same date.
GitHub verifies whose key signed, never who is named as author, so the key must be the signer's own. GitHub's own key
counts only where the signer opened a pull request in this repository with that commit alone: GitHub signs what the web
editor commits, but also a squash that names the pull request's opener, whoever merged it and wrote the message.
Three records of one act are harder to dispute than one. The pull request that adds the signature, and nothing else, is
the only one that passes without it. The owner and the repository's own bots are exempt. Pull requests
land as merge commits, because a squash would replace the signer's commit.

O5. Every page of the web client links to its source, the guest pages included, because section 13 of the AGPL offers it
to every remote user. An operator who changes the client builds it with `PUBLIC_SOURCE_URL` naming their own tree.

:::

## Inbound

The allowlist has allowlist semantics: a licence not named is refused. It holds the attribution-only licences, plus
`MPL-2.0` (file-level copyleft) and `Apache-2.0 WITH LLVM-exception` (more permissive than Apache alone). The list
itself is `allow` in [`deny.toml`](https://github.com/Capsulsaurus/Capsule/blob/master/deny.toml), and is not repeated
here.

:::rules[Inbound]{complete}

I1. A dependency's licence is on the allowlist or has a named exception. Attribution is discharged by the root
`NOTICE`.

I2. For a multi-licensed crate Capsule elects a permitted arm. A disjunction with a forbidden arm is fine (`r-efi`,
elected MIT). A conjunction is not, unless its other arm is excepted below.

I3. `MPL-2.0` files are linked unmodified. Modifying one in-tree needs this page revisited first.

I4. An obligation beyond attribution needs a per-crate exception in `deny.toml` and a `NOTICE` entry, and must be
bounded and dischargeable.

I5. `GPL-*`, `LGPL-*` and `AGPL-*` never enter the dependency tree. This is Capsule's choice and no store's rule. They
are compatible with an AGPL project, but their authors gave the owner no right to ship under a store's terms. LGPL is
refused with them to be safe, since :rule[L2] could admit it on some targets. The exceptions are system
libraries of the Linux programs, which are no dependency of the tree (:rule[L5], :rule[L6]).

:::

The exceptions are these, and no others:

| Component               | Licence                                  | Why it is bounded                                                                                                                                                         |
| ----------------------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tzf-dist`              | `ODbL-1.0`                               | Share-alike binds the database only; embedded unmodified, no derivative database.                                                                                         |
| `placewise-world-admin` | `CC-BY-4.0`, `OGDL-Taiwan-1.0`           | Data that asks only for attribution, given in `NOTICE`; embedded unmodified.                                                                                              |
| GTK 4, libadwaita       | `LGPL-2.0-or-later`, `LGPL-2.1-or-later` | Shared libraries of the user's own system, with the libraries they load, in the Linux app only (:rule[L5]). Not crates: `deny.toml` holds their MIT bindings to that app. |
| FFmpeg's `libavcodec`   | `LGPL-2.1-or-later`, or `GPL`            | A library of the user's own system that two Linux programs open at run time, if it is there (:rule[L6]). Never linked, shipped or needed.                                 |
| Geist, Geist Mono       | `OFL-1.1`                                | Fonts the docs site and the web client serve unmodified, with their licence. It binds the fonts, not the pages. Not a crate, so `deny.toml` does not see it.              |

## Linkage

:::rules[Linkage]{complete}

L1. No artifact statically links copyleft code. The CLI, the iOS static library and the wasm bundle are static.

L2. LGPL is not a safe harbour on iOS, because a signed store binary cannot be relinked. An LGPL exception is off
for app-store targets, dynamically linked elsewhere, and carries a relinking offer in `NOTICE`. :rule[L5] and
:rule[L6] are the only ones.

L3. Native components are optional features, absent from `default`.

L4. Build-time tooling is out of scope while it is never shipped. `sharp`/libvips (LGPL) builds the docs site; shipping
an image that contains `node_modules` is a licensing change.

L5. Only the Linux app, `capsule-desktop`, links GTK 4 and libadwaita, and it links no other LGPL
component of its own choice. It links them dynamically, from the user's system, so a user can replace them with a
modified build. Capsule never distributes them: a package that contains them, such as an AppImage, or a build for an
app store needs this page changed first. A packaged app carries the text of the LGPL beside `NOTICE`. The CLI, the
server and the mobile and web clients link none of this.

L6. On Linux, the CLI and `capsule-desktop` may open the `libavcodec` of the user's own system to read HEIC photos
(:rule[design/thumbnails#B6]). They open it at run time, in a process of its own, and work without it. No build links it,
and Capsule never distributes it: a package that contains it, such as an AppImage or a Flatpak, needs this page changed
first. The feature that does this is `media-heic-decode`. The mobile FFI, the web client, the server and the SDK may not
enable it, nor depend on a crate that does.

:::

An FFmpeg built with x264 or x265 is under the GPL, and distributions ship it so. That binds whoever distributes it. The
AGPL and the GPL allow Capsule and it to be combined by a user, and the owner's right to other terms does not reach a
program that needs :rule[L6], which is why no app-store build may have it.

**HEVC is covered by patents**, whatever the licence of the code. Several pools and single owners ask for royalties, and
some of them from whoever ships a decoder. Capsule ships none: the user's graphics driver or FFmpeg decodes. Fedora leaves
HEVC out of its own packages for this reason. Whether a published binary that calls such a decoder needs a licence is for
the owner to settle with a lawyer before one is published ([#2113](https://github.com/Capsulsaurus/Capsule/issues/2113)).
Building Capsule for oneself does not wait for that.

The app can still be offered under terms other than the AGPL. Section 6 of the LGPL asks that those terms let a user
modify the app for their own use and reverse engineer it to debug that, which the AGPL does already. Why the app is on GTK is in
:adr[0058].

### The video transcoder seam

Video is the likeliest route for copyleft, because the usual toolchain is LGPL and becomes GPL with the encoders people
want. So the toolchain is decided before any of it is written ([](/design/thumbnails/#video-previews)).

:::rules[Video]{complete}

T1 (planned #907). Video decode and transcode come from `rawshift-video`, like stills. Capsule links no demuxer,
decoder or encoder of its own. Encoding goes through platform hardware codecs.

T2. ffmpeg is in no build and is linked by none. The one use of it is a system's own copy, opened at run time for HEIC
photos (:rule[L6]). `deny.toml` `[bans]` refuses the ffmpeg, x264 and x265 binding crates by name, because a binding can carry
a permissive licence of its own.

T3. Lifting :rule[T1] or :rule[T2] means editing this page and `deny.toml` first.

:::

## Model Weights and Datasets

Weights are data a client fetches at runtime, never linked or bundled. They come from Ocelia, a separate project
([](/design/ai/#the-engine)). Their licences matter all the same, because a release Capsule pins is something every user
runs.

:::rules[Weights and datasets]{complete}

W1. Weights are fetched at runtime ([](/design/ai/#fetching-and-readiness)). They are never linked, bundled into
an app-store binary or server image, or listed in `NOTICE`.

W2 (planned #1453). Each release's weight licence, training-data licences and teacher models are in its release
manifest, and `license-check` reads them from the manifests a build pins (:rule[design/ai#L3]). A model named in a design
page is not thereby admitted: it counts as chosen only when a pinned manifest carries a verified licence and an
evaluation.

W3. Permitted: the inbound allowlist, and open-data licences that ask only for attribution (`CC-BY-4.0`,
`CDLA-Permissive-2.0`, `ODC-By-1.0`). The offline geocoder's datasets ([](/design/places/#the-geocoder)) may also use
the ones in the table below. A dataset under any other licence is refused until this page lists it, and so is one
marked share-alike (placewise names those `-sa`; they are `ODbL-1.0`), because the cached names would be derived from
it.

W4. Forbidden, for weights and for what they were trained on: non-commercial, research-only, no-derivatives and
use-restricted licences, whether or not a build is commercial, because the app-store grant must stay available. A
teacher model distilled into a release is judged by its weight licence. The teacher's own training data is recorded in
the manifest and not judged, since the release never contains it.

W5. Hard copyleft (`GPL-*`, `AGPL-*`, `CC-BY-SA-*`, `ODbL-1.0` and the like) is forbidden unless the closest permitted
alternative is much worse on the release's own evaluation. The comparison is recorded and re-examined at every later
release of that lineage.

W6. Where nothing admissible exists, the remedy is training in Ocelia on permitted data and releasing the result
under a permitted licence.

W7. One dataset is linked into every client: the geocoder's small `world-admin` pack. It has a named exception in
`deny.toml` and an entry in `NOTICE`, like any dependency with an obligation of its own. Every other
dataset is fetched, and is credited in the client from the attribution it carries rather than in `NOTICE`.

:::

What the geocoder's attribution-only datasets are licensed under, besides the public domain and `CC0-1.0`:

| Licence                           | From                                                                                         |
| --------------------------------- | -------------------------------------------------------------------------------------------- |
| `CC-BY-4.0`                       | GeoNames, placewise's curated data, HydroLAKES, GHSL, and Japan's and Australia's boundaries |
| `CC-BY-3.0-IGO`                   | OCHA and geoBoundaries administrative boundaries                                             |
| `Unicode-3.0`                     | CLDR country names                                                                           |
| `OGL-Canada-2.0`                  | Canadian place names                                                                         |
| `LicenseRef-StatCan-Open-Licence` | Canadian census boundaries                                                                   |
| `LicenseRef-GODL-India`           | Indian postal boundaries                                                                     |
| `OGDL-Taiwan-1.0`                 | Taiwanese boundaries and romanised names                                                     |
| `OGL-UK-3.0`                      | British districts                                                                            |
| `DL-DE-BY-2.0`                    | German boundaries                                                                            |
| `etalab-2.0`                      | French boundaries                                                                            |

## Validation

`mise run license-check` runs the allowlist and the exceptions offline, inside `check-rust` and CI.
`mise run deny-check` runs advisories, bans and sources in CI, and fails the build too. The bans hold
:rule[T2], and the part of :rule[L5] that keeps the GTK 4 and libadwaita bindings to the app. `cargo xtask architecture-check` holds who may enable the feature of :rule[L6]. The `CLA` workflow runs `scripts/cla-check.sh` for :rule[O4], and `xtask/tests/repo_scripts.rs` tests it against each way a commit can fall
short. `capsule-web/src/components/source-link.test.tsx` holds :rule[O5]. The rest of :rule[O3], :rule[W3] to :rule[W6] and :rule[L4] are held by review. `scripts/release-assets.sh` refuses
a release archive without `LICENSE` and `NOTICE`.

- :rule[L6]: only the two Linux programs may have the feature: `xtask/src/architecture/tests.rs::only_the_two_linux_programs_may_use_a_decoder_of_the_system`. That a build links no FFmpeg is held by `deny.toml`.
- :rule[L5]: the app loads GTK 4 and libadwaita from the system: `capsule-desktop/tests/linkage.rs::the_app_loads_gtk_and_libadwaita_from_the_system`. That no package contains them is held by review, and there is no package yet.

## Gaps

- `CLA.md` names Google Play beside Apple as a store whose terms conflict with the AGPL. This page finds no such conflict.
- The `CLA` check runs but is not yet a required check of `master`: that is a repository setting.
- A contributor under the Corporate CLA fails the `CLA` check, and the owner clears the pull request by hand.
- The server's own API offers no source link, so an operator who changes the server alone carries that duty.
- The third-party part of `NOTICE` is kept by hand.
- No gate reads what a built app links, so that it links nothing else under the LGPL is held by review.
- No gate reads the pinned release manifests ([#1453](https://github.com/Capsulsaurus/Capsule/issues/1453)).
- The OpenAPI document states no licence.
