//! What a player is given, how long it is there, and whose videos it never gets.

use std::io::Write;

use capsule_core::drop::{DropAdopter, LinkCaps, UploadLinkIssuer, seal_drop};
use tempfile::TempDir;

use super::*;
use crate::library::{self, Opened, Step};

const CLIP: &[u8] = b"what the camera wrote";

static GO: AtomicBool = AtomicBool::new(false);

/// An open library.
fn library() -> (TempDir, Opened) {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Library");
    let opened = library::enter(&path, Step::Create, "correct horse").unwrap();
    (scratch, opened)
}

/// Do `work` in the open library, and wait for its end.
fn change<T: Send + 'static>(
    opened: &Opened,
    work: impl FnOnce(&mut Workspace) -> T + Send + 'static,
) -> T {
    let (answer, done) = channel();
    let run = opened.session.run(move |ws| answer.send(work(ws)).unwrap());
    run.unwrap();
    done.recv().unwrap()
}

/// Import a video of `bytes` called `name`.
fn add(scratch: &TempDir, opened: &Opened, name: &str, bytes: &[u8]) -> Uuid {
    let file = scratch.path().join(name);
    fs::write(&file, bytes).unwrap();
    change(opened, move |ws| {
        ws.import_asset(ws.default_album_id(), &file).unwrap()
    })
}

fn source(opened: &Opened, video: Uuid) -> Result<Source, Refusal> {
    Source::ask(&opened.session, video).recv().unwrap()
}

fn lend(source: &Source, kept: Option<Loan>) -> Loan {
    Loan::of(source, kept, &GO).unwrap().unwrap()
}

fn staged(source: &Source) -> usize {
    fs::read_dir(&source.staging).map_or(0, Iterator::count)
}

/// Everything a program of the same user can do to a file that it was given.
fn vandalize(path: &Path) {
    let mut mode = fs::metadata(path).unwrap().permissions();
    assert!(mode.readonly(), "a player is told not to write");
    #[allow(clippy::permissions_set_readonly_false)]
    mode.set_readonly(false);
    fs::set_permissions(path, mode).unwrap();
    // In place, so that a link of any kind would carry it to the original.
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.write_all(b"XXXX").unwrap();
    file.set_len(4).unwrap();
}

#[test]
fn what_a_player_does_to_its_copy_never_reaches_the_original() {
    let (scratch, opened) = library();
    let video = add(&scratch, &opened, "clip.mp4", CLIP);
    let source = source(&opened, video).unwrap();
    let loan = lend(&source, None);
    assert_ne!(loan.path(), source.original);
    assert_eq!(loan.path().extension().unwrap(), "mp4");
    assert_eq!(fs::read(loan.path()).unwrap(), CLIP);

    let before = look(&source.original).unwrap();
    vandalize(loan.path());
    assert_eq!(fs::read(loan.path()).unwrap(), b"XXXX");
    assert_eq!(fs::read(&source.original).unwrap(), CLIP);
    assert_eq!(look(&source.original).unwrap(), before);

    // A copy that was changed is not shown as the video again.
    let again = lend(&source, Some(loan));
    assert_eq!(fs::read(again.path()).unwrap(), CLIP);
    assert_eq!(staged(&source), 1);
}

#[test]
fn a_copy_is_lent_again_and_goes_with_the_next_video_or_the_loan() {
    let (scratch, opened) = library();
    let first = add(&scratch, &opened, "clip.mp4", CLIP);
    let second = add(&scratch, &opened, "other.mov", b"another");
    let (first, second) = (
        source(&opened, first).unwrap(),
        source(&opened, second).unwrap(),
    );
    let loan = lend(&first, None);
    let path = loan.path().to_owned();
    let loan = lend(&first, Some(loan));
    assert_eq!(loan.path(), path);

    let loan = lend(&second, Some(loan));
    assert!(!path.exists());
    assert_eq!(fs::read(loan.path()).unwrap(), b"another");
    assert_eq!(staged(&second), 1);
    drop(loan);
    assert_eq!(staged(&second), 0);
}

#[test]
fn a_copy_that_is_stopped_or_fails_leaves_nothing() {
    let (scratch, opened) = library();
    let video = add(&scratch, &opened, "clip.mp4", CLIP);
    let mut source = source(&opened, video).unwrap();
    let stopped = Loan::of(&source, None, &AtomicBool::new(true)).unwrap();
    assert!(stopped.is_none());
    assert_eq!(staged(&source), 0);

    // A folder opens like a file, and cannot be read.
    let original = std::mem::replace(&mut source.original, scratch.path().to_owned());
    let failed = Loan::of(&source, None, &GO).unwrap_err();
    assert!(matches!(failed, Refusal::Other(_)), "{failed:?}");
    assert_eq!(staged(&source), 0);

    fs::remove_file(&original).unwrap();
    source.original = original;
    assert_eq!(Loan::of(&source, None, &GO).unwrap_err(), Refusal::NotHere);
    assert_eq!(
        super::Source::ask(&opened.session, video).recv().unwrap(),
        Err(Refusal::NotHere)
    );
}

#[test]
fn a_video_that_is_being_opened_is_not_started_again() {
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
    let lender = Lender::default();
    let opening = lender.begin(first).unwrap();
    assert!(lender.begin(first).is_none());
    assert!(!opening.is_stopped(), "the copy goes on");

    let other = lender.begin(second).unwrap();
    assert!(opening.is_stopped() && !other.is_stopped());
    lender.stop();
    assert!(other.is_stopped());
    assert!(lender.begin(second).is_some(), "it is over");
}

/// The app may end as soon as the library is let go, and the copy is made on another thread.
#[cfg(unix)]
#[test]
fn letting_go_waits_until_a_copy_that_is_being_made_is_gone() {
    let (scratch, opened) = library();
    let video = add(&scratch, &opened, "clip.mp4", CLIP);
    let mut source = source(&opened, video).unwrap();
    // An original that is read for as long as the test writes it.
    source.original = scratch.path().join("slow.mp4");
    let made = std::process::Command::new("mkfifo")
        .arg(&source.original)
        .status();
    assert!(made.unwrap().success());

    let lender = Lender::default();
    let opening = lender.begin(video).unwrap();
    let copying = std::thread::spawn({
        let (opening, source) = (opening.clone(), source.clone());
        move || opening.lend(&source)
    });
    let mut slow = File::create(&source.original).unwrap();
    // More than a pipe holds, so some of it was read when this returns.
    let piece = vec![7; 1 << 20];
    slow.write_all(&piece).unwrap();
    assert_eq!(staged(&source), 1);
    // It has no end, so only being stopped ends the copy, and then nobody reads this.
    let writing = std::thread::spawn(move || while slow.write_all(&piece).is_ok() {});
    lender.let_go();
    assert_eq!(staged(&source), 0);
    writing.join().unwrap();
    assert_eq!(copying.join().unwrap(), Ok(None));

    // One that had not begun makes none.
    assert_eq!(opening.lend(&source), Ok(None));
    assert_eq!(staged(&source), 0);
}

#[test]
fn a_copy_that_a_crash_left_goes_when_the_library_is_opened() {
    let (scratch, opened) = library();
    let video = add(&scratch, &opened, "clip.mp4", CLIP);
    let source = source(&opened, video).unwrap();
    std::mem::forget(lend(&source, None));
    assert_eq!(staged(&source), 1);
    let path = opened.path.clone();
    opened.session.close();
    let _opened = library::enter(&path, Step::Unlock, "correct horse").unwrap();
    assert_eq!(staged(&source), 0);
}

#[test]
fn a_strangers_video_is_never_lent_and_ones_own_is_from_any_album() {
    let (scratch, opened) = library();
    let own = add(&scratch, &opened, "clip.mp4", CLIP);
    let (own, dropped, moved) = change(&opened, move |ws| {
        let trip = ws.create_album("Trip").unwrap();
        let own = ws.move_to_album(&own, trip).unwrap().asset_id;
        let link = UploadLinkIssuer::create_link(ws, LinkCaps::default(), None).unwrap();
        let sealed = seal_drop(
            b"what a stranger sent",
            &link.drop_pubkey,
            link.link_id,
            "video/mp4",
            Some("clip.mp4"),
        );
        let dropped = ws.receive_drop(link.link_id, sealed.unwrap()).unwrap();
        let dropped = ws.adopt(dropped, ws.default_album_id()).unwrap().asset_id();
        let moved = ws.move_to_album(&dropped, trip).unwrap().asset_id;
        (own, dropped, moved)
    });
    let lent = lend(&source(&opened, own).unwrap(), None);
    assert_eq!(fs::read(lent.path()).unwrap(), CLIP);
    // Another album does not make it anyone's own.
    for video in [dropped, moved] {
        assert_eq!(source(&opened, video), Err(Refusal::FromGuest));
    }
}
