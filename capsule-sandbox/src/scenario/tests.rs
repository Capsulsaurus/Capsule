use super::*;

#[test]
fn the_ten_scenarios_of_the_page_and_the_drills_are_there() {
    let page = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../capsule-docs/src/content/docs/development/sandbox.md"
    ))
    .unwrap()
    .to_lowercase();
    for scenario in &SCENARIOS[..10] {
        assert!(
            page.contains(scenario.goal),
            "the page does not have: {}",
            scenario.goal
        );
    }
}

#[test]
fn a_blocked_scenario_is_not_run_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::at(dir.path().to_owned()).unwrap();
    for scenario in SCENARIOS.iter().filter(|one| one.blocked.is_some()) {
        let failure = run(&state, scenario.name, &Settings::default()).unwrap_err();
        assert_eq!(failure.reason, Reason::NotRun);
        assert!(failure.message.contains('#'), "{}", failure.message);
    }
}

#[test]
fn the_older_builds_are_whole_commits_with_a_reason() {
    let list = include_str!("../../previous-builds.txt");
    let builds: Vec<_> = list.lines().filter(|line| !line.starts_with('#')).collect();
    assert!(!builds.is_empty());
    for build in builds {
        let (commit, why) = build.split_once(' ').unwrap();
        assert!(
            commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit()),
            "{commit}"
        );
        assert!(!why.is_empty());
    }
}

#[test]
fn every_scenario_fits_under_the_ceilings() {
    for scenario in &SCENARIOS {
        let specs: Vec<Spec> = scenario
            .guests
            .split(',')
            .map(|name| Spec::named(name).unwrap())
            .collect();
        assert!(
            crate::guest::check_ceiling(&specs).is_ok(),
            "{}",
            scenario.name
        );
    }
}
