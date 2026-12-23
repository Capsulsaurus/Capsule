//! Describing the extension members Capsule's problems actually carry.
//!
//! # The regression this closes
//!
//! Kynos's `#[problem(extension)]` is a **runtime** attachment: the derive expands it to
//! `problem.with_extension(name, value)` and nothing feeds it into the emitted schema. So every
//! problem response in `openapi.json` referenced one generic `Problem` with
//! `additionalProperties: true` and **zero** occurrences of `code` — while every rejection the
//! server renders carries one, and the `409` on `POST /v1/upload` carries an `existing_asset` a
//! client is supposed to merge on.
//!
//! That is not a cosmetic omission. Capsule's whole i18n design is that the server sends a
//! stable `error.*` code and the client localizes it **offline** — and a generated client is
//! generated from this document. The field it is supposed to switch on was not in the contract
//! it was built from, which made the client half of the i18n contract unreachable except by
//! reaching past the generated type. It was also a **regression against the surface being
//! retired**: the Salvo document described `code` in six places.
//!
//! The Salvo surface's failure was statuses the code returns and the schema omits, and Kynos
//! makes that unrepresentable because status is part of the return type. This is *members* the
//! code returns and the schema omits, which Kynos does not make unrepresentable — so the class
//! the rebuild claimed to close was only half closed.
//!
//! # What this does
//!
//! Rewrites the document after Kynos builds it: every `application/problem+json` response points
//! at a Capsule problem schema instead of the bare `Problem`, and those schemas are **derived
//! from `Problem` itself** rather than restated — the base is read out of the components the
//! router just emitted, cloned, and extended. If Kynos changes what a problem contains, these
//! follow.
//!
//! Two kinds of member:
//!
//! - **`code` is universal and required.** Every rejection this crate owns declares one, and
//!   every rejection it does *not* own is given one by
//!   [`crate::problem::CodedProblems`]. The two are one contract: this module makes the
//!   document claim it, that one makes the claim true for the framework's own responses.
//! - **Everything else is per-response and optional**, listed in [`EXTRAS`]. Optional because a
//!   status carries one response in a description while an enum may reach it from several
//!   variants — `ChunkRejection`'s `409` is a range conflict *or* a plain conflict — so a
//!   member one variant renders is a member the response *may* carry.
//!
//! # The honest limit
//!
//! [`EXTRAS`] is a table, and a table is a second statement of a fact that lives in the type. A
//! new `#[problem(extension)]` field that is not `code` will not appear in the document until
//! somebody adds a row, and nothing here fails when they forget.
//!
//! Three things bound that. The table is small — six rows against the non-`code` fields
//! across the rejection enums — and `every_row_names_a_response_that_exists` fails on a row that has gone
//! stale, so it cannot rot in the other direction. The `code` member, which is the one the i18n
//! contract turns on and 104 of the 120 extension fields on this surface, needs no table at all.
//! And the real fix is upstream: `#[problem(extension)]` should carry a schema, which is the
//! same seam framework rejections need to carry an `error.*` code. Recorded here rather than
//! papered over.
//!
//! # Why the served document is not this one
//!
//! [`crate::service`] builds its own description and Kynos exposes no way to edit a built
//! service's document, so `assert_conformance` validates bodies against the *untransformed*
//! schema. That direction is safe — this transform only adds properties and one required member,
//! so anything conforming to the published schema conforms to the looser one — but it does mean
//! the walk cannot catch a response that fails to carry `code`. `tests/problem.rs` asserts that
//! directly instead, over the statuses the framework renders.

use kynos::openapi::{Document, Schema};

/// The media type a problem is served as, as the document spells it.
const PROBLEM_JSON: &str = "application/problem+json";

/// The media types Capsule carries as raw bytes.
///
/// `application/octet-stream` is ciphertext and staged upload chunks; `application/cbor` is the
/// signed documents that are served byte-for-byte — a device directory, a custody receipt, an
/// upgrade intent, a wrapped master key. Neither has a JSON shape and neither is ever decoded by
/// the transport.
const RAW_BYTE_MEDIA: &[&str] = &["application/octet-stream", "application/cbor"];

/// The component name Kynos emits for its own problem type.
const BASE: &str = "Problem";

/// The schema every problem response points at unless [`EXTRAS`] says otherwise.
const CODED: &str = "CodedProblem";

/// One member a specific response may carry beyond `code`.
struct Member {
    /// The member's name on the wire.
    name: &'static str,
    /// Its JSON Schema type.
    json_type: &'static str,
    /// Its JSON Schema `format`, when the type alone would lose the Rust one.
    ///
    /// Kynos gives the *body* schemas their `format` from the Rust type; this table is
    /// hand-written, so a member that is a `u64` on the wire has to say so here, or the
    /// document describes it as a bare integer and the contract is less true than the code.
    ///
    /// **It buys truthfulness, not safety.** spargen lowers every integer in this document as
    /// `i64` and emits no `u64` at all — `RosterResponse.roster_version` carries
    /// `format: uint64` *and* `minimum: 0` and is still generated as `i64`. So a member whose
    /// value can exceed `i64::MAX` breaks the generated client's *decode*, which is not a typed
    /// API error: the `code` and every recovery hint are discarded and the caller cannot tell
    /// the refusal from a network fault. The defence is therefore not this field but the
    /// bound on the value: every integer member in this table is one the server cannot emit
    /// above `i64::MAX` (see `MAX_ROSTER_VERSION` for the roster counters), and a number that
    /// cannot be bounded belongs in the English `detail`, not in an extension.
    format: Option<&'static str>,
    /// What it means, for the client that has to act on it.
    description: &'static str,
    /// Whether the member may be `null` — the shape a `Option<String>` extension renders as.
    nullable: bool,
}

/// A problem shape beyond the universal one.
struct Extra {
    /// The component name this shape is published under.
    component: &'static str,
    /// The operation that renders it.
    operation: &'static str,
    /// The status it renders it at.
    status: u16,
    /// The members it adds.
    members: &'static [Member],
}

/// Every response that carries an extension member beyond `code`.
///
/// See the module docs for why this is a table and what bounds the risk of one.
const EXTRAS: &[Extra] = &[
    Extra {
        component: "ProtocolRangeProblem",
        operation: "album_lifecycle_op",
        status: 426,
        members: PROTOCOL_RANGE,
    },
    Extra {
        component: "DuplicateBlobProblem",
        operation: "create_upload",
        status: 409,
        members: &[Member {
            name: "existing_asset",
            json_type: "string",
            format: None,
            description: "The asset already holding these exact bytes in the same album. \
                          Structured so a client merges rather than re-parsing a sentence.",
            nullable: false,
        }],
    },
    Extra {
        component: "UploadChunkConflictProblem",
        operation: "append_chunk",
        status: 409,
        members: &[
            Member {
                name: "committed",
                json_type: "string",
                format: None,
                description: "On `error.upload.range_conflict`, the session's committed set as \
                              `X-Capsule-Committed` spells it, which the response also carries: \
                              comma-separated inclusive byte ranges. The client re-plans from \
                              it. Absent on every other conflict.",
                nullable: true,
            },
            Member {
                name: "retry_after",
                json_type: "integer",
                format: Some("uint64"),
                description: "When the caller may retry, as Unix seconds; the `Retry-After` \
                              header carries the same instant as a delay. Set on \
                              `error.upload.too_many_in_flight`, and on `range_conflict` and \
                              `too_fragmented` when a range of the session is in flight.",
                nullable: true,
            },
        ],
    },
    Extra {
        component: "DirectoryConflictProblem",
        operation: "publish_device_directory",
        status: 409,
        members: &[
            Member {
                name: "submitted",
                json_type: "integer",
                format: None,
                description: "The directory version the request carried.",
                nullable: false,
            },
            Member {
                name: "stored",
                json_type: "integer",
                format: None,
                description: "The version the server holds. A client re-signs above this one.",
                nullable: false,
            },
        ],
    },
    Extra {
        component: "RosterVersionLeapProblem",
        operation: "publish_album_roster",
        status: 400,
        members: &[
            Member {
                name: "current_version",
                json_type: "integer",
                format: Some("uint64"),
                description: "The roster version the server holds; `0` when it holds none.",
                nullable: false,
            },
            Member {
                name: "max_version",
                json_type: "integer",
                format: Some("uint64"),
                description: "The highest version this album would have accepted. A client \
                              re-signs the same roster at `current_version + 1`; a version \
                              nothing could supersede would freeze the album's membership.",
                nullable: false,
            },
        ],
    },
    Extra {
        component: "RosterStaleProblem",
        operation: "publish_album_roster",
        status: 409,
        members: &[Member {
            name: "current_version",
            json_type: "integer",
            format: Some("uint64"),
            description: "The roster version the server holds. A client re-syncs and republishes above it.",
            nullable: false,
        }],
    },
    Extra {
        component: "StaleCursorProblem",
        operation: "sync_feed",
        status: 409,
        members: &[Member {
            name: "sync_epoch",
            json_type: "integer",
            format: Some("uint64"),
            description: "The sync epoch the library is in now. A client resyncs only to one above its own.",
            nullable: false,
        }],
    },
    Extra {
        component: "StaleRevivalProblem",
        operation: "album_lifecycle_op",
        status: 409,
        members: &[
            Member {
                name: "chain_head",
                json_type: "string",
                format: None,
                description: "The manifest hash the asset's chain is actually at. Absent when \
                              the conflict is not a chain conflict, which is why it is nullable.",
                nullable: true,
            },
            Member {
                name: "retention_until",
                json_type: "string",
                format: None,
                description: "On `error.upload.retention_elapsed`, the signed retention floor \
                              (RFC 3339) the trash-restore came too late for. Absent on every \
                              other conflict, which is why it is nullable.",
                nullable: true,
            },
        ],
    },
    Extra {
        component: "FileTooLargeProblem",
        operation: "create_drop",
        status: 413,
        members: &[Member {
            name: "limit",
            json_type: "integer",
            format: None,
            description: "The largest file this drop link accepts, in bytes.",
            nullable: false,
        }],
    },
    Extra {
        component: "DropRateLimitedProblem",
        operation: "create_drop",
        status: 429,
        members: RETRY_AFTER,
    },
    Extra {
        component: "DropStorageFullProblem",
        operation: "create_drop",
        status: 507,
        members: DROP_CREATE_RETRY_AFTER,
    },
    Extra {
        component: "EnrollmentRateLimitedProblem",
        operation: "redeem_enrollment_code",
        status: 429,
        members: RETRY_AFTER,
    },
    Extra {
        component: "ShareMetadataRateLimitedProblem",
        operation: "share_metadata",
        status: 429,
        members: RETRY_AFTER,
    },
    Extra {
        component: "ShareSecretRateLimitedProblem",
        operation: "share_wrapped_secret",
        status: 429,
        members: RETRY_AFTER,
    },
    Extra {
        component: "StorageVerifyRateLimitedProblem",
        operation: "verify_storage",
        status: 429,
        members: RETRY_AFTER,
    },
    Extra {
        component: "ShareBlobRateLimitedProblem",
        operation: "share_blob",
        status: 429,
        members: RETRY_AFTER,
    },
    Extra {
        component: "RegistrationRateLimitedProblem",
        operation: "register_user",
        status: 429,
        members: RETRY_AFTER,
    },
    // The upload surface's three waits (transfer/upload.md, Hostile Clients): a spent budget or
    // the live-session cap, an outage, and a full disk. Each says when, and `Retry-After` says it
    // again on the header.
    Extra {
        component: "UploadCreateRateLimitedProblem",
        operation: "create_upload",
        status: 429,
        members: UPLOAD_RETRY_AFTER,
    },
    Extra {
        component: "UploadCreateUnavailableProblem",
        operation: "create_upload",
        status: 503,
        members: UPLOAD_RETRY_AFTER,
    },
    Extra {
        component: "UploadCreateStorageFullProblem",
        operation: "create_upload",
        status: 507,
        members: UPLOAD_RETRY_AFTER,
    },
    Extra {
        component: "UploadChunkRateLimitedProblem",
        operation: "append_chunk",
        status: 429,
        members: UPLOAD_RETRY_AFTER,
    },
    Extra {
        component: "UploadChunkUnavailableProblem",
        operation: "append_chunk",
        status: 503,
        members: UPLOAD_RETRY_AFTER,
    },
    Extra {
        component: "UploadChunkStorageFullProblem",
        operation: "append_chunk",
        status: 507,
        members: UPLOAD_RETRY_AFTER,
    },
    Extra {
        component: "UploadHeadUnavailableProblem",
        operation: "head_upload",
        status: 503,
        members: UPLOAD_RETRY_AFTER,
    },
    Extra {
        component: "UploadCancelUnavailableProblem",
        operation: "cancel_upload",
        status: 503,
        members: UPLOAD_RETRY_AFTER,
    },
    // The guest drop chunk's two waits, the album chunk's answers under `error.drop.*` codes.
    Extra {
        component: "DropChunkUnavailableProblem",
        operation: "append_drop_chunk",
        status: 503,
        members: DROP_CHUNK_RETRY_AFTER,
    },
    Extra {
        component: "DropChunkStorageFullProblem",
        operation: "append_drop_chunk",
        status: 507,
        members: DROP_CHUNK_RETRY_AFTER,
    },
];

/// The retry hint a refused guest drop carries when the server's disk is full.
const DROP_CREATE_RETRY_AFTER: &[Member] = &[Member {
    name: "retry_after",
    json_type: "integer",
    format: Some("uint64"),
    description: "When the guest may retry, as Unix seconds; the `Retry-After` header carries \
                  the same instant as a delay. The guest waits, then opens the drop again.",
    nullable: false,
}];

/// The retry hint the guest drop chunk's waits carry.
///
/// [`UPLOAD_RETRY_AFTER`]'s member, except for what the client does afterwards: the drop surface
/// has no `HEAD`, so a guest resends the refused chunk at the same offset, which lands — or is
/// answered as the replay it is — because nothing of it was kept.
const DROP_CHUNK_RETRY_AFTER: &[Member] = &[Member {
    name: "retry_after",
    json_type: "integer",
    format: Some("uint64"),
    description: "When the guest may retry, as Unix seconds; the `Retry-After` header carries \
                  the same instant as a delay. The guest waits, then resends the same chunk at \
                  the same offset.",
    nullable: false,
}];

/// The retry hint the upload surface's waits carry (transfer/upload.md, Hostile Clients).
///
/// The same member, type and bound as [`RETRY_AFTER`], with a meaning wide enough for the three
/// causes that set it: a limiter, an outage, a full disk.
const UPLOAD_RETRY_AFTER: &[Member] = &[Member {
    name: "retry_after",
    json_type: "integer",
    format: Some("uint64"),
    description: "When the caller may retry, as Unix seconds; the `Retry-After` header carries \
                  the same instant as a delay. The client waits, then resumes from `HEAD` at the \
                  authoritative offset.",
    nullable: false,
}];

/// The retry hint every throttled response carries.
///
/// One `429` reaches a caller from two causes — the key's own budget spent, or the limiter's
/// partition full — and the `code` tells them apart. `retry_after` is what a client acts on
/// either way, which is why it is not nullable: both causes set it.
const RETRY_AFTER: &[Member] = &[Member {
    name: "retry_after",
    json_type: "integer",
    // `counter::unix_seconds` returns a `u64`, so the document says so. It is bounded well under
    // `i64::MAX` by construction — it is a wall-clock second derived from a live budget window —
    // which is the property that matters, per this field's own documentation.
    format: Some("uint64"),
    description: "When the caller may retry, as Unix seconds. From the limiter's own window \
                  when a budget is spent, and an upper bound of one window when the limiter \
                  is at capacity.",
    nullable: false,
}];

/// The protocol window a **body-level** `426` publishes as extension members.
///
/// One row is left: `album_lifecycle_op` refuses a manifest envelope pinned outside the window
/// and still renders the range in the body. The four upload operations no longer do — since
/// issue #404 the window rides `X-Capsule-Protocol-Min`/`-Max` on every response, header-gated
/// and body-gated `426`s alike, which is where the SDK reads it; a second spelling in the body
/// is the drift the census exists to prevent. The remaining row goes when `routes/ops.rs`
/// drops its members.
const PROTOCOL_RANGE: &[Member] = &[
    Member {
        name: "protocol_min",
        json_type: "string",
        format: None,
        description: "The oldest protocol date this server still speaks (`YYYY-MM-DD`).",
        nullable: false,
    },
    Member {
        name: "protocol_max",
        json_type: "string",
        format: None,
        description: "The newest protocol date this server speaks (`YYYY-MM-DD`).",
        nullable: false,
    },
];

/// Points every problem response at a schema that describes its extension members.
///
/// Does nothing if the document carries no `Problem` component, which is the state a document
/// with no failing operation would be in — an empty router rather than an error.
/// Gives every raw-byte body and response an explicit binary schema.
///
/// # What Kynos emits, and why a generator cannot use it
///
/// A `Binary<M>` body or a `Served` response is described as `"schema": {}` — the empty schema,
/// which in JSON Schema means *any instance* and is the idiomatic 3.1 spelling for "these are
/// just bytes". It is not wrong. It is also not actionable: `spargen` refuses a raw-byte media
/// type whose schema it cannot recognise as byte-shaped, because the alternative is guessing —
/// and guessing wrong on a ciphertext body means decoding a blob as UTF-8.
///
/// So the empty schema is filled in with the marker every OpenAPI generator recognises:
/// `{"type": "string", "format": "binary"}`. This **adds** description rather than removing any:
/// the set of instances is unchanged, and a reader who ignores `format` sees the same document.
///
/// `contentEncoding: base64` would also satisfy the generator and would be a **lie** — these
/// bodies are raw octets on the wire, not base64 text, and a client that believed the annotation
/// would decode every blob to nothing.
///
/// Only an *empty* schema is filled. A media object that already describes its payload is left
/// exactly as the router emitted it, so this can never overwrite a real declaration.
///
/// Owed upstream, like the problem-extension schema seam: Kynos knows the body is bytes — that is
/// what `Binary<M>` means — so it is the natural place to say so.
pub(crate) fn describe_raw_byte_payloads(document: &mut Document) {
    for item in document.paths.items.values_mut() {
        let slots: Vec<&mut Option<Box<kynos::openapi::Operation>>> = vec![
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.options,
            &mut item.head,
            &mut item.patch,
            &mut item.trace,
            &mut item.query,
        ];
        for operation in slots.into_iter().filter_map(|slot| slot.as_deref_mut()) {
            if let Some(kynos::openapi::RefOr::Item(body)) = operation.request_body.as_mut() {
                for media in RAW_BYTE_MEDIA {
                    // A referenced media type is a component this crate does not emit.
                    if let Some(kynos::openapi::RefOr::Item(entry)) = body.content.get_mut(*media) {
                        fill_binary(&mut entry.schema);
                    }
                }
            }
            for response in operation.responses.responses.values_mut() {
                let kynos::openapi::RefOr::Item(response) = response else {
                    continue;
                };
                for media in RAW_BYTE_MEDIA {
                    if let Some(kynos::openapi::RefOr::Item(entry)) =
                        response.content.get_mut(*media)
                    {
                        fill_binary(&mut entry.schema);
                    }
                }
            }
        }
    }
}

/// The binary marker, when the media object carries no schema of its own.
fn fill_binary(schema: &mut Option<Schema>) {
    // No schema at all, `true`, and an object with no keywords are the three spellings of "any
    // instance"; Kynos emits the last. Anything else is a real declaration and is left alone.
    let empty = match schema {
        None | Some(Schema::Bool(true)) => true,
        Some(Schema::Object(object)) => **object == kynos::openapi::SchemaObject::default(),
        Some(Schema::Bool(false)) => false,
    };
    if !empty {
        return;
    }
    *schema = Some(
        serde_json::from_value(serde_json::json!({
            "type": "string",
            "format": "binary",
        }))
        .expect("a literal binary schema is a schema"),
    );
}

/// The contract every operation shares, as the document's `info.description`: protocol
/// negotiation and the operations exempt from its gate, the one bearer scheme, and how a
/// rejection is coded and mapped to a status.
///
/// Kept in `contract.md` beside this module so it is read and reviewed as prose, and emitted
/// into the document so the generated REST reference and every generated client carry it from
/// the one place the server defines it.
pub(crate) const CONTRACT: &str = include_str!("contract.md");

/// Sets the document's description to [`CONTRACT`].
pub(crate) fn describe_contract(document: &mut Document) {
    document.info.description = Some(CONTRACT.trim_end().to_owned());
}

/// Files the protocol window's three response headers under every response (issue #404).
///
/// [`crate::negotiation::Negotiation`] attaches `X-Capsule-Protocol-Min`, `-Max` and
/// `X-Capsule-Min-Client-Build` to **every** response it forwards, and it forwards everything —
/// a short-circuit from an inner interceptor, an extractor's rejection, a handler's answer.
/// Kynos describes an interceptor's `Adds` at `StatusPattern::Success` only
/// (`kynos/src/middleware/erased.rs`), so without this the document would promise the headers
/// on a `200` and stay silent on the `426` where a client most needs them.
///
/// The declarations come from [`crate::negotiation::response_header_declarations`] — the same
/// source the interceptor's own description uses — and a response that already declares a
/// header under one of these names is left exactly as the router emitted it, so this can never
/// overwrite what Kynos said.
pub(crate) fn describe_negotiation_headers(document: &mut Document) {
    declare_on_every_response(
        document,
        &crate::negotiation::response_header_declarations(),
    );
}

/// Files `X-Request-Id` under every response.
///
/// [`crate::request_span::RequestSpan`] is the root router's outermost interceptor and attaches
/// the header to everything it forwards, so the gap [`describe_negotiation_headers`] closes for
/// the protocol window is the same gap here: Kynos would declare it on success responses only.
/// The declaration is [`crate::request_span::response_header_declaration`], the one the
/// interceptor's own description uses.
pub(crate) fn describe_request_id_header(document: &mut Document) {
    declare_on_every_response(
        document,
        &[crate::request_span::response_header_declaration()],
    );
}

/// Declares each `(name, header)` on every response that does not already declare it.
///
/// A response that declares a header under one of these names, in any case, is left exactly as
/// the router emitted it, so this can never overwrite what Kynos said.
fn declare_on_every_response(
    document: &mut Document,
    declarations: &[(&'static str, kynos::openapi::Header)],
) {
    for item in document.paths.items.values_mut() {
        let slots: Vec<&mut Option<Box<kynos::openapi::Operation>>> = vec![
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.options,
            &mut item.head,
            &mut item.patch,
            &mut item.trace,
            &mut item.query,
        ];
        for operation in slots.into_iter().filter_map(|slot| slot.as_deref_mut()) {
            let responses = operation
                .responses
                .responses
                .values_mut()
                .chain(operation.responses.default_response.iter_mut());
            for response in responses {
                let kynos::openapi::RefOr::Item(response) = response else {
                    continue;
                };
                for (name, header) in declarations {
                    let declared = response
                        .headers
                        .keys()
                        .any(|existing| existing.eq_ignore_ascii_case(name));
                    if !declared {
                        response.headers.insert(
                            (*name).to_owned(),
                            kynos::openapi::RefOr::Item(header.clone()),
                        );
                    }
                }
            }
        }
    }
}

/// Files `Retry-After` under exactly the responses that carry it.
///
/// [`crate::problem::RetryAfter`] attaches the header to a problem that names a retry instant,
/// and to nothing else. Kynos describes an interceptor's `Adds` on success responses only, which
/// for this header is precisely backwards: it would promise `Retry-After` on every `200` and say
/// nothing on the `429` a client is waiting out. So the walk removes it from every response whose
/// problem carries no `retry_after` member — which is every success — and declares it on every
/// response [`EXTRAS`] says does carry one.
pub(crate) fn describe_retry_after_header(document: &mut Document) {
    let header: kynos::openapi::Header = serde_json::from_value(serde_json::json!({
        "description": "Seconds to wait before retrying (RFC 9110 delta-seconds): the problem's \
                        `retry_after` instant, measured from the server's clock.",
        "schema": { "type": "integer", "format": "uint64", "minimum": 0 },
    }))
    .expect("a literal header object is a header");

    for item in document.paths.items.values_mut() {
        let slots: Vec<&mut Option<Box<kynos::openapi::Operation>>> = vec![
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.options,
            &mut item.head,
            &mut item.patch,
            &mut item.trace,
            &mut item.query,
        ];
        for operation in slots.into_iter().filter_map(|slot| slot.as_deref_mut()) {
            let operation_id = operation.operation_id.clone().unwrap_or_default();
            for (key, response) in &mut operation.responses.responses {
                let kynos::openapi::RefOr::Item(response) = response else {
                    continue;
                };
                let carries = key.parse::<u16>().is_ok_and(|status| {
                    EXTRAS.iter().any(|extra| {
                        extra.operation == operation_id
                            && extra.status == status
                            && extra
                                .members
                                .iter()
                                .any(|member| member.name == crate::problem::RETRY_AFTER_MEMBER)
                    })
                });
                response.headers.retain(|name, _| {
                    !name.eq_ignore_ascii_case(crate::problem::RETRY_AFTER_HEADER)
                });
                if carries {
                    response.headers.insert(
                        crate::problem::RETRY_AFTER_HEADER.to_owned(),
                        kynos::openapi::RefOr::Item(header.clone()),
                    );
                }
            }
        }
    }
}

/// Files `X-Capsule-Committed` under the chunk route's `409`, where
/// [`crate::routes::upload::CommittedOnRefusal`] attaches it.
///
/// The interceptor's header is one Kynos describes on success responses only, and the chunk's
/// `204` already declares the same header itself, required. So the one refusal that carries it
/// — `range_conflict`, among the `409`s — is declared here, optional, as the [`EXTRAS`] row's
/// `committed` member is.
pub(crate) fn describe_refusal_committed_header(document: &mut Document) {
    let header: kynos::openapi::Header = serde_json::from_value(serde_json::json!({
        "description": "On `error.upload.range_conflict`, the session's committed set to re-plan \
                        from: comma-separated inclusive byte ranges, as `HEAD` spells it. Absent \
                        on every other refusal.",
        "schema": { "type": "string" },
    }))
    .expect("a literal header object is a header");

    for item in document.paths.items.values_mut() {
        let Some(operation) = item.patch.as_deref_mut() else {
            continue;
        };
        if operation.operation_id.as_deref() != Some("append_chunk") {
            continue;
        }
        if let Some(kynos::openapi::RefOr::Item(response)) =
            operation.responses.responses.get_mut("409")
        {
            response.headers.insert(
                "X-Capsule-Committed".to_owned(),
                kynos::openapi::RefOr::Item(header.clone()),
            );
        }
    }
}

pub(crate) fn describe_problem_extensions(document: &mut Document) {
    let Some(base) = document.components.schemas.get(BASE).cloned() else {
        return;
    };

    document
        .components
        .schemas
        .insert(CODED.to_owned(), extended(&base, CODED, &[]));
    for extra in EXTRAS {
        document.components.schemas.insert(
            extra.component.to_owned(),
            extended(&base, extra.component, extra.members),
        );
    }

    for item in document.paths.items.values_mut() {
        let slots: Vec<&mut Option<Box<kynos::openapi::Operation>>> = vec![
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.options,
            &mut item.head,
            &mut item.patch,
            &mut item.trace,
            &mut item.query,
        ];
        for operation in slots.into_iter().filter_map(|slot| slot.as_deref_mut()) {
            point_at_capsule_problems(operation);
        }
    }
}

/// Repoints one operation's problem responses.
fn point_at_capsule_problems(operation: &mut kynos::openapi::Operation) {
    let operation_id = operation.operation_id.clone().unwrap_or_default();
    for (key, response) in &mut operation.responses.responses {
        let kynos::openapi::RefOr::Item(response) = response else {
            // A referenced response is a component this crate does not emit; nothing in
            // Capsule's surface produces one, and rewriting through a reference would edit
            // every operation sharing it rather than this one.
            continue;
        };
        // A referenced media type is skipped for the reason a referenced response is.
        let Some(kynos::openapi::RefOr::Item(media)) = response.content.get_mut(PROBLEM_JSON)
        else {
            continue;
        };
        let component = key
            .parse::<u16>()
            .ok()
            .and_then(|status| {
                EXTRAS
                    .iter()
                    .find(|extra| extra.operation == operation_id && extra.status == status)
            })
            .map_or(CODED, |extra| extra.component);
        media.schema = Some(reference(component));
    }
}

/// A `$ref` to a component schema.
fn reference(component: &str) -> Schema {
    Schema::Object(Box::new(kynos::openapi::SchemaObject {
        reference: Some(format!("#/components/schemas/{component}")),
        ..Default::default()
    }))
}

/// `Problem`, plus a required `code` and whatever `members` adds.
///
/// Derived from the emitted base rather than restated, so a change to what Kynos puts in a
/// problem reaches these without anyone editing this file.
fn extended(base: &Schema, title: &str, members: &[Member]) -> Schema {
    let Schema::Object(base) = base else {
        return base.clone();
    };
    let mut object = (**base).clone();
    object.title = Some(title.to_owned());

    object.properties.insert(
        crate::problem::CODE_MEMBER.to_owned(),
        member_schema(
            "string",
            None,
            false,
            "The stable `error.*` catalog code. The client localizes this; `detail` stays \
             English. Present on every problem this server renders.",
        ),
    );
    let required = object.required.get_or_insert_with(Vec::new);
    if !required
        .iter()
        .any(|name| name == crate::problem::CODE_MEMBER)
    {
        required.push(crate::problem::CODE_MEMBER.to_owned());
    }

    // Declared on every problem and **not** required: the server stamps it on every one it
    // sends, but a native client must stay lenient toward a server that predates it, and a
    // required member a generated decoder cannot find would discard the `code` with it.
    object.properties.insert(
        crate::problem::REQUEST_ID_MEMBER.to_owned(),
        member_schema(
            // No `format: uuid`, for the reason `request_span`'s header schema gives.
            "string",
            None,
            false,
            "The UUIDv7 this server minted for the request, as the `X-Request-Id` header \
             carries it. Quote it when reporting the failure: it names the request's log lines.",
        ),
    );

    for member in members {
        object.properties.insert(
            member.name.to_owned(),
            member_schema(
                member.json_type,
                member.format,
                member.nullable,
                member.description,
            ),
        );
    }

    Schema::Object(Box::new(object))
}

/// One member's schema.
fn member_schema(
    json_type: &str,
    format: Option<&str>,
    nullable: bool,
    description: &str,
) -> Schema {
    let types = if nullable {
        serde_json::json!([json_type, "null"])
    } else {
        serde_json::json!(json_type)
    };
    let mut schema = serde_json::json!({
        "type": types,
        "description": description,
    });
    if let Some(format) = format {
        schema["format"] = serde_json::json!(format);
    }
    serde_json::from_value(schema).expect("a literal member schema is a schema")
}

#[cfg(test)]
mod tests;
