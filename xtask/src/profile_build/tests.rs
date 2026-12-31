use super::*;

/// Three units of a real report of cargo 1.100, without the fields that are not read.
const REPORT_HTML: &str = r#"<script>
const CONCURRENCY_DATA = [{"t": 0.0, "active": 1}];
const UNIT_DATA = [
  {"i": 31, "name": "aws-lc-sys", "version": "0.47.0", "mode": "run-custom-build",
   "target": " build-script (run)", "start": 4.08, "duration": 67.97, "sections": null},
  {"i": 61, "name": "capsule-cli", "version": "0.1.0", "mode": "todo",
   "target": " capsule \"bin\"", "start": 260.95, "duration": 98.48, "sections": null},
  {"i": 66, "name": "capsule-library", "version": "0.1.0", "mode": "todo", "target": "",
   "start": 81.48, "duration": 98.49,
   "sections": [["frontend", {"start": 0.0, "end": 11.68}],
                ["codegen", {"start": 11.68, "end": 98.49}]]}
];
// Objects of {x, y, x2, y2, i} where `i` is the index into UNIT_DATA.
</script>"#;

fn program(args: &[&str]) -> Result<Program> {
    Program::parse(args.iter().map(ToString::to_string))
}

fn unit(name: &str, duration: f64) -> Unit {
    Unit {
        name: name.to_owned(),
        version: "1.0.0".to_owned(),
        target: String::new(),
        start: 0.0,
        duration,
        sections: None,
    }
}

fn phase(pass: &str, time: f64) -> Phase {
    Phase {
        pass: pass.to_owned(),
        time,
    }
}

#[test]
fn the_linux_app_is_the_default() {
    let default = program(&[]).expect("no argument is valid");
    assert_eq!(default, program(&["desktop"]).expect("desktop is valid"));
    assert_eq!(
        default.cargo_args().join(" "),
        "rustc --locked --release --timings --target-dir target/profile-build \
         -p capsule-desktop --bin capsule-desktop --features gtk \
         -- -Ztime-passes -Ztime-passes-format=json"
    );
}

#[test]
fn unstable_flags_are_permitted_by_crate_name() {
    let name = |arg| program(&[arg]).expect("a known program").crate_name();
    assert_eq!(name("desktop"), "capsule_desktop");
    assert_eq!(name("cli"), "capsule");
    assert_eq!(name("server"), "capsule_server");
}

#[test]
fn an_unknown_or_second_argument_is_refused() {
    for args in [&["nonsense"][..], &["cli", "server"]] {
        let error = program(args).expect_err("refused").to_string();
        assert!(error.contains(USAGE), "{error}");
    }
}

#[test]
fn units_are_read_from_the_report() {
    let units = parse_units(REPORT_HTML).expect("a valid report");
    assert_eq!(units.len(), 3);
    assert!(units[1].is_bin("capsule"));
    assert!(!units[2].is_bin("capsule"));
    assert_eq!(units[0].section("codegen"), None);
    let codegen = units[2].section("codegen").expect("it has the section");
    assert!((codegen - 86.81).abs() < 1e-9, "{codegen}");
}

#[test]
fn a_report_of_another_form_is_an_error() {
    for html in [
        "<html></html>",
        "const UNIT_DATA = ",
        r#"const UNIT_DATA = [{"crate": "a"}];"#,
    ] {
        assert!(parse_units(html).is_err(), "{html}");
    }
}

#[test]
fn only_the_lines_of_the_compiler_are_phases() {
    let line = r#"time: {"pass":"LLVM_thinlto","time":49.485680553,"rss_start":1319444480,"rss_end":877879296}"#;
    assert_eq!(
        parse_phase(line),
        Some(phase("LLVM_thinlto", 49.485_680_553))
    );
    for other in ["   Compiling time v0.3.47", "time: soon", ""] {
        assert_eq!(parse_phase(other), None, "{other}");
    }
}

#[test]
fn the_report_puts_the_slowest_first() {
    let report = render(
        &program(&["cli"]).expect("a known program"),
        360.0,
        parse_units(REPORT_HTML).expect("a valid report"),
        vec![phase("link", 0.29), phase("LLVM_thinlto", 49.49)],
        &BTreeSet::from(["capsule-cli".to_owned(), "capsule-library".to_owned()]),
    );
    assert_eq!(
        report,
        r#"
capsule-cli: 360 s from nothing, of which the final binary is the last 98 s (27%)

Slowest of 3 units, in seconds (* is a crate of this repository)
  total  frontend  codegen   start
   98.5      11.7     86.8    81.5 * capsule-library 0.1.0
   98.5         -        -   260.9 * capsule-cli 0.1.0 capsule "bin"
   68.0         -        -     4.1   aws-lc-sys 0.47.0 build-script (run)

Slowest phases of the final binary, in seconds (one can contain others: they do not add up)
   49.5   LLVM_thinlto
    0.3   link
"#
    );
}

#[test]
fn the_tables_are_cut_and_a_missing_one_is_told() {
    let units = (0..50)
        .map(|n| unit(&format!("crate-{n}"), f64::from(n)))
        .collect();
    let report = render(
        &program(&["cli"]).expect("a known program"),
        100.0,
        units,
        Vec::new(),
        &BTreeSet::new(),
    );
    assert_eq!(report.matches("crate-").count(), UNITS_SHOWN);
    assert!(report.contains("crate-49 ") && !report.contains("crate-29 "));
    assert!(report.contains("rustc reported none"));
    assert!(!report.contains("final binary is"));
}
