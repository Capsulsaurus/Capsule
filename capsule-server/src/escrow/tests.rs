//! The escrow port's bounds. What a store owes is in [`super::conformance`].

use super::*;

#[test]
fn an_empty_body_is_not_an_escrow() {
    assert_eq!(admissible(b""), Err(MalformedEscrow::Empty));
}

#[test]
fn a_body_past_the_ceiling_is_refused() {
    let huge = vec![0_u8; MAX_ESCROW_BYTES + 1];
    assert_eq!(
        admissible(&huge),
        Err(MalformedEscrow::TooLarge {
            size: MAX_ESCROW_BYTES + 1,
            ceiling: MAX_ESCROW_BYTES,
        })
    );
}

/// The per-account bound on album key escrows: the slot count after the store stays within
/// `MAX_ESCROWED_ALBUMS` and the total within `MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES`.
#[test]
fn album_key_escrows_fit_within_the_per_account_bound() {
    assert!(album_keys_fit(0, 0, MAX_ALBUM_KEY_ESCROW_BYTES));
    assert!(album_keys_fit(MAX_ESCROWED_ALBUMS - 1, 0, 1));
    assert!(
        !album_keys_fit(MAX_ESCROWED_ALBUMS, 0, 1),
        "one slot past the count"
    );
    assert!(album_keys_fit(1, MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES - 10, 10));
    assert!(
        !album_keys_fit(1, MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES - 10, 11),
        "one byte past the total"
    );
    assert!(!album_keys_fit(0, usize::MAX, 1), "no overflow");
}

/// An album key escrow is held to its own, larger ceiling: past the escrow's and inside its
/// own is admissible, and one byte past its own is refused naming it.
#[test]
fn an_album_key_escrow_is_held_to_its_own_ceiling() {
    assert_eq!(admissible_album_keys(b""), Err(MalformedEscrow::Empty));
    assert_eq!(
        admissible_album_keys(&vec![0_u8; MAX_ESCROW_BYTES + 1]),
        Ok(())
    );
    assert_eq!(
        admissible_album_keys(&vec![0_u8; MAX_ALBUM_KEY_ESCROW_BYTES]),
        Ok(())
    );
    assert_eq!(
        admissible_album_keys(&vec![0_u8; MAX_ALBUM_KEY_ESCROW_BYTES + 1]),
        Err(MalformedEscrow::TooLarge {
            size: MAX_ALBUM_KEY_ESCROW_BYTES + 1,
            ceiling: MAX_ALBUM_KEY_ESCROW_BYTES,
        })
    );
}

#[test]
fn anything_of_a_plausible_size_is_admissible() {
    // The bound is a refusal to store something that cannot be an escrow at any version — not a
    // format check. The server cannot tell a real wrap from noise of the same length, and
    // pretending otherwise would put a format it does not own on its critical path.
    assert_eq!(admissible(b"x"), Ok(()));
    assert_eq!(admissible(&vec![0_u8; MAX_ESCROW_BYTES]), Ok(()));
}
