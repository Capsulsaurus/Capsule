//! The `required` job of `.github/workflows/ci.yml` is the one check branch protection reads, so
//! its script is run here, as committed, against the results GitHub can report.

use std::path::Path;
use std::process::Command;

/// The `run:` script of the `required` job, cut out by indentation: the one step it has.
fn gate_script() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows/ci.yml");
    let workflow = std::fs::read_to_string(path).expect("ci.yml");
    let (_, job) = workflow
        .split_once("\n  required:\n")
        .expect("the `required` job");
    assert!(
        job.contains("RESULTS: ${{ join(needs.*.result, ',') }}"),
        "the gate must read the result of every job in `needs`"
    );
    let (_, script) = job.split_once("        run: |\n").expect("its script");
    let script: String = script
        .lines()
        .take_while(|line| line.is_empty() || line.starts_with("          "))
        .flat_map(|line| [line, "\n"])
        .collect();
    assert!(
        !script.contains("${{"),
        "results reach the script through `env`, where this test can set them"
    );
    script
}

fn passes(changes: &str, results: &str) -> bool {
    Command::new("bash")
        .args(["-e", "-c", &gate_script()])
        .env("CHANGES", changes)
        .env("RESULTS", results)
        .output()
        .expect("bash")
        .status
        .success()
}

#[test]
fn success_and_skipped_pass() {
    assert!(passes("success", "success,success,skipped"));
    assert!(passes("success", "success,skipped,skipped"));
}

#[test]
fn every_other_result_is_refused() {
    // `abandoned` is a job GitHub never assigned a runner; the last two stand for a result it
    // adds later and one it leaves blank.
    for result in ["failure", "cancelled", "abandoned", "neutral", ""] {
        for results in [
            format!("success,{result}"),
            format!("success,{result},skipped"),
        ] {
            assert!(!passes("success", &results), "`{results}` must not pass");
        }
    }
}

#[test]
fn a_skip_is_trusted_only_when_the_path_filter_succeeded() {
    for changes in ["skipped", "abandoned", "failure", ""] {
        assert!(!passes(changes, "success,skipped"), "changes: `{changes}`");
    }
}
