//! `profile-build [desktop|cli|server]`: what makes a release build slow.
//!
//! One build from nothing, with the `release` profile that ships, in a target directory of its own.
//! It prints two tables. The first is the time per crate, from the report of `cargo --timings`. The
//! second is the time per compiler phase of the final binary: `lto = "thin"` puts much of the
//! optimization off until there, and cargo shows that as one bar without parts.
//!
//! The phases come from `-Ztime-passes`. `RUSTC_BOOTSTRAP` permits it on a stable compiler for the
//! one crate it names, so that the build scripts of dependencies still find a stable compiler and
//! build what they always build.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use eyre::{Context, ContextCompat as _, Result, bail};
use serde::Deserialize;

const USAGE: &str = "usage: xtask profile-build [desktop | cli | server]";

/// Emptied at the start of each run, so that every crate is compiled and `target/release` stays.
const TARGET_DIR: &str = "target/profile-build";
/// Cargo's own report of the last build, relative to [`TARGET_DIR`].
const REPORT: &str = "cargo-timings/cargo-timing.html";
/// What precedes the units in that report. It is no stable interface of cargo's.
const UNIT_DATA: &str = "const UNIT_DATA = ";

const UNITS_SHOWN: usize = 20;
const PHASES_SHOWN: usize = 15;

/// A program that ships, built with the features its install task or image gives it.
#[derive(Debug, PartialEq, Eq)]
struct Program {
    package: &'static str,
    bin: &'static str,
    features: &'static [&'static str],
}

impl Program {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let program = match args.next().as_deref() {
            None | Some("desktop") => Self {
                package: "capsule-desktop",
                bin: "capsule-desktop",
                features: &["gtk"],
            },
            Some("cli") => Self {
                package: "capsule-cli",
                bin: "capsule",
                features: &[],
            },
            Some("server") => Self {
                package: "capsule-server",
                bin: "capsule-server",
                features: &[],
            },
            Some(other) => bail!("unknown program `{other}`; {USAGE}"),
        };
        if let Some(extra) = args.next() {
            bail!("unexpected argument `{extra}`; {USAGE}");
        }
        Ok(program)
    }

    /// The name rustc knows the binary's crate by.
    fn crate_name(&self) -> String {
        self.bin.replace('-', "_")
    }

    /// The arguments of cargo. Those after `--` reach the final binary's rustc and no other.
    fn cargo_args(&self) -> Vec<&'static str> {
        let mut args = vec!["rustc", "--locked", "--release", "--timings"];
        args.extend(["--target-dir", TARGET_DIR]);
        args.extend(["-p", self.package, "--bin", self.bin]);
        for feature in self.features {
            args.extend(["--features", feature]);
        }
        args.extend(["--", "-Ztime-passes", "-Ztime-passes-format=json"]);
        args
    }
}

/// One rustc call or build script, as cargo's report has it. Times are in seconds.
#[derive(Debug, Deserialize)]
struct Unit {
    name: String,
    version: String,
    /// Empty for a library; otherwise the kind, such as ` capsule "bin"` or ` build-script (run)`.
    target: String,
    start: f64,
    duration: f64,
    /// `frontend` and `codegen`. Absent where cargo does not see the boundary.
    sections: Option<Vec<(String, Section)>>,
}

#[derive(Debug, Deserialize)]
struct Section {
    start: f64,
    end: f64,
}

impl Unit {
    fn section(&self, name: &str) -> Option<f64> {
        let (_, section) = self
            .sections
            .as_ref()?
            .iter()
            .find(|(key, _)| key == name)?;
        Some(section.end - section.start)
    }

    fn is_bin(&self, bin: &str) -> bool {
        self.target.trim() == format!("{bin} \"bin\"")
    }
}

/// One phase of the final binary's rustc.
#[derive(Debug, PartialEq, Deserialize)]
struct Phase {
    pass: String,
    time: f64,
}

pub(crate) fn run(root: &Path, args: impl Iterator<Item = String>) -> Result<()> {
    let program = Program::parse(args)?;
    let target = root.join(TARGET_DIR);
    match fs::remove_dir_all(&target) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("emptying {}", target.display()));
        }
        _ => {}
    }

    let started = Instant::now();
    let phases = build(root, &program)?;
    let wall = started.elapsed().as_secs_f64();
    tracing::info!(package = program.package, seconds = wall, "build finished");

    let report = target.join(REPORT);
    let html =
        fs::read_to_string(&report).with_context(|| format!("reading {}", report.display()))?;
    let units = parse_units(&html).with_context(|| {
        format!(
            "cargo's report has another form than this tool reads; open it instead: {}",
            report.display()
        )
    })?;
    let ours = workspace_packages(root)?;
    print!("{}", render(&program, wall, units, phases, &ours));
    println!("\nWhat ran at the same time: {}", report.display());
    Ok(())
}

/// Build `program`, pass on what cargo says, and return the phases among it.
fn build(root: &Path, program: &Program) -> Result<Vec<Phase>> {
    let args = program.cargo_args();
    tracing::info!(command = %format!("cargo {}", args.join(" ")), "building from nothing");
    let mut child = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(&args)
        .env("RUSTC_BOOTSTRAP", program.crate_name())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting cargo")?;
    let stderr = child.stderr.take().context("cargo has no stderr")?;
    let mut phases = Vec::new();
    for line in BufReader::new(stderr).lines() {
        let line = line.context("reading what cargo says")?;
        match parse_phase(&line) {
            Some(phase) => phases.push(phase),
            None => eprintln!("{line}"),
        }
    }
    let status = child.wait().context("waiting for cargo")?;
    if !status.success() {
        bail!("the build failed ({status})");
    }
    Ok(phases)
}

/// The names of the packages in this repository.
fn workspace_packages(root: &Path) -> Result<BTreeSet<String>> {
    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
    }
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["metadata", "--locked", "--no-deps", "--format-version=1"])
        .stderr(Stdio::inherit())
        .output()
        .context("running cargo metadata")?;
    if !output.status.success() {
        bail!("cargo metadata failed ({})", output.status);
    }
    let metadata: Metadata =
        serde_json::from_slice(&output.stdout).context("parsing cargo metadata")?;
    Ok(metadata.packages.into_iter().map(|p| p.name).collect())
}

/// The units in cargo's HTML report.
fn parse_units(html: &str) -> Result<Vec<Unit>> {
    let (_, data) = html
        .split_once(UNIT_DATA)
        .with_context(|| format!("no `{UNIT_DATA}` in it"))?;
    serde_json::Deserializer::from_str(data)
        .into_iter()
        .next()
        .context("no units in it")?
        .context("parsing its units")
}

/// A line of `-Ztime-passes-format=json`, or nothing for any other line.
fn parse_phase(line: &str) -> Option<Phase> {
    serde_json::from_str(line.strip_prefix("time: ")?).ok()
}

fn render(
    program: &Program,
    wall: f64,
    mut units: Vec<Unit>,
    mut phases: Vec<Phase>,
    ours: &BTreeSet<String>,
) -> String {
    let mut out = format!("\n{}: {wall:.0} s from nothing", program.package);
    if let Some(bin) = units.iter().find(|unit| unit.is_bin(program.bin)) {
        let share = 100.0 * bin.duration / wall;
        let _ = write!(
            out,
            ", of which the final binary is the last {:.0} s ({share:.0}%)",
            bin.duration
        );
    }

    units.sort_by(|a, b| b.duration.total_cmp(&a.duration));
    let _ = write!(
        out,
        "\n\nSlowest of {} units, in seconds (* is a crate of this repository)\n\
         {:>7} {:>9} {:>8} {:>7}\n",
        units.len(),
        "total",
        "frontend",
        "codegen",
        "start"
    );
    for unit in units.iter().take(UNITS_SHOWN) {
        let part = |name| {
            unit.section(name)
                .map_or_else(|| "-".to_owned(), |seconds| format!("{seconds:.1}"))
        };
        let mark = if ours.contains(&unit.name) { '*' } else { ' ' };
        let _ = writeln!(
            out,
            "{:>7.1} {:>9} {:>8} {:>7.1} {mark} {} {}{}",
            unit.duration,
            part("frontend"),
            part("codegen"),
            unit.start,
            unit.name,
            unit.version,
            unit.target
        );
    }

    phases.sort_by(|a, b| b.time.total_cmp(&a.time));
    out.push_str(
        "\nSlowest phases of the final binary, in seconds (one can contain others: they do not add up)\n",
    );
    if phases.is_empty() {
        out.push_str("  rustc reported none\n");
    }
    for phase in phases.iter().take(PHASES_SHOWN) {
        let _ = writeln!(out, "{:>7.1}   {}", phase.time, phase.pass);
    }
    out
}

#[cfg(test)]
mod tests;
