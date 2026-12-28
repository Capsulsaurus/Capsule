use serde_json::json;

use super::*;
use crate::domain::{GeoBox, GeoDisc};
use crate::search::fold;

const TRIP: Uuid = Uuid::from_u128(0xA1);
const PHONE: Uuid = Uuid::from_u128(0xD1);

/// One album, one label, one place, one device.
struct Fixed;

fn kyoto() -> GpsTerm {
    GpsTerm::Near(GeoDisc::new(35.0, 135.75, 20_000.0).unwrap())
}

impl Names for Fixed {
    fn word(&self, text: &str) -> Resolution {
        let is_in = |name: &str| name.contains(&fold(text));
        Resolution {
            known: ["trip to japan", "beach", "kyoto"].into_iter().any(is_in),
            albums: is_in("trip to japan").then_some(TRIP).into_iter().collect(),
            places: is_in("kyoto").then(kyoto).into_iter().collect(),
        }
    }

    fn albums(&self, name: &str) -> Vec<Uuid> {
        let found = fold(name) == "trip to japan";
        found.then_some(TRIP).into_iter().collect()
    }

    fn devices(&self, name: &str) -> Vec<Uuid> {
        (name == "phone").then_some(PHONE).into_iter().collect()
    }

    fn has_label(&self, name: &str) -> bool {
        fold(name) == "beach"
    }

    fn place(&self, name: &str) -> Option<GpsTerm> {
        (fold(name) == "kyoto").then(kyoto)
    }

    fn nearest(&self, text: &str, _: &[NameKind]) -> Option<String> {
        (text == "beahc").then(|| "Beach".to_owned())
    }
}

fn run(text: &str) -> Compiled {
    compile(&Query::parse(text), &Fixed, false)
}

fn wire(text: &str) -> serde_json::Value {
    serde_json::to_value(run(text).predicate).unwrap()
}

/// Every qualifier, lowered to its term.
#[test]
fn every_filter_has_its_term() {
    let term = |field: &str, of: serde_json::Value| json!({"term": {"field": field, "match": of}});
    let near = json!({"near": [35.0, 135.75, 20_000.0]});
    for (text, expected) in [
        ("#beach", term("tags_user", json!({"contains": "beach"}))),
        ("@beach", term("tags_user", json!({"contains": "beach"}))),
        (
            "in:\"trip to japan\"",
            term("album_id", json!({"contains": TRIP})),
        ),
        ("camera:x100", term("camera", json!({"matches": "x100"}))),
        ("lens:50mm", term("lens", json!({"matches": "50mm"}))),
        ("from:nikon", term("camera", json!({"matches": "nikon"}))),
        ("near:kyoto", term("gps", near.clone())),
        (
            "before:2024",
            term("capture_time", json!({"before": "2024-01-01T00:00:00"})),
        ),
        (
            "after:2024",
            term("capture_time", json!({"after": "2025-01-01T00:00:00"})),
        ),
        (
            "on:2024-06",
            term(
                "capture_time",
                json!({"in_range": ["2024-06-01T00:00:00", "2024-07-01T00:00:00"]}),
            ),
        ),
        ("has:location", term("gps", json!({"exists": true}))),
        ("has:caption", term("presence", json!({"caption": true}))),
        ("has:label", term("presence", json!({"tags_user": true}))),
        (
            "has:video",
            term("media_kind", json!({"in": ["video", "live"]})),
        ),
        ("is:favorite", term("rating", json!({"eq": 5}))),
        ("is:pick", term("cull", json!({"is": "pick"}))),
        ("is:neutral", term("cull", json!({"is": "neutral"}))),
        ("is:reject", term("cull", json!({"is": "reject"}))),
        ("is:raw", term("content_type", json!({"eq": "raw"}))),
        ("is:photo", term("media_kind", json!({"eq": "photo"}))),
        ("is:video", term("media_kind", json!({"eq": "video"}))),
        ("is:live", term("media_kind", json!({"eq": "live"}))),
        (
            "is:screenshot",
            term("media_subtype", json!({"eq": "screenshot"})),
        ),
        ("rating:>=4", term("rating", json!({"gte": 4}))),
        (
            "iso:>3200",
            term("capture_settings.iso", json!({"gte": 3201})),
        ),
        ("iso:<0", json!({"any": []})),
        (
            "-#beach",
            json!({"not": term("tags_user", json!({"contains": "beach"}))}),
        ),
        ("", json!({"all": []})),
    ] {
        assert_eq!(wire(text), expected, "{text}");
        assert_eq!(run(text).diagnostics, [], "{text}");
        assert_eq!(run(text).predicate.validate(), Ok(()), "{text}");
    }
    assert_eq!(
        wire("from:phone"),
        json!({"any": [
            term("camera", json!({"matches": "phone"})),
            term("device_id", json!({"contains": PHONE})),
        ]})
    );
}

#[test]
fn a_word_looks_in_names_captions_and_places() {
    let compiled = run("Kyoto");
    let Predicate::Any(any) = &compiled.predicate else {
        panic!("{compiled:?}")
    };
    assert!(any.contains(&Predicate::Term(Term::Gps(kyoto()))));
    assert!(any.contains(&Predicate::Term(Term::Text(TextMatch::Matches(
        "Kyoto".into()
    )))));
    let Predicate::Any(any) = run("trip").predicate else {
        panic!()
    };
    assert!(any.contains(&Predicate::Term(Term::Album(SetMatch::Contains(TRIP)))));
}

#[test]
fn a_misspelt_word_is_read_as_the_closest_name_and_says_so() {
    let compiled = run("beahc -kyoto");
    assert_eq!(
        compiled.words,
        [Word {
            text: "beahc".into(),
            read_as: Some("Beach".into())
        }]
    );
    let terms = compiled.predicate.terms();
    assert!(terms.contains(&&Term::Text(TextMatch::Matches("Beach".into()))));
}

#[test]
fn a_name_nothing_has_matches_nothing_and_suggests() {
    let compiled = run("@beahc");
    assert_eq!(compiled.predicate, nothing());
    assert_eq!(
        compiled.diagnostics[0].kind,
        DiagnosticKind::Unresolved {
            suggestion: Some("Beach".into())
        }
    );
    for text in ["in:x", "near:x", "person:ana"] {
        assert_eq!(run(text).predicate, nothing(), "{text}");
        assert_eq!(run(text).diagnostics.len(), 1, "{text}");
    }
}

#[test]
fn hidden_is_never_searched_outside_its_view() {
    for text in ["is:hidden", "beach OR is:hidden", "-is:hidden"] {
        let compiled = run(text);
        assert_eq!(compiled.predicate, nothing(), "{text}");
        assert_eq!(
            compiled.diagnostics[0].kind,
            DiagnosticKind::HiddenElsewhere
        );
    }
    let gated = compile(&Query::parse("is:hidden"), &Fixed, true);
    assert_eq!(gated.predicate, Predicate::Term(Term::Hidden(Is::Is(true))));
}

#[test]
fn what_does_not_fit_is_left_out_and_reported() {
    let compiled = run(&"w ".repeat(40));
    assert_eq!(compiled.predicate.validate(), Ok(()));
    assert_eq!(compiled.words.len(), 21);
    assert_eq!(compiled.diagnostics.len(), 19);

    let too_long = run(&"x".repeat(300));
    assert_eq!(too_long.predicate, nothing());
    assert_eq!(too_long.diagnostics[0].kind, DiagnosticKind::TooMany);
}

/// What is saved decodes to what ran, whatever the query.
#[test]
fn a_saved_predicate_is_the_live_one() {
    let area = GpsTerm::Within(GeoBox::new(-10.5, 170.25, 0.1, -170.0).unwrap());
    for predicate in [
        run("beach OR (kyoto -is:raw) after:2024 rating:>2").predicate,
        Predicate::Term(Term::Gps(area)),
    ] {
        let json = serde_json::to_string(&predicate).unwrap();
        assert_eq!(serde_json::from_str::<Predicate>(&json).unwrap(), predicate);
        let cbor = crate::cbor::to_canonical_vec(&predicate).unwrap();
        assert_eq!(
            crate::cbor::from_slice::<Predicate>(&cbor).unwrap(),
            predicate
        );
    }
}
