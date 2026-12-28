//! Linking against a server that runs in this process, through the library's own thread, as the
//! window does it.

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use capsule_e2e::proxy::{Fault, Loss, Proxy};
use capsule_e2e::{Server, fixtures};
use capsule_sdk::auth::AuthClient;
use capsule_sdk::recovery::RecoveryClient;
use tempfile::TempDir;

use super::*;
use crate::library::{Opened, Step, enter};

const PASSPHRASE: &str = "correct horse";
const PASSWORD: &str = "a long enough password";
const EMAIL: &str = "link@capsule.test";

/// A server, and a folder for libraries and for what the app notes.
struct Set {
    server: Server,
    scratch: TempDir,
}

impl Set {
    async fn new() -> Self {
        Self {
            server: Box::pin(Server::boot()).await,
            scratch: TempDir::new().unwrap(),
        }
    }

    fn linker(&self) -> Linker {
        Linker::new(self.scratch.path().join("accounts"))
    }

    fn account(&self) -> Account {
        Account::typed(self.server.base_url(), EMAIL).unwrap()
    }

    /// Open the library called `name`, or make it.
    async fn open(&self, name: &str) -> Opened {
        let path = self.scratch.path().join(name);
        blocking(move || enter(&path, Step::Create, PASSPHRASE).unwrap()).await
    }

    /// Make a library with a photo in it, which keeps its own id.
    async fn with_photo(&self, name: &str) -> Opened {
        let opened = self.open(name).await;
        let photo = self.scratch.path().join(format!("{name}.jpg"));
        fs::write(&photo, fixtures::synthetic_jpeg()).unwrap();
        on(&opened, async move |ws| {
            let album = ws.default_album_id();
            ws.import_asset(album, &photo).unwrap();
            Ok(())
        })
        .await
        .unwrap();
        opened
    }

    async fn status(&self, opened: &Opened) -> Status {
        let linker = self.linker();
        on(opened, async move |ws| Ok(linker.status(ws)))
            .await
            .unwrap()
    }

    async fn start(&self, opened: &Opened, password: &'static str) -> Result<Next, Refusal> {
        self.start_with(opened, self.account(), password).await
    }

    async fn start_with(
        &self,
        opened: &Opened,
        account: Account,
        password: &'static str,
    ) -> Result<Next, Refusal> {
        let linker = self.linker();
        on(opened, async move |ws| {
            linker.start(ws, account, password).await
        })
        .await
    }

    async fn resume(&self, opened: &Opened, password: &'static str) -> Result<Next, Refusal> {
        let linker = self.linker();
        on(opened, async move |ws| linker.resume(ws, password).await).await
    }

    async fn finish(&self, opened: &Opened, key: MintedSecret) -> Result<(), Refusal> {
        let linker = self.linker();
        on(opened, async move |ws| {
            linker.finish(ws, PASSWORD, &key).await
        })
        .await
    }

    /// Change the note of the library, as a cut or the passing of time would leave it.
    async fn renote(&self, opened: &Opened, change: impl FnOnce(&mut Note) + Send + 'static) {
        let linker = self.linker();
        on(opened, async move |ws| {
            let mut note = linker.note(ws).expect("a note");
            change(&mut note);
            linker.keep(ws, &note)
        })
        .await
        .unwrap();
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.unwrap()
}

async fn on<T: Send + 'static>(
    opened: &Opened,
    work: impl AsyncFnOnce(&mut Workspace) -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    let (hold, answer) = on_session(&opened.session, work);
    let done = blocking(move || answer.recv().expect("an answer")).await;
    drop(hold);
    done
}

async fn close(opened: Opened) {
    blocking(move || drop(opened)).await;
}

fn key(next: Next) -> MintedSecret {
    match next {
        Next::SaveKey(key) => key,
        Next::Linked => panic!("a key was expected"),
    }
}

/// Every file below `root`.
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_library_with_photos_is_linked_after_a_stop_half_way() {
    let set = Box::pin(Set::new()).await;
    let opened = set.with_photo("Photos").await;
    assert_eq!(set.status(&opened).await, Status::Unlinked(None));

    // The first key is never saved: the app is closed instead.
    key(set.start(&opened, PASSWORD).await.unwrap());
    let account = set.account();
    let unfinished = Status::Unfinished {
        account: account.clone(),
        left: None,
    };
    assert_eq!(set.status(&opened).await, unfinished);
    close(opened).await;

    let opened = set.open("Photos").await;
    assert_eq!(opened.shelves.len(), 1);
    assert_eq!(set.status(&opened).await, unfinished);
    let refused = set.resume(&opened, "not the password").await.unwrap_err();
    assert_eq!(refused, Refusal::WrongPassword);
    let key = key(set.resume(&opened, PASSWORD).await.unwrap());
    let typed = format!(" {} ", shown(&key).to_uppercase());
    assert!(is_typed_back(&key, &typed));
    assert!(!is_typed_back(&key, &shown(&key)[2..]));

    // Writing the key down took so long that the session is no good any more.
    let linker = set.linker();
    on(&opened, async move |ws| {
        linker.store(ws).clear().unwrap();
        Ok(())
    })
    .await
    .unwrap();
    set.finish(&opened, key).await.unwrap();
    let linked = Status::Linked(Some(account));
    assert_eq!(set.status(&opened).await, linked);
    close(opened).await;

    let opened = set.open("Photos").await;
    assert_eq!(set.status(&opened).await, linked);
    // No photo went to the server, which keeps its records and the recovery key in the ledger.
    let root = set.server.blob_root.path();
    let mut blobs = walk(root);
    blobs.retain(|file| !file.starts_with(root.join("ledger")));
    assert!(blobs.is_empty(), "{blobs:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_whose_answer_was_lost_is_found_again() {
    let set = Box::pin(Set::new()).await;
    let opened = set.with_photo("Photos").await;
    key(set.start(&opened, PASSWORD).await.unwrap());
    // The server made the account, and this device never heard of it.
    set.renote(&opened, |note| {
        note.registered = false;
        note.published = false;
    })
    .await;
    let unknown = Status::Unlinked(Some(set.account()));
    assert_eq!(set.status(&opened).await, unknown);

    let refused = set.start(&opened, "another long password").await;
    assert_eq!(refused.unwrap_err(), Refusal::AddressTaken);
    let key = key(set.start(&opened, PASSWORD).await.unwrap());
    set.finish(&opened, key).await.unwrap();
    let linked = Status::Linked(Some(set.account()));
    assert_eq!(set.status(&opened).await, linked);

    // What a try here that made no account leaves, once the CLI linked the library.
    set.renote(&opened, |note| {
        note.account.email = "mistyped@capsule.test".to_owned();
        note.registered = false;
        note.published = false;
    })
    .await;
    assert_eq!(set.status(&opened).await, Status::Linked(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_cut_after_the_account_is_made_keeps_its_time_limit() {
    let set = Box::pin(Set::new()).await;
    let proxy = Proxy::before(set.server.base_url());
    let refused = |path| Fault {
        method: "POST",
        starts: path,
        ends: path,
        loss: Loss::Refused,
    };
    // A library with photos is published in a step of its own. An empty one is published while its
    // account is registered.
    let full = (set.with_photo("Full").await, "/v1/auth/account-id");
    let empty = (set.open("Empty").await, "/v1/auth/devices/directory");
    for ((opened, cut), email) in [(full, "full@capsule.test"), (empty, "empty@capsule.test")] {
        let account = Account::typed(&proxy.url(), email).unwrap();
        let start = |password| set.start_with(&opened, account.clone(), password);
        let unfinished = |left| Status::Unfinished {
            account: account.clone(),
            left,
        };
        proxy.play(Some(refused(cut)));
        start(PASSWORD).await.unwrap_err();
        assert_eq!(proxy.struck(), 1, "{cut}");
        let limited = unfinished(Some(Left::Days(6)));
        assert_eq!(set.status(&opened).await, limited, "{cut}");

        // Another try that makes nothing loses nothing.
        proxy.play(None);
        let refusal = start("another long password").await.unwrap_err();
        assert_eq!(refusal, Refusal::AddressTaken);
        assert_eq!(set.status(&opened).await, limited, "{cut}");
        proxy.play(Some(refused("/v1/auth/register")));
        start(PASSWORD).await.unwrap_err();
        assert_eq!(proxy.struck(), 1);
        assert_eq!(set.status(&opened).await, limited, "{cut}");

        proxy.play(None);
        let key = key(set.resume(&opened, PASSWORD).await.unwrap());
        assert_eq!(set.status(&opened).await, unfinished(None));
        let refusal = start("another long password").await.unwrap_err();
        assert_eq!(refusal, Refusal::AddressTaken);
        assert_eq!(set.status(&opened).await, unfinished(None));
        set.resume(&opened, PASSWORD).await.unwrap();
        set.finish(&opened, key).await.unwrap();
        let linked = Status::Linked(Some(account.clone()));
        assert_eq!(set.status(&opened).await, linked);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_library_that_an_earlier_account_took_says_so_and_goes_back_to_it() {
    let set = Box::pin(Set::new()).await;
    let proxy = Proxy::before(set.server.base_url());
    let first = Account::typed(&proxy.url(), EMAIL).unwrap();
    let opened = set.with_photo("Photos").await;
    // The directory is published, and this device never heard of it.
    proxy.play(Some(Fault {
        method: "POST",
        starts: "/v1/auth/devices/directory",
        ends: "/v1/auth/devices/directory",
        loss: Loss::AnswerLost,
    }));
    let cut = set.start_with(&opened, first.clone(), PASSWORD).await;
    cut.unwrap_err();
    assert_eq!(proxy.struck(), 1);
    proxy.play(None);
    let status = set.status(&opened).await;
    let is_limited = matches!(status, Status::Unfinished { left: Some(_), .. });
    assert!(is_limited, "{status:?}");
    let linker = set.linker();
    on(&opened, async move |ws| linker.forget(ws))
        .await
        .unwrap();

    let second = Account::typed(&proxy.url(), "second@capsule.test").unwrap();
    let refused = set.start_with(&opened, second, PASSWORD).await;
    assert_eq!(refused.unwrap_err(), Refusal::OtherAccount);
    assert_eq!(set.status(&opened).await, Status::Unlinked(None));

    let next = set.start_with(&opened, first.clone(), PASSWORD).await;
    set.finish(&opened, key(next.unwrap())).await.unwrap();
    assert_eq!(set.status(&opened).await, Status::Linked(Some(first)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_whose_answer_was_lost_is_not_asked_for_again() {
    let set = Box::pin(Set::new()).await;
    let opened = set.with_photo("Photos").await;
    let key = key(set.start(&opened, PASSWORD).await.unwrap());

    // The server stored it, and this device never heard of it.
    let (linker, api) = (set.linker(), set.server.base_url().to_owned());
    on(&opened, async move |ws| {
        let kept = linker.store(ws).load().unwrap().expect("a session");
        let remote = RemoteConfig::for_server(&api);
        let session = AuthClient::new(&remote.auth_endpoint)
            .and_then(|client| client.resume(kept))
            .unwrap();
        let generation = ws.next_escrow_generation(None).unwrap();
        let params = DeviceTier::Normal.params();
        let escrow = ws.sign_root_escrow(key.as_bytes(), params, generation, None);
        let recovery = RecoveryClient::new(session, &api).unwrap();
        recovery.store_escrow(&escrow.unwrap()).await.unwrap();
        Ok(())
    })
    .await
    .unwrap();

    let status = set.status(&opened).await;
    assert!(matches!(status, Status::Unfinished { .. }), "{status:?}");
    let next = set.resume(&opened, PASSWORD).await.unwrap();
    assert!(matches!(next, Next::Linked), "{next:?}");
    assert!(matches!(set.status(&opened).await, Status::Linked(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_that_is_in_use_is_refused_and_left_alone() {
    let set = Box::pin(Set::new()).await;
    let owner = set.with_photo("Owner").await;
    let key = key(set.start(&owner, PASSWORD).await.unwrap());

    // Before the owner's key is stored, and after it. An empty library, and one with photos.
    let empty = set.open("Empty").await;
    let full = set.with_photo("Full").await;
    for other in [&empty, &full] {
        let refused = set.start(other, PASSWORD).await.unwrap_err();
        assert_eq!(refused, Refusal::AccountInUse);
        assert_eq!(set.status(other).await, Status::Unlinked(None));
    }
    set.finish(&owner, key).await.unwrap();
    for other in [&empty, &full] {
        let refused = set.start(other, PASSWORD).await.unwrap_err();
        assert_eq!(refused, Refusal::AccountInUse);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_typed_wrong_makes_no_account() {
    let set = Box::pin(Set::new()).await;
    let opened = set.open("Photos").await;
    let refused = set.start(&opened, "short").await.unwrap_err();
    let code = codes::AUTH_REGISTRATION_INVALID.to_owned();
    assert_eq!(refused, Refusal::Server(code));
    assert!(matches!(set.status(&opened).await, Status::Unlinked(_)));

    let nobody = Account::typed("http://127.0.0.1:1", EMAIL).unwrap();
    let linker = set.linker();
    let refused = on(&opened, async move |ws| {
        linker.start(ws, nobody, PASSWORD).await
    })
    .await;
    assert_eq!(refused.unwrap_err(), Refusal::Unreachable);

    // The right ones are taken after that.
    key(set.start(&opened, PASSWORD).await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_time_to_finish_runs_out() {
    let set = Box::pin(Set::new()).await;
    let opened = set.with_photo("Photos").await;
    key(set.start(&opened, PASSWORD).await.unwrap());
    set.renote(&opened, |note| {
        note.published = false;
        // The server deleted the account, so it knows no such address.
        note.account.email = "gone@capsule.test".to_owned();
    })
    .await;
    let status = set.status(&opened).await;
    let Status::Unfinished { left, .. } = status else {
        panic!("{status:?}");
    };
    assert_eq!(left, Some(Left::Days(6)));
    let refused = set.resume(&opened, PASSWORD).await.unwrap_err();
    assert_eq!(refused, Refusal::WrongPassword);

    set.renote(&opened, |note| note.asked_at -= UNPUBLISHED_LIMIT)
        .await;
    let refused = set.resume(&opened, PASSWORD).await.unwrap_err();
    assert_eq!(refused, Refusal::Expired);

    let linker = set.linker();
    on(&opened, async move |ws| linker.forget(ws))
        .await
        .unwrap();
    assert_eq!(set.status(&opened).await, Status::Unlinked(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_that_closes_does_not_wait_for_the_server() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    let opened = blocking(move || enter(&path, Step::Create, PASSPHRASE).unwrap()).await;
    let (hold, answer) = on_session(&opened.session, async |_| {
        std::future::pending::<Result<(), Refusal>>().await
    });
    drop(hold);
    // The session ends too, which waits for all that was asked of it.
    close(opened).await;
    assert_eq!(answer.recv().unwrap(), Err(Refusal::Interrupted));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_that_closes_does_not_wait_for_a_name() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    let opened = blocking(move || enter(&path, Step::Create, PASSPHRASE).unwrap()).await;
    // The lookup of a name is a call that blocks, on a thread of the runtime.
    let (begin, begun) = mpsc::channel();
    let (end, ended) = mpsc::channel::<()>();
    let is_over = Arc::new(AtomicBool::new(false));
    let over = Arc::clone(&is_over);
    let (hold, answer) = on_session(&opened.session, async move |_| {
        let lookup = tokio::task::spawn_blocking(move || {
            begin.send(()).unwrap();
            let _ = ended.recv_timeout(Duration::from_secs(20));
            over.store(true, Ordering::SeqCst);
        });
        lookup.await.unwrap();
        Ok(())
    });
    blocking(move || begun.recv().unwrap()).await;
    drop(hold);
    close(opened).await;
    assert!(!is_over.load(Ordering::SeqCst), "the lookup was waited for");
    assert_eq!(answer.recv().unwrap(), Err(Refusal::Interrupted));
    drop(end);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_never_answers_is_not_waited_for() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    let opened = blocking(move || enter(&path, Step::Create, PASSPHRASE).unwrap()).await;
    // The system takes the connection, and nobody reads from it.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", silent.local_addr().unwrap());
    let account = Account::typed(&origin, EMAIL).unwrap();
    let linker = Linker {
        dir: scratch.path().join("accounts"),
        patience: Duration::from_millis(100),
    };
    let refusals = on(&opened, async move |ws| {
        let started = linker.start(ws, account.clone(), PASSWORD).await;
        assert_eq!(linker.status(ws), Status::Unlinked(None));
        let note = Note {
            account,
            asked_at: Timestamp::UNIX_EPOCH,
            registered: true,
            published: true,
        };
        linker.keep(ws, &note)?;
        let resumed = linker.resume(ws, PASSWORD).await;
        let key = MintedSecret::generate();
        let finished = linker.finish(ws, PASSWORD, &key).await;
        Ok([started.err(), resumed.err(), finished.err()])
    });
    let refusals = tokio::time::timeout(Duration::from_secs(30), refusals).await;
    let unreachable = Some(Refusal::Unreachable);
    let all = [unreachable.clone(), unreachable.clone(), unreachable];
    assert_eq!(refusals.expect("an end").unwrap(), all);
    drop(silent);
}

#[test]
fn the_time_left_is_never_more_than_the_server_gives() {
    let registered = Timestamp::UNIX_EPOCH;
    let after = |hours| Left::at(registered + SignedDuration::from_hours(hours), registered);
    assert_eq!(after(0), Left::Days(6));
    assert_eq!(after(5 * 24 - 1), Left::Days(2));
    assert_eq!(after(5 * 24), Left::Hours(47));
    assert_eq!(after(7 * 24 - 2), Left::Hours(1));
    assert_eq!(after(7 * 24 - 1), Left::Nothing);
    assert_eq!(after(70 * 24), Left::Nothing);
}

#[test]
fn a_server_is_typed_with_or_without_its_scheme() {
    let origin = |typed: &str| Account::typed(typed, "").map(|account| account.server);
    for (typed, server) in [
        ("photos.example.com", "https://photos.example.com"),
        (" photos.example.com/ ", "https://photos.example.com"),
        ("photos.example.com:8443", "https://photos.example.com:8443"),
        ("http://192.168.1.5:3000/v1", "http://192.168.1.5:3000"),
    ] {
        assert_eq!(origin(typed).as_deref(), Ok(server), "{typed:?}");
    }
    for typed in ["", "  ", "ftp://example.com", "https://", "a b"] {
        assert_eq!(origin(typed), Err(Refusal::BadServer), "{typed:?}");
    }
}
