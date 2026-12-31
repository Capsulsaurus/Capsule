//! `capsule edit-folder` through the real binary: photos go out, another program works on them, and
//! what it made comes back.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::lifecycle::Workspace;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const PASSPHRASE: &str = "edit-folder-passphrase";

/// A token cost for the account the fixture seeds. The binary runs the cost the file records.
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A JPEG container that ends where it should and holds `salt`.
fn jpeg(salt: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xFE];
    bytes.extend(
        u16::try_from(salt.len() + 2)
            .expect("a short salt")
            .to_be_bytes(),
    );
    bytes.extend(salt.as_bytes());
    bytes.extend([0xFF, 0xD9]);
    bytes
}

struct Desk(TempDir);

impl Desk {
    /// A library of the files in `folders`, each imported from a folder of its own.
    fn with(folders: &[&[(&str, Vec<u8>)]]) -> Self {
        let desk = Self(TempDir::new().expect("a scratch folder"));
        let library = desk.at("library");
        let init = desk.start(
            &["library", "init", library.to_str().expect("a UTF-8 path")],
            "off",
        );
        assert!(
            init.wait_with_output()
                .expect("wait for capsule")
                .status
                .success()
        );
        drop(Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("seed the account"));
        for (n, files) in folders.iter().enumerate() {
            let source = desk.at(&format!("source-{n}"));
            std::fs::create_dir(&source).expect("the fixture");
            for (name, bytes) in *files {
                std::fs::write(source.join(name), bytes).expect("the fixture");
            }
            desk.run(&["import", source.to_str().expect("a UTF-8 path")], 0);
        }
        desk
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn start(&self, args: &[&str], log: &str) -> Child {
        let home = self.0.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
            .args(args)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", log)
            .env("LC_ALL", "en_US.UTF-8")
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn capsule");
        let mut stdin = child.stdin.take().expect("stdin piped");
        // A command that asks for no passphrase may have closed the pipe.
        let _ = stdin.write_all(format!("{PASSPHRASE}\n").as_bytes());
        child
    }

    fn begin(&self, args: &[&str], log: &str) -> Child {
        let library = self.at("library");
        let library = library.to_str().expect("a UTF-8 path");
        let opened = ["--library", library, "--passphrase-stdin", "--json"];
        self.start(&[args, &opened[..]].concat(), log)
    }

    /// The document of `args`, which end with `status`.
    fn run(&self, args: &[&str], status: i32) -> Value {
        let out = self
            .begin(args, "off")
            .wait_with_output()
            .expect("wait for capsule");
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(status), "{args:?}: {said}");
        serde_json::from_slice(&out.stdout).expect("one JSON document")
    }

    fn send(&self, extra: &[&str], status: i32) -> Value {
        let folder = self.at("edit");
        let send = [
            "edit-folder",
            "send",
            folder.to_str().expect("a UTF-8 path"),
        ];
        self.run(&[&send[..], extra].concat(), status)
    }

    fn collect(&self, extra: &[&str], status: i32) -> Value {
        let folder = self.at("edit");
        let collect = [
            "edit-folder",
            "collect",
            folder.to_str().expect("a UTF-8 path"),
        ];
        self.run(&[&collect[..], &["--settle", "0"], extra].concat(), status)
    }

    fn put(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.at("edit").join(name), bytes).expect("the fixture");
    }

    fn open(&self) -> Workspace {
        Workspace::open(&self.at("library"), PASSPHRASE.as_bytes(), FAST_KDF).expect("the fixture")
    }

    /// The asset with these bytes.
    fn holding(&self, bytes: &[u8]) -> Uuid {
        let ws = self.open();
        let holds = |id: &Uuid| {
            std::fs::read(ws.original_path(id).expect("a path")).expect("the fixture") == bytes
        };
        ws.asset_ids().into_iter().find(holds).expect("it is held")
    }
}

/// Every file of `folder` by its name.
fn files(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    let listed = std::fs::read_dir(folder)
        .expect("the fixture")
        .map(|entry| {
            let path = entry.expect("list the folder").path();
            let name = path
                .file_name()
                .expect("the fixture")
                .to_str()
                .expect("a UTF-8 path")
                .to_owned();
            (name, std::fs::read(path).expect("the fixture"))
        });
    listed.collect()
}

/// The path, the kind and the photo of each file that came back.
fn brought(report: &Value) -> Vec<(String, String, String)> {
    let text = |value: &Value| value.as_str().expect("the fixture").to_owned();
    let all = report["collected"].as_array().expect("the fixture").iter();
    all.map(|file| {
        (
            text(&file["path"]),
            text(&file["kind"]),
            text(&file["photo"]),
        )
    })
    .collect()
}

#[test]
fn picks_go_out_and_the_edits_come_back_to_their_photos() {
    let (first, second) = (jpeg("the first"), jpeg("the second"));
    let desk = Desk::with(&[
        &[
            ("IMG_1.jpg", first.clone()),
            ("IMG_1.jpg.dop", b"as shot".to_vec()),
        ],
        &[("IMG_1.jpg", second.clone())],
        &[("IMG_2.jpg", jpeg("not picked"))],
    ]);
    let (one, two) = (desk.holding(&first), desk.holding(&second));
    let picks = [one.to_string(), two.to_string()];
    desk.run(
        &[
            "cull", "--flag", "pick", "--asset", &picks[0], "--asset", &picks[1],
        ],
        0,
    );

    let chosen = ["--search", "is:pick"];
    let dry = desk.send(&[&chosen[..], &["--dry-run"]].concat(), 0);
    assert!(!desk.at("edit").exists());
    let sent = desk.send(&chosen, 0);
    assert_eq!(sent["written"], dry["written"]);
    let there = files(&desk.at("edit"));
    let names: Vec<&str> = there.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "IMG_1 (2).jpg",
            "IMG_1 (2).xmp",
            "IMG_1.jpg",
            "IMG_1.jpg.dop",
            "IMG_1.xmp",
            "capsule-edit.json"
        ]
    );
    // Which of the two has the plain name is the plan's to say.
    let is_plain = there["IMG_1.jpg"] == first;
    let (plain, numbered) = if is_plain { (one, two) } else { (two, one) };
    assert_eq!(desk.send(&chosen, 0)["written"], json!([]));
    assert_eq!(files(&desk.at("edit")), there);

    desk.put("IMG_1_DxO.jpg", &jpeg("an edit"));
    desk.put("IMG_1 (2)_DxO.jpg", &jpeg("an edit of the other"));
    let dop = if is_plain {
        "IMG_1.jpg.dop"
    } else {
        "IMG_1 (2).jpg.dop"
    };
    desk.put(dop, b"brighter");
    let after_the_edit = files(&desk.at("edit"));
    let dry = desk.collect(&["--dry-run"], 0);
    assert_eq!(files(&desk.at("edit")), after_the_edit);
    let report = desk.collect(&[], 0);
    assert_eq!(brought(&report), brought(&dry));
    let row =
        |path: &str, kind: &str, photo: Uuid| (path.to_owned(), kind.to_owned(), photo.to_string());
    assert_eq!(
        brought(&report),
        [
            row("IMG_1 (2)_DxO.jpg", "picture", numbered),
            row("IMG_1_DxO.jpg", "picture", plain),
            row(dop, "attached", one),
        ]
    );
    let again = desk.collect(&[], 0);
    assert_eq!(
        (&again["collected"], &again["already_held"]),
        (&json!([]), &json!(0))
    );

    let edit = desk.holding(&jpeg("an edit"));
    // The originals are as they were, and nothing in the folder went.
    desk.holding(&first);
    desk.holding(&second);
    for (name, bytes) in &after_the_edit {
        if name != "capsule-edit.json" {
            assert_eq!(&files(&desk.at("edit"))[name], bytes, "{name}");
        }
    }
    let ws = desk.open();
    let stack = |id: &Uuid| {
        let register = ws.asset(id).unwrap().sidecar.stack_membership.get();
        register.unwrap().as_ref().unwrap().stack_id
    };
    assert_eq!(stack(&edit), stack(&plain));
    let versions = ws.attached_files(&one);
    assert_eq!(versions.len(), 2);
    let current = ws.original_path(&versions[0].asset_id).unwrap();
    assert_eq!(std::fs::read(current).unwrap(), b"brighter");
}

#[test]
fn a_killed_collect_is_finished_by_the_same_command() {
    let count = 12;
    let photos: Vec<(String, Vec<u8>)> = (0..count)
        .map(|n| (format!("p{n}.jpg"), jpeg(&format!("photo {n}"))))
        .collect();
    let named: Vec<(&str, Vec<u8>)> = photos
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.clone()))
        .collect();
    let desk = Desk::with(&[&named]);
    desk.send(&["--search", "is:neutral"], 0);
    for n in 0..count {
        desk.put(&format!("p{n}_DxO.jpg"), &jpeg(&format!("edit {n}")));
    }

    let folder = desk.at("edit");
    let collect = [
        "edit-folder",
        "collect",
        folder.to_str().unwrap(),
        "--settle",
        "0",
    ];
    let mut cut = desk.begin(&collect, "capsule_library=debug");
    // With --json the log goes to stderr.
    let stderr = BufReader::new(cut.stderr.take().unwrap());
    let mut lines = stderr.lines().map(|line| line.unwrap());
    assert!(lines.any(|line| line.contains("a file came back")));
    cut.kill().unwrap();
    let _ = cut.wait().unwrap();
    let held = desk.open().asset_ids().len();
    assert!(held > count && held < 2 * count, "{held} assets");

    let rest = desk.collect(&[], 0);
    let taken = brought(&rest).len();
    assert_eq!(
        taken + usize::try_from(rest["already_held"].as_u64().unwrap()).unwrap(),
        count
    );
    let ws = desk.open();
    let ids = ws.asset_ids();
    assert_eq!(ids.len(), 2 * count);
    let is_stacked = |id: &Uuid| {
        let register = ws.asset(id).unwrap().sidecar.stack_membership.get();
        register.is_some_and(Option::is_some)
    };
    assert!(ids.iter().all(is_stacked));
}

#[test]
fn what_is_left_behind_makes_the_command_exit_as_a_partial_one() {
    let photo = jpeg("a photo");
    let desk = Desk::with(&[&[("a.jpg", photo.clone())]]);
    let id = desk.holding(&photo).to_string();
    desk.send(&["--asset", &id], 0);
    let edited = jpeg("an edit");
    desk.put("a_1.jpg", &edited[..edited.len() - 1]);
    desk.put("elsewhere.jpg", &jpeg("of no photo"));
    let report = desk.collect(&[], 8);
    assert_eq!(report["unfinished"], json!(["a_1.jpg"]));
    assert_eq!(
        report["unmatched"],
        json!([{"path": "elsewhere.jpg", "reason": "no_photo"}])
    );
    desk.send(&["--asset", &Uuid::nil().to_string()], 8);
}
