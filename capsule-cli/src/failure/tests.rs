use eyre::WrapErr as _;

use super::*;

fn status(code: u16) -> RemoteError {
    RemoteError::Push(PushError::Upload(UploadError::Rejected {
        status: code,
        code: Some("error.upload.refused".to_owned()),
        message: String::new(),
    }))
}

#[test]
fn an_answer_is_classified_by_its_status() {
    for (code, kind) in [
        (401, Kind::NotAuthenticated),
        (409, Kind::Refused),
        (429, Kind::Refused),
        (503, Kind::Unreachable),
    ] {
        let (found, stable) = status(code).classify();
        assert_eq!(found, kind, "{code}");
        assert_eq!(stable.as_deref(), Some("error.upload.refused"));
    }
}

#[test]
fn a_wrapped_error_keeps_its_class_and_says_the_whole_chain() {
    let refused: eyre::Result<()> = Err(status(409)).wrap_err("Push stopped");
    let failure = Failure::of(&refused.unwrap_err());
    assert_eq!(failure.kind, Kind::Refused);
    assert_eq!(failure.code.as_deref(), Some("error.upload.refused"));
    assert!(failure.message.starts_with("Push stopped: "), "{failure}");

    let named = failed(&RemoteError::NotAuthenticated, "Sign in first");
    let failure = Failure::of(&after("Nothing done. ", &named));
    assert_eq!(failure.kind, Kind::NotAuthenticated);
    assert_eq!(failure.message, "Nothing done. Sign in first");
}

#[test]
fn an_unknown_error_is_a_plain_failure() {
    let failure = Failure::of(&eyre::eyre!("no idea"));
    assert_eq!((failure.kind, failure.code), (Kind::Failed, None));
}

#[test]
fn the_json_line_is_one_line_with_everything_a_script_needs() {
    let failure = Failure::of(&failed(&status(409), "two\nlines"));
    let line = failure.line(Some(Path::new("/logs/cli/a.jsonl")));
    assert!(!line.to_string().contains('\n'));
    assert_eq!(
        line,
        json!({
            "schema": 1,
            "error": {
                "kind": "refused",
                "code": "error.upload.refused",
                "exit_status": 4,
                "log": "/logs/cli/a.jsonl",
                "message": "two\nlines",
            },
        })
    );
}

/// The table people script against says what the binary does.
#[test]
fn the_reference_page_lists_every_kind_with_its_status() {
    let page = include_str!("../../../capsule-docs/src/content/docs/reference/cli.md");
    for kind in Kind::ALL {
        let row = format!("| {} | `{}` |", kind.exit_status(), kind.as_str());
        let squeezed: String = page
            .split(' ')
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(squeezed.contains(&row), "no row {row}");
    }
}
