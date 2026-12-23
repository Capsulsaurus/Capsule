use super::*;

const ROW: Row = Row {
    scheme: "x",
    declared: "{LISTED_VERSION}",
    constants: &[("LISTED_VERSION", "a.rs")],
    bump: "b",
    class: "R",
};

fn found(names: &[&str]) -> BTreeSet<(String, String)> {
    names
        .iter()
        .map(|name| ((*name).to_string(), "a.rs".to_string()))
        .collect()
}

/// The faults that name `a.rs`: the excuses name files this fixture does not have.
fn faults_in(source: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), source).unwrap();
    let names = version_constants(source).unwrap();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    faults(&found(&names), &[&ROW], dir.path())
        .unwrap()
        .into_iter()
        .filter(|fault| fault.ends_with("a.rs") || fault.contains("a.rs has"))
        .collect()
}

#[test]
fn a_constant_without_a_row_is_a_fault() {
    let source = "pub const LISTED_VERSION: u8 = 1;\nconst NEW_FORMAT_VERSION: u16 = 1;\n";
    assert_eq!(faults_in(source), ["NEW_FORMAT_VERSION in a.rs has no row"]);
}

#[test]
fn a_row_without_its_constant_is_a_fault() {
    assert_eq!(faults_in(""), ["LISTED_VERSION is not declared in a.rs"]);
}

#[test]
fn a_matching_registry_has_no_fault() {
    assert!(faults_in("pub(crate) const LISTED_VERSION: u8 = 1;\n").is_empty());
}

#[test]
fn a_name_says_whether_a_constant_is_a_version() {
    let source = r#"
pub const SCHEMA: u32 = 1;
    const INNER_FORMAT: u16 = 1;
static SPEC_VERSION: SpecVersion =
    SpecVersion::V3_2;
const WINDOW_PROTOCOL_MIN: &str = "2026-01-01";
const LABEL_V12: &[u8] = b"x";
const CRYPTO_SUITE_ID: u16 = 1;
pub const PROTOCOL_VERSION: &str = other::PROTOCOL_VERSION;
const RAW_FORMATS: &[u8] = &[];
const VERSION_LEN: usize = 2;
"#;
    assert_eq!(
        version_constants(source).unwrap(),
        [
            "SCHEMA",
            "INNER_FORMAT",
            "SPEC_VERSION",
            "WINDOW_PROTOCOL_MIN",
            "LABEL_V12",
            "CRYPTO_SUITE_ID"
        ]
    );
}

#[test]
fn a_constant_a_row_does_not_show_is_an_error() {
    let hidden = Row {
        declared: "nothing",
        ..ROW
    };
    assert!(render(&[hidden]).is_err());
    assert!(
        render(&[ROW])
            .unwrap()
            .contains(":source[LISTED_VERSION]{file=\"a.rs\"}")
    );
}

#[test]
fn the_registry_matches_the_code() {
    assert_eq!(tables(&crate::repo_root()).unwrap().len(), 4);
}
