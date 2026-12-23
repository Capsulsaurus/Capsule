//! Client code draws randomness from the operating system alone.
//!
//! A nonce prefix that repeats leaks what it sealed, and a generator seeded in the process repeats
//! after a fork or a restored snapshot. `capsule_core::crypto::rng` is the one place the clients
//! reach the operating system's generator, so this reads the sources: no other generator is named
//! in them, and the system's is named only there.

use std::fs;
use std::path::Path;
use std::process::Command;

use regex::Regex;

/// The crates that make keys and nonces on a device.
const CLIENT_CRATES: &[&str] = &[
    "capsule-core/src",
    "capsule-library/src",
    "capsule-sdk/src",
    "capsule-cli/src",
    "capsule-wasm/src",
];

/// The one source that calls the operating system's generator.
const SOURCE: &str = "capsule-core/src/crypto/rng.rs";

/// A line of code that names a generator.
fn generator() -> Regex {
    Regex::new(r"\b(getrandom|rand|rand_core|rand_chacha|fastrand|oorandom)::|\b(ThreadRng|SmallRng|StdRng|ChaCha\w*Rng|thread_rng)\b")
        .expect("the pattern compiles")
}

#[test]
fn clients_draw_randomness_from_the_operating_system_only() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a parent");
    let listed = Command::new("git")
        .arg("ls-files")
        .args(CLIENT_CRATES)
        .current_dir(root)
        .output()
        .expect("git lists files");
    assert!(listed.status.success());
    let pattern = generator();
    let mut named = Vec::new();
    for path in String::from_utf8(listed.stdout)
        .expect("paths are UTF-8")
        .lines()
    {
        let test_code = path.ends_with("/tests.rs") || path.contains("/tests/");
        if test_code || Path::new(path).extension().is_none_or(|kind| kind != "rs") {
            continue;
        }
        // A file deleted in the working tree is still listed.
        let Ok(source) = fs::read_to_string(root.join(path)) else {
            continue;
        };
        named.extend(
            source
                .lines()
                .filter(|line| !line.trim_start().starts_with("//") && pattern.is_match(line))
                .map(|line| format!("{path}: {}", line.trim())),
        );
    }
    assert!(
        matches!(named.as_slice(), [one] if one.starts_with(SOURCE) && one.contains("getrandom::fill(")),
        "draw it with `capsule_core::crypto::rng`:\n{}",
        named.join("\n")
    );
}
