# ADR-0059 — Each still tier is one JPEG, for now

- **Status:** accepted
- **Date:** 2026-12-30
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Thumbnails and Previews — Formats](../capsule-docs/src/content/docs/design/thumbnails.md#thumbnail-and-preview-formats)
- **Issues:** #1395, #2094

## Context

The plan gave each tier up to three formats: JPEG XL as the master, AVIF for delivery and WebP as the last resort. The
command line made the first two, the app build AVIF alone. An import of a large library pays for every one of them, and
a server stores and sends them all.

The AVIF encoder was an old release of gamut, the only one that took seconds and not minutes. Seven photos, encoded by it
at the settings that shipped, showed two things. A preview took over four seconds of one core. And the previews were
damaged: blocks of wrong colour in those that were opened and compared, and one that neither gamut nor dav1d could
decode.

## Decision

Every build makes each still tier once, as a baseline JPEG by gamut: 256 px and 3072 px on the long edge, at quality 80.
JPEG XL, AVIF and WebP stay in the closed set and are read. This is provisional until the research of #1395.

The quality is the lowest step of five at which SSIMULACRA 2, over seven photos of 9 to 30 megapixels, averaged 80 for a
thumbnail and 75 for a preview against the picture before encoding. At that quality a thumbnail takes about 7 kB and a
preview about 630 kB, in 1.5 ms and 0.2 s of one core on a workstation.

## Considered and rejected

- **AVIF by the current gamut release.** It takes minutes for a photo.
- **Several formats of one tier.** It multiplies the time of an import and the bytes of a server.
- **AVIF alone**, for its smaller files. Not every device decodes AV1 in hardware, and Android 8 to 11 has no decoder of
  its own.
- **Progressive JPEG.** The files came out the same size as with fitted Huffman tables, and took longer to write.
- **Full-resolution chroma.** About a quarter more bytes for a preview, for little that shows.
- **Writing JPEG XL from the JPEG on the server.** The server holds only ciphertext. The device can do it before it seals
  the file. libjxl gave back the same bytes for every file tried, a preview was a fifth smaller, and a thumbnail less
  than a tenth. Nothing does this yet.

## Consequences

- A later format is a change of what is made, not of what is read, so it needs no new version of the library.
- A preview is 8 bits deep and in sRGB. HDR stays in the original.
