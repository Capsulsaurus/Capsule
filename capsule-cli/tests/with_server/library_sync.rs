//! `capsule sync --library`: two machines of one account hold the same library after a push and a
//! sync, whatever was done to it, each step by the real binary.

use capsule_e2e::fixtures::synthetic_jpeg;
use capsule_e2e::proxy::{Fault, Loss, Proxy};

use super::*;

const SYNCED: [&str; 10] = [
    "applied",
    "albums",
    "pages",
    "dry_run",
    "resynced",
    "held",
    "unverified",
    "recovery",
    "library",
    "reannounce",
];

const APPLIED: [&str; 9] = [
    "applied",
    "originals",
    "remade",
    "gone",
    "waiting",
    "failed",
    "not_tried",
    "epochs_rebuilt",
    "epochs_unknown",
];

/// One of the two machines, with its library.
struct Side {
    machine: Machine,
    root: PathBuf,
    stdin: String,
}

impl Side {
    /// Run `command` on the library, which succeeds, and give its document.
    fn library(&self, command: &[&str]) -> Value {
        let args = with_library(command, &self.root);
        let out = self.machine.run(&args, &self.stdin);
        assert!(
            out.status.success(),
            "capsule {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("one document")
    }

    /// Sync the library, and give what came into it.
    fn sync(&self) -> Value {
        let mut synced = self.library(&["sync"]);
        assert_fields(&synced, &SYNCED);
        assert_eq!(synced["unverified"], serde_json::json!([]), "{synced}");
        let applied = synced["library"].take();
        assert_members(&applied, &APPLIED);
        assert_eq!(applied["failed"], serde_json::json!([]), "{applied}");
        applied
    }

    /// The photos on the timeline or in the `trash`, by id and content.
    fn listed(&self, view: &str) -> Vec<(String, String)> {
        let mut search = vec!["search", "query", ""];
        if view != "timeline" {
            search.extend(["--view", view]);
        }
        let listed = self.library(&search);
        let mut photos: Vec<_> = listed["assets"]
            .as_array()
            .expect("the photos")
            .iter()
            .map(|photo| {
                let id = photo["asset_id"].as_str().expect("an id").to_owned();
                let hash = self.library(&["show", &id])["hash"].to_string();
                (id, hash)
            })
            .collect();
        photos.sort();
        photos
    }

    fn import(&self, name: &str, seed: u8) -> String {
        let photo = self.machine.home.join(name);
        let mut bytes = synthetic_jpeg();
        bytes.extend(std::iter::repeat_n(seed, 70_000));
        std::fs::write(&photo, bytes).expect("a photo");
        let before = self.listed("timeline");
        self.library(&["import", text(&photo)]);
        let after = self.listed("timeline");
        let mut new = after.into_iter().filter(|photo| !before.contains(photo));
        new.next().expect("the photo imported").0
    }

    fn push(&self) {
        self.library(&["push"]);
    }

    fn caption(&self, photo: &str) -> Value {
        self.library(&["show", photo])["caption"].take()
    }
}

/// Everything at `root` that a run could have written, by path and content.
fn contents(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("a folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let bytes = std::fs::read(&path).expect("a file");
                found.insert(path, bytes);
            }
        }
    }
    found
}

/// The owner's machine, and a second one that recovered the account and reaches the server through
/// a proxy. Nothing is pushed yet.
async fn two_machines(server: &Server, scratch: &TempDir, name: &str) -> (Side, Side, Proxy) {
    let owner = Box::pin(Device::register_at(server.base_url(), name, SHIPPED_KDF)).await;
    let mut old = Machine::new(scratch, "old", server);
    let mut new = Machine::new(scratch, "new", server);
    let proxy = Proxy::before(server.base_url());
    new.endpoint = proxy.url();
    old.log = "warn";
    new.log = "warn";
    old.sign_in(&owner.email).await;
    new.sign_in(&owner.email).await;
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);
    let root = root.keep();
    off_the_runtime(move || {
        let old = Side {
            machine: old,
            root,
            stdin: PASS.to_owned(),
        };
        let secret = set_up_recovery(&old.machine, &old.root);
        let new = Side {
            root: new.home.join("library"),
            machine: new,
            stdin: format!("{NEW_PASSPHRASE}\n"),
        };
        let recover = ["auth", "recover", "--recovery-secret-stdin"];
        let typed = format!("{secret}\n{NEW_PASSPHRASE}\n");
        let args = with_library(&recover, &new.root);
        let out = new.machine.run(&args, &typed);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        (old, new, proxy)
    })
    .await
}

/// An import, an edit, a delete and a restore on one machine are each in the other's library after
/// a sync, and the other way round. A photo first heard of when it is deleted can be restored on
/// either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_libraries_converge_through_push_and_sync() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let (old, new, _proxy) = Box::pin(two_machines(&server, &scratch, "converge")).await;
    off_the_runtime(move || {
        let same = |view: &str, photos: usize| {
            let shown = old.listed(view);
            assert_eq!(shown.len(), photos, "{shown:?}");
            assert_eq!(shown, new.listed(view));
        };
        let beach = old.import("beach.jpg", 1);
        let unseen = old.import("unseen.jpg", 2);
        old.push();
        old.library(&["trash", "delete", "--asset", &unseen]);

        // A sync without the library verifies nothing it could bring in, and the next brings it in.
        let bare = ["sync", "--json"];
        let bare = new.machine.document(&bare, "", &SYNCED);
        assert_eq!(bare["library"], Value::Null);
        let first = new.sync();
        assert_eq!(
            (&first["applied"], &first["originals"]),
            (&2.into(), &2.into())
        );
        same("timeline", 1);
        same("trash", 1);

        old.library(&["edit", "caption", "Low tide", "--asset", &beach]);
        old.push();
        old.library(&["trash", "restore", "--asset", &unseen]);
        let edited = new.sync();
        assert_eq!(
            (&edited["applied"], &edited["originals"]),
            (&2.into(), &0.into())
        );
        assert_eq!(new.caption(&beach), "Low tide");
        same("timeline", 2);

        // And the other way: the second machine's photo, its edit of the first's, and its delete.
        new.import("dunes.jpg", 3);
        new.library(&["edit", "caption", "High tide", "--asset", &beach]);
        new.push();
        new.library(&["trash", "delete", "--asset", &unseen]);
        assert_eq!(old.sync()["applied"], 3);
        assert_eq!(old.caption(&beach), "High tide");
        same("timeline", 2);
        same("trash", 1);
        assert_eq!(old.sync()["applied"], 0, "a sync with nothing new");
    })
    .await;
}

/// A dry run says nothing of the library, fetches no original and leaves every file as it was. An
/// original that cannot be fetched is a partial failure, and the next sync brings it in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dry_run_writes_nothing_and_a_failed_original_is_tried_again() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let (old, new, proxy) = Box::pin(two_machines(&server, &scratch, "dry-run")).await;
    off_the_runtime(move || {
        old.import("beach.jpg", 1);
        old.push();
        let blobs = Fault {
            method: "GET",
            starts: "/v1/blob/",
            ends: "",
            loss: Loss::Refused,
        };
        proxy.play(Some(blobs));
        let media = new.root.join("media");
        let (before, listed) = (contents(&media), new.listed("timeline"));
        let dry = new.library(&["sync", "--dry-run"]);
        assert_eq!(dry["library"], Value::Null, "{dry}");
        assert_eq!(proxy.struck(), 0, "a dry run fetched a blob");
        assert_eq!(contents(&media), before);
        assert_eq!(new.listed("timeline"), listed);

        let args = with_library(&["sync"], &new.root);
        let out = new.machine.run(&args, &new.stdin);
        assert_eq!(out.status.code(), Some(8));
        let document: Value = serde_json::from_slice(&out.stdout).expect("one document");
        let failed = &document["library"]["failed"][0];
        assert_members(failed, &["asset", "reason", "code", "detail"]);
        assert_eq!(failed["reason"], "fetch", "{document}");

        proxy.play(None);
        assert_eq!(new.sync()["applied"], 1);
        assert_eq!(new.listed("timeline"), old.listed("timeline"));
    })
    .await;
}
