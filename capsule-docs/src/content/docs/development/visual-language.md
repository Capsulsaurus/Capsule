---
title: Visual Language
description: The brand tokens every Capsule surface shares, how each platform adopts them, and the rules the docs site follows
audit:
  commit: 8cac2c71a7a135d66ea6f01aa4b10a42717b3719
  date: 2026-12-23
  digest: sha256:df4b2be59eda081b005883957bf8996e870c62804678d7b678fe016135fef888
governs:
  - capsule-docs/src/styles/**
  - capsule-docs/src/components/**
  - capsule-docs/src/lib/site-nav.mjs
  - capsule-docs/src/lib/library-links.mjs
  - capsule-docs/src/lib/terms.mjs
  - capsule-web/src/index.css
  - capsule-swift/Modules/CapsuleUI/Sources/Glass/CapsuleTheme.swift
---

This doc owns Capsule's **brand tokens**: the accent, neutral ramp, type, radius and spacing scales
defined in one place. It also owns the **voice** of public copy and the **docs-site
rules** (header, status badges, sidebar, front page, footer, blog). It defers everything else about a client's look to
[](/design/clients/#design-language): native material on each platform,
no third house style. The brand reaches a native client only through its accent and its app icon.

## Principles

- **Photos are the colour.** The interface stays quiet so that photographs carry the screen. The
  accent marks what to act on and small identity cues (an icon well, a selected tab), never a large
  surface.
- **Native material, shared identity.** Apple clients follow HIG and Android clients follow Material.
  The accent is the only brand token a native client adopts; type, controls, radius and spacing are
  the platform's own. The radius and spacing scales below are the Apple client's; the docs site
  mirrors the radii, and Android keeps Material's shape and spacing scales.
- **Nothing leaks.** A product surface that shows a user's library (the web client, share and
  guest-upload pages) MUST NOT request a third-party asset: fonts, images, scripts and analytics come
  from the same origin or are not used. The docs site is not a product surface: it self-hosts its
  fonts and scripts, and may show third-party images such as a blog author's GitHub avatar
  (`avatars.githubusercontent.com`).
- **Accessible by default.** Text and interactive accents meet WCAG AA (4.5:1) in both themes, motion
  is decorative only and stops under `prefers-reduced-motion`, and a state is never conveyed by
  colour alone.
- **Never a status colour.** The accent must not read as error, warning or success, so those keep
  their meaning wherever they appear.

## Tokens

### Accent

One accent, defined once as an OKLCH hue and chroma, from which every theme's three steps are derived
at fixed lightness. The current accent is **Slate Blue** (hue 255, chroma 0.09).

| Step     | Light     | Dark      | Use                                                            |
| -------- | --------- | --------- | -------------------------------------------------------------- |
| `low`    | `#dce9fa` | `#19273a` | Tinted surfaces: callouts, icon wells, selected rows.          |
| `accent` | `#3e6596` | `#7ea7dc` | Fills: primary buttons, the selected tab, focus rings.         |
| `high`   | `#173357` | `#a1c7f8` | Text in the accent colour: links, and text on a `low` surface. |

A light link is `accent` on white (6.0:1); a dark link is `high` on the dark background (10.4:1).
Changing the accent changes these six values together and nothing else.

### Neutrals

An 11-step ramp from `#f7fafe` to `#0c0d10`, tinted toward the accent hue at chroma 0.006 so greys sit
with the accent instead of against it. Light surfaces use the top of the ramp and dark surfaces the
bottom; body text is the opposite end.

### Type

- **Web and docs:** Geist for text and Geist Mono for code, self-hosted. Each vendors
  upstream Geist 1.9's variable cuts (`src/assets/fonts/`), upright in the web client, upright and
  italic in the docs site; at a named weight their outlines match the static cuts.
- **Apple and Android:** the platform's system text styles (Dynamic Type, Material type scale). No
  brand font ships in a native app.

### Radius and spacing

Radii are 8, 12, 16 and 22 points (small, card, medium, large), continuous corners where the platform
offers them. Spacing is a 4-point scale (2, 4, 8, 12, 16, 24, 32). Both match
`capsule-swift/Modules/CapsuleUI/Sources/Glass/CapsuleTheme.swift`. The docs site adds a pill
radius (`--capsule-radius-pill`) for fully rounded ends: header links and controls, badges and
tags.

## Adoption per Surface

| Surface    | Where the accent lands                                                                                      | Everything else                                  | Status                                   |
| ---------- | ----------------------------------------------------------------------------------------------------------- | ------------------------------------------------ | ---------------------------------------- |
| Docs site  | `--capsule-accent-*` in `capsule-docs/src/styles/global.css`, mapped onto Starlight's `--sl-color-accent*`. | Starlight, restyled per the rules below.         | Implemented                              |
| Apple      | An `AccentColor` asset, read once through `CapsuleTheme.accent`.                                            | SwiftUI system styles, SF Symbols, Liquid Glass. | Planned: the apps use the system tint    |
| Android    | The Material 3 seed colour, with the scheme generated from it and dynamic colour as a user option.          | Material 3 components and type scale.            | Planned: the app uses the default scheme |
| Web client | The shadcn `--primary` token, with Geist self-hosted.                                                       | Neutral shadcn tokens.                           | Planned: neutral primary                 |

The docs favicon is a provisional capsule mark in the accent colour; the app icon replaces it once
one is designed.

## Voice

- **Lead with what is hard.** Headlines name what Capsule achieves that others do not: organization
  of very large libraries on the user's devices, a server that holds no keys, sharing across servers.
  Claims any photo service would make go in an "everything you would expect" tier, not a headline.
- **Address everyone.** No copy targets the users of a named competitor; importing from other
  services belongs under getting started.
- **Open source, not "free".** Say Capsule is open source and openly developed. The licence is written
  `AGPL-3.0`.
- **State where things are.** Describe the current state in present tense without hedging, and never
  claim a feature ships before it does. Designed-but-deferred work is described as designed.

## Docs Site

How each part of the site looks and behaves is written beside its code, in `capsule-docs/src/components`,
`src/styles` and `src/lib`. What a writer or a designer has to hold to is this.

:::rules[The site]{complete}

S1. The front page says what is being built and where it stands, and claims nothing that does not work.

S2. A state is never shown by colour alone, text and accents meet WCAG AA in both themes, and motion stops for a reader who
asks for less of it.

S3. The audit status of a page is computed and always shown. A page's audit is the maintainer's
([](/design/principles/#audit-status)).

S4. A generated page says that it is generated, and from what.

S5. The site serves its own fonts and scripts.

S6. A post is published only when it computes to audited, and the blog has no link anywhere until one is.

:::

## Docs Prose

:::rules[Writing]{complete}

W1. One idea per sentence. Cut words, never technical depth.

W2. A table compares items on two or more attributes. A list is a procedure, a closed enumeration or a block of rules.

W3. A link to a page or heading on this site is written with empty text and takes its target's name. A rule and a decision
record are cited as :rule[design/developer-docs#L4] says. The build refuses any other form.

W4. The first mention of a library or of a standard on a page links itself. Later ones stay plain, and neither looks like
a link the author chose. The names are in `library-links.mjs` and `terms.mjs`.

W5. A graph, flow or state machine is a Mermaid fence with a title, and its nodes use the house classes.

W6. Request and response shapes live in the code that emits them. A page says why, and links the reference.

:::

## Validation

The tests beside each file in `capsule-docs/src/lib`, `scripts/page-audit.test.mjs` for audit pins and posts, and the link
validator in the build. `capsule-web/src/same-origin.test.ts` refuses a third-party address in the web client's
sources. Nothing checks contrast.

## Gaps

None.
