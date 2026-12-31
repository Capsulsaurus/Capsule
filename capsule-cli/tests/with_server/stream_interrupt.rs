//! Ctrl-C during `capsule import --stream`.

use super::*;

/// The run finishes the file in hand, says that it paused and how to go on, and does not come to
/// the other files. The same command then goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_streaming_import_that_is_interrupted_stops_and_the_next_goes_on() {
    const FILES: usize = 30;
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "stream-interrupt",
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
        let photos = scratch.path().join("photos");
        std::fs::create_dir(&photos).expect("a folder");
        for at in 0..FILES {
            std::fs::write(photos.join(format!("{at}.jpg")), format!("photo {at}"))
                .expect("a source");
        }
        let args = [
            "import",
            "--library",
            text(root.path()),
            "--passphrase-stdin",
            "--stream",
            text(&photos),
        ];
        let is_released =
            |line: &str| line.starts_with('✓') && line.contains("uploaded and released");

        let mut child = machine.spawn(&args);
        // The summary is short, so its pipe cannot fill up while the progress is read.
        let progress = BufReader::new(child.stderr.take().expect("stderr is piped"));
        let (mut stdin, _stdout) = pipes(&mut child);
        stdin.write_all(PASS.as_bytes()).expect("the passphrase");
        drop(stdin);
        let mut lines = progress.lines().map(|line| line.expect("UTF-8"));
        let mut told: Vec<String> = Vec::new();
        while !told.last().is_some_and(|line| is_released(line)) {
            let line = lines.next();
            told.push(line.unwrap_or_else(|| panic!("no file is released: {told:?}")));
        }
        let pid = libc::pid_t::try_from(child.id()).expect("a process id");
        // SAFETY: `pid` is a child that has not been waited for, so it names no other process.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        told.extend(lines);
        let released = told.iter().filter(|line| is_released(line)).count();
        let status = child.wait().expect("the import ends");

        let stderr = told.join("\n");
        assert_eq!(status.code(), Some(8), "{stderr}");
        assert!(
            stderr.contains("Stopping after the file in hand"),
            "{stderr}"
        );
        assert!(stderr.contains("the import paused (cancelled)"), "{stderr}");
        assert!(released < FILES, "every file was imported");

        let rest = machine.run(&[&args[..], &["--json"]].concat(), PASS);
        let stderr = String::from_utf8_lossy(&rest.stderr);
        assert_eq!(rest.status.code(), Some(0), "{stderr}");
        let rest: Value = serde_json::from_slice(&rest.stdout).expect("one document");
        assert_eq!(rest["duplicates"], released, "{rest}");
        assert_eq!(rest["released"], FILES - released, "{rest}");
    })
    .await;
}
