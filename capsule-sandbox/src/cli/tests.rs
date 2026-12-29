use clap::CommandFactory as _;

use super::*;

#[test]
fn the_definitions_are_sound() {
    Cli::command().debug_assert();
}

#[test]
fn the_manual_names_every_verb_flag_and_reason() {
    let manual = context::manual(None);
    for verb in context::verbs() {
        let mut open = vec![(verb.get_name().to_owned(), verb.clone())];
        while let Some((path, command)) = open.pop() {
            assert!(manual.contains(&format!("- `{path}`: ")), "{path}");
            for flag in command
                .get_arguments()
                .filter(|arg| !arg.is_hide_set())
                .filter_map(clap::Arg::get_long)
            {
                assert!(
                    flag == "help" || manual.contains(&format!("`--{flag}")),
                    "{path} --{flag}"
                );
            }
            for sub in command.get_subcommands() {
                open.push((format!("{path} {}", sub.get_name()), sub.clone()));
            }
        }
    }
    for reason in Reason::ALL {
        assert!(manual.contains(&format!("| {} | `{}` |", reason.code(), reason.name())));
    }
}

#[test]
fn every_verb_has_one_example_and_it_parses() {
    let mut verbs: Vec<String> = context::verbs()
        .iter()
        .map(|v| v.get_name().to_owned())
        .collect();
    let mut shown: Vec<String> = context::EXAMPLES
        .iter()
        .map(|(v, _)| (*v).to_owned())
        .collect();
    verbs.sort();
    shown.sort();
    assert_eq!(verbs, shown);
    for (verb, example) in context::EXAMPLES {
        let line = example
            .split(" <")
            .next()
            .unwrap()
            .replace("'the passphrase'", "secret");
        let mut words: Vec<&str> = std::iter::once("capsule-sandbox")
            .chain(line.split(' '))
            .collect();
        // mise fills the revision in.
        if verb == "install" && !line.contains("--revision") {
            words.extend(["--revision", "HEAD"]);
        }
        let parsed =
            Cli::try_parse_from(&words).unwrap_or_else(|error| panic!("{example}: {error}"));
        assert_eq!(name_of(&parsed.verb), verb);
    }
}

#[test]
fn the_manual_is_short_enough_to_give_to_an_agent() {
    let lines = context::manual(Some(Role::Adversary)).lines().count();
    assert!(lines <= 240, "{lines} lines");
}

#[test]
fn a_wrong_flag_is_one_document_and_the_usage_code() {
    assert_eq!(
        main(["capsule-sandbox", "exec"].map(OsString::from)),
        Reason::Usage.code()
    );
}

#[test]
fn a_journal_is_read_back_as_verbs() {
    let entries = [
        json!({ "action": ["up", "--seed", "7"], "ok": true }),
        json!({ "action": ["exec", "client-1", "--", "sh", "-c", "echo 'a  b'"], "ok": true }),
    ];
    let words = actions(&entries);
    assert_eq!(words[1][5], "echo 'a  b'");
    for action in words {
        let words = std::iter::once("capsule-sandbox".to_owned()).chain(action);
        assert!(Cli::try_parse_from(words).is_ok());
    }
}

#[test]
fn a_run_whose_files_pass_the_ceiling_is_stopped_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::at(dir.path().to_path_buf()).unwrap();
    let mut machine = Machine {
        run: crate::state::RunDir::new(&state, state.path("runs/1")),
        state: state.clone(),
        record: serde_json::from_value(json!({
            "id": "1", "seed": 1, "image": "x", "guests": { "client-1": { "on": true } },
        }))
        .unwrap(),
    };
    machine.save().unwrap();
    fs::write(state.claim(state.current()).unwrap(), "1").unwrap();
    let log = state.claim(machine.files("client-1").log()).unwrap();
    let ceiling = (2 << 30) + 4_000_000;
    let mut stops = 0;
    let mut look = |stopped: bool| {
        let Some((why, last)) = to_stop(state.about_full_with(u64::MAX, ceiling)) else {
            return false;
        };
        assert!(!last, "a disk that was measured does not end the container");
        stop(&state, &why, |_| {
            stops += 1;
            Ok(stopped)
        })
        .unwrap();
        true
    };
    assert!(!look(true));
    // What a guest that overwrites one file leaves: a log that only grows.
    fs::write(&log, vec![1; 5_000_000]).unwrap();
    assert!(look(true) && look(false));
    assert_eq!(stops, 2);
    machine = Machine::current(&state).unwrap();
    let written = machine.run.entries().unwrap();
    assert_eq!(
        written.len(),
        1,
        "once, when a guest was stopped: {written:?}"
    );
    assert_eq!(written[0]["reason"], "no_space");
}

#[test]
fn a_look_that_fails_or_never_returns_ends_the_run() {
    let blind = Failure::new(Reason::Internal, "it cannot be read");
    let (_, last) = to_stop(Err(blind)).unwrap();
    assert!(last);

    // Nobody ever sends: a look at a disk that does not answer.
    let (kept, never) = std::sync::mpsc::channel::<()>();
    let looked = within(Duration::from_millis(20), "looking", move || {
        let _ = never.recv();
        Ok(None)
    });
    drop(kept);
    let (why, last) = to_stop(looked).unwrap();
    assert!(last && why.reason == Reason::Deadline);
    assert!(to_stop(Ok(None)).is_none());
}

#[test]
fn a_run_without_the_router_is_refused() {
    let failure = named(&["client-1".to_owned()]).unwrap_err();
    assert_eq!(failure.reason, Reason::Usage);
    let order = named(&["client-1".to_owned(), "router".to_owned()]).unwrap();
    assert_eq!(order[0].name, "router");
}
