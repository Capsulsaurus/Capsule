The `capsule` command line for Linux, to import, review and cull photos in a library on your own disk, without a server.

**This is an alpha. Keep a copy of your photos that Capsule never touches, on another disk, and check that it is
whole.** Follow
[Try it with your photos](https://capsule.justinchung.net/guides/local-library/) from its first step.

- It holds the command line only. The Linux app is built from source, and there is no server in it.
- It needs glibc 2.39 or newer, as in Ubuntu 24.04, Debian 13 and Fedora 40.
- `capsule --version` prints the version without the name of this pre-release, and the commit after the `+`.
- `sha256sum --check --ignore-missing SHA256SUMS` checks a download, and
  `gh attestation verify <archive> --repo Capsulsaurus/Capsule` tells which commit it was built from.
