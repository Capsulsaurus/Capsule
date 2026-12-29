//! A CR3, a CRW and a RAF, imported by the real `capsule` binary, land in the month folder of their
//! own capture date. The folder is fixed at import, so a date that is missed there stays wrong.
//!
//! The files are generated (`capsule_core::exif::raw_fixtures`) and hold no picture, so what is
//! proved is that the date and the camera come from the metadata alone. The account is seeded
//! in-process at a fast Argon2id cost, as `import_round_trip.rs` explains.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::exif::raw_fixtures;
use capsule_core::sidecar::{SIDECAR_SCHEMA_V1, SidecarV1};
use capsule_library::lifecycle::Workspace;
use jiff::civil::date;

const PASSPHRASE: &str = "import-raw-dates-passphrase";
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A temp directory that removes itself.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("capsule-cli-raw-{}", nanoid::nanoid!()));
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn path(p: &Path) -> &str {
    p.to_str().expect("scratch paths are UTF-8")
}

/// The stdout of one successful `capsule` run, with the CLI's own directories under `home`.
fn capsule(home: &Path, args: &[&str]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .env("LC_ALL", "en_US.UTF-8")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn capsule");
    // A run that asks for no passphrase may end before it is written.
    let mut stdin = child.stdin.take().expect("stdin piped");
    let _ = stdin.write_all(format!("{PASSPHRASE}\n").as_bytes());
    drop(stdin);
    let out = child.wait_with_output().expect("wait for capsule");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "capsule {args:?} failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

#[test]
fn canon_and_fuji_raw_files_land_in_the_month_they_were_taken() {
    let scratch = ScratchDir::new();
    let [home, library, source] = ["home", "library", "source"].map(|name| scratch.0.join(name));
    std::fs::create_dir_all(&home).expect("create scratch home");
    std::fs::create_dir_all(&source).expect("create source dir");
    // The months differ from each other and from the one the files are written in.
    let r6 = raw_fixtures::cr3(date(2021, 6, 5).at(14, 3, 2, 0));
    let ten_d = raw_fixtures::crw(date(2003, 8, 9).at(10, 11, 12, 0));
    let xt4 = raw_fixtures::raf(date(2020, 12, 31).at(23, 59, 58, 0));
    for (name, bytes) in [
        ("IMG_1.CR3", &r6),
        ("CRW_1.CRW", &ten_d),
        ("DSCF1.RAF", &xt4),
    ] {
        std::fs::write(source.join(name), bytes).expect("write a source file");
    }

    capsule(&home, &["library", "init", path(&library), "--name", "Raw"]);
    drop(Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("seed the account"));
    let out = capsule(
        &home,
        &[
            "import",
            path(&source),
            "--library",
            path(&library),
            "--passphrase-stdin",
        ],
    );
    assert!(
        out.contains("Done: 3 imported, 0 duplicate(s), 0 error(s)."),
        "stdout:\n{out}"
    );

    for (folder, original, taken, model) in [
        // The offset beside the date makes it an instant.
        (
            "2021/2021-06",
            &r6,
            "2021-06-05T14:03:02+02:00",
            "Canon EOS R6",
        ),
        // A CRW records none.
        (
            "2003/2003-08",
            &ten_d,
            "2003-08-09T10:11:12",
            "Canon EOS 10D",
        ),
        ("2020/2020-12", &xt4, "2020-12-31T23:59:58+02:00", "X-T4"),
    ] {
        let folder = library.join("media").join(folder);
        let files: Vec<PathBuf> = std::fs::read_dir(&folder)
            .unwrap_or_else(|error| panic!("{}: {error}", folder.display()))
            .map(|entry| entry.expect("read the month folder").path())
            .filter(|file| file.is_file())
            .collect();
        assert!(
            files
                .iter()
                .any(|file| std::fs::read(file).is_ok_and(|bytes| bytes == *original)),
            "the original of the {model} is in {}",
            folder.display()
        );
        let sidecar = files
            .iter()
            .find(|file| {
                file.extension().is_some_and(|ext| ext == "cbor")
                    && !path(file).ends_with(".provenance.cbor")
            })
            .expect("a sidecar beside the original");
        let bytes = std::fs::read(sidecar).expect("read the sidecar");
        let sidecar =
            SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).expect("decode the sidecar");
        assert_eq!(*sidecar.capture_timestamp, *taken);
        assert_eq!(sidecar.camera_id.expect("the camera").model, model);
    }
}
