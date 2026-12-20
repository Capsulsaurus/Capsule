use super::*;

fn index() -> Value {
    let pack = |kind: &str, extra: Value| {
        let mut pack = json!({
            "url": "x.pw", "sha256": "00", "size_bytes": 1, "dir_sha256": "11", "kind": kind,
            "covers": ["*"], "requires": [], "fallback": [], "sources": ["geonames"],
        });
        for (key, value) in extra.as_object().unwrap() {
            pack[key] = value.clone();
        }
        pack
    };
    json!({
        "schema": 3, "version": "2027.01",
        "mirrors": ["https://example.org/2027.01/"],
        "sources": {
            "geonames": {"title": "GeoNames", "licence": "CC-BY-4.0"},
            "osm": {"title": "OpenStreetMap", "licence": "ODbL-1.0"},
        },
        "packs": {
            "world": pack("base", json!({})),
            "can": pack("country", json!({"fallback": ["world", "chn-sa"]})),
            "chn-sa": pack("country", json!({"share_alike": true, "sources": ["osm"]})),
            "usa-parks": pack("parks", json!({})),
            "parks-names-fr": pack("names", json!({"requires": ["usa-parks"]})),
            "world-admin": pack("admin", json!({})),
        },
    })
}

#[test]
fn only_what_a_name_is_made_from_is_pinned() {
    let pinned = pin(&index().to_string()).unwrap();
    let names: Vec<&String> = pinned["packs"].as_object().unwrap().keys().collect();
    assert_eq!(names, ["can", "world"]);
    let written: Value = serde_json::from_str(&render(&pinned).unwrap()).unwrap();
    assert_eq!(written, pinned);
    assert_eq!(pinned["packs"]["can"]["fallback"], json!(["world"]));
    assert_eq!(pinned["packs"]["world"]["sha256"], "00");
    assert!(pinned["packs"]["world"]["dir_sha256"].is_null());
    let sources: Vec<&String> = pinned["sources"].as_object().unwrap().keys().collect();
    assert_eq!(
        sources,
        ["geonames"],
        "the sources of what is left out go with it"
    );
}

#[test]
fn an_index_that_cannot_be_trusted_is_refused() {
    let refuse = |edit: fn(&mut Value), why: &str| {
        let mut index = index();
        edit(&mut index);
        let error = pin(&index.to_string()).unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
    };
    refuse(|i| i["mirrors"] = json!(["http://example.org/"]), "https");
    refuse(|i| i["mirrors"] = json!([]), "empty");
    refuse(|i| i["schema"] = json!(4), "schema");
    refuse(|i| i["packs"]["world"]["sha256"] = Value::Null, "sha256");
    refuse(
        |i| i["packs"]["world"]["sources"] = json!(["osm"]),
        "share-alike",
    );
    refuse(
        |i| i["packs"]["world"]["sources"] = json!(["new"]),
        "no source new",
    );
}
