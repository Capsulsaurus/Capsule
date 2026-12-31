//! How `capsule import --move` ends when it keeps a source it was asked to delete.

use capsule_e2e::fixtures::synthetic_jpeg;

use super::*;

/// The library's own copy of `bytes`.
fn copy_of(root: &Path, bytes: &[u8]) -> PathBuf {
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("a folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
            } else if std::fs::read(&path).expect("a file") == bytes {
                return path;
            }
        }
    }
    panic!("the library has no copy");
}

/// A source goes once the server holds it, and the run is a success. When the library's copy
/// is lost, the import puts it back and the source stays. When that copy is damaged and has kept its
/// size, the source is the last good one here: it stays, and the run is partial, with and without
/// `--stream`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_that_keeps_a_source_is_partial() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "move-release",
        SHIPPED_KDF,
    ))
    .await;
    let machine = Machine::new(&scratch, "home", &server);
    machine.sign_in(&owner.email).await;
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);

    off_the_runtime(move || {
        let library = text(root.path());
        let photo = machine.home.join("photo.jpg");
        let bytes = synthetic_jpeg();
        let import = |mode: &[&str]| {
            std::fs::write(&photo, &bytes).expect("the source");
            let args = [
                &[
                    "import",
                    "--library",
                    library,
                    "--passphrase-stdin",
                    "--move",
                ],
                mode,
                &[text(&photo)],
            ]
            .concat();
            machine.run(&args, PASS)
        };

        let released = import(&["--push"]);
        let stderr = String::from_utf8_lossy(&released.stderr);
        assert_eq!(released.status.code(), Some(0), "{stderr}");
        assert!(!photo.exists(), "the server holds it");

        let copy = copy_of(root.path(), &bytes);
        std::fs::remove_file(&copy).expect("the copy is lost");
        let put_back = import(&["--push"]);
        let stderr = String::from_utf8_lossy(&put_back.stderr);
        assert_eq!(put_back.status.code(), Some(0), "{stderr}");
        assert!(photo.exists(), "nothing takes this source away");
        assert_eq!(std::fs::read(&copy).expect("the copy is back"), bytes);

        std::fs::write(&copy, vec![0; bytes.len()]).expect("the copy is damaged");
        for mode in [&["--push"][..], &["--stream"], &["--stream", "--json"]] {
            let kept = import(mode);
            let stderr = String::from_utf8_lossy(&kept.stderr);
            assert_eq!(kept.status.code(), Some(8), "{mode:?}: {stderr}");
            let why = if mode == ["--push"] {
                "Push failed"
            } else {
                "1 source file(s) were kept"
            };
            assert!(stderr.contains(why), "{stderr}");
            assert!(photo.exists(), "{mode:?}: the last copy here stays");
        }
    })
    .await;
}
