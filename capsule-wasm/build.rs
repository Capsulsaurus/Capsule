//! Build-time generation of the web client's API client, and of the TypeScript that names its
//! bodies.
//!
//! `spargen` lowers the committed `capsule-server/openapi.json`, as it does for `capsule-sdk`,
//! narrowed to the operations [`KEPT`] lists: the SDK itself is not a browser crate (it links the
//! library's SQLite and a TLS stack), and every operation left out is bytes a guest does not
//! download to open a share link. The narrowing is computed from the document, so an operation the
//! contract adds later is not compiled in unnoticed.
//!
//! The same document also yields `contract.d.ts`: one interface per schema those operations send
//! or answer in JSON, which `api.rs` hands to `wasm-bindgen`. So a body the contract changes is a
//! type error in `capsule-web`, and nobody restates a shape there.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use serde_json::Value;

/// The operations the web client calls, as `(method, path)` in the document.
const KEPT: &[(&str, &str)] = &[
    // Signing in and out.
    ("post", "/v1/auth/register"),
    ("post", "/v1/auth/login"),
    ("post", "/v1/auth/login/verify-totp"),
    ("post", "/v1/auth/oidc/authorize"),
    ("post", "/v1/auth/oidc/callback"),
    ("post", "/v1/auth/refresh"),
    ("post", "/v1/auth/logout"),
    ("get", "/.well-known/capsule/server-info"),
    // The account.
    ("get", "/v1/auth/profile"),
    ("patch", "/v1/auth/profile"),
    ("post", "/v1/auth/password"),
    ("post", "/v1/auth/totp/enroll"),
    ("post", "/v1/auth/totp/verify-enrollment"),
    ("post", "/v1/auth/totp/disable"),
    ("get", "/v1/auth/devices"),
    // The library.
    ("get", "/v1/sync"),
    ("get", "/v1/blob/{hash}"),
    // A share link.
    ("get", "/s/{opaque_id}"),
    ("get", "/s/{opaque_id}/wrapped-secret"),
    ("get", "/s/{opaque_id}/blob/{hash}"),
    // A guest drop.
    ("post", "/d/{opaque_id}"),
    ("patch", "/d/{opaque_id}/{upload_id}"),
    ("get", "/d/{opaque_id}/{upload_id}"),
];

/// Writing to a `String` cannot fail.
const WRITES: &str = "a String takes every write";

fn main() {
    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
    );
    let spec = manifest_dir.join("../capsule-server/openapi.json");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    println!("cargo:rerun-if-changed={}", spec.display());
    println!("cargo:rerun-if-changed=build.rs");

    let document: Value = serde_json::from_slice(
        &std::fs::read(&spec).expect("the committed openapi.json is readable"),
    )
    .expect("the committed openapi.json is JSON");
    for (method, path) in KEPT {
        assert!(
            document["paths"][path].get(method).is_some(),
            "the web client calls {method} {path}, and the committed document no longer declares it"
        );
    }

    std::fs::write(out.join("contract.d.ts"), contract(&document)).expect("OUT_DIR is writable");
    generate_client(&document, &spec, &out.join("api_client.rs"));
}

/// Generate the client for [`KEPT`] alone.
fn generate_client(document: &Value, spec: &std::path::Path, out: &std::path::Path) {
    let utf8 = |path: &std::path::Path| path.to_str().expect("a UTF-8 path").to_owned();
    let mut narrowed = spargen::Spec::new(utf8(spec))
        .with_uuid(spargen::UuidMapping::String)
        .with_datetime(spargen::DateTimeBackend::Jiff)
        .with_closed_enums(spargen::StringEnums::Closed);
    for (path, item) in document["paths"]
        .as_object()
        .expect("the document declares paths")
    {
        if KEPT.iter().all(|(_, kept)| kept != path) {
            narrowed = narrowed.add_omit_rule(spargen::OmitRule::path(path.clone()));
            continue;
        }
        for method in item.as_object().expect("a path item is an object").keys() {
            if KEPT.contains(&(method.as_str(), path.as_str())) {
                continue;
            }
            if let Some(method) = omit_method(method) {
                narrowed =
                    narrowed.add_omit_rule(spargen::OmitRule::operation(method, path.clone()));
            }
        }
    }
    let report = spargen::generate(&narrowed.build(utf8(out)));
    assert!(
        matches!(
            report.outcome(),
            spargen::Outcome::Generated | spargen::Outcome::Cached
        ),
        "spargen could not generate the web client's calls from {}: {report:#?}",
        spec.display()
    );
}

/// A path item's method key as an omit rule's method, or `None` for a key that is not one.
fn omit_method(key: &str) -> Option<spargen::OmitMethod> {
    Some(match key {
        "get" => spargen::OmitMethod::Get,
        "put" => spargen::OmitMethod::Put,
        "post" => spargen::OmitMethod::Post,
        "delete" => spargen::OmitMethod::Delete,
        "patch" => spargen::OmitMethod::Patch,
        "head" => spargen::OmitMethod::Head,
        _ => return None,
    })
}

/// The TypeScript interfaces of every JSON body the kept operations send or answer with success.
fn contract(document: &Value) -> String {
    let schemas = &document["components"]["schemas"];
    let mut named = BTreeMap::new();
    for (method, path) in KEPT {
        let operation = &document["paths"][path][method];
        let mut bodies = vec![&operation["requestBody"]];
        for (status, response) in operation["responses"]
            .as_object()
            .expect("an operation declares responses")
        {
            if status.starts_with('2') {
                bodies.push(response);
            }
        }
        for body in bodies {
            reach(
                schemas,
                &body["content"]["application/json"]["schema"],
                &mut named,
            );
        }
    }
    let mut out = String::new();
    for (name, schema) in named {
        // A string enum is written out where it is used.
        let Some(properties) = schema["properties"].as_object() else {
            continue;
        };
        out.push('\n');
        doc(&mut out, "", schema);
        writeln!(out, "export interface {name} {{").expect(WRITES);
        let required = schema["required"].as_array();
        for (member, value) in properties {
            doc(&mut out, "    ", value);
            let optional = if required.is_some_and(|names| names.iter().any(|n| n == member)) {
                ""
            } else {
                "?"
            };
            writeln!(
                out,
                "    readonly {member}{optional}: {};",
                spelled(schemas, value)
            )
            .expect(WRITES);
        }
        out.push_str("}\n");
    }
    out
}

/// Collect every named schema `schema` reaches.
fn reach<'a>(schemas: &'a Value, schema: &'a Value, named: &mut BTreeMap<&'a str, &'a Value>) {
    match schema {
        Value::Object(members) => {
            if let Some(name) = members.get("$ref").and_then(Value::as_str).map(name_of)
                && named.insert(name, &schemas[name]).is_none()
            {
                reach(schemas, &schemas[name], named);
            }
            for value in members.values() {
                reach(schemas, value, named);
            }
        }
        Value::Array(items) => {
            for value in items {
                reach(schemas, value, named);
            }
        }
        _ => {}
    }
}

fn name_of(reference: &str) -> &str {
    reference
        .strip_prefix("#/components/schemas/")
        .expect("a schema reference")
}

/// A schema as TypeScript spells it. A construct no body uses today is refused here, so it is
/// spelled on purpose when one does.
fn spelled(schemas: &Value, schema: &Value) -> String {
    if let Some(reference) = schema["$ref"].as_str() {
        let name = name_of(reference);
        if schemas[name]["enum"].is_array() {
            return spelled(schemas, &schemas[name]);
        }
        return name.to_owned();
    }
    let union = |of: &[Value], each: &dyn Fn(&Value) -> String| {
        of.iter().map(each).collect::<Vec<_>>().join(" | ")
    };
    if let Some(values) = schema["enum"].as_array() {
        return union(values, &Value::to_string);
    }
    if let Some(any) = schema["anyOf"].as_array() {
        return union(any, &|schema| spelled(schemas, schema));
    }
    let primitive = |kind: &Value| match kind.as_str() {
        Some("string") => "string".to_owned(),
        Some("integer" | "number") => "number".to_owned(),
        Some("boolean") => "boolean".to_owned(),
        Some("null") => "null".to_owned(),
        Some("array") => format!("Array<{}>", spelled(schemas, &schema["items"])),
        _ => panic!("no TypeScript spelling for {schema}"),
    };
    match &schema["type"] {
        Value::Array(kinds) => union(kinds, &primitive),
        kind => primitive(kind),
    }
}

/// The schema's description as a doc comment. A link relative to the server's source leads nowhere
/// from here, so its text stays and its target goes.
fn doc(out: &mut String, indent: &str, schema: &Value) {
    let Some(text) = schema["description"].as_str() else {
        return;
    };
    let mut text = text.to_owned();
    while let Some(at) = text.find("](../") {
        let end = at + text[at..].find(')').expect("a link closes");
        text.replace_range(at..=end, "");
        let open = text[..at].rfind('[').expect("a link opens");
        text.remove(open);
    }
    writeln!(out, "{indent}/**").expect(WRITES);
    for line in text.lines() {
        writeln!(out, "{indent} * {}", line.replace("*/", "* /")).expect(WRITES);
    }
    writeln!(out, "{indent} */").expect(WRITES);
}
