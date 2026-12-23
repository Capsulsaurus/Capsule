//! Build-time code generation for the SDK's **one** typed transport.
//!
//! `spargen`, our in-house OpenAPI generator, lowers the committed
//! `capsule-server/openapi.json` — the **Kynos** document, emitted deterministically from the
//! server's own types and gated by `mise run openapi-check-kynos` — into a typed, freestanding
//! `reqwest` client emitted into `OUT_DIR` and `include!`d by [`crate::rest`]. Build-time
//! generation makes the client a pure function of the committed contract: it is regenerated on
//! every build, so a checked-in client can never drift from the document, and the document
//! cannot drift from the server. spargen never enters the SDK's *runtime* dependency tree — the
//! runtime support is embedded verbatim into the generated module — and it fails the build
//! loudly and precisely (naming the construct and its JSON Pointer) on anything it cannot
//! lower. The schema is never downgraded to appease a generator.
//!
//! **There is no second transport.** The gRPC sync stub this file used to build is gone with
//! the `capsule.sync.v1` service: the feed is `GET /v1/sync` and is a generated operation like
//! every other. One document, one client, one wire.

use std::path::PathBuf;

fn main() {
    build_rest_client();
}

/// Generate the typed REST client from the committed OpenAPI 3.2 schema.
fn build_rest_client() {
    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
    );
    // The **Kynos** document, not this crate's own copy. One contract, one file: the SDK
    // generates from exactly the bytes `mise run openapi-check-kynos` gates, so there is no
    // second copy to keep in step and no window in which the client is generated from a
    // document the server no longer serves.
    let spec = manifest_dir.join("../capsule-server/openapi.json");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"))
        .join("rest_client.rs");

    // Regenerate whenever the committed schema changes.
    println!("cargo:rerun-if-changed={}", spec.display());

    // spargen speaks `camino::Utf8PathBuf`; our paths are UTF-8 (repo + `OUT_DIR`), so a
    // lossless string hop is the conversion — a non-UTF-8 path here is a broken toolchain.
    let spec = spec
        .into_os_string()
        .into_string()
        .expect("UTF-8 spec path");
    let out = out
        .into_os_string()
        .into_string()
        .expect("UTF-8 OUT_DIR path");

    // Every operation is generated, the four `application/cbor` ones included (spargen 0.8): their
    // documents are signed, so their bodies are carried as the bytes they are.
    // `Jiff`: the workspace's one datetime crate, should the contract ever carry a `date-time`
    // (it carries RFC 3339 strings and integer epochs today, so nothing maps to it yet); the
    // generator's default is `time`, a second datetime crate. `Closed` keeps the string enums
    // the SDK matches on exhaustive, as they were before spargen 0.8 made them open: a value
    // this build does not know is a decode failure, never a silent `Unknown`.
    let report = spargen::generate(
        &spargen::Spec::new(spec.clone())
            .with_datetime(spargen::DateTimeBackend::Jiff)
            .with_closed_enums(spargen::StringEnums::Closed)
            .build(out),
    );

    // `Cached` is a success: spargen verified the already-rendered module against the build
    // cache and had no work to do. Demanding `Generated` alone would fail every incremental
    // build that legitimately had nothing to regenerate. `Rejected` is the failure to catch.
    assert!(
        matches!(
            report.outcome(),
            spargen::Outcome::Generated | spargen::Outcome::Cached
        ),
        "spargen could not generate the REST client from {spec}: {report:#?}. \
         The schema is OpenAPI 3.2 by contract and is never downgraded — not to 3.1, and \
         certainly not to 3.0. If spargen rejects a construct, fix the schema or narrow the \
         surface with `spargen::omit!` — never mutilate the spec."
    );
}
