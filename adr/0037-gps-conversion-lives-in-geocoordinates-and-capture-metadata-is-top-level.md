# ADR-0037 — GPS conversion lives in geocoordinates, and capture metadata is a top-level sidecar key

- **Status:** proposed
- **Date:** 2026-11-30
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Metadata § Geolocation](../capsule-docs/src/content/docs/design/metadata.md#geolocation), [Metadata § Closed Enum Value Sets](../capsule-docs/src/content/docs/design/metadata.md#closed-enum-value-sets)
- **Issues:** #986, #325, #1503, justin13888/geocoordinates-rs#221, justin13888/geocoordinates-rs#274

## Context

Capsule converted EXIF GPS by hand: it summed degrees, minutes and seconds, took the sign from
whether the Ref text contained an `S` or a `W`, and checked neither range nor finiteness. It read
nothing but latitude and longitude, and tagged every fix WGS-84 whatever `GPSMapDatum` said. The
2026-08-21 gates decision kept a BD-09 → GCJ-02 fold in-house, and nothing outside tests called it.
Issue #325 had asked for datum conversion to live in a separate, validated library. geocoordinates
now ships an EXIF tag adapter and the China datums with tested bounds.

A sidecar that drops altitude, accuracy, GPS time and direction at import cannot recover them
without the original, so the stored format had to grow before the freeze.

## Decision

**1. Conversion.** The EXIF reader hands raw GPS tag values to `geocoordinates::exif`. That
library owns every conversion rule, and the BD-09 fold is its `china` module. Capsule maps the
result onto its own sidecar types, and none of the library's types reach the wire. It converts
with `AuxiliaryTagPolicy::Drop`, so a malformed auxiliary tag costs only that tag.

**2. Datums.** The stored set stays `wgs84 | gcj02`. BD-09 is folded to GCJ-02 on entry, and
refused past 1 m. A classic datum an original names (Tokyo) is shifted to WGS-84 on entry within
its published Helmert accuracy, rather than stored under a datum it is not in. An original that
names no datum stays WGS-84, and inside China it is flagged `possibly-gcj02`.

**3. Placement.** The new fields go in a top-level `gps_capture` key, not inside `gps`. A reader
that predates them keeps an unknown top-level key and re-signs it. `Gps` decodes nested unknown
keys by dropping them, so fields inside it would be lost on the first re-sign by an older client.

**4. Unknown keys.** A key inside `gps_capture` that a reader does not know is kept verbatim and re-signed, as at every
other depth. The first version of this record refused it, which contradicted
[versioning invariant 2](../capsule-docs/src/content/docs/design/versioning.md#system-invariants). The code still
refuses it, and #1503 changes that.

## Consequences

- Datum arithmetic lives in no Capsule crate. A conversion bug is fixed upstream and pinned here.
- The dependency was a reviewed git pin until geocoordinates released `exif`. Since 0.15 it comes
  from crates.io (#1650).
- A Tokyo-datum photo now moves by about 450 m to where it was actually taken. Before this change,
  it was stored there as WGS-84.
- `gps_capture` leaves an export only with full-precision GPS. Altitude, time and direction locate
  a capture more finely than a rounded fix does.

Roads not taken:

- **Optional fields inside `Gps`.** That is what #986 first specified. Older readers would drop
  them on re-sign.
- **A schema bump for nested fields.** It is correct, but it needs migration rules and new golden
  vectors for data a top-level key carries without either.
- **Adding `tokyo` to the stored datum set.** It is a closed-enum change for a datum only old
  Japanese handsets wrote, and one that every display client would then have to convert anyway.
