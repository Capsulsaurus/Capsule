use super::*;

fn waiting(file_name: Option<&str>, opens: bool) -> Waiting {
    Waiting {
        drop_id: "d1".to_owned(),
        link: "aa".to_owned(),
        file_name: file_name.map(str::to_owned),
        content_type: "image/jpeg\u{1b}[2J".to_owned(),
        size: 9,
        received_at: "2026-12-24T00:00:00Z".to_owned(),
        opens,
        adopting: false,
    }
}

/// A stranger names the file, so its name is shown and never obeyed.
#[test]
fn a_file_name_cannot_drive_the_terminal() {
    let line = describe_waiting(&waiting(Some("a\u{1b}[2J\r\n.jpg"), true));
    assert!(line.chars().all(|c| !c.is_control()), "{line:?}");
    assert!(line.contains(".jpg"), "{line}");
}

/// A long wait says who asked for it, until when and why, whether the server gave a code or
/// nothing at all.
#[test]
fn a_long_wait_says_who_until_when_and_why() {
    let now = "2026-12-26T12:00:00+01:00[Europe/Paris]"
        .parse()
        .expect("a time");
    let told = |error: &GuestError| {
        waiting_line("https://a.example", Duration::from_secs(45), error, &now)
    };
    let code = "error.drop.storage_full";
    assert_eq!(
        told(&GuestError::Refused {
            status: 507,
            code: Some(code.to_owned())
        }),
        format!(
            "Waiting for https://a.example until 12:00:45. {}",
            error_message(code)
        )
    );
    assert_eq!(
        told(&GuestError::Transport("refused".to_owned())),
        "Waiting for https://a.example until 12:00:45. It did not answer."
    );
}

#[test]
fn a_file_that_does_not_open_says_so() {
    let line = describe_waiting(&waiting(None, false));
    assert!(line.contains("does not open"), "{line}");
}
