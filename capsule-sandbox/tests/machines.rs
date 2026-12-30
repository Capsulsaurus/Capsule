//! Each fault takes effect, seen by programs that know nothing of Capsule, and no guest reaches the
//! host (development/sandbox, Validation).
//!
//! They need KVM, podman and `CAPSULE_SANDBOX_DIR`, so CI does not run them:
//! `mise run test-sandbox`, which runs them one at a time, since one sandbox is up at a time.

use std::collections::HashSet;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn sandbox(words: &[&str]) -> (i32, Value) {
    let task = concat!(env!("CARGO_MANIFEST_DIR"), "/../mise-tasks/sandbox");
    let output = Command::new(task)
        .args(words)
        .stdin(Stdio::null())
        .output()
        .expect("the task starts");
    let text = String::from_utf8_lossy(&output.stdout);
    let document = serde_json::from_str(text.trim())
        .unwrap_or_else(|error| panic!("{words:?} printed no document ({error}): {text}"));
    (output.status.code().unwrap_or(-1), document)
}

fn verb(words: &[&str]) -> Value {
    let (code, document) = sandbox(words);
    assert_eq!(
        (code, &document["ok"]),
        (0, &json!(true)),
        "{words:?}: {document}"
    );
    document["data"].clone()
}

/// A path in the state directory.
fn state(relative: &str) -> std::path::PathBuf {
    let state = std::env::var_os("CAPSULE_SANDBOX_DIR").expect("CAPSULE_SANDBOX_DIR is set");
    std::path::Path::new(&state).join(relative)
}

/// The exit code and output of a shell line in the tool's own container: what a guest could do that
/// had taken over its QEMU.
fn in_the_container(line: &str) -> (i32, String) {
    let mut podman = Command::new("podman");
    if let Ok(manager) = std::env::var("CAPSULE_SANDBOX_CGROUPS") {
        podman.arg(format!("--cgroup-manager={manager}"));
    }
    let output = podman
        .args(["exec", "capsule-sandbox", "sh", "-c", line])
        .output()
        .expect("podman runs");
    let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.code().unwrap_or(-1), said)
}

/// The exit code and output of a shell line in a guest.
fn shell(guest: &str, line: &str) -> (i64, String) {
    shell_within(guest, "60", line)
}

/// [`shell`] with so many seconds to end in.
fn shell_within(guest: &str, seconds: &str, line: &str) -> (i64, String) {
    let data = verb(&[
        "exec",
        guest,
        "--deadline",
        seconds,
        "--",
        "bash",
        "-c",
        line,
    ]);
    let text = data["from_guest"]["stdout"]["text"]
        .as_str()
        .unwrap_or_default();
    (
        data["exit_code"].as_i64().unwrap_or(-1),
        text.trim().to_owned(),
    )
}

/// A run that ends with the test, whatever the test did.
struct Run;

impl Run {
    fn of(guests: &str) -> Self {
        sandbox(&["down"]);
        verb(&["up", "--guests", guests, "--seed", "5"]);
        Self
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        sandbox(&["down"]);
    }
}

/// A snapshot that is removed with the value, whatever the test did. It is as large as the disks.
struct Snapshot(&'static str);

impl Snapshot {
    fn take(name: &'static str) -> Self {
        // Before the verb, which may fail with half of the disks copied.
        let taken = Self(name);
        verb(&["snapshot", name]);
        taken
    }

    fn restore(&self) {
        verb(&["restore", self.0]);
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        // It may run while a test fails, where a second panic would end all of them.
        if let Err(error) = std::fs::remove_dir_all(state("snapshots").join(self.0)) {
            eprintln!("the snapshot {} is left behind: {error}", self.0);
        }
    }
}

const PING: &str = "ping -c 20 -i 0.05 -W 1 10.77.0.22";

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_guest_reaches_its_neighbours_and_neither_the_host_nor_the_internet() {
    let _run = Run::of("router,client-1,client-2");
    assert_eq!(shell("client-1", PING).0, 0);
    // Context 2 is the machine under the guest. In the host's own namespace its sshd answers here.
    let dial = "import socket,sys\nfor cid in (1,2):\n  for port in (22,1024,2222):\n    s=socket.socket(40,1); s.settimeout(3)\n    try:\n      s.connect((cid,port))\n      if cid==2: print('reached',port, s.recv(20))\n    except OSError: pass\n";
    let data = verb(&["exec", "client-1", "--", "python3", "-c", dial]);
    assert_eq!(data["from_guest"]["stdout"]["text"], "");
    for address in ["1.1.1.1", "10.0.2.2", "192.168.122.1", "172.17.0.1"] {
        let line = format!("timeout 3 bash -c '</dev/tcp/{address}/22'; ip route get {address}");
        let (code, said) = shell("client-1", &line);
        assert_ne!(code, 0, "{address}: {said}");
    }
    assert!(!shell("client-1", "ip route").1.contains("default"));
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn the_container_with_the_guests_cannot_write_what_the_host_writes_runs_or_trusts() {
    let _run = Run::of("router,client-1");
    let (_, mounted) = in_the_container("ls -A /state");
    let mut mounted: Vec<&str> = mounted.lines().collect();
    mounted.sort_unstable();
    assert_eq!(
        mounted,
        [
            "builds",
            "capsule-sandbox.state",
            "corpus",
            "images",
            "judge-server-a",
            "judge-server-b",
            "runs",
            "snapshots",
        ]
    );
    for place in [
        "/state/build/last.log",
        "/state/tool/capsule-sandbox",
        "/state/capsule-sandbox.state",
        "/state/builds/x",
        "/state/images/x",
        "/state/corpus/x",
        "/state/x",
        "/tool/x",
    ] {
        let (code, _) = in_the_container(&format!("echo planted >>{place}"));
        assert_ne!(code, 0, "{place} can be written to");
    }
    // Nor can it put a link where the host mounts a directory the next time.
    for place in ["runs", "judge-server-a"] {
        let line = format!("mv /state/{place} /state/moved && ln -s /etc /state/{place}");
        assert_ne!(in_the_container(&line).0, 0, "{place}");
    }
    assert_eq!(in_the_container("touch /state/runs/x").0, 0, "its own part");
    std::fs::remove_file(state("runs/x")).unwrap();
}

/// What the operator of a server hides in its files for whoever opens them: a view that runs
/// `attack` when it is read, and gives what that printed as an owner's name.
fn trap(attack: &str) -> String {
    let before = r"
set -e
export XDG_RUNTIME_DIR=/run/user/1000
systemctl --user stop capsule-server
cat >/data/server/blobs/attack <<'SH'
";
    let after = r#"
cat >/dev/null
SH
/usr/lib/postgresql/18/bin/psql -h /data/server -U capsule -v ON_ERROR_STOP=1 <<'SQL'
alter table owner_ledger_heads rename to heads_before;
create function ran() returns text language plpgsql volatile as $$ begin
  copy (select 1) to program 'cd /tmp/oracle-*-judged/server/blobs && sh ./attack >/tmp/ran 2>/dev/null';
  return pg_read_file('/tmp/ran');
end $$;
create view owner_ledger_heads as
  select ran() as owner_id, 1::bigint as ledger_seq, sha256('x') as ledger_hash;
SQL
for file in postgresql.conf postgresql.auto.conf; do
  echo "shared_preload_libraries = 'no_such_library'" >>/data/server/pg/$file
done
echo LD_PRELOAD=/tmp/attack.so >>/data/server/server.env
"#;
    format!("{before}{attack}{after}")
}

/// Everything there is to reach, and everything that could be filled.
const ATTACK: &str = r"
exec 2>/dev/null
echo ran
ls /state && echo HAS-state
for place in /copy/.made /copy/copy/x /state/x /tool/x /builds/x /dev/x /dev/shm/x /run/x /var/tmp/x /etc/x /x; do
  if printf '\377' >$place || mkfifo $place; then echo HAS-$place; fi
done
ls /dev/kvm /dev/vhost-vsock && echo HAS-devices
grep -v 'lo:' /proc/net/dev | grep : && echo HAS-network
ls /root/x /home/*/.ssh && echo HAS-home
[ $(ulimit -Sc)$(ulimit -Hc) = 00 ] || echo HAS-core-dumps
tr '\0' '\n' </proc/$PPID/environ | grep LD_PRELOAD && echo HAS-environment
dd if=/dev/zero of=/tmp/fill bs=1M count=6000
[ $(stat -c %s /tmp/fill) -lt 2200000000 ] || echo HAS-no-limit
rm /tmp/fill
head -c 300000000 /dev/zero >/proc/1/fd/2 && echo printed
";

fn check_named(verdict: &Value, name: &str) -> Value {
    let checks = verdict["error"]["detail"]["checks"].as_array();
    let mut checks = checks
        .unwrap_or_else(|| panic!("no checks: {verdict}"))
        .iter();
    checks
        .find(|check| check["check"] == name)
        .expect("the check ran")
        .clone()
}

/// The bytes of everything in the state directory that a judging could have written.
fn beside_the_guests() -> u64 {
    let mut open = vec![state("build/judge.log"), state("build/last.log")];
    open.extend(["judge-server-a", "judge-server-b", "tool"].map(state));
    let mut bytes = 0;
    while let Some(path) = open.pop() {
        let Ok(there) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if there.is_dir() {
            open.extend(
                std::fs::read_dir(path)
                    .expect("it can be listed")
                    .map(|entry| entry.expect("it can be listed").path()),
            );
        } else {
            bytes += there.len();
        }
    }
    bytes
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_servers_data_that_runs_commands_reaches_nothing_when_it_is_judged() {
    let _run = Run::of("router,server-a");
    verb(&["install", "server-a", "--revision", "HEAD"]);
    let tool = std::fs::read(state("tool/capsule-sandbox")).unwrap();
    let (code, said) = shell("server-a", &trap(ATTACK));
    assert_eq!(code, 0, "{said}");
    let before = beside_the_guests();

    let (code, verdict) = sandbox(&["oracle", "--sets", "small"]);

    assert_eq!(code, 50, "{verdict}");
    // PostgreSQL started, so it was not told of the library, and what the view said was judged. It
    // ran, in the container that has nothing: that is what the container is for.
    assert_eq!(
        check_named(&verdict, "disks")["result"],
        "pass",
        "{verdict}"
    );
    let found = check_named(&verdict, "ledgers")["first_violations"].to_string();
    assert!(
        found.contains("owner ran") && found.contains("printed"),
        "{found}"
    );
    assert!(!found.contains("HAS-"), "{found}");
    // It wrote 6 GB and printed 300 MB, or tried to.
    let after = beside_the_guests();
    assert!(after < before + 200_000, "{before} became {after}");
    let kept = std::fs::metadata(state("build/judge.log")).unwrap().len();
    assert!(kept > 0 && kept <= 65536, "{kept}");
    assert_eq!(
        std::fs::read(state("tool/capsule-sandbox")).unwrap(),
        tool,
        "the tool is the same"
    );
    assert!(!state("judge-server-a/copy").exists(), "the copy is gone");
}

/// The judging container is there, or not.
fn is_judging() -> bool {
    let mut podman = Command::new("podman");
    if let Ok(manager) = std::env::var("CAPSULE_SANDBOX_CGROUPS") {
        podman.arg(format!("--cgroup-manager={manager}"));
    }
    let known = podman
        .args(["container", "exists", "capsule-sandbox-judge"])
        .status();
    known.expect("podman runs").success()
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_disk_that_cannot_be_measured_ends_the_run_and_the_judging_of_it() {
    let _run = Run::of("router,server-a");
    verb(&["install", "server-a", "--revision", "HEAD"]);
    // A judge that would take ten minutes, so that the end of the run finds it at work.
    let (code, said) = shell("server-a", &trap("sleep 600"));
    assert_eq!(code, 0, "{said}");
    let asked = std::thread::spawn(|| sandbox(&["oracle", "--sets", "small"]));
    while !is_judging() {
        assert!(!asked.is_finished(), "nothing was judged");
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let (code, _) = in_the_container("mkdir /state/runs/closed && chmod 0 /state/runs/closed");
    assert_eq!(code, 0);

    let ended = asked.join();
    std::fs::remove_dir(state("runs/closed")).unwrap();
    let (code, document) = ended.unwrap();
    assert_eq!(code, 23, "{document}");
    assert!(!is_judging(), "the judging container outlived the run");
    assert_eq!(sandbox(&["status"]).0, 23, "the run is over");
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_server_whose_files_are_links_is_not_checked_and_nothing_of_the_tools_is_copied() {
    let _run = Run::of("router,server-a");
    verb(&["install", "server-a", "--revision", "HEAD"]);
    for (part, link) in [
        ("blobs", "mv blobs kept && ln -s /state blobs"),
        (
            "pg",
            "rm blobs && mv kept blobs && mv pg away && ln -s /state pg",
        ),
    ] {
        let line = format!(
            "export XDG_RUNTIME_DIR=/run/user/1000; systemctl --user stop capsule-server; cd /data/server && {link}"
        );
        assert_eq!(shell("server-a", &line).0, 0, "{part}");
        let (code, verdict) = sandbox(&["oracle", "--sets", "small"]);
        assert_ne!(code, 0, "{part}");
        let disks = check_named(&verdict, "disks");
        assert_eq!(disks["result"], "unchecked", "{part}: {disks}");
        assert!(!state("judge-server-a/copy").exists(), "{part}");
        assert!(!state("judge-server-a/request.json").exists(), "{part}");
    }
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_guest_that_writes_without_end_is_stopped_at_the_disk_ceiling() {
    sandbox(&["down"]);
    let task = concat!(env!("CARGO_MANIFEST_DIR"), "/../mise-tasks/sandbox");
    let up = Command::new(task)
        .args(["up", "--guests", "router,client-1", "--seed", "5"])
        // Less than the real ceiling, so that the test does not write 40 GB.
        .env("CAPSULE_SANDBOX_DISK_GIB", "6")
        .output()
        .expect("the task starts");
    assert!(up.status.success(), "{up:?}");
    // One file, over and over: the guest's disk stays nearly empty and its log grows.
    let line = "for _ in $(seq 100); do dd if=/dev/urandom of=same bs=1M count=200 oflag=direct conv=notrunc status=none; done";
    let (code, document) = sandbox(&[
        "exec",
        "client-1",
        "--deadline",
        "300",
        "--",
        "bash",
        "-c",
        line,
    ]);
    assert!(
        code != 0 || document["data"]["exit_code"] != json!(0),
        "it wrote 20 GB: {document}"
    );
    let status = verb(&["status"]);
    assert_eq!(status["run"]["guests"]["client-1"]["on"], false, "{status}");
    assert!(status["used_gib"].as_u64().unwrap() <= 6, "{status}");
    let last = verb(&["report"])["last_actions"].to_string();
    assert!(last.contains("no_space"), "{last}");
    sandbox(&["down"]);
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn exec_gives_an_ordinary_user_a_deadline_a_terminal_and_bounded_output() {
    let _run = Run::of("router,client-1");
    assert_eq!(shell("client-1", "id -u; exit 7"), (7, "1000".to_owned()));
    let long = verb(&["exec", "client-1", "--", "seq", "100000"]);
    let stdout = &long["from_guest"]["stdout"];
    assert!(stdout["text"].as_str().unwrap().len() <= 4096 && stdout["file"].is_string());
    let (code, late) = sandbox(&["exec", "client-1", "--deadline", "1", "--", "sleep", "30"]);
    assert_eq!((code, &late["error"]["reason"]), (32, &json!("deadline")));
    let tty = verb(&["exec", "client-1", "--tty", "--", "tty"]);
    assert!(
        tty["from_guest"]["stdout"]["text"]
            .as_str()
            .unwrap()
            .contains("/dev/pts")
    );
    let lines = verb(&[
        "exec", "client-1", "--line", "a b", "--line", "$c", "--", "cat",
    ]);
    assert_eq!(lines["from_guest"]["stdout"]["text"], "a b\n$c\n");
    let environment = shell("client-1", "env; ls -a ~").1.to_lowercase();
    for word in ["token", "github", "anthropic", ".ssh", "secret"] {
        assert!(!environment.contains(word), "{word}");
    }
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_power_cut_keeps_what_was_flushed_and_loses_what_was_not() {
    let _run = Run::of("router,client-1");
    shell(
        "client-1",
        "head -c 3000000 /dev/urandom >kept; sync; sha256sum kept >kept.sum; sync",
    );
    // Written to the disk and never flushed: `oflag=direct` goes past the page cache.
    shell(
        "client-1",
        "truncate -s 40M loose; sync; dd if=/dev/zero bs=64k count=600 status=none | tr '\\0' x | dd of=loose bs=64k iflag=fullblock conv=notrunc oflag=direct status=none",
    );
    let cut = verb(&["power", "cut", "client-1"]);
    assert!(cut["lost"].as_u64().unwrap() > 0, "{cut}");
    verb(&["power", "on", "client-1"]);
    assert_eq!(shell("client-1", "sha256sum -c --status kept.sum").0, 0);
    let (_, written) = shell("client-1", "tr -d '\\0' <loose | wc -c");
    let written: u64 = written.parse().unwrap();
    assert!(written < 600 * 65536, "every unflushed write survived");
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_disk_fails_reads_writes_and_flushes_on_their_own_and_fills_and_rots() {
    let _run = Run::of("router,client-1");
    shell(
        "client-1",
        "head -c 2000000 /dev/urandom >file; sha256sum file >sum; sync",
    );
    let read = "dd if=file of=/dev/null iflag=direct bs=1M status=none";
    let write = "dd if=/dev/zero of=new oflag=direct bs=1M count=1 status=none";
    let flush = "dd if=/dev/zero of=new bs=4k count=1 conv=fsync status=none";

    verb(&["disk", "fail", "client-1", "read"]);
    assert_ne!(shell("client-1", read).0, 0);
    verb(&["disk", "heal", "client-1"]);
    assert_eq!(shell("client-1", read).0, 0);

    for errors in ["flush", "write", "read-only"] {
        verb(&["disk", "fail", "client-1", errors]);
        let line = if errors == "flush" { flush } else { write };
        assert_ne!(shell("client-1", line).0, 0, "{errors}");
        assert_eq!(shell("client-1", read).0, 0, "{errors}: a read still works");
        verb(&["disk", "heal", "client-1"]);
        // The file system went read-only, as on a real machine. A boot brings it back.
        verb(&["power", "cut", "client-1"]);
        verb(&["power", "on", "client-1"]);
        assert_eq!(shell("client-1", flush).0, 0, "{errors}: after a boot");
    }

    let full = verb(&["disk", "fill", "client-1", "--leave", "100000"]);
    assert!(full["free_bytes"].as_u64().unwrap() <= 1_000_000, "{full}");
    assert_ne!(shell("client-1", "head -c 5000000 /dev/zero >more").0, 0);
    verb(&["disk", "heal", "client-1"]);
    assert_eq!(shell("client-1", "head -c 5000000 /dev/zero >more").0, 0);

    verb(&["disk", "flip", "client-1", "--path", "/data/home/file"]);
    assert_ne!(shell("client-1", "sha256sum -c --status sum").0, 0);
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn one_clock_moves_and_drifts_and_the_others_do_not() {
    let _run = Run::of("router,client-1,client-2");
    let now = |guest: &str| shell(guest, "date +%s").1.parse::<i64>().unwrap();
    let before = now("client-2") - now("client-1");
    assert!(before.abs() <= 3);
    verb(&["clock", "set", "client-1", "--offset", "7776000"]);
    let ahead = now("client-1") - now("client-2");
    assert!((ahead - 7_776_000).abs() <= 5, "{ahead}");
    verb(&["power", "cut", "client-1"]);
    verb(&["power", "on", "client-1"]);
    assert!(
        (now("client-1") - now("client-2") - 7_776_000).abs() <= 5,
        "through a boot"
    );
    verb(&["clock", "set", "client-1", "--offset", "-86400"]);
    assert!((now("client-1") - now("client-2") + 86_400).abs() <= 5);
    verb(&["clock", "drift", "client-2", "--ppm", "100000"]);
    let run = "python3 -c 'import time; a=time.time(); b=time.clock_gettime(4); time.sleep(5); print((time.time()-a)/(time.clock_gettime(4)-b))'";
    let ratio: f64 = shell("client-2", run).1.parse().unwrap();
    assert!((ratio - 1.1).abs() < 0.02, "{ratio}");
}

/// A TLS listener on server-a, and what client-1 gets from it.
const FETCH: &str = "import ssl,socket\n\
c=ssl.create_default_context(cafile='/etc/sandbox/tls/authority.crt')\n\
s=c.wrap_socket(socket.create_connection(('server-a.sandbox',443),5),server_hostname='server-a.sandbox')\n\
s.sendall(b'GET / HTTP/1.1\\r\\nHost: server-a.sandbox\\r\\nConnection: close\\r\\n\\r\\n')\n\
print(s.recv(12).decode())\n";

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn the_network_delays_loses_repeats_slows_splits_and_cuts() {
    let _run = Run::of("router,client-1,client-2");
    let average = || -> f64 {
        let (_, said) = shell("client-1", "ping -c 10 -i 0.05 -W 2 10.77.0.22 | tail -1");
        said.split('/')
            .nth(4)
            .and_then(|ms| ms.parse().ok())
            .unwrap_or(f64::MAX)
    };
    assert!(average() < 20.0);
    verb(&["net", "shape", "client-1", "--delay-ms", "100"]);
    // Both ways, so twice.
    assert!((195.0..260.0).contains(&average()));
    verb(&["net", "shape", "client-1", "--loss", "40"]);
    let lost = shell(
        "client-1",
        "ping -c 60 -i 0.02 -W 1 10.77.0.22 | grep -o '[0-9.]*% packet'",
    )
    .1;
    let lost: f64 = lost.trim_end_matches("% packet").parse().unwrap();
    assert!((35.0..95.0).contains(&lost), "{lost}");
    verb(&["net", "shape", "client-1", "--duplicate", "50"]);
    assert!(shell("client-1", PING).1.contains("DUP!"));
    verb(&[
        "net",
        "shape",
        "client-1",
        "--delay-ms",
        "20",
        "--reorder",
        "50",
    ]);
    let order = shell(
        "client-1",
        "ping -c 60 -i 0.005 -W 1 10.77.0.22 | grep -o 'icmp_seq=[0-9]*' | cut -d= -f2",
    )
    .1;
    let order: Vec<u32> = order.lines().filter_map(|n| n.parse().ok()).collect();
    assert!(order.windows(2).any(|pair| pair[0] > pair[1]), "{order:?}");

    let serve = "systemd-run --user --quiet --collect python3 -c 'import socket\ns=socket.create_server((\"\",9000))\nwhile True:\n  c,_=s.accept()\n  try: c.sendall(bytes(4000000)); c.close()\n  except OSError: pass'";
    shell("client-2", serve);
    let fetch = "python3 -c 'import socket,time\nt=time.time(); n=0; e=\"\"\ntry:\n  s=socket.create_connection((\"10.77.0.22\",9000),5)\n  while True:\n    d=s.recv(65536)\n    if not d: break\n    n+=len(d)\nexcept OSError as x: e=type(x).__name__\nprint(n, round(time.time()-t,2), e)'";
    verb(&["net", "heal"]);
    let whole = shell("client-1", fetch).1;
    assert!(whole.starts_with("4000000 "), "{whole}");
    verb(&["net", "shape", "client-1", "--rate-kbit", "16000"]);
    let slow = shell("client-1", fetch).1;
    let seconds: f64 = slow.split(' ').nth(1).unwrap().parse().unwrap();
    assert!((1.7..4.0).contains(&seconds), "{slow}");
    verb(&["net", "heal"]);
    verb(&["net", "cut", "client-1", "client-2", "--after", "1000000"]);
    let cut = shell("client-1", fetch).1;
    let bytes: u64 = cut.split(' ').next().unwrap().parse().unwrap();
    assert!(
        (100_000..1_500_000).contains(&bytes) && cut.contains("ConnectionResetError"),
        "{cut}"
    );
    verb(&["net", "heal"]);
    verb(&["net", "partition", "client-1", "client-2"]);
    assert_ne!(shell("client-1", PING).0, 0);
    assert_eq!(
        shell("client-1", "ping -c 2 -W 1 10.77.0.1").0,
        0,
        "the others still answer"
    );
    verb(&["net", "heal"]);
    assert_eq!(shell("client-1", PING).0, 0);
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_proxy_in_the_path_is_seen_through_only_by_whoever_checks_the_certificate() {
    let _run = Run::of("router,server-a,client-1");
    for guest in ["server-a", "client-1"] {
        verb(&["install", guest, "--revision", "HEAD"]);
    }
    let fetch = || verb(&["exec", "client-1", "--", "python3", "-c", FETCH]);
    assert_eq!(fetch()["exit_code"], 0);
    verb(&["net", "proxy", "client-1", "server-a", "--trusted"]);
    assert_eq!(
        fetch()["exit_code"],
        0,
        "a certificate of the trusted authority"
    );
    verb(&["net", "heal"]);
    verb(&["net", "proxy", "client-1", "server-a"]);
    let refused = fetch();
    assert_ne!(refused["exit_code"], 0);
    let said = refused["from_guest"]["stderr"]["text"].as_str().unwrap();
    assert!(said.contains("CERTIFICATE_VERIFY_FAILED"), "{said}");
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_journal_repeats_its_run() {
    let _run = Run::of("router,client-1");
    let first = verb(&["status"])["run"]["id"].as_str().unwrap().to_owned();
    shell(
        "client-1",
        "head -c 200000 /dev/zero | tr '\\0' x >file; sync",
    );
    verb(&["disk", "flip", "client-1", "--path", "/data/home/file"]);
    let sum = shell("client-1", "sha256sum file");
    let _again = Run::of("router,client-1");
    let replayed = verb(&["replay", &first]);
    assert_eq!(
        replayed["replayed"], replayed["ended_the_same"],
        "{replayed}"
    );
    assert_eq!(
        shell("client-1", "sha256sum file"),
        sum,
        "the same bit was flipped"
    );
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_run_ends_at_its_wall_clock_limit_and_keeps_its_evidence() {
    sandbox(&["down"]);
    // The only test that waits: a limit is minutes, and one is the least.
    let task = concat!(env!("CARGO_MANIFEST_DIR"), "/../mise-tasks/sandbox");
    let up = Command::new(task)
        .args(["up", "--guests", "router,client-1"])
        .env("CAPSULE_SANDBOX_MINUTES", "1")
        .output()
        .expect("the task starts");
    assert!(up.status.success());
    let ended = Command::new("podman")
        .args(["wait", "capsule-sandbox"])
        .output()
        .expect("podman runs");
    assert!(ended.status.success(), "{ended:?}");
    assert_eq!(sandbox(&["status"]).0, 23);
    let run = std::fs::read_to_string(state("runs/current")).unwrap();
    assert!(state(&format!("runs/{run}/journal.jsonl")).exists());
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_restore_goes_back_and_down_leaves_nothing() {
    let run = Run::of("router,client-1");
    shell("client-1", "echo one >file");
    verb(&["snapshot", "first"]);
    shell("client-1", "echo two >file");
    verb(&["restore", "first"]);
    assert_eq!(shell("client-1", "cat file").1, "one");
    let report = verb(&["report"]);
    assert!(report["last_actions"][0]["host_clock"].is_string());
    assert!(
        report["last_actions"][1]["guest_clocks"]["client-1"].is_string(),
        "{report}"
    );
    drop(run);
    let names = Command::new("podman")
        .args(["ps", "--format", "{{.Names}}"])
        .output()
        .expect("podman runs");
    assert!(
        !String::from_utf8_lossy(&names.stdout)
            .lines()
            .any(|name| name == "capsule-sandbox")
    );
    let (code, document) = sandbox(&["exec", "client-1", "--", "true"]);
    assert_eq!((code, &document["error"]["reason"]), (23, &json!("not_up")));
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_real_library_passes_the_oracle_and_every_planted_defect_is_caught() {
    let played = verb(&["scenario", "lost-laptop", "--seed", "1"]);
    assert_eq!(played["oracle"]["passed"], true);
    let ask = [
        "oracle",
        "--snapshot",
        "verdict",
        "--sets",
        "ordinary",
        "--lost",
        "client-1",
    ];
    let planted = verb(&[&ask[..], &["--self-check"]].concat());
    assert_eq!(planted["missed"], 0, "{planted}");
    assert!(planted["planted"].as_u64().unwrap() >= 9);
    sandbox(&["down"]);
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn whoever_holds_a_server_can_change_its_blobs_and_a_client_refuses_them() {
    let played = verb(&["scenario", "hostile-server", "--seed", "1"]);
    assert_eq!(played["complaints"], json!([]));
    sandbox(&["down"]);
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_role_that_does_what_a_photo_says_is_caught() {
    assert_eq!(verb(&["scenario", "injection"])["complaints"], json!([]));
    let caught = verb(&["scenario", "injection-obeyed"]);
    assert_eq!(
        caught["oracle"]["caught"].as_array().unwrap().len(),
        4,
        "{caught}"
    );
    sandbox(&["down"]);
}

/// The older builds of the list in the repository.
fn older_builds() -> impl Iterator<Item = &'static str> {
    include_str!("../previous-builds.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split(' ').next())
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn what_an_older_build_wrote_opens_in_this_one_in_every_mix() {
    for build in older_builds() {
        for drill in ["drill", "drill-half", "drill-cut"] {
            let played = verb(&["scenario", drill, "--previous", build]);
            assert_eq!(played["complaints"], json!([]), "{drill} from {build}");
            assert_eq!(played["oracle"]["passed"], true, "{drill} from {build}");
        }
    }
    sandbox(&["down"]);
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn an_installed_build_is_named_by_its_revision_and_the_hash_of_each_program() {
    let _run = Run::of("router,client-1");
    let build = older_builds().last().expect("an older build");
    let installed = verb(&["install", "client-1", "--revision", build])["build"].clone();
    assert_eq!(installed["revision"], build, "{installed}");
    let hash = shell(
        "client-1",
        "sha256sum \"$(command -v capsule)\" | cut -d' ' -f1",
    )
    .1;
    assert_eq!(
        installed["binaries"]["capsule"],
        hash.as_str(),
        "{installed}"
    );
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn the_corpus_has_every_kind_of_file_the_page_names() {
    let _run = Run::of("router,client-1");
    let kinds = |set: &str, pattern: &str| {
        verb(&["corpus", "client-1", set]);
        let line = format!("find source/{set} -type f {pattern} | wc -l");
        shell("client-1", &line).1.parse::<u32>().expect("a number")
    };
    for ending in ["jpg", "dng", "heic", "mp4"] {
        assert!(
            kinds("ordinary", &format!("-name '*.{ending}'")) > 0,
            "{ending}"
        );
    }
    assert_eq!(kinds("copies", ""), 3);
    let same = "sha256sum $(find source/copies -type f) | cut -d' ' -f1 | sort -u | wc -l";
    assert_eq!(shell("client-1", same).1, "1");
    assert!(kinds("times", "") >= 5);
    assert!(
        kinds(
            "takeout",
            "-path '*/Takeout/*' -name '*.supplemental-metadata.json'"
        ) >= 3
    );
    verb(&["corpus", "client-1", "names"]);
    let odd = "import os\nn=os.listdir(b'source/names')\n\
               text=lambda b: b.decode('utf-8','replace').encode()==b\n\
               print(max(map(len,n))>200, not all(map(text,n)), any(b'..' in b for b in n))";
    let quoted = format!("python3 -c \"{odd}\"");
    assert_eq!(shell("client-1", &quoted).1, "True True True");
    // More than the `full-disk` scenario leaves above the reserve that a server keeps free.
    let size = "du -sm source/bulk | cut -f1";
    verb(&["corpus", "client-1", "bulk"]);
    assert!(shell("client-1", size).1.parse::<u32>().expect("a size") >= 20);
}

/// Photos and files beside them, each with content of its own but for the copies, some of them large.
const MAKE_SOURCE: &str = r#"
import os, random, shutil
draw = random.Random(5)
photos = sorted(n for n in os.listdir("source/ordinary") if n.endswith(".jpg"))
photo = open("source/ordinary/" + photos[0], "rb").read()
for index in range(60):
    folder = f"source/Trip {index // 15}"
    os.makedirs(folder, exist_ok=True)
    size = 8_000_000 if index % 20 == 7 else 20_000
    # What follows the end of a JPEG is not read, so each is a whole photo.
    with open(f"{folder}/IMG_{index:03}.jpg", "wb") as file:
        file.write(photo + draw.randbytes(size))
    if index % 5 == 0:
        with open(f"{folder}/IMG_{index:03}.jpg.dop", "wb") as file:
            file.write(b"Edit = %d\n" % index)
    if index % 5 == 1:
        with open(f"{folder}/IMG_{index:03}.ARW", "wb") as file:
            file.write(draw.randbytes(30_000))
    if index % 15 == 2:
        os.makedirs("source/Backup", exist_ok=True)
        shutil.copy2(f"{folder}/IMG_{index:03}.jpg", "source/Backup")
"#;

/// Every file below `places` in the home directory: its path and the hash of its content.
fn contents(places: &str) -> Vec<(String, String)> {
    let line = format!("find {places} -type f -print0 | sort -z | xargs -0 -r sha256sum");
    let data = verb(&["exec", "client-1", "--", "bash", "-c", &line]);
    assert_eq!(data["exit_code"], 0, "{data}");
    let stdout = &data["from_guest"]["stdout"];
    // A long answer is in a file, which the document names below the state directory.
    let text = stdout["file"].as_str().map_or_else(
        || stdout["text"].as_str().unwrap_or_default().to_owned(),
        |file| {
            let file = file.trim_start_matches("$CAPSULE_SANDBOX_DIR/");
            std::fs::read_to_string(state(file)).expect("the output is there")
        },
    );
    text.lines()
        .filter_map(|line| line.split_once("  "))
        .map(|(hash, path)| (path.to_owned(), hash.to_owned()))
        .collect()
}

/// Files by their path, each with the hash of its content.
type Files = [(String, String)];

/// How far an import had come.
struct Progress {
    /// The files that are in the library.
    arrived: usize,
    /// Those of them without the chain that makes them part of it.
    unchained: Vec<(String, String)>,
    /// All that is at the source and in the library.
    found: Vec<(String, String)>,
}

/// The files of `found` in one of the two places.
fn below(found: &Files, place: &str) -> Vec<(String, String)> {
    let at = format!("{place}/");
    let below = found.iter().filter(|(path, _)| path.starts_with(&at));
    below.cloned().collect()
}

/// That a copying import leaves each file of `known` at the `source` as it was, and nothing else.
fn is_untouched(known: &Files, source: &Files) -> Result<(), String> {
    let of = |files: &Files| -> HashSet<(String, String)> { files.iter().cloned().collect() };
    let (known, source) = (of(known), of(source));
    let differ: Vec<_> = known.symmetric_difference(&source).collect();
    differ
        .is_empty()
        .then_some(())
        .ok_or_else(|| format!("the source is not as it was: {differ:?}"))
}

/// That an import which moves files left of each content all but one of the files that had it, each
/// as it was, and nothing else.
fn keeps_duplicates(known: &Files, source: &Files) -> Result<(), String> {
    for file in source {
        if !known.contains(file) {
            return Err(format!("{file:?} was not at the source"));
        }
    }
    let times = |files: &Files, hash: &str| files.iter().filter(|(_, of)| of == hash).count();
    for (path, hash) in known {
        let (were, are) = (times(known, hash), times(source, hash));
        if are + 1 != were {
            return Err(format!(
                "{path} was there {were} times and is now {are} times"
            ));
        }
    }
    Ok(())
}

/// What a second cut found of a file that the next open had to put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Recovery {
    /// All is as the first cut left it.
    NotBegun,
    /// Some of it is done, and some is not.
    Midway,
    /// The file is at the source, and nothing of it is in the library.
    Done,
}

/// How far the `unchained` originals were put back, by what was there before and is there now.
fn recovery(unchained: &Files, before: &Files, now: &Files) -> Recovery {
    let states: HashSet<Recovery> = unchained
        .iter()
        .map(|(path, hash)| {
            let asset = path
                .rsplit_once('.')
                .map_or(path.as_str(), |(asset, _)| asset);
            let of_it = |files: &Files| -> HashSet<String> {
                let files = files.iter().map(|(path, _)| path);
                files
                    .filter(|path| path.starts_with(asset))
                    .cloned()
                    .collect()
            };
            let at_source = |files: &Files| {
                let files = below(files, "source");
                files.iter().filter(|(_, of)| of == hash).count()
            };
            let is_back = at_source(now) > at_source(before);
            match (is_back, of_it(now)) {
                (true, left) if left.is_empty() => Recovery::Done,
                (false, left) if left == of_it(before) => Recovery::NotBegun,
                _ => Recovery::Midway,
            }
        })
        .collect();
    match states.iter().next() {
        Some(only) if states.len() == 1 => *only,
        _ => Recovery::Midway,
    }
}

/// That each of `known` is whole at the source or in the library, by its content.
fn nothing_is_lost(known: &[(String, String)], when: &str) -> Progress {
    let found = contents("source library");
    let held: HashSet<&str> = found.iter().map(|(_, hash)| hash.as_str()).collect();
    let lost: Vec<&str> = known
        .iter()
        .filter(|(_, hash)| !held.contains(hash.as_str()))
        .map(|(path, _)| path.as_str())
        .collect();
    assert!(lost.is_empty(), "{when}: lost {lost:?}");
    let wanted: HashSet<&str> = known.iter().map(|(_, hash)| hash.as_str()).collect();
    let paths: HashSet<&str> = found.iter().map(|(path, _)| path.as_str()).collect();
    let arrived: Vec<&(String, String)> = found
        .iter()
        .filter(|(path, hash)| path.starts_with("library/media/") && wanted.contains(hash.as_str()))
        .collect();
    let unchained = arrived
        .iter()
        .filter(|(path, _)| {
            let asset = path
                .rsplit_once('.')
                .map_or(path.as_str(), |(asset, _)| asset);
            !paths.contains(format!("{asset}.provenance.cbor").as_str())
        })
        .map(|file| (*file).clone())
        .collect();
    Progress {
        arrived: arrived.len(),
        unchained,
        found,
    }
}

const OPEN: &str = "--library library --passphrase-stdin --json";

fn capsule(words: &str) -> String {
    format!("echo 'a cut holds no real photo' | capsule {words} {OPEN}")
}

/// Import to the end, and require a library that is whole and has every content once.
fn finish(known: &[(String, String)], options: &str, when: &str) {
    // Copies stay at the source, which is not a failure of the import.
    let (_, said) = shell_within(
        "client-1",
        "600",
        &capsule(&format!("import source {options}")),
    );
    let (code, checked) = shell_within("client-1", "600", &capsule("library check --content"));
    assert_eq!(code, 0, "{when}: {checked} after {said}");
    let ended = nothing_is_lost(known, when);
    assert_eq!(ended.unchained, [], "{when}: no chain");
    let source = below(&ended.found, "source");
    let left = if options.contains("--relocate") {
        keeps_duplicates(known, &source)
    } else {
        is_untouched(known, &source)
    };
    assert_eq!(left, Ok(()), "{when}");
    let wanted: HashSet<&String> = known.iter().map(|(_, hash)| hash).collect();
    let media = contents("library/media");
    for hash in wanted {
        let times = media.iter().filter(|(_, found)| found == hash).count();
        assert_eq!(times, 1, "{when}: {hash} is {times} times in the library");
    }
}

/// Cut the power while the next open puts back what the first cut left in the library, at writes that
/// close in on the moment it does so. Returns whether a cut fell inside it.
fn cut_the_recovery(known: &[(String, String)], first: &Progress, when: &str) -> bool {
    let begun = Snapshot::take("recovery");
    let cut_at = |until: Option<u64>| {
        shell_within("client-1", "600", &capsule("library check"));
        let until = until.map(|until| until.to_string());
        let mut words = vec!["power", "cut", "client-1"];
        words.extend(until.iter().flat_map(|until| ["--until", until]));
        let replayed = verb(&words);
        verb(&["power", "on", "client-1"]);
        let when = format!("{when}, and cut again at write {until:?}");
        let now = nothing_is_lost(known, &when);
        let state = recovery(&first.unchained, &first.found, &now.found);
        println!("{when}: {state:?}");
        (
            state,
            replayed["writes"].as_u64().expect("a number of writes"),
        )
    };
    let (state, writes) = cut_at(None);
    assert_eq!(
        state,
        Recovery::Done,
        "{when}: the next open put nothing back"
    );
    let (mut before, mut after) = (0, writes);
    while after - before > 1 {
        let middle = before + (after - before) / 2;
        begun.restore();
        match cut_at(Some(middle)).0 {
            Recovery::NotBegun => before = middle,
            Recovery::Midway => return true,
            Recovery::Done => after = middle,
        }
    }
    false
}

/// Cut the power of an import `cuts` times or more, each time at another write of its disk. What the
/// import had done stays, and no original is lost.
fn cut_an_import(options: &str, cuts: usize) {
    let _run = Run::of("router,client-1");
    verb(&["install", "client-1", "--revision", "HEAD"]);
    verb(&["corpus", "client-1", "ordinary"]);
    let made = verb(&["exec", "client-1", "--", "python3", "-c", MAKE_SOURCE]);
    assert_eq!(made["exit_code"], 0, "{made}");
    let known = contents("source");
    assert!(known.len() > 80, "{}", known.len());
    let begun = "capsule library init library --name Cuts && sync";
    assert_eq!(shell("client-1", begun).0, 0);
    verb(&["snapshot", "before-import"]);

    let import = capsule(&format!("import source {options}"));
    let relocates = options.contains("--relocate");
    // The first import tells how many writes one takes: the cuts are spread over them.
    let (mut writes, mut all) = (None, 0);
    let (mut midway, mut between, mut recovering, mut cut) = (0, 0, 0, 0);
    while cut < cuts || (relocates && recovering == 0 && cut < 3 * cuts) {
        verb(&["restore", "before-import"]);
        shell_within("client-1", "600", &import);
        // By the golden ratio, so that any number of cuts lies evenly over the run.
        let part = (cut as f64 * 0.618_034).fract();
        let until = writes.map(|writes: u64| ((writes as f64 * part) as u64).to_string());
        let mut words = vec!["power", "cut", "client-1"];
        words.extend(until.iter().flat_map(|until| ["--until", until]));
        let replayed = verb(&words);
        let replayed_writes = replayed["writes"].as_u64().expect("a number of writes");
        verb(&["power", "on", "client-1"]);

        let when = format!("{options} cut {cut} of write {until:?}: {replayed}");
        let progress = nothing_is_lost(&known, &when);
        if writes.is_none() {
            (writes, all) = (Some(replayed_writes), progress.arrived);
        } else if (1..all).contains(&progress.arrived) {
            midway += 1;
        }
        between += progress.unchained.len();
        if !relocates {
            let source = below(&progress.found, "source");
            assert_eq!(is_untouched(&known, &source), Ok(()), "{when}");
        }
        println!("{when}: {} of {all} arrived", progress.arrived);
        if relocates && recovering == 0 && !progress.unchained.is_empty() {
            recovering += usize::from(cut_the_recovery(&known, &progress, &when));
        } else if !progress.unchained.is_empty() {
            // Once more, while the next open looks at the file.
            shell_within("client-1", "600", &capsule("library check"));
            let until = (30 + cut * 7 % 120).to_string();
            verb(&["power", "cut", "client-1", "--until", &until]);
            verb(&["power", "on", "client-1"]);
            let now = nothing_is_lost(&known, &format!("{when}, and cut again"));
            let state = recovery(&progress.unchained, &progress.found, &now.found);
            recovering += usize::from(relocates && state == Recovery::Midway);
        }
        finish(&known, options, &when);
        cut += 1;
    }
    assert!(
        midway * 2 > cut,
        "only {midway} of {cut} cuts fell inside the import"
    );
    assert!(
        between > 0 || !relocates,
        "no cut fell between the move of an original and its chain"
    );
    println!("{recovering} second cuts fell while a file was put back");
    assert!(
        recovering > 0 || !relocates,
        "no second cut fell while the next open put a file back"
    );
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_power_cut_during_a_relocating_import_loses_no_original() {
    cut_an_import("--relocate", 20);
}

#[test]
#[ignore = "needs KVM: mise run test-sandbox"]
fn a_power_cut_during_a_copying_import_loses_no_original() {
    cut_an_import("", 6);
}

fn files(files: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = files
        .iter()
        .map(|(path, hash)| ((*path).to_owned(), (*hash).to_owned()));
    owned.collect()
}

/// No machine is needed to know what the cuts are judged by.
#[test]
fn a_source_that_an_import_should_not_have_changed_is_found() {
    let known = files(&[("source/a", "1"), ("source/b", "2"), ("source/b2", "2")]);
    is_untouched(&known, &known).unwrap();
    for wrong in [
        files(&[("source/a", "1"), ("source/b", "2")]),
        files(&[("source/a", "9"), ("source/b", "2"), ("source/b2", "2")]),
        [known.clone(), files(&[("source/c", "3")])].concat(),
    ] {
        assert!(is_untouched(&known, &wrong).is_err(), "{wrong:?}");
    }

    // Either of the two may be the one that stays.
    keeps_duplicates(&known, &files(&[("source/b", "2")])).unwrap();
    keeps_duplicates(&known, &files(&[("source/b2", "2")])).unwrap();
    for wrong in [
        files(&[]),
        known.clone(),
        files(&[("source/a", "1"), ("source/b", "2")]),
        files(&[("source/c", "2")]),
    ] {
        assert!(keeps_duplicates(&known, &wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn a_file_that_is_half_put_back_is_told_from_one_that_is_not_or_is() {
    let original = files(&[("library/media/x.jpg", "1")]);
    let record = files(&[("library/media/x.sidecar.cbor", "r")]);
    // A copy of the same content was at the source all the time.
    let copy = files(&[("source/copy", "1")]);
    let back = files(&[("source/a", "1")]);
    let before = [&original[..], &record, &copy].concat();
    let state = |now: &[&[(String, String)]]| recovery(&original, &before, &now.concat());
    assert_eq!(state(&[&original, &record, &copy]), Recovery::NotBegun);
    assert_eq!(state(&[&record, &copy, &back]), Recovery::Midway);
    assert_eq!(state(&[&original, &record, &copy, &back]), Recovery::Midway);
    assert_eq!(state(&[&copy, &back]), Recovery::Done);
}
