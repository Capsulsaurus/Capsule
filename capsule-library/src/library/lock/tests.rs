use std::fs;
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;

use super::*;

fn library_dir() -> TempDir {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".library")).unwrap();
    tmp
}

#[test]
fn test_double_acquire_fails() {
    let tmp = library_dir();
    let held = LibraryLock::try_acquire(tmp.path()).unwrap();
    match LibraryLock::try_acquire(tmp.path()) {
        Err(LibraryError::Locked { pid, .. }) => assert_eq!(pid, std::process::id()),
        other => panic!("expected Locked, got {other:?}"),
    }
    drop(held);
    LibraryLock::try_acquire(tmp.path()).expect("released on drop");
}

#[test]
fn a_lock_is_this_process_s_own_by_its_number_and_its_computer() {
    let tmp = library_dir();
    let _held = LibraryLock::try_acquire(tmp.path()).unwrap();
    let refused = LibraryLock::try_acquire(tmp.path()).unwrap_err();
    assert!(refused.is_locked_by_this_process(), "{refused:?}");

    let own = std::process::id();
    for (pid, hostname) in [
        (own + 1, current_hostname()),
        (own, format!("not-{}", current_hostname())),
    ] {
        let other = LibraryError::Locked {
            pid,
            hostname,
            locked_at: 0,
        };
        assert!(!other.is_locked_by_this_process(), "{other:?}");
    }
    assert!(!LibraryError::DirectoryNotEmpty.is_locked_by_this_process());
}

/// **The race.** An opener that finds the lock file empty, because its holder has created it and
/// not yet written it, must be refused; it must not take the file for a corrupt leftover.
#[test]
fn an_empty_lock_file_that_is_held_still_refuses() {
    let tmp = library_dir();
    let path = tmp.path().join(".library/lock");
    let holder = File::create(&path).unwrap();
    holder.try_lock().unwrap();

    assert!(matches!(
        LibraryLock::try_acquire(tmp.path()),
        Err(LibraryError::Locked { .. })
    ));
    assert!(path.exists(), "a refused opener never deletes the file");
    drop(holder);
    LibraryLock::try_acquire(tmp.path()).unwrap();
}

/// Many openers at once, on a library whose lock file does not exist yet: one gets it.
#[test]
fn racing_openers_never_both_hold_the_lock() {
    for _ in 0..50 {
        let tmp = library_dir();
        let (start, done) = (Barrier::new(8), Barrier::new(8));
        let taken = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let lock = LibraryLock::try_acquire(tmp.path());
                    if lock.is_ok() {
                        taken.fetch_add(1, Ordering::SeqCst);
                    }
                    // Hold it until every opener has tried.
                    done.wait();
                    drop(lock);
                });
            }
        });
        assert_eq!(taken.load(Ordering::SeqCst), 1);
    }
}

/// The record a killed process left behind says nothing about who holds the lock now, even when
/// its PID has been given to a live process since.
#[test]
fn a_leftover_record_does_not_hold_the_lock() {
    let tmp = library_dir();
    let leftover = LockRecord {
        pid: std::process::id(),
        hostname: current_hostname(),
        locked_at: 0,
    };
    let path = tmp.path().join(".library/lock");
    for contents in [serde_json::to_vec(&leftover).unwrap(), b"torn {".to_vec()] {
        fs::write(&path, contents).unwrap();
        LibraryLock::try_acquire(tmp.path()).expect("nobody holds it");
    }
}

/// The child half of [`another_process_holds_the_lock_until_it_ends`]: run only when that test
/// re-executes this binary with `CAPSULE_TEST_LOCK_CHILD` naming the library.
#[test]
fn lock_child_holds_it_until_it_is_killed() {
    let Ok(root) = std::env::var("CAPSULE_TEST_LOCK_CHILD") else {
        return;
    };
    let _held = LibraryLock::try_acquire(Path::new(&root)).unwrap();
    println!("CAPSULE-LOCK-HELD");
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
}

/// Another process is refused by the lock and named in the refusal, and one that is killed leaves
/// a library the next opener can take, although nothing in it got to release anything.
#[test]
fn another_process_holds_the_lock_until_it_ends() {
    use std::io::{BufRead as _, BufReader};
    use std::process::{Command, Stdio};

    if std::env::var_os("CAPSULE_TEST_LOCK_CHILD").is_some() {
        return;
    }
    let tmp = library_dir();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "library::lock::tests::lock_child_holds_it_until_it_is_killed",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("CAPSULE_TEST_LOCK_CHILD", tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let held = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|line| line.contains("CAPSULE-LOCK-HELD"));
    assert!(held, "the child never took the lock");
    let refused = LibraryLock::try_acquire(tmp.path());
    let id = child.id();
    child.kill().unwrap();
    child.wait().unwrap();
    match refused {
        Err(LibraryError::Locked { pid, .. }) => assert_eq!(pid, id),
        other => panic!("expected Locked, got {other:?}"),
    }
    LibraryLock::try_acquire(tmp.path()).expect("a killed holder holds nothing");
}

/// Whoever is refused is told which program to go to, and how to free the library there.
#[test]
fn a_refusal_names_the_program_and_says_how_to_close_the_library() {
    let app = describe_holder(Some(APP), 7, "here");
    for part in ["Capsule app", "process 7", "Close Library", "Ctrl+W"] {
        assert!(app.contains(part), "{app}");
    }
    let other = describe_holder(Some(CLI), 7, "here");
    assert!(
        other.contains("another capsule command (process 7)"),
        "{other}"
    );
    let stranger = describe_holder(Some("firefox"), 7, "here");
    assert!(!stranger.contains("firefox") && stranger.contains("process 7 on here"));
    let far = held_by(7, "another-computer");
    assert!(far.contains("process 7 on another-computer"), "{far}");
    let unknown = held_by(0, "unknown");
    assert!(!unknown.contains("process"), "{unknown}");
}

/// The system cuts the name of a process after 15 bytes, so a longer one would never be met.
#[test]
#[cfg(target_os = "linux")]
fn the_system_names_this_process() {
    assert!(APP.len() <= 15);
    let program = program_of(std::process::id()).unwrap();
    assert_eq!(program, program.trim());
    assert_eq!(program_of(u32::MAX), None);
}
