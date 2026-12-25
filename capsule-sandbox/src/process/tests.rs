use super::*;

fn sh(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", script]);
    command
}

#[test]
fn a_program_past_its_deadline_is_killed() {
    let error = run(sh("exec sleep 600"), &[], Duration::from_millis(50)).unwrap_err();
    assert_eq!(error.reason, Reason::Deadline);
}

#[test]
fn both_streams_and_the_exit_code_come_back() {
    let output = run(
        sh("cat; echo err >&2; exit 3"),
        b"in",
        Duration::from_mins(1),
    )
    .unwrap();
    assert_eq!(output.code, Some(3));
    assert_eq!(output.stdout, b"in");
    assert_eq!(output.stderr, b"err\n");
    assert!(output.success(Reason::Internal, "sh").is_err());
}

#[test]
fn a_quoted_word_reaches_the_shell_as_it_was() {
    for word in ["plain", "a b", "it's; $(reboot) `x` \"y\"", "", "new\nline"] {
        let output = run(
            sh(&format!("printf %s {}", quoted(word))),
            &[],
            Duration::from_mins(1),
        )
        .unwrap();
        assert_eq!(output.stdout, word.as_bytes());
    }
}
