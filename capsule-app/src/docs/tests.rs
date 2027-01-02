use super::*;

/// The apps open this address, so it names their exact version and a heading that is on the page.
#[test]
fn the_guide_is_in_the_docs_of_this_version() {
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        heic_guide(),
        format!(
            "https://capsule.justinchung.net/v/{version}/guides/troubleshooting/#heic-photos-have-no-pictures"
        )
    );
}
