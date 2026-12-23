use std::collections::BTreeSet;

use super::*;
use crate::crypto::keys::HybridSigningKey;
use crate::crypto::label::Label;

#[test]
fn no_context_equals_or_begins_another() {
    for (i, a) in SignedKind::ALL.iter().enumerate() {
        for b in &SignedKind::ALL[i + 1..] {
            let (a, b) = (a.context(), b.context());
            assert!(!a.starts_with(b) && !b.starts_with(a), "{a} and {b}");
        }
    }
}

#[test]
fn a_context_is_ours_versioned_and_without_a_zero_byte() {
    for kind in SignedKind::ALL {
        let context = kind.context();
        let name = context.strip_prefix("capsule/").expect("the prefix");
        let (_, version) = name.rsplit_once("/v").expect("a version");
        assert!(version.parse::<u32>().is_ok_and(|v| v > 0), "{context}");
        assert!(!context.contains('\0'), "{context}");
    }
}

/// A server signs with keys derived under labels, and a reader should never have to ask which of
/// the two registries a string is from.
#[test]
fn no_context_is_also_a_label() {
    for kind in SignedKind::ALL {
        assert!(
            Label::ALL
                .iter()
                .all(|label| label.as_str() != kind.context()),
            "{kind:?}"
        );
    }
}

/// The bytes may even try to imitate another kind's context.
#[test]
fn two_kinds_never_share_a_message() {
    for signed in [&b""[..], b"bytes", b"\0", b"capsule/sidecar/v1\0bytes"] {
        let messages: BTreeSet<_> = SignedKind::ALL
            .iter()
            .map(|kind| kind.message(signed))
            .collect();
        assert_eq!(messages.len(), SignedKind::ALL.len());
    }
}

#[test]
fn a_signature_verifies_as_its_own_kind_and_no_other() {
    let key = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    for signed_as in SignedKind::ALL {
        let signature = key.sign(*signed_as, b"the same bytes");
        for read_as in SignedKind::ALL {
            assert_eq!(
                key.verifying_key()
                    .verify(*read_as, b"the same bytes", &signature),
                signed_as == read_as,
                "{signed_as:?} read as {read_as:?}"
            );
        }
    }
}

/// Changing a context orphans every signature of its kind, so a change has to be made in two
/// places.
#[test]
fn the_message_of_a_kind_is_pinned() {
    assert_eq!(
        SignedKind::AssetManifest.message(b"x"),
        b"capsule/asset-manifest/v1\0x"
    );
    let contexts: Vec<_> = SignedKind::ALL.iter().map(|kind| kind.context()).collect();
    assert_eq!(
        crate::crypto::hash::hash_bytes(contexts.join("\n").as_bytes()).to_hex(),
        "63b5e8e5ed9744a7e7bd78ac6d335ea90ef34479c44de03369fa568216650dfe"
    );
}
