//! `capsule drop`: a link is made, files are sent through it, and they are listed, adopted and
//! rejected, each by the real binary and without a terminal.

use capsule_e2e::fixtures::synthetic_jpeg;

use super::*;

/// The library's own flags.
fn with_library<'a>(command: &[&'a str], root: &'a Path) -> Vec<&'a str> {
    let mut args = command.to_vec();
    args.extend(["--library", text(root), "--passphrase-stdin", "--json"]);
    args
}

/// A file sent through a link by somebody with no account is listed under the name its sender
/// gave it, becomes an asset the server holds with its metadata, and leaves the inbox. One that is
/// rejected is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_sent_through_a_link_are_listed_adopted_and_rejected() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "json-drops",
        SHIPPED_KDF,
    ))
    .await;
    let machine = Machine::new(&scratch, "home", &server);
    let guest = Machine::new(&scratch, "guest", &server);
    machine.sign_in(&owner.email).await;
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);

    let photo = scratch.path().join("beach.jpg");
    let other = scratch.path().join("spam.txt");
    std::fs::write(&photo, synthetic_jpeg()).expect("a photo");
    std::fs::write(&other, b"buy something").expect("a file");

    off_the_runtime(move || {
        let root = root.path();
        let create = with_library(
            &[
                "drop",
                "link",
                "create",
                "--protect",
                "--link-passphrase-stdin",
            ],
            root,
        );
        let stdin = format!("{PASS}open sesame\n");
        let fields = ["opaque_id", "url", "passphrase_protected", "limits"];
        let link = machine.document(&create, &stdin, &fields);
        let url = link["url"].as_str().expect("a URL");

        let send = [
            "drop",
            "send",
            url,
            text(&photo),
            text(&other),
            "--link-passphrase-stdin",
            "--json",
        ];
        let fields = ["server", "link", "files"];
        let sent = guest.document(&send, "open sesame\n", &fields);
        assert_eq!(sent["link"], link["opaque_id"]);
        for file in sent["files"].as_array().expect("files") {
            assert_members(file, &["path", "sent", "error"]);
            assert_eq!(file["sent"], true, "{file}");
        }
        // The whole of a wrong passphrase's run is told, and it is not a success.
        let out = guest.run(&send, "guessed\n");
        assert_eq!(out.status.code(), Some(8));

        let list = with_library(&["drop", "list"], root);
        let waiting = machine.document(&list, PASS, &["drops"]);
        let waiting = waiting["drops"].as_array().expect("drops");
        assert_eq!(waiting.len(), 2, "{waiting:?}");
        let fields = [
            "drop_id",
            "link",
            "file_name",
            "content_type",
            "size",
            "received_at",
            "opens",
            "adopting",
        ];
        let named = |name: &str| {
            let found = waiting.iter().find(|drop| drop["file_name"] == name);
            let found = found.expect("a file by its name");
            assert_members(found, &fields);
            assert_eq!(found["opens"], true, "{found}");
            found["drop_id"].as_str().expect("an id")
        };
        let (wanted, spam) = (named("beach.jpg"), named("spam.txt"));

        let reject = ["drop", "reject", spam, "--json"];
        machine.refuses(&reject, "", "--yes");
        let reject = ["drop", "reject", spam, "--yes", "--json"];
        let rejected = machine.document(&reject, "", &["drops"]);
        assert_members(&rejected["drops"][0], &["drop_id", "rejected", "error"]);
        assert_eq!(rejected["drops"][0]["rejected"], true, "{rejected}");

        let adopt = with_library(&["drop", "adopt", wanted], root);
        let adopted = machine.document(&adopt, PASS, &["drops"]);
        let adopted = &adopted["drops"][0];
        let fields = ["drop_id", "asset_id", "album_id", "published", "error"];
        assert_members(adopted, &fields);
        assert_eq!(adopted["published"], true, "{adopted}");
        let asset = adopted["asset_id"].as_str().expect("an asset");

        let left = machine.document(&list, PASS, &["drops"]);
        assert_eq!(left["drops"], serde_json::json!([]));
        let verify = with_library(&["verify", "--asset", asset], root);
        let out = machine.run(&verify, PASS);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Neither twice, nor one that never was.
        let out = machine.run(&adopt, PASS);
        assert_eq!(out.status.code(), Some(8));
    })
    .await;
}
