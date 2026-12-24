use super::super::tests::sidecar;
use super::*;
use crate::metadata::crdt::{AddId, Stamp};
use crate::sidecar::{CameraId, CaptureSettings, StackMembership, StackRole};

const DEVICE: Uuid = Uuid::from_u128(0xD1);

fn stamp() -> Stamp {
    Stamp::new(1, "2026-05-31T12:00:00Z", DEVICE)
}

fn holds(predicate: &Predicate, sidecar: &SidecarV1, gated: bool) -> bool {
    predicate.matches(&AssetContext {
        labels: LabelContext {
            sidecar,
            stack: None,
            album: None,
        },
        album_id: Uuid::from_u128(0xA1),
        gated,
    })
}

fn is(term: Term, sidecar: &SidecarV1) -> bool {
    holds(&Predicate::Term(term), sidecar, false)
}

fn moment(text: &str) -> Moment {
    Moment::try_from(text.to_owned()).unwrap()
}

#[test]
fn empty_lists_and_not() {
    let s = sidecar();
    assert!(holds(&Predicate::All(vec![]), &s, false));
    assert!(!holds(&Predicate::Any(vec![]), &s, false));
    assert!(holds(
        &Predicate::Not(Box::new(Predicate::Any(vec![]))),
        &s,
        false
    ));
}

/// 23:30 in Tokyo on the 31st is 14:30 UTC: the wall clock decides without an offset, the
/// instant with one.
#[test]
fn a_date_is_the_wall_clock_and_an_offset_makes_it_an_instant() {
    let mut s = sidecar();
    s.capture_timestamp = "2025-12-31T23:30:00+09:00".into();
    let year =
        |from: &str, to: &str| Term::CaptureTime(TimeMatch::InRange(moment(from), moment(to)));
    assert!(is(year("2025-01-01", "2026-01-01"), &s));
    assert!(!is(year("2026-01-01", "2027-01-01"), &s));
    assert!(is(
        Term::CaptureTime(TimeMatch::After(moment("2025-12-31T14:30:00Z"))),
        &s
    ));
    assert!(is(
        Term::CaptureTime(TimeMatch::Before(moment("2025-12-31T14:30:01Z"))),
        &s
    ));

    // Nobody recorded an offset: no instant can be compared with it.
    s.capture_timestamp = "2025-12-31T23:30:00".into();
    assert!(is(year("2025-01-01", "2026-01-01"), &s));
    for term in [TimeMatch::Before, TimeMatch::After] {
        assert!(!is(
            Term::CaptureTime(term(moment("2025-12-31T14:30:00Z"))),
            &s
        ));
    }
}

#[test]
fn a_live_photo_is_neither_a_photo_nor_a_video() {
    let kind = |k| Term::MediaKind(OneOf::Eq(k));
    let mut s = sidecar();
    assert!(is(kind(MediaKind::Photo), &s));
    s.content_type = "video/quicktime".into();
    assert!(is(kind(MediaKind::Video), &s));
    s.stack_membership.set(
        Some(StackMembership {
            stack_id: Uuid::from_u128(1),
            stack_type: StackType::LivePhoto,
            role: StackRole::Member,
            member_index: None,
            unknown: Default::default(),
        }),
        stamp(),
    );
    assert!(is(kind(MediaKind::Live), &s));
    assert!(!is(kind(MediaKind::Video), &s));
}

#[test]
fn text_reads_the_caption_and_the_labels_and_folds() {
    let mut s = sidecar();
    s.caption.set("Dîner à Málaga".into(), stamp());
    let add = AddId {
        device: DEVICE,
        counter: 1,
    };
    s.tags_user.add("Straße".into(), add);
    let matches = |text: &str| Term::Text(TextMatch::Matches(text.into()));
    assert!(is(matches("diner a mal"), &s));
    assert!(is(matches("STRASS"), &s));
    assert!(!is(matches("beach"), &s));
    // A lone accent folds to nothing, which is in every text.
    assert!(!is(matches("\u{301}"), &s));
    assert!(is(Term::Text(TextMatch::Eq("strasse".into())), &s));
    assert!(!is(Term::Text(TextMatch::Eq("diner".into())), &s));
}

#[test]
fn a_camera_is_found_by_make_and_model_together() {
    let mut s = sidecar();
    s.camera_id = Some(CameraId {
        model: "X100V".into(),
        serial: String::new(),
        unknown: Default::default(),
    });
    s.capture_settings = Some(CaptureSettings {
        camera_make: Some("FUJIFILM".into()),
        iso: Some(3200),
        ..Default::default()
    });
    assert!(is(
        Term::Camera(TextMatch::Matches("fujifilm x100".into())),
        &s
    ));
    assert_eq!(camera_names(&s), ["FUJIFILM X100V", "X100V", "FUJIFILM"]);
    assert!(lens_names(&s).is_empty());
    assert!(is(Term::Iso(NumberMatch::InRange(3200, 6400)), &s));
    assert!(!is(Term::Iso(NumberMatch::Gte(3201)), &s));
}

#[test]
fn a_term_on_hidden_matches_nothing_without_the_gate() {
    let mut s = sidecar();
    s.hidden.set(true, stamp());
    let hidden = Predicate::Term(Term::Hidden(Is::Is(true)));
    let not_hidden = Predicate::Not(Box::new(hidden.clone()));
    assert!(holds(&hidden, &s, true));
    assert!(!holds(&hidden, &s, false));
    assert!(!holds(&not_hidden, &sidecar(), false));
}

#[test]
fn the_grammar_is_closed_and_bounded() {
    for wire in [
        r#"{"term":{"field":"mood","match":{"eq":1}}}"#,
        r#"{"term":{"field":"rating","match":{"matches":"5"}}}"#,
        r#"{"term":{"field":"rating","match":{"gte":"5"}}}"#,
        r#"{"term":{"field":"gps","match":{"near":[91.0,0.0,5.0]}}}"#,
        r#"{"term":{"field":"capture_time","match":{"before":"soon"}}}"#,
    ] {
        assert!(serde_json::from_str::<Predicate>(wire).is_err(), "{wire}");
    }

    let term = Predicate::Term(Term::Rating(NumberMatch::Eq(5)));
    let many = Predicate::All(vec![term.clone(); MAX_TERMS + 1]);
    assert_eq!(many.validate(), Err(PredicateError::Terms));
    let deep = (0..MAX_DEPTH).fold(term, |p, _| Predicate::Not(Box::new(p)));
    assert_eq!(deep.validate(), Err(PredicateError::Depth));
    for (term, error) in [
        (
            Term::Labels(SetMatch::ContainsAny(vec![])),
            PredicateError::Members,
        ),
        (
            Term::Labels(SetMatch::Contains("x".repeat(257))),
            PredicateError::Text,
        ),
        (
            Term::Text(TextMatch::Matches(String::new())),
            PredicateError::Text,
        ),
        (
            Term::ContentType(OneOf::Eq("text/html".into())),
            PredicateError::ContentType,
        ),
    ] {
        assert_eq!(Predicate::Term(term).validate(), Err(error));
    }
}
