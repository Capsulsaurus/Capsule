use std::collections::BTreeMap;

use super::*;

/// The page's finding tables: each code with its class and command cells.
fn page() -> BTreeMap<String, Vec<(String, String)>> {
    let page = include_str!(
        "../../../capsule-docs/src/content/docs/design/server/storage/failure-matrix.md"
    );
    let mut rows: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut columns: Option<(usize, usize)> = None;
    for line in page.lines() {
        if !line.starts_with('|') {
            columns = None;
            continue;
        }
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        if let Some((class, command)) = columns {
            if cells[0].starts_with('`') {
                rows.entry(cells[0].replace('`', ""))
                    .or_default()
                    .push((cells[class].to_owned(), cells[command].replace('`', "")));
            }
        } else if cells[0] == "Finding" {
            let at = |name| cells.iter().position(|cell| *cell == name);
            columns = Some((at("Class").unwrap(), at("Command").unwrap()));
        }
    }
    rows
}

#[test]
fn the_page_and_the_table_hold_the_same_rows() {
    let page = page();
    for code in Code::ALL {
        let row = page.get(code.as_str()).map_or(&[][..], Vec::as_slice);
        let expected = (
            code.class().letter().to_owned(),
            code.command().unwrap_or("—").to_owned(),
        );
        assert_eq!(row, [expected], "the page's rows of `{code}`");
    }
    assert_eq!(
        page.len(),
        Code::ALL.len(),
        "the page names a code no table has"
    );
}

fn found(code: Code) -> Found {
    Found::new(code, "a-subject", "seen")
}

#[test]
fn a_finding_outranks_a_check_that_did_not_end_and_a_self_healing_one_is_clean() {
    let mut report = Report::default();
    report.completed("store", [found(Code::Orphan)]);
    report.not_applicable("jobs", "nothing is recorded in memory");
    assert_eq!(report.verdict(), Verdict::Clean);

    let mut cut = report.clone();
    cut.cut_short("content", "its budget was spent", [found(Code::StaleStage)]);
    assert_eq!(cut.verdict(), Verdict::Unchecked);
    assert_eq!(cut.verdict().exit_status(), 3);

    report.could_not_run("clock", "the index did not answer", []);
    assert_eq!(report.verdict(), Verdict::Unchecked);
    report.completed("quarantine", [found(Code::Quarantined)]);
    assert_eq!(report.verdict(), Verdict::Findings);
}

#[test]
fn a_blob_that_may_be_lost_for_good_is_never_clean() {
    let mut report = Report::default();
    report.completed("store", [found(Code::BlobLost)]);
    assert_eq!(report.verdict().exit_status(), 1);
}

#[test]
fn the_document_lists_a_bounded_number_and_counts_them_all() {
    let mut report = Report::default();
    report.completed(
        "store",
        std::iter::repeat_with(|| found(Code::Debris)).take(LISTED_PER_CODE + 5),
    );
    let document = serde_json::to_value(&report).unwrap();
    assert_eq!(document["findings"].as_array().unwrap().len(), 1_000);
    assert_eq!(document["counts"][0]["count"], 1_005);
    assert_eq!(document["checks"][0]["to_act_on"], 1_005);
    assert_eq!(document["complete"], true);
    let first = &document["findings"][0];
    assert_eq!(first["code"], "debris");
    assert_eq!(first["class"], "admin_action");
    assert_eq!(first["command"], Code::Debris.command().unwrap());
    assert!(report.to_string().contains("and 5 more"), "{report}");
}
