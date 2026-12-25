use super::*;

#[test]
fn no_setting_that_a_guest_wrote_reaches_postgres() {
    let (data, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for name in SETTINGS {
        fs::write(
            data.path().join(name),
            "restore_command = 'touch /copy/ran'",
        )
        .unwrap();
    }
    fs::write(data.path().join("PG_VERSION"), "18").unwrap();
    let arguments = configure(data.path(), home.path()).unwrap().join(" ");
    let left: Vec<_> = fs::read_dir(data.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["PG_VERSION"]);
    let home = home.path().display();
    for file in ["config_file", "hba_file", "ident_file"] {
        assert!(arguments.contains(&format!("{file}={home}/")), "{file}");
    }
}

#[test]
fn the_servers_check_gets_the_key_and_no_other_word_of_the_guest() {
    let request = Request {
        server: "server-a".to_owned(),
        revision: "0a".repeat(20),
        seed: STANDARD.encode([1; 64]),
        caption: None,
        alter: false,
    };
    let names: Vec<&str> = environment(&request, Path::new("/copy/copy/blobs"), "postgres://x")
        .iter()
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(
        names,
        [
            "PATH",
            "BLOB_ROOT",
            "BLOB_RESERVE",
            "DATABASE_URL",
            "SERVER_DOMAIN",
            "API_BASE_URL",
            "ATTESTATION_KEY_SEED",
            "RUST_LOG",
        ]
    );
}
