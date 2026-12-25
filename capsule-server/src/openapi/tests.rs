//! The document says what the server sends.

use std::collections::BTreeSet;

use super::*;

/// The document, as the committed contract is generated from it.
fn document() -> Document {
    crate::openapi().expect("the router describes itself")
}

/// Every problem response in the document is a *Capsule* problem, and every Capsule problem
/// requires `code`.
///
/// Over the document rather than per handler, for the same reason the document is gated as a
/// whole: a per-handler assertion passes on the operations somebody remembered.
#[test]
fn every_problem_response_declares_the_code_a_client_localizes() {
    let document = document();
    let json = serde_json::to_value(&document).expect("a document serializes");
    let schemas = &json["components"]["schemas"];

    let mut checked = 0_usize;
    for (path, item) in json["paths"].as_object().expect("paths") {
        for (method, operation) in item.as_object().expect("a path item") {
            let Some(responses) = operation.get("responses").and_then(|r| r.as_object()) else {
                continue;
            };
            for (status, response) in responses {
                let Some(media) = response.pointer("/content/application~1problem+json") else {
                    continue;
                };
                let reference = media["schema"]["$ref"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{method} {path} {status}: no problem schema ref"));
                let name = reference
                    .strip_prefix("#/components/schemas/")
                    .expect("a local component reference");
                assert_ne!(
                    name, BASE,
                    "{method} {path} {status} points at the framework's bare problem, so the \
                     `code` a client is supposed to switch on is invisible in the contract"
                );
                let required = schemas[name]["required"]
                    .as_array()
                    .expect("a required list");
                assert!(
                    required
                        .iter()
                        .any(|member| member == crate::problem::CODE_MEMBER),
                    "{name} does not require `code`"
                );
                assert_eq!(
                    schemas[name]["properties"]["code"]["type"], "string",
                    "{name} describes `code` as something other than a string"
                );
                checked += 1;
            }
        }
    }

    assert!(
        checked > 50,
        "only {checked} problem responses were found, which means this walk stopped seeing the \
         document rather than that the surface shrank"
    );
}

/// Every row of the table names a response that exists.
///
/// The table is a second statement of a fact that lives in the Rust types, so it can go stale in
/// two directions. This catches one of them — a row naming an operation that was renamed, or a
/// status that stopped being declared — and the module docs say plainly that nothing catches the
/// other.
#[test]
fn every_row_names_a_response_that_exists() {
    let json = serde_json::to_value(document()).expect("a document serializes");

    for extra in EXTRAS {
        let mut found = false;
        for item in json["paths"].as_object().expect("paths").values() {
            for operation in item.as_object().expect("a path item").values() {
                if operation["operationId"] != serde_json::json!(extra.operation) {
                    continue;
                }
                let key = extra.status.to_string();
                found = operation
                    .pointer(&format!(
                        "/responses/{key}/content/application~1problem+json"
                    ))
                    .is_some();
                assert!(
                    found,
                    "`{}` declares no {} problem response, so this row is stale",
                    extra.operation, extra.status
                );
            }
        }
        assert!(
            found,
            "no operation is called `{}`, so this row is stale",
            extra.operation
        );
    }
}

/// The extension members really reach the document.
#[test]
fn the_structured_members_a_client_merges_on_are_described() {
    let json = serde_json::to_value(document()).expect("a document serializes");
    let schemas = &json["components"]["schemas"];

    for extra in EXTRAS {
        for member in extra.members {
            let described = &schemas[extra.component]["properties"][member.name];
            assert!(
                !described.is_null(),
                "{} does not describe `{}`",
                extra.component,
                member.name
            );
            if member.nullable {
                assert_eq!(
                    described["type"],
                    serde_json::json!([member.json_type, "null"]),
                    "{}.{} is absent on some variants, so it has to be nullable",
                    extra.component,
                    member.name
                );
            } else {
                assert_eq!(described["type"], serde_json::json!(member.json_type));
            }
        }
    }

    // The `existing_asset` member, named by hand because it is the member the SDK's merge path
    // switches on.
    assert_eq!(
        schemas["UploadCreateConflictProblem"]["properties"]["existing_asset"]["type"],
        serde_json::json!(["string", "null"])
    );
}

/// The Capsule problems are derived from the framework's, not restated beside it.
///
/// If Kynos changes what a problem carries, these follow — which is the property that keeps this
/// module from becoming a second, drifting definition of an RFC 9457 body.
#[test]
fn the_capsule_problems_carry_everything_the_base_one_does() {
    let json = serde_json::to_value(document()).expect("a document serializes");
    let schemas = &json["components"]["schemas"];
    let base = schemas[BASE]["properties"].as_object().expect("properties");

    for name in std::iter::once(CODED).chain(EXTRAS.iter().map(|extra| extra.component)) {
        let derived = schemas[name]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{name} has no properties"));
        for (member, schema) in base {
            assert_eq!(
                derived.get(member),
                Some(schema),
                "{name} lost or changed the base problem's `{member}`"
            );
        }
        for member in schemas[BASE]["required"].as_array().expect("required") {
            assert!(
                schemas[name]["required"]
                    .as_array()
                    .expect("required")
                    .contains(member),
                "{name} dropped the base problem's required `{member}`"
            );
        }
    }
}

/// **Every write declares the early-data `425`, and no read does** (design/networking.md, HTTP
/// Transport). The refusal is mounted per group, so this is what catches a new group of writes
/// that forgot it, or a read placed behind it.
#[test]
fn the_early_data_refusal_is_declared_on_every_write_and_no_read() {
    let json = serde_json::to_value(document()).expect("a document serializes");

    let (mut writes, mut reads) = (0_usize, 0_usize);
    for (path, item) in json["paths"].as_object().expect("paths") {
        for (method, operation) in item.as_object().expect("a path item") {
            let Some(responses) = operation.get("responses").and_then(|r| r.as_object()) else {
                continue;
            };
            let declared = responses.contains_key("425");
            if matches!(method.as_str(), "get" | "head" | "options" | "trace") {
                assert!(!declared, "{method} {path} is safe and declares a 425");
                reads += 1;
            } else {
                assert!(declared, "{method} {path} is a write and declares no 425");
                writes += 1;
            }
        }
    }
    assert!(
        writes > 0 && reads > 0,
        "both kinds of operation were checked"
    );
}

/// The document carries the shared contract as its description, and is dated by the protocol it
/// describes.
#[test]
fn the_document_describes_the_shared_contract() {
    assert_eq!(
        document().info.version,
        capsule_core::crypto::primitives::PROTOCOL_VERSION
    );
    assert_eq!(
        document().info.description.as_deref(),
        Some(CONTRACT.trim_end())
    );
}

/// **The contract names every operation exempt from the protocol gate.** An operation that does
/// not require `X-Capsule-Protocol` skips the gate; the description must list it by its own path,
/// or for the well-known, share and drop families by the family. A new route outside those
/// families that skips the gate fails here; one inside them is covered by the family's line, and
/// `tests/conformance.rs` pins the exact exempt set.
#[test]
fn the_contract_lists_every_operation_the_protocol_gate_exempts() {
    let json = serde_json::to_value(document()).expect("a document serializes");

    let mut exempt = 0_usize;
    for (path, item) in json["paths"].as_object().expect("paths") {
        for (method, operation) in item.as_object().expect("a path item") {
            let gated = operation
                .get("parameters")
                .and_then(|p| p.as_array())
                .is_some_and(|parameters| {
                    parameters.iter().any(|parameter| {
                        parameter["in"] == "header"
                            && parameter["name"] == "X-Capsule-Protocol"
                            && parameter["required"] == true
                    })
                });
            if gated {
                continue;
            }
            exempt += 1;
            let named_by = ["/.well-known/capsule/", "/s/{opaque_id}", "/d/{opaque_id}"]
                .into_iter()
                .find(|family| path.starts_with(family))
                .map_or_else(
                    || path.clone(),
                    |family| family.replace("capsule/", "capsule/*"),
                );
            assert!(
                CONTRACT.contains(&format!("{named_by}`")),
                "{method} {path} skips the protocol gate and contract.md does not list it"
            );
        }
    }
    assert!(exempt > 0, "the exempt operations were checked");
}

/// Every instant the contract carries, each a thing that happened or a claim somebody signed.
///
/// A deadline is never one of them (design/filesystem/operations.md, CK1): it is a number of
/// seconds, which a client with a wrong clock reads like any other. A new row here is a decision
/// that the field is no deadline.
const INSTANTS: &[(&str, &str)] = &[
    ("ActivityEventView", "at"),
    ("AssetReceipt", "received_at"),
    ("BlockResponse", "since"),
    ("CohortView", "first_seen"),
    ("CohortView", "last_seen"),
    ("DeprecationResponse", "announced_at"),
    // A date the operator announces. The negotiation window is what refuses a version, so nothing
    // judges this against a clock.
    ("DeprecationResponse", "cutoff"),
    ("DropPassphraseProof", "sent_at"),
    // Which key signed the store, not a time.
    ("EscrowRevision", "signed_by"),
    ("EscrowRevision", "stored_at"),
    ("EscrowedAlbumKeys", "stored_at"),
    ("FederatedReportRequest", "reported_at"),
    ("FederatedReportResponse", "received_at"),
    ("InboxEntryResponse", "received_at"),
    // The signed manifest's own field, which the server checks against the signed bytes.
    ("ManifestEnvelope", "retention_until"),
    ("ManifestEnvelope", "timestamp"),
    ("MintedCapabilityResponse", "issued_at"),
    ("ModerationEventResponse", "at"),
    ("ModerationRecordResponse", "suspended_since"),
    ("ProfileResponse", "created_at"),
    ("PublishedKeyResponse", "active_from"),
    ("PullHintRequest", "sent_at"),
    ("PullHintResponse", "received_at"),
    ("PulledAssetView", "timestamp"),
    ("ReauthenticateResponse", "authenticated_at"),
    ("RevokedJtiResponse", "generated_at"),
    ("SessionSummary", "created_at"),
    ("SessionSummary", "last_progress_at"),
    ("SessionView", "authenticated_at"),
    ("SessionView", "created_at"),
    ("SessionView", "last_active_at"),
    ("StorageVerdictResponse", "checked_at"),
    ("StoreAlbumKeysResponse", "stored_at"),
    ("StoreEscrowResponse", "stored_at"),
    ("SubscriptionView", "failing_since"),
    ("SubscriptionView", "issued_at"),
    ("SubscriptionView", "subscribed_at"),
    ("SyncEntry", "changed_at"),
    ("UploadLinkResponse", "created_at"),
    ("UploadLinkResponse", "revoked_at"),
];

/// A field that names or describes an instant is one of [`INSTANTS`], and what expires is a whole
/// number of seconds.
#[test]
fn no_deadline_crosses_the_wire_as_an_instant() {
    let json = serde_json::to_value(document()).expect("a document serializes");
    let schemas = json["components"]["schemas"]
        .as_object()
        .expect("the document has schemas");
    let mut instants = BTreeSet::new();
    let mut durations = 0;
    for (schema, body) in schemas {
        let Some(properties) = body["properties"].as_object() else {
            continue;
        };
        for (field, property) in properties {
            let described = property["description"].as_str().unwrap_or_default();
            let names_an_instant = ["_at", "_by", "_until", "_since", "not_after", "timestamp"]
                .iter()
                .any(|suffix| field.ends_with(suffix));
            let says_an_instant = ["RFC 3339", "Unix", "instant"]
                .iter()
                .any(|word| described.contains(word));
            if says_an_instant || names_an_instant {
                instants.insert((schema.as_str(), field.as_str()));
            }
            if field.ends_with("expires_in") {
                durations += 1;
                assert!(
                    property["type"].to_string().contains("integer"),
                    "{schema}.{field}"
                );
                assert!(described.contains("seconds"), "{schema}.{field}");
            }
        }
    }
    let expected: BTreeSet<_> = INSTANTS.iter().copied().collect();
    assert_eq!(instants, expected);
    assert!(durations > 10, "{durations} deadlines were read");
}
