//! Secrets that are chosen at a terminal, through the real `capsule` binary: the passphrase of a
//! library that has none yet and the password of a new account are asked for twice, and nothing goes
//! on until both answers are alike.
#![cfg(unix)]

mod terminal;

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use capsule_e2e::{PASSWORD, Server};

use self::terminal::{is_readable, terminal};

const CHOSEN: &str = "a passphrase typed twice alike";

/// How long a command may take. One that asks for more than the test answers would wait for ever.
/// Less than the runner gives a test, so that the failure says what was on the screen.
const BOUND: Duration = Duration::from_secs(90);

fn capsule(home: &Path, args: &[&str]) -> Command {
    program(env!("CARGO_BIN_EXE_capsule"), home, args)
}

fn program(name: &str, home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(name);
    command
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"));
    command
}

/// Whether `terminal` shows what is typed. A prompt for a secret turns that off after it is on the
/// screen, and discards what was typed before.
fn echoes(terminal: &File) -> bool {
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `tcgetattr` writes a whole `termios` to the pointer when it returns 0.
    let settings = unsafe {
        let read = libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr());
        assert_eq!(read, 0, "{}", std::io::Error::last_os_error());
        settings.assume_init()
    };
    settings.c_lflag & libc::ECHO != 0
}

/// Run `capsule` at a terminal, type each of `answers` once its prompt is on the screen and
/// the command listens, and give back everything the screen showed. The command has to succeed
/// within [`BOUND`].
fn at_a_terminal(home: &Path, args: &[&str], answers: &[(&str, &str)]) -> String {
    typed_into(capsule(home, args), answers)
}

/// [`at_a_terminal`], for a command that is made already.
fn typed_into(mut command: Command, answers: &[(&str, &str)]) -> String {
    let (mut ours, theirs) = terminal();
    let end = || Stdio::from(theirs.try_clone().expect("another handle on the terminal"));
    command.stdin(end()).stdout(end()).stderr(end());
    let mut child = command.spawn().expect("spawn capsule");
    // The command holds the far end until it is dropped, and the screen ends when nobody does.
    drop(command);
    drop(theirs);
    let deadline = Instant::now() + BOUND;

    let mut screen = String::new();
    let mut read_to = 0;
    let mut answers = answers.iter();
    let mut next = answers.next();
    let mut buffer = [0; 4096];
    loop {
        if Instant::now() >= deadline {
            child.kill().expect("kill capsule");
            child.wait().expect("wait for capsule");
            let awaited = next.map(|(prompt, _)| prompt);
            panic!("not done after {BOUND:?}; next prompt: {awaited:?}; on the screen:\n{screen}");
        }
        if is_readable(&ours) {
            // The read fails with `EIO` once the command has closed its end.
            let Ok(read @ 1..) = ours.read(&mut buffer) else {
                break;
            };
            screen.push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
        // The command turns echo on again before it writes the next prompt. So with that prompt on
        // the screen, echo that is off is off for its answer.
        if let Some((prompt, answer)) = next
            && let Some(at) = screen[read_to..].find(&format!("{prompt}: "))
            && !echoes(&ours)
        {
            read_to += at + prompt.len();
            writeln!(ours, "{answer}").expect("type an answer");
            next = answers.next();
        }
    }
    let status = child.wait().expect("wait for capsule");
    assert!(status.success(), "{status}:\n{screen}");
    assert_eq!(next, None, "the command never asked:\n{screen}");
    screen
}

#[test]
fn a_new_passphrase_is_typed_twice_before_anything_is_imported() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path();
    let (library, photos) = (home.join("library"), home.join("photos"));
    std::fs::create_dir(&photos).expect("create the source folder");
    std::fs::write(photos.join("photo.jpg"), b"\xFF\xD8\xFF\xD9").expect("write a photo");
    let at = library.to_str().expect("scratch paths are UTF-8");
    let source = photos.to_str().expect("scratch paths are UTF-8");
    let made = capsule(home, &["library", "init", at, "--name", "Photos"])
        .output()
        .expect("run capsule");
    assert!(made.status.success(), "{made:?}");

    let (first, second) = ("New library passphrase", "Repeat the library passphrase");
    let import = ["import", source, "--library", at];
    let answers = [
        (first, "a passphrase with a tyop"),
        (second, CHOSEN),
        (first, CHOSEN),
        (second, CHOSEN),
    ];
    let screen = at_a_terminal(home, &import, &answers);
    assert!(screen.contains("Nobody can reset or change it"), "{screen}");
    let differ = screen.find("do not match").expect("the typo was told");
    let scanned = screen.find("Scanning").expect("the import went on");
    assert!(differ < scanned, "{screen}");

    // It has a passphrase now, so one prompt is enough, and the first answer was not kept.
    let list = ["library", "list", "--library", at];
    let screen = at_a_terminal(home, &list, &[("Library passphrase", CHOSEN)]);
    assert!(!screen.contains("New library passphrase"), "{screen}");
    assert!(screen.contains("jpg"), "{screen}");
}

/// `2>&1 | tee` takes stderr away from the terminal, and the passphrase is asked for there all the same.
/// Without a terminal the option is named. `setsid` gives the shell the test's terminal as its own.
#[cfg(target_os = "linux")]
#[test]
fn a_passphrase_is_asked_for_at_the_terminal_when_the_output_is_piped() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path();
    let library = home.join("library");
    let at = library.to_str().expect("scratch paths are UTF-8");
    let photo = home.join("photo.jpg");
    std::fs::write(&photo, b"\xFF\xD8\xFF\xD9").expect("write a photo");
    let made = capsule(home, &["library", "init", at]).output();
    assert!(made.expect("run capsule").status.success());
    let import = r#""$0" import "$1" --library "$2" 2>&1 | cat"#;
    let args = [
        "--ctty",
        "sh",
        "-c",
        import,
        env!("CARGO_BIN_EXE_capsule"),
        photo.to_str().expect("scratch paths are UTF-8"),
        at,
    ];
    let answers = [
        ("New library passphrase", CHOSEN),
        ("Repeat the library passphrase", CHOSEN),
    ];
    let screen = typed_into(program("setsid", home, &args), &answers);
    assert!(screen.contains("1 file was imported"), "{screen}");

    let nobody = capsule(home, &["library", "list", "--library", at])
        .stdin(Stdio::null())
        .output()
        .expect("run capsule");
    let said = String::from_utf8_lossy(&nobody.stderr);
    assert!(!nobody.status.success(), "{said}");
    assert!(said.contains("--passphrase-stdin"), "{said}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_account_password_is_typed_twice() {
    let server = Server::boot().await;
    let endpoint = server.base_url().to_owned();
    // The command blocks, so it runs off the runtime that the server answers on.
    tokio::task::spawn_blocking(move || {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let home = scratch.path();
        let library = home.join("library");
        let at = library.to_str().expect("scratch paths are UTF-8");
        let made = capsule(home, &["library", "init", at, "--name", "Photos"])
            .output()
            .expect("run capsule");
        assert!(made.status.success(), "{made:?}");
        let (password, repeat) = ("New account password", "Repeat the account password");
        let (first, second) = ("New library passphrase", "Repeat the library passphrase");
        let register = ["auth", "register", "--library", at];
        let mut command = capsule(home, &register);
        command
            .args(["--email", "typed-twice@capsule.test"])
            .env("CAPSULE_ENDPOINT", &endpoint);
        let screen = typed_into(
            command,
            &[
                (password, "correct horse battery stapel"),
                (repeat, PASSWORD),
                (password, PASSWORD),
                (repeat, PASSWORD),
                (first, CHOSEN),
                (second, CHOSEN),
            ],
        );
        assert!(screen.contains("The passwords do not match"), "{screen}");
        assert!(screen.contains("Account created"), "{screen}");
    })
    .await
    .expect("the command ran");
}
