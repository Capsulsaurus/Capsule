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
fn a_run_without_the_router_is_refused() {
    let failure = named(&["client-1".to_owned()]).unwrap_err();
    assert_eq!(failure.reason, Reason::Usage);
    let order = named(&["client-1".to_owned(), "router".to_owned()]).unwrap();
    assert_eq!(order[0].name, "router");
}
