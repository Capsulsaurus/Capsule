//! `rehearse-import`: a whole import with the real `capsule` binary, before real photos go in.
//!
//! It generates a source ([`source`]), then goes through what an owner does, each step a process
//! of its own ([`capsule`]): a dry run, an import that is killed at each of
//! [`capsule::KILL_POINTS`] and begun again, a content check, picks and stars, an index that is
//! deleted and rebuilt, and an export of the picks. After each step it compares the files by
//! itself ([`check`]). Last it measures the rate on photos and videos of a real size.
//!
//! What contradicts a promise of the library ends the run, and the folder it worked in is kept. A
//! target that is missed, or a date that is not what the file says, is told and makes the run fail
//! at its end. A step this build cannot do is named as skipped.
//!
//! The short run is the default. `--full` is the one of 300,000 files, for a machine that does
//! nothing else. `mise run rehearse-import` builds both programs and starts it.

mod capsule;
mod check;
mod listed;
mod source;
mod strays;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use eyre::{Context, ContextCompat as _, Result, bail, ensure};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde_json::Value;

use self::capsule::{Capsule, Finished, KILL_POINTS, KillPoint, MOVED, PARTIAL, RELOCATING, arg};
use self::source::{Kind, SourceFile};
use self::strays::Strays;

const USAGE: &str = "usage: xtask rehearse-import --capsule <binary> [--full] \
                     [--mode copy|relocate|all] [--files N] [--stills N] [--videos N] \
                     [--video-mib N] [--dir <folder>] [--keep]";

/// The targets of issue 1907, for a machine of 16 GB. They are not moved to fit a result.
const TARGET_MEMORY: u64 = 8 << 30;
const TARGET_OPEN: Duration = Duration::from_secs(60);
const TARGET_IMPORT: Duration = Duration::from_hours(7 * 24);
/// The collection that the time of a whole import is estimated for.
const COLLECTION_BYTES: u64 = 10_000_000_000_000;
const COLLECTION_FILES: u64 = 300_000;

/// The folder of the source that is another library.
const OTHER_LIBRARY: &str = "An older library";

/// How many photos get stars. Each is a process of its own.
const STARRED: usize = 5;

/// Whether an import copies its sources or renames them into the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Copy,
    Relocate,
}

impl Mode {
    /// The option of `capsule import` that asks for it.
    const fn option(self) -> Option<&'static str> {
        match self {
            Self::Copy => None,
            Self::Relocate => Some("--relocate"),
        }
    }

    /// Where an import of this mode is killed.
    fn kill_points(self) -> Vec<KillPoint> {
        let mut points = KILL_POINTS.to_vec();
        if self == Self::Relocate {
            points.push(RELOCATING);
        }
        points
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Relocate => "relocate",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Options {
    capsule: PathBuf,
    full: bool,
    modes: Vec<Mode>,
    files: usize,
    stills: usize,
    videos: usize,
    video_mib: usize,
    dir: Option<PathBuf>,
    keep: bool,
}

impl Options {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
        let args: Vec<String> = args.collect();
        // `--full` sets the sizes that the other options change, wherever it stands.
        let full = args.iter().any(|arg| arg == "--full");
        let mut options = Self {
            capsule: PathBuf::new(),
            full,
            modes: vec![Mode::Copy, Mode::Relocate],
            files: if full { 300_000 } else { 3_000 },
            stills: if full { 300 } else { 24 },
            videos: if full { 4 } else { 2 },
            video_mib: if full { 4096 } else { 512 },
            dir: None,
            keep: false,
        };
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let mut value = || {
                args.next()
                    .with_context(|| format!("{flag} needs a value; {USAGE}"))
            };
            let number = |value: String| {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|number| *number > 0)
                    .with_context(|| format!("{flag} needs a number above 0, not `{value}`"))
            };
            match flag.as_str() {
                "--full" => {}
                "--keep" => options.keep = true,
                "--capsule" => options.capsule = value()?.into(),
                "--dir" => options.dir = Some(value()?.into()),
                "--files" => options.files = number(value()?)?,
                "--stills" => options.stills = number(value()?)?,
                "--videos" => options.videos = number(value()?)?,
                "--video-mib" => options.video_mib = number(value()?)?,
                "--mode" => {
                    options.modes = match value()?.as_str() {
                        "copy" => vec![Mode::Copy],
                        "relocate" => vec![Mode::Relocate],
                        "all" => vec![Mode::Copy, Mode::Relocate],
                        other => bail!("unknown mode `{other}`; {USAGE}"),
                    }
                }
                other => bail!("unknown argument `{other}`; {USAGE}"),
            }
        }
        ensure!(
            !options.capsule.as_os_str().is_empty(),
            "--capsule is missing; {USAGE}"
        );
        Ok(options)
    }

    /// The most room the run takes: a source and a library for one mode at a time, and the large
    /// files beside their library. A small file takes about 60 KiB in both, with what is written
    /// about it.
    const fn space(&self) -> u64 {
        const STILL: u64 = 24 << 20;
        let large =
            self.stills as u64 * STILL + ((self.videos * self.video_mib) as u64) * (1 << 20);
        self.files as u64 * (60 << 10) + 2 * large + (1 << 30)
    }
}

/// `rehearse-import`.
pub(crate) fn run(root: &Path, args: impl Iterator<Item = String>) -> Result<()> {
    let options = Options::parse(args)?;
    let parent = options
        .dir
        .clone()
        .unwrap_or_else(|| root.join("target/rehearse-import"));
    fs::create_dir_all(&parent).with_context(|| format!("creating {}", parent.display()))?;
    // Absolute, because a library is opened by processes with a home of their own.
    let parent = fs::canonicalize(&parent)?;
    let free = free_space(&parent)?;
    ensure!(
        free >= options.space(),
        "{} has {} free and the run may take {}",
        parent.display(),
        gib(free),
        gib(options.space())
    );
    let work = parent.join(format!("run-{}", std::process::id()));
    fs::create_dir(&work).with_context(|| format!("creating {}", work.display()))?;

    let mut rehearsal = Rehearsal {
        capsule: Capsule::new(
            fs::canonicalize(&options.capsule)
                .with_context(|| format!("finding {}", options.capsule.display()))?,
            work.join("home"),
        )?,
        work: work.clone(),
        peak: None,
        opened: Duration::ZERO,
        misses: Vec::new(),
    };
    let ended = rehearsal.all(&options);
    if ended.is_ok() && !options.keep {
        fs::remove_dir_all(&work).with_context(|| format!("removing {}", work.display()))?;
    } else {
        println!("kept: {}", work.display());
    }
    ended?;
    ensure!(
        rehearsal.misses.is_empty(),
        "{} miss(es):\n- {}",
        rehearsal.misses.len(),
        rehearsal.misses.join("\n- ")
    );
    Ok(())
}

/// One run: where it works, and what it measured so far.
struct Rehearsal {
    capsule: Capsule,
    work: PathBuf,
    /// The most memory a step held, and which one.
    peak: Option<(u64, String)>,
    /// The slowest open.
    opened: Duration,
    /// What fell short without contradicting a promise.
    misses: Vec<String>,
}

/// One library, the source it is filled from, and how.
struct Case {
    mode: Mode,
    source: PathBuf,
    library: PathBuf,
    files: Vec<SourceFile>,
    /// What the file system calls the files of the source, before anything is done to them.
    inodes: BTreeSet<u64>,
    /// What else is in the source, and stays there.
    strays: Strays,
}

impl Case {
    /// The arguments of the import, which are the same for each run of it.
    fn import(&self) -> Vec<String> {
        let mut args = import_args(&self.source, &self.library);
        args.push("--folders-as-albums".into());
        args.extend(self.mode.option().map(Into::into));
        args
    }

    /// The hashes of what is left of `files` at the source. What no import takes has to be whole.
    fn at_source(&self) -> Result<BTreeMap<String, String>> {
        strays::without(&self.strays, check::hashes(&self.source)?)
    }

    /// The files that the report of an import has to name as left behind. One that copies leaves the
    /// whole source, and names none.
    fn left(&self) -> Strays {
        match self.mode {
            Mode::Copy => Strays::new(),
            Mode::Relocate => self.strays.clone(),
        }
    }
}

/// The files whose move is cut, by what they are and what stands beside them. The files of a group
/// are moved one after the other, so some of these leave a group in two parts.
const CUT: [(&str, Kind, Option<Kind>); 11] = [
    ("a photo", Kind::Photo, None),
    ("a photo with a RAW", Kind::Photo, Some(Kind::Raw)),
    ("a RAW with a photo", Kind::Raw, Some(Kind::Photo)),
    ("a RAW", Kind::Raw, None),
    ("a photo with a sidecar", Kind::Photo, Some(Kind::Sidecar)),
    ("a sidecar", Kind::Sidecar, Some(Kind::Photo)),
    ("a file without a date", Kind::Undated, None),
    ("a video", Kind::Video, None),
    ("a file with an odd name", Kind::Odd, None),
    ("a second one", Kind::Odd, None),
    ("a third one", Kind::Odd, None),
];

/// The newest file of `kind` with `beside` in its group that is still at the source, nowhere else
/// in it, and not one of `cut`, which were cut before. An import takes the newest first, so the kill at it leaves work for the next.
fn to_cut<'a>(
    files: &'a [SourceFile],
    at_source: &BTreeMap<String, String>,
    cut: &BTreeSet<&str>,
    kind: Kind,
    beside: Option<Kind>,
) -> Option<&'a SourceFile> {
    let mut groups: BTreeMap<&str, Vec<Kind>> = BTreeMap::new();
    let mut held: BTreeMap<&str, usize> = BTreeMap::new();
    for file in files {
        groups.entry(file.group()).or_default().push(file.kind);
        *held.entry(&file.sha256).or_default() += 1;
    }
    let fits = |file: &&SourceFile| {
        let others: Vec<Kind> = groups[file.group()]
            .iter()
            .copied()
            .filter(|other| *other != kind)
            .collect();
        file.kind == kind
            && others == Vec::from_iter(beside)
            && held[file.sha256.as_str()] == 1
            && at_source.contains_key(&file.path)
            && !cut.contains(file.path.as_str())
    };
    files.iter().filter(fits).max_by_key(|file| file.modified)
}

fn import_args(source: &Path, library: &Path) -> Vec<String> {
    let mut args = vec!["import".into(), arg(source)];
    args.extend(of(library));
    args
}

/// The arguments that name a library and give its passphrase.
fn of(library: &Path) -> [String; 3] {
    [
        "--library".into(),
        arg(library),
        "--passphrase-stdin".into(),
    ]
}

fn check_args(library: &Path) -> Vec<String> {
    [words(&["library", "check"]), of(library).to_vec()].concat()
}

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

impl Rehearsal {
    fn all(&mut self, options: &Options) -> Result<()> {
        for &mode in &options.modes {
            self.rehearse(mode, options.files)
                .with_context(|| format!("in mode {}", mode.name()))?;
        }
        self.measure_rate(options)?;

        if let Some((peak, step)) = self.peak.clone() {
            println!("peak memory: {}, by {step}", gib(peak));
            self.target("peak memory", peak <= TARGET_MEMORY, &gib(peak));
        } else {
            println!("SKIPPED: peak memory, which this system does not tell");
        }
        let opened = seconds(self.opened);
        println!("slowest open: {opened}, with the files in the system's cache");
        self.target("open", self.opened <= TARGET_OPEN, &opened);
        if !options.full {
            println!("this was the short run: its numbers are not those of 300,000 files");
        }
        Ok(())
    }

    /// Run a step, tell how long it took, and keep the most memory.
    fn step(&mut self, name: &str, args: &[String]) -> Result<Finished> {
        self.step_ending(name, args, 0)
    }

    /// [`Self::step`], for a command that has to end with the exit code `code`.
    fn step_ending(&mut self, name: &str, args: &[String], code: i32) -> Result<Finished> {
        let run = self.capsule.run_ending(args, code);
        let finished = run.with_context(|| name.to_owned())?;
        println!(
            "{name}: {}, {}",
            seconds(finished.took),
            finished
                .peak
                .map_or_else(|| "memory unknown".to_owned(), gib)
        );
        if let Some(peak) = finished.peak
            && self.peak.as_ref().is_none_or(|(most, _)| peak > *most)
        {
            self.peak = Some((peak, name.to_owned()));
        }
        Ok(finished)
    }

    fn target(&mut self, what: &str, met: bool, measured: &str) {
        if !met {
            self.misses.push(format!("target of {what}: {measured}"));
        }
    }

    /// The smallest command that opens a library as every other does.
    fn open(&mut self, library: &Path) -> Result<()> {
        let args = [words(&["album", "default"]), of(library).to_vec()].concat();
        let took = self.step("open", &args)?.took;
        self.opened = self.opened.max(took);
        Ok(())
    }

    fn rehearse(&mut self, mode: Mode, files: usize) -> Result<()> {
        println!("== mode {}", mode.name());
        let source = self.work.join(format!("source-{}", mode.name()));
        let began = Instant::now();
        let odd = source::odd(&source, files).context("generating the odd files")?;
        let mut files = source::generate(&source, files).context("generating the source")?;
        files.extend(odd);
        println!(
            "generated {} files, {} bytes: {}",
            files.len(),
            files.iter().map(|file| file.bytes).sum::<u64>(),
            seconds(began.elapsed())
        );
        let inodes = check::inodes(&source)?;
        let case = Case {
            mode,
            library: self.work.join(format!("library-{}", mode.name())),
            inodes,
            strays: self.strays(mode, &source)?,
            source,
            files,
        };
        self.create(&case.library)?;
        self.dry_run(&case)?;
        self.import_with_kills(&case)?;
        self.open(&case.library)?;
        let library = Library::read(&self.capsule, &case.library)?;
        self.dates(&case, &library)?;
        albums(&case, &library)?;
        self.groups(&case, &library)?;
        self.content(&case, "check of the content")?;
        let picked = self.cull(&case, &library)?;
        self.imported(&case).context("after the picks and stars")?;
        self.rebuild(&case)?;
        self.imported(&case).context("after the rebuild")?;
        self.content(&case, "check of the content after the rebuild")?;
        self.export(&case, &picked)?;
        self.imported(&case).context("after the export")?;
        println!(
            "originals: each is whole and has its name after the picks, the rebuild and the export"
        );
        // The next mode needs the room.
        for folder in [&case.source, &case.library] {
            fs::remove_dir_all(folder).with_context(|| format!("removing {}", folder.display()))?;
        }
        Ok(())
    }

    /// Put into the source what the import has to leave there. A copying import would take the files
    /// of another library as it takes any, so only one that moves them gets that.
    fn strays(&self, mode: Mode, source: &Path) -> Result<Strays> {
        let mut strays = strays::plant(source)?;
        if mode == Mode::Relocate {
            let photos = self.work.join("source-other");
            // A photo of a size that the source has none of, so it is no duplicate.
            source::generate_large(&photos, 1, 0, 1).context("generating a photo")?;
            let library = source.join(OTHER_LIBRARY);
            self.create(&library)?;
            self.capsule.run(&import_args(&photos, &library))?;
            strays.extend(strays::of_library(source, OTHER_LIBRARY)?);
        }
        println!("{} files beside them that have to stay", strays.len());
        Ok(strays)
    }

    fn create(&self, library: &Path) -> Result<()> {
        let args = [
            words(&["library", "init"]),
            vec![arg(library)],
            words(&["--name", "Rehearsal"]),
        ]
        .concat();
        self.capsule.run(&args).map(drop)
    }

    /// The dry run counts what the import will do, and does nothing of it.
    fn dry_run(&mut self, case: &Case) -> Result<()> {
        let args = [case.import(), words(&["--dry-run"])].concat();
        let document = self.step("dry run", &args)?.document;
        let copies = count(&case.files, Kind::Copy);
        // The scan passes over what is never imported, and meets the others.
        let left = case.left();
        let met = left.values().filter(|s| s.because != strays::NEVER);
        let met = met.count();
        for (field, wanted) in [
            ("files", case.files.len() + met),
            ("would_import", case.files.len() - copies),
            ("duplicates", copies),
            ("errors", 0),
        ] {
            expect(&document, field, wanted).context("the dry run")?;
        }
        strays::named(&document, &case.source, &left).context("the dry run")?;
        ensure!(
            check::originals(&case.library)?.is_empty(),
            "the dry run put files into the library"
        );
        check::source_untouched(&case.files, &case.at_source()?).context("after the dry run")
    }

    /// The import, killed at each point and begun again. What a killed run said was done stays,
    /// and no file is lost.
    fn import_with_kills(&mut self, case: &Case) -> Result<()> {
        // The kills together leave about half of the files for the run that is not killed.
        let points = case.mode.kill_points();
        let shares = points.iter().filter(|point| point.each_file).count();
        let share = (case.files.len() / (2 * shares)).max(1);
        let mut done = BTreeSet::new();
        for point in &points {
            let nth = if point.each_file { share } else { 1 };
            self.kill(case, &mut done, point, nth, None)?;
        }
        if case.mode == Mode::Relocate {
            let mut seen = 0;
            let mut cut = BTreeSet::new();
            for (what, kind, beside) in CUT {
                let at_source = case.at_source()?;
                let file = to_cut(&case.files, &at_source, &cut, kind, beside)
                    .with_context(|| format!("there is not {what} left; ask for more --files"))?;
                cut.insert(file.path.as_str());
                println!("next, {what}: {}", file.path);
                seen += usize::from(self.kill(case, &mut done, &MOVED, 1, Some(file))?);
            }
            ensure!(
                seen > 0,
                "no kill found an original in the library without its chain, so the way back is \
                 untested"
            );
            println!(
                "{seen} of {} kills found an original in the library without its chain, and it \
                 went back",
                CUT.len()
            );
        }
        ensure!(
            !done.is_empty(),
            "no killed run had said that a file is done"
        );

        let before = check::originals(&case.library)?.len();
        let left = case.left();
        // A run that leaves files where they are did only a part.
        let code = if left.is_empty() { 0 } else { PARTIAL };
        let document = self
            .step_ending("import to its end", &case.import(), code)?
            .document;
        let distinct = case.files.len() - count(&case.files, Kind::Copy);
        expect(&document, "imported", distinct - before)?;
        if case.mode == Mode::Relocate {
            expect(&document, "relocated", distinct - before)?;
        }
        strays::named(&document, &case.source, &left)?;
        expect(&document, "errors", 0)?;
        expect(&document, "not_reached", 0)?;
        self.imported(case).context("after the import")?;

        let document = self
            .step_ending("the same import again", &case.import(), code)?
            .document;
        strays::named(&document, &case.source, &left).context("the same import again")?;
        expect(&document, "imported", 0)?;
        expect(&document, "errors", 0)?;
        self.imported(case).context("after the same import again")
    }

    /// Kill one run of the import and look at what it left, before and after the next open. `done` is
    /// what all of them said was done. Returns whether the kill fell while `at` was in the library and
    /// had no chain.
    fn kill(
        &self,
        case: &Case,
        done: &mut BTreeSet<String>,
        point: &KillPoint,
        nth: usize,
        at: Option<&SourceFile>,
    ) -> Result<bool> {
        let stages = self.work.join("stages.jsonl");
        let before = check::originals(&case.library)?.len();
        let path = at.map(|file| case.source.join(&file.path));
        let args = case.import();
        let said = self
            .capsule
            .kill_at(&args, &stages, point, nth, path.as_deref())?;
        let now_done = said.len();
        done.extend(said);

        let (at_source, originals) = (case.at_source()?, check::originals(&case.library)?);
        let unchained = check::unchained(&case.library)?;
        check::nothing_lost(&case.files, &at_source, &originals)
            .with_context(|| format!("right after a kill when {point}"))?;
        check::said(now_done, originals.len() - unchained.len() - before)
            .with_context(|| format!("right after a kill when {point}"))?;
        let between = at.is_some_and(|file| check::is_between(file, &at_source, &unchained));

        // The next open puts right what the kill left, and the check finds nothing wrong.
        let findings = self.capsule.run(&check_args(&case.library))?.document;
        expect_none(&findings, "findings").with_context(|| format!("after a kill when {point}"))?;
        let originals = check::originals(&case.library)?;
        let lost = done
            .iter()
            .filter(|id| !originals.contains_key(*id))
            .count();
        ensure!(
            lost == 0,
            "a kill when {point} lost {lost} file(s) that were said to be done"
        );
        let at_source = case.at_source()?;
        match case.mode {
            Mode::Copy => check::source_untouched(&case.files, &at_source)
                .and_then(|()| check::nothing_lost(&case.files, &at_source, &originals)),
            Mode::Relocate => check::in_one_place(&case.files, &at_source, &originals),
        }
        .with_context(|| format!("after a kill when {point}"))?;
        if between && let Some(file) = at {
            check::put_back(file, &at_source, &check::unchained(&case.library)?)
                .with_context(|| format!("after a kill when {point}"))?;
        }
        println!(
            "killed when {point}: {now_done} files done in this run, {} in the library",
            originals.len()
        );
        Ok(between)
    }

    /// That the library holds each file once, and the source what the mode leaves there.
    fn imported(&self, case: &Case) -> Result<()> {
        let originals = check::originals(&case.library)?;
        check::whole_library(&case.files, &originals)?;
        check::named(&case.files, &originals, &check::records(&case.library)?)?;
        let at_source = case.at_source()?;
        match case.mode {
            Mode::Copy => check::source_untouched(&case.files, &at_source),
            Mode::Relocate => {
                check::in_one_place(&case.files, &at_source, &originals)?;
                // Renamed, and not copied and removed: that would need the room twice.
                let kept = check::inodes(&check::media(&case.library))?;
                let copied = case.inodes.difference(&kept).count();
                let copies = count(&case.files, Kind::Copy);
                ensure!(
                    copied == copies,
                    "{copied} files of the source are not in the library as the same file, and \
                     {copies} were expected to stay"
                );
                Ok(())
            }
        }
    }

    /// What `capsule library check` finds wrong is a failure of the rehearsal.
    fn content(&mut self, case: &Case, name: &str) -> Result<()> {
        let args = [check_args(&case.library), words(&["--content"])].concat();
        let document = self.step(name, &args)?.document;
        expect_none(&document, "findings").with_context(|| name.to_owned())?;
        let distinct = case.files.len() - count(&case.files, Kind::Copy);
        expect(&document, "originals_hashed", distinct).with_context(|| name.to_owned())
    }

    /// That each file has the date it says itself, and the others that of the file system: of
    /// identical files, the earliest.
    fn dates(&mut self, case: &Case, library: &Library) -> Result<()> {
        let assets = library.assets_by_hash();
        let mut earliest: BTreeMap<&str, DateTime> = BTreeMap::new();
        for file in &case.files {
            let at = earliest.entry(&file.sha256).or_insert(file.modified);
            *at = file.modified.min(*at);
        }
        // What is dated otherwise is a miss and no broken promise, so all of it is told of.
        let mut wrong: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        let mut looked_at = 0;
        // A search does not list a sidecar, which has no date, and a copy is the asset of the file it
        // repeats.
        let own = |file: &&SourceFile| !matches!(file.kind, Kind::Sidecar | Kind::Copy);
        for file in case.files.iter().filter(own) {
            let found = assets
                .get(file.sha256.as_str())
                .and_then(|asset| library.captured.get(*asset))
                .with_context(|| format!("a search for everything does not list {}", file.path))?;
            let wanted = file.taken.unwrap_or(earliest[file.sha256.as_str()]);
            looked_at += 1;
            if clock(found) == Some(wanted) {
                continue;
            }
            let what = match (file.kind, file.taken) {
                (Kind::Video, Some(_)) => "videos that say when they were made",
                (Kind::Raw, _) => "RAWs with a capture date",
                (_, Some(_)) => "photos with a capture date",
                _ => "files without a date of their own",
            };
            let line = format!("{} should be {wanted} and is {found}", file.path);
            wrong.entry(what).or_default().push(line);
        }
        let missed: usize = wrong.values().map(Vec::len).sum();
        println!(
            "dates: {} of {looked_at} files are right",
            looked_at - missed
        );
        for (what, lines) in wrong {
            self.misses.push(format!(
                "dates: {} of the {what} are wrong, such as {}",
                lines.len(),
                lines[0]
            ));
        }
        Ok(())
    }

    /// That each RAW is in the stack of its JPEG, and each sidecar on its photo, although kills fell
    /// between them.
    fn groups(&self, case: &Case, library: &Library) -> Result<()> {
        let view = |view: &str| -> Result<Value> {
            let args = [
                words(&["library", "list", "--view", view]),
                of(&case.library).to_vec(),
            ]
            .concat();
            Ok(self.capsule.run(&args)?.document)
        };
        listed::grouped(
            &case.files,
            &library.assets_by_hash(),
            &listed::stacks(&view("stacks")?)?,
            &listed::ids(&view("timeline")?)?,
            &check::records(&case.library)?,
        )?;
        println!("groups: each RAW is in a stack with its photo, and each sidecar on its photo");
        Ok(())
    }

    /// Pick one album and some photos besides, reject another, and give stars. Returns the hashes
    /// of the files that were picked, with what stands beside each photo.
    fn cull(&mut self, case: &Case, library: &Library) -> Result<BTreeSet<String>> {
        let whole = case.files.iter().filter(|file| file.kind != Kind::Copy);
        let folders: BTreeSet<&str> = whole.filter_map(SourceFile::folder).collect();
        let mut folders = folders.into_iter();
        let (Some(picks), Some(rejects)) = (folders.next(), folders.next()) else {
            bail!("the source has fewer than two folders; ask for more --files");
        };
        let assets = library.assets_by_hash();
        // Photos right in the source, which are in neither album, and after them the odd files.
        let single: Vec<&SourceFile> = case
            .files
            .iter()
            .filter(|file| file.folder().is_none() && file.kind == Kind::Photo)
            .step_by(4)
            .chain(case.files.iter().filter(|file| file.kind == Kind::Odd))
            .collect();
        let asset_of = |file: &SourceFile| {
            assets
                .get(file.sha256.as_str())
                .map(|asset| (*asset).to_owned())
                .with_context(|| format!("{} has no asset", file.path))
        };

        for (folder, flag) in [(picks, "pick"), (rejects, "reject")] {
            let album = library
                .albums
                .get(folder)
                .with_context(|| format!("no album is called {folder}"))?;
            let args = [
                words(&["cull", "--confirm-many", "--flag", flag, "--album"]),
                vec![album.id.clone()],
                of(&case.library).to_vec(),
            ]
            .concat();
            let document = self.step(&format!("{flag} an album"), &args)?.document;
            ensure!(
                document["flagged"]
                    .as_u64()
                    .is_some_and(|flagged| flagged > 0),
                "no photo of the album {folder} was marked {flag}"
            );
        }
        let mut args = [
            words(&["cull", "--flag", "pick"]),
            of(&case.library).to_vec(),
        ]
        .concat();
        for file in &single {
            args.extend(["--asset".into(), asset_of(file)?]);
        }
        self.step("pick single photos", &args)?;
        let mut starred: BTreeMap<u8, BTreeSet<String>> = BTreeMap::new();
        for (file, stars) in single.iter().take(STARRED).zip([5, 4, 3, 5, 4]) {
            starred.entry(stars).or_default().insert(asset_of(file)?);
            let args = [
                words(&["edit", "rating", &stars.to_string(), "--asset"]),
                vec![asset_of(file)?],
                of(&case.library).to_vec(),
            ]
            .concat();
            self.step("give stars", &args)?;
        }
        let groups: BTreeSet<&str> = single.iter().map(|file| file.group()).collect();
        // A file that is in two folders went into the album of one of them.
        let copied: BTreeSet<&str> = case
            .files
            .iter()
            .filter(|file| file.kind == Kind::Copy)
            .map(|file| file.sha256.as_str())
            .collect();
        let went_to = |folder: &str, file: &SourceFile| {
            let asset = assets.get(file.sha256.as_str());
            let is_in = asset.is_some_and(|asset| library.albums[folder].assets.contains(*asset));
            file.folder() == Some(folder) && (!copied.contains(file.sha256.as_str()) || is_in)
        };

        // A search does not list a sidecar.
        let mut rejected = BTreeSet::new();
        for file in &case.files {
            if file.kind != Kind::Sidecar && went_to(rejects, file) {
                rejected.insert(asset_of(file)?);
            }
        }
        let stars = starred
            .into_iter()
            .map(|(stars, ids)| (format!("rating:{stars}"), ids));
        for (search, wanted) in stars.chain([("is:reject".to_owned(), rejected)]) {
            let found = self.capsule.run(&query(&search, &case.library))?.document;
            listed::chosen(&format!("`{search}`"), &wanted, &listed::ids(&found)?)?;
        }
        println!("flags and stars: on the files that were chosen and no others");
        Ok(case
            .files
            .iter()
            .filter(|file| went_to(picks, file) || groups.contains(file.group()))
            .map(|file| file.sha256.clone())
            .collect())
    }

    /// Delete the index and rebuild it. Every date, album, stack, flag and star is as it was, and
    /// no file below `media` changed.
    fn rebuild(&mut self, case: &Case) -> Result<()> {
        let before = (
            views(&self.capsule, &case.library)?,
            check::hashes(&check::media(&case.library))?,
        );
        let index = case.library.join("index");
        for file in ["library.sqlite", "library.sqlite-wal", "library.sqlite-shm"] {
            let path = index.join(file);
            if path.exists() || file == "library.sqlite" {
                fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            }
        }
        let args = [words(&["library", "rebuild"]), vec![arg(&case.library)]].concat();
        self.step("rebuild the index", &args)?;
        check::same("a view", &before.0, &views(&self.capsule, &case.library)?)
            .context("after the index was rebuilt")?;
        check::same(
            "the files of the library",
            &before.1,
            &check::hashes(&check::media(&case.library))?,
        )
        .context("after the index was rebuilt")?;
        println!("rebuilt: the same dates, albums, stacks, flags and stars");
        Ok(())
    }

    /// Export the picks to a folder, and compare each byte with the source.
    fn export(&mut self, case: &Case, picked: &BTreeSet<String>) -> Result<()> {
        let out = self.work.join(format!("export-{}", case.mode.name()));
        let args = [
            words(&[
                "export",
                "run",
                "--search",
                "is:pick",
                "--container",
                "folder",
            ]),
            words(&["--sidecars", "none", "--keep-file-names", "--out"]),
            vec![arg(&out)],
            of(&case.library).to_vec(),
        ]
        .concat();
        let document = self.step("export the picks", &args)?.document;
        expect_none(&document, "refused")?;
        expect_none(&document, "failed")?;
        expect(&document, "files", picked.len()).context("the export")?;

        let wanted: BTreeMap<String, usize> = picked.iter().map(|hash| (hash.clone(), 1)).collect();
        let mut exported = check::hashes(&out)?;
        // What the export says about itself is not a photo.
        exported.retain(|path, _| !EXPORT_OWN.contains(&path.as_str()));
        let mut found = BTreeMap::new();
        for hash in exported.values() {
            *found.entry(hash.clone()).or_insert(0) += 1;
        }
        check::same("the exported files", &wanted, &found)?;
        let renamed = listed::exported(&case.files, &exported, &document)?;
        println!(
            "exported {} files, each byte as in the source: {} under their exact names, and \
             {renamed} under another that the report gives a reason for",
            exported.len(),
            exported.len() - renamed
        );
        Ok(())
    }

    /// Import photos and videos of a real size, and estimate the whole collection from them.
    fn measure_rate(&mut self, options: &Options) -> Result<()> {
        println!("== rate");
        let source = self.work.join("source-large");
        let (still_bytes, video_bytes) =
            source::generate_large(&source, options.stills, options.videos, options.video_mib)
                .context("generating the large files")?;
        let library = self.work.join("library-large");
        self.create(&library)?;
        // The account is made by the first command that needs one, which is not the import's time.
        self.open(&library)?;
        let mut took = Vec::new();
        for (folder, files) in [("stills", options.stills), ("videos", options.videos)] {
            let args = import_args(&source.join(folder), &library);
            let finished = self.step(&format!("import {files} large {folder}"), &args)?;
            expect(&finished.document, "imported", files)?;
            took.push(finished.took);
        }
        let generated = check::hashes(&source)?.into_values().map(|hash| (hash, 1));
        let mut held = BTreeMap::new();
        for hash in check::originals(&library)?.into_values() {
            *held.entry(hash).or_insert(0) += 1;
        }
        check::same("the large files", &generated.collect(), &held)?;
        let estimate = estimate(
            took[0].div_f64(options.stills as f64),
            took[1].div_f64(video_bytes as f64 / 1e9),
        );
        println!(
            "stills of 24 megapixels, {} each: {} for each",
            mib(still_bytes / options.stills as u64),
            seconds(took[0].div_f64(options.stills as f64))
        );
        println!(
            "videos: {}/s",
            mib((video_bytes as f64 / took[1].as_secs_f64()) as u64)
        );
        let days = format!("{:.1} days", estimate.as_secs_f64() / 86_400.0);
        println!(
            "estimate for 10 TB in 300,000 files, from generated files on the local disk: {days}"
        );
        self.target("the whole import", estimate <= TARGET_IMPORT, &days);
        Ok(())
    }
}

/// The files an export writes about itself.
const EXPORT_OWN: [&str; 2] = ["capsule-export.json", "SHA256SUMS"];

/// The time of the whole collection: each file as a photo of 24 megapixels, and each byte as one of
/// a video. The bytes of the photos are thus counted twice. What a RAW or a larger photo costs is not
/// in it.
fn estimate(still: Duration, video_gigabyte: Duration) -> Duration {
    still.mul_f64(COLLECTION_FILES as f64) + video_gigabyte.mul_f64(COLLECTION_BYTES as f64 / 1e9)
}

fn query(words: &str, library: &Path) -> Vec<String> {
    let mut args = vec!["search".into(), "query".into(), words.to_owned()];
    args.extend(["--limit".into(), "10000000".into()]);
    args.extend(of(library));
    args
}

/// Everything a library says of its photos, by the command that says it.
fn views(capsule: &Capsule, library: &Path) -> Result<BTreeMap<String, Value>> {
    let mut views = BTreeMap::new();
    for view in ["timeline", "albums", "stacks"] {
        let args = [
            words(&["library", "list", "--view", view]),
            of(library).to_vec(),
        ]
        .concat();
        views.insert(view.to_owned(), args);
    }
    for search in [
        "",
        "is:pick",
        "is:reject",
        "rating:5",
        "rating:4",
        "rating:3",
    ] {
        views.insert(format!("search `{search}`"), query(search, library));
    }
    views.insert(
        "cull".to_owned(),
        [words(&["cull"]), of(library).to_vec()].concat(),
    );
    views
        .into_iter()
        .map(|(name, args)| Ok((name, capsule.run(&args)?.document)))
        .collect()
}

/// What a finished library says, by the ids of its assets.
struct Library {
    originals: BTreeMap<String, String>,
    /// The capture time of each asset that a search lists.
    captured: BTreeMap<String, String>,
    /// The albums by name.
    albums: BTreeMap<String, Album>,
}

struct Album {
    id: String,
    assets: BTreeSet<String>,
}

impl Library {
    fn read(capsule: &Capsule, root: &Path) -> Result<Self> {
        let found = capsule.run(&query("", root))?.document;
        let captured = list(&found, "assets")?
            .iter()
            .map(|asset| Ok((text(asset, "asset_id")?, text(asset, "capture_timestamp")?)))
            .collect::<Result<_>>()?;
        let args = [
            words(&["library", "list", "--view", "albums"]),
            of(root).to_vec(),
        ]
        .concat();
        let found = capsule.run(&args)?.document;
        let mut albums = BTreeMap::new();
        for album in list(&found, "albums")? {
            let assets = list(album, "assets")?
                .iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect();
            let id = text(album, "album_id")?;
            albums.insert(text(album, "name")?, Album { id, assets });
        }
        Ok(Self {
            originals: check::originals(root)?,
            captured,
            albums,
        })
    }

    /// The asset that has each content.
    fn assets_by_hash(&self) -> BTreeMap<&str, &str> {
        self.originals
            .iter()
            .map(|(asset, hash)| (hash.as_str(), asset.as_str()))
            .collect()
    }
}

/// That each photo is in the album of its folder and in no other, and one in no folder in none of
/// these. One that is in two folders goes into the album of either.
fn albums(case: &Case, library: &Library) -> Result<()> {
    let assets = library.assets_by_hash();
    let mut folders_of: BTreeMap<&str, BTreeSet<Option<&str>>> = BTreeMap::new();
    for file in &case.files {
        let folders = folders_of.entry(&file.sha256).or_default();
        folders.insert(file.folder());
    }
    let folders: BTreeSet<&str> = case.files.iter().filter_map(SourceFile::folder).collect();
    let mut album_of: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, album) in &library.albums {
        if folders.contains(name.as_str()) {
            for asset in &album.assets {
                album_of.entry(asset).or_default().push(name);
            }
        }
    }
    let shown = |file: &&SourceFile| matches!(file.kind, Kind::Photo | Kind::Raw);
    for file in case.files.iter().filter(shown) {
        let asset = assets
            .get(file.sha256.as_str())
            .with_context(|| format!("{} has no asset", file.path))?;
        let holding = album_of.get(asset).map_or(&[][..], Vec::as_slice);
        ensure!(
            holding.len() < 2
                && folders_of[file.sha256.as_str()].contains(&holding.first().copied()),
            "{} is in the albums {holding:?}",
            file.path
        );
    }
    println!("albums: each photo and each RAW is in that of its folder");
    Ok(())
}

fn count(files: &[SourceFile], kind: Kind) -> usize {
    files.iter().filter(|file| file.kind == kind).count()
}

/// The date and time a capture time shows, without its zone.
fn clock(captured: &str) -> Option<DateTime> {
    captured
        .parse::<Timestamp>()
        .map(|at| TimeZone::UTC.to_datetime(at))
        .or_else(|_| captured.parse::<DateTime>())
        .ok()
}

fn list<'a>(document: &'a Value, field: &str) -> Result<&'a Vec<Value>> {
    document[field]
        .as_array()
        .with_context(|| format!("the document has no list `{field}`"))
}

fn text(document: &Value, field: &str) -> Result<String> {
    document[field]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("the document has no text `{field}`"))
}

fn expect(document: &Value, field: &str, wanted: usize) -> Result<()> {
    let found = document[field].as_u64();
    ensure!(
        found == Some(wanted as u64),
        "`{field}` is {found:?}, and {wanted} was expected"
    );
    Ok(())
}

fn expect_none(document: &Value, field: &str) -> Result<()> {
    let found = list(document, field)?;
    let shown: Vec<&Value> = found.iter().take(3).collect();
    ensure!(
        found.is_empty(),
        "`{field}` has {} entries: {shown:?}",
        found.len()
    );
    Ok(())
}

/// What is free on the volume of `folder`, from `df`.
fn free_space(folder: &Path) -> Result<u64> {
    let output = Command::new("df")
        .arg("-Pk")
        .arg(folder)
        .output()
        .context("asking df for the free space")?;
    parse_free(&String::from_utf8_lossy(&output.stdout)).context("reading what df printed")
}

fn parse_free(df: &str) -> Option<u64> {
    let kib: u64 = df.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kib * 1024)
}

fn seconds(took: Duration) -> String {
    format!("{:.2} s", took.as_secs_f64())
}

fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / f64::from(1 << 30))
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / f64::from(1 << 20))
}

#[cfg(test)]
mod tests;
