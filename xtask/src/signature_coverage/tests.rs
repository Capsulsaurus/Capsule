use super::*;

fn names(kinds: &[SignedKind]) -> BTreeSet<String> {
    kinds.iter().map(|kind| format!("{kind:?}")).collect()
}

#[test]
fn a_kind_without_a_row_is_a_fault() {
    let (first, rest) = SignedKind::ALL.split_first().unwrap();
    let signed = names(SignedKind::ALL);
    assert_eq!(faults(rest, &signed), [format!("{first:?} has no row")]);
    assert!(faults(SignedKind::ALL, &signed).is_empty());
}

#[test]
fn a_kind_with_two_rows_is_a_fault() {
    let first = SignedKind::ALL[0];
    let rows = [SignedKind::ALL, &[first]].concat();
    assert_eq!(
        faults(&rows, &names(SignedKind::ALL)),
        [format!("{first:?} has more than one row")]
    );
}

#[test]
fn a_kind_nothing_signs_is_a_fault() {
    let (first, rest) = SignedKind::ALL.split_first().unwrap();
    assert_eq!(
        faults(SignedKind::ALL, &names(rest)),
        [format!("no production code signs {first:?}")]
    );
}

#[test]
fn a_signing_call_is_found_in_every_layout() {
    let source = "a.sign(SignedKind::Sidecar, x);\n\
                  b\n    .sign(\n        signed_kind::SignedKind::AlbumDoc,\n        x)\n\
                  c.verify(SignedKind::StackDoc, x, y);\n\
                  const KIND: SignedKind = SignedKind::HandOffStart;\n";
    assert_eq!(
        kinds_signed(source).unwrap(),
        ["Sidecar", "AlbumDoc", "HandOffStart"]
    );
}

#[test]
fn a_row_shows_the_context_of_every_kind_it_has() {
    let row = Row {
        object: "Documents",
        kinds: &[SignedKind::AlbumDoc, SignedKind::StackDoc],
        cells: &["Device"],
    };
    let text = render(["Signer"], &[row]);
    assert!(
        text.contains("| `capsule/album-doc/v1`<br/>`capsule/stack-doc/v1` | Device |"),
        "{text}"
    );
}
