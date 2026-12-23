use super::*;

/// What the registry promises, over any list of labels, so that the check itself is tested.
fn collisions(labels: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for (i, a) in labels.iter().enumerate() {
        for b in &labels[i + 1..] {
            if a.starts_with(b) || b.starts_with(a) {
                found.push(format!("{a} and {b}"));
            }
        }
    }
    found
}

fn all() -> Vec<&'static str> {
    Label::ALL.iter().map(|label| label.as_str()).collect()
}

#[test]
fn no_label_equals_or_begins_another() {
    assert_eq!(collisions(&all()), Vec::<String>::new());
}

#[test]
fn the_check_finds_an_equal_label_and_a_prefix() {
    assert_eq!(collisions(&["a/v1", "a/v1"]).len(), 1);
    assert_eq!(collisions(&["a/v1", "a/v10"]).len(), 1);
    assert_eq!(collisions(&["a/v10", "a/v1"]).len(), 1);
    assert_eq!(collisions(&["a/v1", "b/v1"]).len(), 0);
}

#[test]
fn every_label_of_ours_ends_in_a_version() {
    for label in Label::ALL {
        // A draft fixes the text of each KEM combiner's label.
        if matches!(label, Label::XWing | Label::Mlkem768P256) {
            continue;
        }
        let text = label.as_str();
        let (head, version) = text.rsplit_once('v').expect("a version");
        assert!(head.ends_with(['/', '-', ' ']), "{text}");
        assert!(version.parse::<u32>().is_ok_and(|v| v > 0), "{text}");
    }
}

#[test]
fn no_label_uses_a_reserved_prefix() {
    for label in Label::ALL {
        for reserved in Label::RESERVED_PREFIXES {
            assert!(!label.as_str().starts_with(reserved), "{label:?}");
        }
    }
}

/// Changing a label's text orphans everything sealed or named under it, so a change has to be made
/// in two places.
#[test]
fn the_text_of_every_label_is_pinned() {
    let digest = crate::crypto::hash::hash_bytes(all().join("\n").as_bytes());
    assert_eq!(
        digest.to_hex(),
        "b363ccea3baa84b31ea1857de650895005c5a3bcae0bd8f2dfd9e6cdb79747e9"
    );
}
