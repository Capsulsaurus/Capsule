//! `capsule drop`: a link is made, files are sent through it, and they are listed, adopted and
//! rejected, each by the real binary and without a terminal.

use capsule_e2e::fixtures::synthetic_jpeg;
use capsule_e2e::proxy::{Fault, Loss, Proxy};

use super::*;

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

        // It goes where the owner sends new photos.
        let make = with_library(&["album", "create", "Guests"], root);
        let made = machine.document(&make, PASS, &["album_id", "name", "keep_deleted_days"]);
        let guests = made["album_id"].as_str().expect("an album");
        let choose = with_library(&["album", "default", "--set", guests], root);
        let chosen = machine.document(&choose, PASS, &["album_id", "name", "chosen"]);
        assert_eq!(chosen["album_id"], guests);
        let adopt = with_library(&["drop", "adopt", wanted], root);
        let adopted = machine.document(&adopt, PASS, &["drops"]);
        let adopted = &adopted["drops"][0];
        let fields = ["drop_id", "asset_id", "album_id", "published", "error"];
        assert_members(adopted, &fields);
        assert_eq!(adopted["published"], true, "{adopted}");
        assert_eq!(adopted["album_id"], guests);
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

/// An adoption is cut short after each of its steps in turn, and the command is run again. Every
/// file ends as one asset, the one the first run made where it made one, on the server and out of
/// the inbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adoption_cut_short_at_any_step_ends_as_one_asset() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "json-drops-cut",
        SHIPPED_KDF,
    ))
    .await;
    let proxy = Proxy::before(server.base_url());
    let mut machine = Machine::new(&scratch, "home", &server);
    machine.endpoint = proxy.url();
    let guest = Machine::new(&scratch, "guest", &server);
    machine.sign_in(&owner.email).await;
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);
    let photo = scratch.path().join("beach.jpg");
    std::fs::write(&photo, synthetic_jpeg()).expect("a photo");

    /// One step, and what a run cut off there leaves behind.
    struct Step {
        method: &'static str,
        starts: &'static str,
        ends: &'static str,
        loss: Loss,
        /// The library has made its asset.
        made: bool,
        /// The server still has the file in the inbox.
        waits: bool,
    }
    let step = |method, starts, ends, loss, made, waits| Step {
        method,
        starts,
        ends,
        loss,
        made,
        waits,
    };
    let steps = [
        step("GET", "/v1/drops/", "/content", Loss::Refused, false, true),
        step("POST", "/v1/albums", "/albums", Loss::Refused, true, true),
        step("POST", "/v1/drops/", "/adopt", Loss::Refused, true, true),
        step(
            "POST",
            "/v1/drops/",
            "/adopt",
            Loss::AnswerLost,
            true,
            false,
        ),
        step("POST", "/v1/upload", "/upload", Loss::Refused, true, false),
    ];

    off_the_runtime(move || {
        let root = root.path();
        let create = with_library(&["drop", "link", "create"], root);
        let fields = ["opaque_id", "url", "passphrase_protected", "limits"];
        let link = machine.document(&create, PASS, &fields);
        // The link names the proxy, and the guest's own requests are never cut.
        let url = link["url"].as_str().expect("a URL").to_owned();
        let waiting = || {
            let list = with_library(&["drop", "list"], root);
            let shown = machine.document(&list, PASS, &["drops"]);
            shown["drops"].as_array().expect("drops").clone()
        };
        let adopt = |which: &str| -> (Option<i32>, Value) {
            let out = machine.run(&with_library(&["drop", "adopt", which], root), PASS);
            let shown = serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
            (out.status.code(), shown)
        };
        let mut assets = Vec::new();
        for step in steps {
            let named = format!(
                "{} {}{} {:?}",
                step.method, step.starts, step.ends, step.loss
            );
            guest.document(
                &["drop", "send", &url, text(&photo), "--json"],
                "",
                &["server", "link", "files"],
            );
            let id = waiting()[0]["drop_id"].as_str().expect("an id").to_owned();

            proxy.play(Some(Fault {
                method: step.method,
                starts: step.starts,
                ends: step.ends,
                loss: step.loss,
            }));
            let (code, cut) = adopt(&id);
            assert!(proxy.struck() > 0, "{named}: the run reached the step");
            proxy.play(None);
            assert_eq!(code, Some(8), "{named}: {cut}");
            let cut = &cut["drops"][0];
            assert_eq!(cut["published"], false, "{named}: {cut}");
            assert_eq!(cut["asset_id"].is_string(), step.made, "{named}: {cut}");
            assert_eq!(waiting().len(), usize::from(step.waits), "{named}");

            let (code, again) = adopt(if step.waits { &id } else { "--all" });
            assert_eq!(code, Some(0), "{named}: {again}");
            let asset = if step.waits {
                let again = &again["drops"][0];
                assert_eq!(again["published"], true, "{named}: {again}");
                if step.made {
                    assert_eq!(again["asset_id"], cut["asset_id"], "{named}");
                }
                again["asset_id"].clone()
            } else {
                // The server has it, so what is left is what `capsule push` sends.
                assert_eq!(again["drops"], serde_json::json!([]), "{named}");
                let out = machine.run(&with_library(&["push"], root), PASS);
                assert!(
                    out.status.success(),
                    "{named}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                cut["asset_id"].clone()
            };
            let asset = asset.as_str().expect("an asset").to_owned();
            assert!(waiting().is_empty(), "{named}: the inbox is empty");
            let verify = with_library(&["verify", "--asset", &asset], root);
            let out = machine.run(&verify, PASS);
            assert!(
                out.status.success(),
                "{named}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assets.push(asset);

            // The timeline shows the one photo that every round sends once. An album lists each asset.
            let list = with_library(&["library", "list", "--view", "albums"], root);
            let out = machine.run(&list, PASS);
            let shown: Value = serde_json::from_slice(&out.stdout).expect("the library");
            let mut listed: Vec<_> = shown["albums"]
                .as_array()
                .expect("albums")
                .iter()
                .flat_map(|album| album["assets"].as_array().expect("assets"))
                .map(|asset| asset.as_str().expect("an id").to_owned())
                .collect();
            listed.sort();
            assets.sort();
            assert_eq!(listed, assets, "{named}: one asset for each file");
        }
    })
    .await;
}

/// The secret of a link is in its URL. Whoever is given a log never gets it, whatever level the log
/// was kept at and whether the command that was given or made the link succeeded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_log_has_the_secret_of_a_link() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "json-secrets",
        SHIPPED_KDF,
    ))
    .await;
    let photo = scratch.path().join("beach.jpg");
    std::fs::write(&photo, synthetic_jpeg()).expect("a photo");
    let mut machine = Machine::new(&scratch, "home", &server);
    let mut guest = Machine::new(&scratch, "guest", &server);
    machine.sign_in(&owner.email).await;
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);
    machine.log = "trace";
    guest.log = "trace";

    let saved = scratch.path().join("saved");
    off_the_runtime(move || {
        let root = root.path();
        // The stderr of a run that ends as `code`, which holds none of `secrets`.
        let quiet = |machine: &Machine, args: &[&str], code: i32, secrets: &[&str]| -> Vec<u8> {
            let out = machine.run(args, &format!("{PASS}open sesame\n"));
            let log = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(code), "{:?}: {log}", &args[..2]);
            assert!(log.contains("TRACE"), "{:?} is traced", &args[..2]);
            for secret in secrets {
                assert!(!log.contains(secret), "{:?} logs {secret}", &args[..2]);
            }
            out.stdout
        };
        let secret_of = |stdout: &[u8]| -> (String, String, String) {
            let shown: Value = serde_json::from_slice(stdout).expect("a document");
            let url = shown["url"].as_str().expect("a URL").to_owned();
            let (link, secret) = url.split_once('#').expect("a fragment");
            let id = link.rsplit('/').next().expect("an id").to_owned();
            (url.clone(), id, secret.to_owned())
        };
        // A link's secret is known only once it is made, so the run that made it is judged after.
        let made = |command: &[&str]| -> (String, String, String) {
            let out = machine.run(&with_library(command, root), PASS);
            let log = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{log}");
            let link = secret_of(&out.stdout);
            assert!(
                log.contains("TRACE") && !log.contains(&link.2),
                "{command:?}"
            );
            link
        };

        for command in [&["import", text(&photo)][..], &["push"]] {
            let out = machine.run(&with_library(command, root), PASS);
            assert!(out.status.success(), "{command:?}");
        }
        let shown = machine.run(&with_library(&["library", "list"], root), PASS);
        let shown: Value = serde_json::from_slice(&shown.stdout).expect("the library");
        let album = shown["assets"][0]["album_id"].as_str().expect("an album");

        let (url, id, secret) = made(&["drop", "link", "create"]);
        let send = ["drop", "send", &url, text(&photo), "--json"];
        quiet(&guest, &send, 0, &[&secret]);
        // A link that no longer takes files, a whole link where an id belongs, and one cut short.
        quiet(
            &machine,
            &["drop", "link", "revoke", &url, "--json"],
            2,
            &[&secret],
        );
        quiet(
            &machine,
            &["drop", "link", "revoke", &id, "--json"],
            0,
            &[&secret],
        );
        quiet(&guest, &send, 8, &[&secret]);
        let cut = &url[..url.len() - 2];
        quiet(
            &guest,
            &["drop", "send", cut, text(&photo), "--json"],
            2,
            &[&secret[..secret.len() - 2]],
        );

        let (url, id, secret) = made(&["share", "create", "--album", album]);
        let open = ["share", "open", &url, "--out", text(&saved), "--json"];
        quiet(&guest, &open, 0, &[&secret]);
        quiet(
            &machine,
            &["share", "revoke", &url, "--json"],
            2,
            &[&secret],
        );
        quiet(&machine, &["share", "revoke", &id, "--json"], 0, &[&secret]);
        quiet(&guest, &open, 4, &[&secret]);
    })
    .await;
}
