use super::*;

/// One server, however its endpoint is written, has one pin.
#[test]
fn the_pin_key_is_the_canonical_origin_of_the_endpoint() {
    for (endpoint, origin) in [
        ("https://capsule.example", "https://capsule.example"),
        ("https://Capsule.Example:443/", "https://capsule.example"),
        ("https://capsule.example/v1?x=1", "https://capsule.example"),
        ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        ("http://host:80/", "http://host"),
    ] {
        assert_eq!(
            server_origin(endpoint).expect("an origin"),
            origin,
            "{endpoint}"
        );
    }
    assert_ne!(
        server_origin("http://capsule.example").expect("an origin"),
        server_origin("https://capsule.example").expect("an origin"),
        "a scheme change is another origin"
    );
}

#[test]
fn an_endpoint_with_no_network_origin_is_refused() {
    for endpoint in ["not a url", "file:///tmp/server"] {
        assert!(
            matches!(server_origin(endpoint), Err(ServerKeysError::Origin { .. })),
            "{endpoint}"
        );
    }
}
