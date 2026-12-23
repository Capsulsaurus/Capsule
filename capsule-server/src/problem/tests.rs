use super::*;

/// Every status the mapping names is a real catalog key, and the fallback is too.
///
/// Cheap, and it is the check that stops a typo shipping: `code_for` returns a `&'static
/// str` from `capsule_i18n::error_codes`, so a wrong *name* is a compile error, but a
/// mapping that quietly falls through to `UNMAPPED` for a status the surface renders is not.
#[test]
fn every_status_the_surface_renders_has_its_own_code() {
    for status in [
        400_u16, 401, 403, 404, 405, 406, 408, 413, 415, 416, 422, 425, 501,
    ] {
        assert_ne!(
            code_for(status),
            UNMAPPED,
            "status {status} is declared somewhere on this surface and has no code of its own"
        );
    }
    assert_eq!(code_for(418), UNMAPPED, "and anything else is the fallback");
}

/// A framework problem gains a code.
#[test]
fn a_codeless_problem_is_coded() {
    let body = Bytes::from_static(br#"{"type":"about:blank","title":"Unauthorized","status":401}"#);
    let coded: serde_json::Value = serde_json::from_slice(&coded(401, body)).expect("json");
    assert_eq!(coded["code"], "error.request.unauthenticated");
    assert_eq!(coded["title"], "Unauthorized", "and nothing else moved");
}

/// A Capsule problem is passed through untouched, byte for byte.
///
/// The property that keeps this interceptor from being able to reach a rejection this crate
/// owns: a coarse framework code overwriting a specific catalog code would replace a
/// diagnosis with a shrug, and it would do it silently.
#[test]
fn a_problem_that_already_carries_a_code_is_untouched() {
    let body = Bytes::from_static(
        br#"{"type":"about:blank","status":401,"code":"error.auth.session_expired"}"#,
    );
    assert_eq!(
        coded(401, body.clone()),
        body,
        "an existing code is authoritative, and so is the exact encoding around it"
    );
}

/// Anything that is not a JSON object is left alone rather than replaced.
#[test]
fn a_body_this_module_cannot_parse_is_left_alone() {
    for body in [
        Bytes::from_static(b"not json at all"),
        Bytes::from_static(b"[]"),
        Bytes::from_static(b""),
    ] {
        assert_eq!(coded(500, body.clone()), body);
    }
}

/// An unmapped status still gets a code, because a codeless problem is the defect.
#[test]
fn an_unmapped_status_still_gets_a_code() {
    let body = Bytes::from_static(br#"{"status":418}"#);
    let coded: serde_json::Value = serde_json::from_slice(&coded(418, body)).expect("json");
    assert_eq!(coded["code"], UNMAPPED);
}

/// The header is how far off the instant is, never negative, and an outage names its own wait.
#[test]
fn a_retry_after_header_is_the_wait_left() {
    let now = jiff::Timestamp::from_second(1_700_000_000).unwrap();
    let after = |millis| now + jiff::SignedDuration::from_millis(millis);
    assert_eq!(RetryAfterHeader::until(after(60_000), now).retry_after, 60);
    assert_eq!(
        RetryAfterHeader::until(after(59_001), now).retry_after,
        60,
        "part of a second is waited out whole"
    );
    assert_eq!(
        RetryAfterHeader::until(after(-1_000), now).retry_after,
        0,
        "an instant already past is \"retry now\""
    );
    assert_eq!(RetryAfterHeader::outage().retry_after, 30);
}

/// The media-type test is the guard that keeps ciphertext off this path.
#[test]
fn only_a_problem_body_is_read() {
    let mut headers = http::HeaderMap::new();
    assert!(!is_problem(&headers), "no content type is not a problem");
    for (value, expected) in [
        ("application/problem+json", true),
        ("application/problem+json; charset=utf-8", true),
        ("APPLICATION/PROBLEM+JSON", true),
        ("application/json", false),
        ("application/octet-stream", false),
    ] {
        headers.insert(
            header::CONTENT_TYPE,
            http::HeaderValue::from_str(value).expect("a header value"),
        );
        assert_eq!(is_problem(&headers), expected, "for {value}");
    }
}

/// A request with `method` and the given `Early-Data` header values.
fn early(method: &str, values: &[&str]) -> Request {
    let mut request = Request::new(kynos::http::body::Body::empty());
    *request.method_mut() = http::Method::from_bytes(method.as_bytes()).expect("a method");
    for value in values {
        request.headers_mut().append(
            EARLY_DATA_HEADER,
            http::HeaderValue::from_str(value).expect("a header value"),
        );
    }
    request
}

/// **A write in early data is refused; a read in it, or a write outside it, is not**
/// (design/networking.md, HTTP Transport; RFC 8470 §5.1).
#[test]
fn only_a_non_safe_method_in_early_data_is_an_early_write() {
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        assert!(
            is_early_write(&early(method, &["1"])),
            "{method} in early data"
        );
        assert!(
            !is_early_write(&early(method, &[])),
            "{method} without the header"
        );
    }
    for method in ["GET", "HEAD", "OPTIONS", "TRACE"] {
        assert!(!is_early_write(&early(method, &["1"])), "{method} is safe");
    }
}

/// `1` is the header's only defined value: any instance carrying it counts, padding aside, and
/// anything else is not RFC 8470's header.
#[test]
fn only_the_value_one_marks_early_data() {
    assert!(is_early_write(&early("POST", &[" 1 "])));
    assert!(is_early_write(&early("POST", &["0", "1"])));
    for value in ["0", "true", "11", ""] {
        assert!(!is_early_write(&early("POST", &[value])), "{value:?}");
    }
}
