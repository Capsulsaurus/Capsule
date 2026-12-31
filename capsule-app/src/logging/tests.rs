use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

use super::*;

const START_OF_RUN: &str = "2026-12-30T10:15:30Z";

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

/// A log under a fresh folder, with the count of troubles it was told of.
fn log(root: &Path) -> (PathBuf, LogFile, Arc<AtomicUsize>) {
    let (path, file) = open(Some(root), Client::Cli, at(START_OF_RUN), Uuid::now_v7()).unwrap();
    let told = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&told);
    let on_trouble: OnTrouble = Box::new(move |_| {
        count.fetch_add(1, Ordering::Relaxed);
    });
    (path.clone(), LogFile::new(path, file, on_trouble), told)
}

/// What a run logs with `asked` as its `RUST_LOG`, line by line.
fn logged(asked: Option<&str>, run: impl FnOnce()) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let (path, file, _) = log(dir.path());
    let subscriber = subscriber(Some(file), asked, Shown::Never);
    tracing::subscriber::with_default(subscriber, run);
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn three_levels() {
    tracing::info!("told");
    tracing::debug!("asked for");
    tracing::trace!("not asked for");
}

fn messages(lines: &[Value]) -> Vec<&str> {
    lines
        .iter()
        .map(|line| line["fields"]["message"].as_str().unwrap())
        .collect()
}

#[test]
fn a_file_is_named_by_client_start_and_run() {
    let run = Uuid::now_v7();
    let start = at("2026-12-30T10:15:30.5Z");
    let name = file_name(Client::Cli, start, run);
    assert_eq!(name, format!("cli-20261230T101530Z-{run}.jsonl"));
    assert_eq!(
        started_at(Client::Cli, &name),
        Some(at("2026-12-30T10:15:30Z"))
    );
    assert_eq!(started_at(Client::Tui, &name), None);
}

#[test]
fn the_file_holds_info_whatever_is_asked_for() {
    for asked in [None, Some("off"), Some("error"), Some("other=debug")] {
        assert_eq!(
            messages(&logged(asked, three_levels)),
            ["told"],
            "{asked:?}"
        );
    }
    assert_eq!(
        messages(&logged(Some("debug"), three_levels)),
        ["told", "asked for"]
    );
}

#[test]
fn a_dependency_that_sees_secrets_is_capped_whatever_is_asked_for() {
    let lines = logged(Some("trace"), || {
        tracing::trace!(target: "h2::codec", "bytes");
        tracing::debug!(target: "h2::codec", "a frame");
        tracing::debug!(target: "zbus::connection", "a message of the bus");
        tracing::debug!(target: "secret_service::session", "a secret");
        tracing::trace!(target: "h2o", "another crate");
    });
    assert_eq!(messages(&lines), ["a frame", "another crate"]);
}

#[test]
fn a_line_says_when_where_and_within_what() {
    let lines = logged(None, || {
        let _in = tracing::info_span!("import", files = 2).entered();
        tracing::warn!(path = "/photos/a.jpg", "left out");
    });
    let line = &lines[0];
    assert_eq!(line["level"], "WARN");
    assert_eq!(line["target"], "capsule_app::logging::tests");
    assert_eq!(line["fields"]["path"], "/photos/a.jpg");
    assert_eq!(line["spans"][0]["name"], "import");
    assert_eq!(line["spans"][0]["files"], 2);
    line["timestamp"]
        .as_str()
        .unwrap()
        .parse::<Timestamp>()
        .unwrap();
}

#[test]
fn the_terminal_shows_what_is_asked_for_and_never_draws_over_a_screen() {
    for (shown, unasked, asked) in [
        (Shown::Never, None, None),
        (Shown::WhenAsked, None, Some("debug")),
        (Shown::Always, Some("info"), Some("debug")),
    ] {
        assert_eq!(shown.filter(None), unasked, "{shown:?}");
        assert_eq!(shown.filter(Some("debug")), asked, "{shown:?}");
    }
}

#[test]
fn a_filter_that_does_not_read_is_told_and_counts_as_none() {
    assert!(asked(None).unwrap().is_none());
    assert!(asked(Some(" ")).unwrap().is_none());
    assert_eq!(asked(Some("debug")).unwrap().as_deref(), Some("debug"));
    assert!(matches!(asked(Some("a=b=c")), Err(Trouble::Filter(_))));
}

#[test]
fn an_event_is_in_the_file_as_soon_as_it_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    let (path, file, _) = log(dir.path());
    tracing::subscriber::with_default(subscriber(Some(file), None, Shown::Never), || {
        tracing::info!("before the kill");
        // The log is still open, and nothing was flushed.
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("before the kill")
        );
    });
}

#[test]
fn runs_that_start_together_have_a_file_each() {
    let dir = tempfile::tempdir().unwrap();
    let start = at(START_OF_RUN);
    let paths: std::collections::BTreeSet<_> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..16)
            .map(|_| scope.spawn(|| open(Some(dir.path()), Client::Cli, start, Uuid::now_v7())))
            .collect();
        runs.into_iter()
            .map(|run| run.join().unwrap().unwrap().0)
            .collect()
    });
    assert_eq!(paths.len(), 16);
}

#[test]
fn a_file_that_is_there_is_never_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let (start, run) = (at(START_OF_RUN), Uuid::now_v7());
    let (path, mut file) = open(Some(dir.path()), Client::Cli, start, run).unwrap();
    file.write_all(b"the first run\n").unwrap();
    assert!(matches!(
        open(Some(dir.path()), Client::Cli, start, run),
        Err(Trouble::NotOpened { .. })
    ));
    assert_eq!(fs::read(path).unwrap(), b"the first run\n");
}

#[cfg(unix)]
#[test]
fn only_the_owner_reads_a_log() {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state/capsule/logs");
    let (path, _, _) = log(&root);
    assert_eq!(mode(&path), 0o600);
    for folder in [&root.join("cli"), &root, &dir.path().join("state/capsule")] {
        assert_eq!(mode(folder), 0o700, "{}", folder.display());
    }
    // One that others could list is closed to them.
    fs::set_permissions(root.join("cli"), fs::Permissions::from_mode(0o755)).unwrap();
    log(&root);
    assert_eq!(mode(&root.join("cli")), 0o700);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
}

#[test]
fn a_folder_that_cannot_be_made_is_a_trouble() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("logs");
    fs::write(&root, b"a file").unwrap();
    assert!(matches!(
        open(Some(&root), Client::Cli, at(START_OF_RUN), Uuid::now_v7()),
        Err(Trouble::NotOpened { .. })
    ));
    assert!(matches!(
        open(None, Client::Cli, at(START_OF_RUN), Uuid::now_v7()),
        Err(Trouble::NoFolder)
    ));
}

/// `name` under the folder of `client`, last written to at `written`.
fn put(root: &Path, client: Client, name: &str, written: Timestamp) -> PathBuf {
    put_in(root, client, &month_of(written), name, written)
}

fn put_in(root: &Path, client: Client, month: &str, name: &str, written: Timestamp) -> PathBuf {
    let folder = root.join(client.name()).join(month);
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join(name);
    let file = File::create(&path).unwrap();
    file.set_modified(written.try_into().unwrap()).unwrap();
    path
}

#[test]
fn a_log_is_deleted_after_365_days_and_nothing_else_is() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = at("2026-12-30T12:00:00Z");
    let (young, old) = (at("2025-12-30T12:00:00Z"), at("2025-12-30T11:59:59Z"));
    let name = |client, start| file_name(client, start, Uuid::now_v7());

    let gone = Client::ALL.map(|client| put(root, client, &name(client, old), old));
    let kept = [
        put(root, Client::Cli, &name(Client::Cli, young), young),
        // An app that was open for long.
        put_in(
            root,
            Client::Desktop,
            "2025-12",
            &name(Client::Desktop, old),
            now,
        ),
        // None of ours.
        put(root, Client::Cli, "notes.jsonl", old),
        put(root, Client::Cli, "cli-20200101T000000Z-mine.jsonl", old),
        put(
            root,
            Client::Cli,
            &format!("{}.bak", name(Client::Cli, old)),
            old,
        ),
        put(root, Client::Cli, &name(Client::Tui, old), old),
    ];
    let folder = root.join("cli/2025-12").join(name(Client::Cli, old));
    fs::create_dir(&folder).unwrap();

    prune(root, now);

    assert!(gone.iter().all(|path| !path.exists()), "{gone:?}");
    assert!(kept.iter().all(|path| path.exists()), "{kept:?}");
    assert!(folder.is_dir());
}

#[test]
fn whole_months_are_deleted_with_their_folders_and_links_are_left() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = at("2026-12-30T12:00:00Z");
    let name = |start| file_name(Client::Cli, start, Uuid::now_v7());
    let recent = at("2026-12-29T12:00:00Z");
    put(root, Client::Cli, &name(recent), recent);
    let old = at("2025-03-03T12:00:00Z");
    for _ in 0..3 {
        put(root, Client::Cli, &name(old), old);
    }
    let elsewhere = put(&root.join("elsewhere"), Client::Cli, &name(old), old);
    let not_a_month = put_in(root, Client::Cli, "saved", &name(old), old);
    #[cfg(unix)]
    std::os::unix::fs::symlink(elsewhere.parent().unwrap(), root.join("cli/2025-02")).unwrap();

    prune(root, now);

    assert!(!root.join("cli/2025-03").exists());
    assert!(root.join("cli/2026-12").is_dir());
    assert!(elsewhere.exists() && not_a_month.exists());
}

#[test]
fn a_clock_that_jumped_ahead_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let now = at("2030-01-01T00:00:00Z");
    let old = at("2026-12-30T12:00:00Z");
    let name = |start| file_name(Client::Cli, start, Uuid::now_v7());
    let kept = put(dir.path(), Client::Cli, &name(old), old);
    // The log of this very run.
    put(dir.path(), Client::Cli, &name(now), now);
    prune(dir.path(), now);
    assert!(kept.exists());
    // A day later there is a recent one, so the clock was right.
    prune(dir.path(), now + PRUNED_EVERY);
    assert!(!kept.exists());
}

#[test]
fn old_logs_are_looked_for_once_a_day() {
    let dir = tempfile::tempdir().unwrap();
    let now = at(START_OF_RUN);
    let hour = SignedDuration::from_hours(1);
    assert!(is_due(dir.path(), now));
    assert!(!is_due(dir.path(), now + hour));
    assert!(is_due(dir.path(), now + PRUNED_EVERY));
    // The clock was ahead, and is right again.
    assert!(is_due(dir.path(), now));
    // Where nothing can be kept, each start looks.
    assert!(is_due(&dir.path().join("missing"), now));
}

/// The hook is the process's, and nextest gives each test one of its own.
#[test]
fn a_panic_is_logged_without_a_text_that_was_made_at_run_time() {
    let lines = logged(None, || {
        log_panics();
        let caption = String::from("\u{e9} private");
        let _ = std::panic::catch_unwind(|| caption[1..].len());
        let _ = std::panic::catch_unwind(|| panic!("the queue is gone"));
    });
    assert_eq!(messages(&lines), ["a thread panicked"; 2]);
    assert!(!lines[0].to_string().contains("private"), "{}", lines[0]);
    for line in &lines {
        let fields = &line["fields"];
        assert!(fields["at"].as_str().unwrap().contains("logging/tests.rs"));
        assert!(fields["thread"].as_str().is_some());
        assert!(!fields["backtrace"].as_str().unwrap().is_empty());
    }
    assert_eq!(lines[1]["fields"]["text"], "the queue is gone");
}

/// Takes `room` bytes and then is full, until it is given more.
struct Full {
    held: Vec<u8>,
    room: usize,
}

impl Write for Full {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let taken = bytes.len().min(self.room);
        if taken == 0 {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.room -= taken;
        self.held.extend(&bytes[..taken]);
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_full_disk_is_told_once_and_the_next_line_is_whole() {
    let mut lines = Lines::new(Full {
        held: Vec::new(),
        room: 6,
    });
    assert!(lines.write(b"one\n").is_none());
    assert_eq!(
        lines.write(b"two\n").unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    assert!(lines.write(b"three\n").is_none(), "told already");
    lines.out.room = 100;
    assert!(lines.write(b"four\n").is_none());
    assert_eq!(lines.out.held, b"one\ntw\nfour\n");
}

#[cfg(target_os = "linux")]
#[test]
fn a_log_that_cannot_be_written_is_told_once_and_stops_nothing() {
    let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
    let told = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&told);
    let on_trouble: OnTrouble = Box::new(move |trouble| {
        assert!(matches!(trouble, Trouble::CutShort { .. }));
        count.fetch_add(1, Ordering::Relaxed);
    });
    let file = LogFile::new("/dev/full".into(), full, on_trouble);
    tracing::subscriber::with_default(subscriber(Some(file), None, Shown::Never), || {
        three_levels();
        three_levels();
    });
    assert_eq!(told.load(Ordering::Relaxed), 1);
}
