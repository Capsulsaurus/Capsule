//! The album an import goes to.

use capsule_core::import::default_album::{ResolutionRule, resolve_default_album};
use tempfile::TempDir;

use super::*;
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

#[test]
fn the_owners_album_is_kept_and_yields_to_a_pick_and_to_one_not_held() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let family = ws.create_album("Family").unwrap();
    let resolve = |ws: &Workspace, context: &DefaultAlbumContext| {
        let resolved = resolve_default_album(&ws.default_albums(context)).unwrap();
        (resolved.album_id, resolved.rule)
    };
    let derived = (ws.default_album_id(), ResolutionRule::DerivedDeFacto);
    let nothing = DefaultAlbumContext::default();
    assert_eq!(resolve(&ws, &nothing), derived);

    ws.keep_chosen_default_album(Some(family)).unwrap();
    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    let chosen = (family, ResolutionRule::OwnerPointer);
    assert_eq!(resolve(&ws, &nothing), chosen);
    let picked = DefaultAlbumContext {
        explicit_pick: Some(ws.default_album_id()),
        ..DefaultAlbumContext::default()
    };
    let pick = (ws.default_album_id(), ResolutionRule::ExplicitPick);
    assert_eq!(resolve(&ws, &picked), pick);

    ws.keep_chosen_default_album(Some(Uuid::from_u128(7)))
        .unwrap();
    assert_eq!(resolve(&ws, &nothing), derived);
    ws.keep_chosen_default_album(None).unwrap();
    assert_eq!(resolve(&ws, &nothing), derived);
}
