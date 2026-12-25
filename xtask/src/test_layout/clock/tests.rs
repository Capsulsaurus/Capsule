use super::*;

fn lines(source: &str) -> Vec<usize> {
    clock_uses(source).expect("source scans")
}

#[test]
fn every_clock_read_is_counted_called_or_named() {
    let source = "let a = Timestamp::now();\nlet b = jiff::Zoned::now();\n\
                  let c = std::time::SystemTime::now();\nlet d = tokio::time::Instant::now();\n\
                  let e = first.get_or_insert_with(Instant::now);\nlet f = Utc::now();\n";
    assert_eq!(lines(source), [1, 2, 3, 4, 5, 6]);
}

#[test]
fn every_sleep_is_counted_qualified_or_imported() {
    let source = "std::thread::sleep(SOON);\ntokio::time::sleep(SOON).await;\n\
                  use tokio::time::{Duration, sleep};\nsleep(SOON).await;\n\
                  tokio::time::sleep_until(at).await;\n";
    assert_eq!(lines(source), [1, 2, 3, 4, 5]);
}

#[test]
fn an_injected_clock_comments_and_literals_are_not_uses() {
    let source = "let a = clock.now();\nlet id = Uuid::now_v7();\n// Timestamp::now()\n\
                  let b = \"Instant::now() thread::sleep(x)\";\nasync fn sleep(&self) {}\n\
                  port.sleep(SOON).await;\nlet now = Clock::now(&clock);\n";
    assert_eq!(lines(source), [0_usize; 0]);
}

#[test]
fn unit_tests_and_shared_suites_are_read_and_nothing_else() {
    for path in [
        "a/src/tests.rs",
        "a/src/b/tests.rs",
        "a/src/b/tests/scale.rs",
        "a/src/b/conformance.rs",
        "a/src/b/conformance/cases.rs",
    ] {
        assert!(is_unit_test_file(Path::new(path)), "{path}");
    }
    for path in [
        "a/src/b.rs",
        "a/src/attests.rs",
        "a/src/tests/data.json",
        "a/src/testmock.rs",
    ] {
        assert!(!is_unit_test_file(Path::new(path)), "{path}");
    }
}

fn used(file: &str, lines: &[usize]) -> BTreeMap<String, Vec<usize>> {
    BTreeMap::from([(file.to_owned(), lines.to_vec())])
}

#[test]
fn a_list_that_counts_every_use_agrees() {
    let list = "# a comment\n\na/tests.rs\t2\tpaused time\n";
    let wrong = disagreements(&used("a/tests.rs", &[4, 9]), list);
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn a_count_that_is_not_exact_fails_both_ways() {
    let one = used("a/tests.rs", &[4]);
    for (list, expected) in [
        ("", "a/tests.rs: 1 uses of the clock, 0 listed (lines [4])"),
        (
            "a/tests.rs\t0\treason\n",
            "a/tests.rs: 1 uses of the clock, 0 listed (lines [4])",
        ),
        (
            "a/tests.rs\t2\treason\n",
            "a/tests.rs: 1 uses of the clock, 2 listed: lower",
        ),
        (
            "a/tests.rs\t1\treason\ngone/tests.rs\t1\treason\n",
            "gone/tests.rs: no use of the clock, 1 listed: remove",
        ),
    ] {
        let wrong = disagreements(&one, list);
        assert_eq!(wrong.len(), 1, "{wrong:?}");
        assert!(wrong[0].starts_with(expected), "{wrong:?}");
    }
}

#[test]
fn an_entry_without_a_reason_or_listed_twice_fails() {
    let one = used("a/tests.rs", &[4]);
    for (list, expected) in [
        ("a/tests.rs\t1\t \n", "has no reason"),
        ("a/tests.rs\t1\tone\na/tests.rs\t1\ttwo\n", "listed twice"),
        ("a/tests.rs\t1\tone\nb/tests.rs 1 two\n", "not `file"),
    ] {
        let wrong = disagreements(&one, list);
        assert_eq!(wrong.len(), 1, "{wrong:?}");
        assert!(wrong[0].contains(expected), "{wrong:?}");
    }
}

/// The check over a tree on disk: only files of unit tests, by their path from the root.
#[test]
fn the_tree_is_compared_with_the_list_beside_it() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let source = root.path().join("a/src");
    fs::create_dir_all(source.join("b")).expect("directories");
    fs::create_dir_all(root.path().join("xtask")).expect("directories");
    let write = |path: &str, text: &str| fs::write(root.path().join(path), text).expect("written");
    write("a/src/b.rs", "fn f() { Instant::now(); }\n");
    write("a/src/b/tests.rs", "fn f() { Instant::now(); }\n");
    write(ALLOWLIST, "a/src/b/tests.rs\t1\tits own clock\n");
    let dirs = [source];
    assert_eq!(
        check(root.path(), &dirs).expect("it reads"),
        Vec::<String>::new()
    );
    write(ALLOWLIST, "");
    let wrong = check(root.path(), &dirs).expect("it reads");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
}
