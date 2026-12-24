use super::*;

#[test]
fn a_typed_date_is_found_in_every_client_language() {
    let kotlin = "object A {\n    const val PROTOCOL_VERSION = \"2026-05-31\"\n}\n";
    assert_eq!(dates(kotlin), [(2, "2026-05-31".to_owned())]);
    let web = "const PROTOCOL = '2026-05-31';\nconst OTHER = `2026-06-01`;\n";
    assert_eq!(dates(web).len(), 2);
}

#[test]
fn prose_and_longer_literals_are_not_dates() {
    let source = "/// a day key, e.g. `\"2026-08-22\"`\n * '2026-08-22'\nlet at = \"2026-08-22T00:00:00Z\"\n";
    assert!(dates(source).is_empty(), "{:?}", dates(source));
}

/// The gate over a tree: a client file is read, a fixture and a test are not, and a source root
/// that vanished is reported rather than passed.
#[test]
fn the_check_reads_client_sources_and_not_their_fixtures() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let write = |path: &str| {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        std::fs::write(path, "let date = \"2026-05-01\"\n").expect("a file");
    };
    write("capsule-web/src/lib/api.ts");
    write("capsule-web/src/lib/api.test.ts");
    write("capsule-swift/App/Sources/App.swift");
    write("capsule-swift/Modules/CapsuleMock/Sources/Mock.swift");
    write("capsule-swift/Modules/FeatureX/Tests/X.swift");
    write("capsule-swift/Modules/FeatureX/Sources/X.swift");

    let mut violations = Vec::new();
    std::fs::create_dir_all(root.path().join("capsule-android/src/main")).expect("a directory");
    check(root.path(), &mut violations).expect("the tree is read");
    assert_eq!(violations.len(), 4, "{violations:#?}");
    violations.sort();
    assert!(violations[2].starts_with("capsule-web/src/lib/api.ts:1 "));
    assert!(violations[3].contains("capsule-android/src/main"));
}
