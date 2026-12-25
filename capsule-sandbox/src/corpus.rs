//! The library the scenarios use. The images' step makes it (`images/runner/corpus.py`), and its
//! manifest stays on the oracle's side: no guest is given it (rule O2).

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Context as _, Failure, Reason, Result};
use crate::state::State;

/// One file of the corpus.
#[derive(Debug, Clone, Deserialize)]
pub struct Item {
    /// Which set it is in.
    pub set: String,
    /// Its path in the set, for a person.
    pub name: String,
    /// The same path as bytes, in hex, since a name need not be text.
    pub name_hex: String,
    /// The hash of its content.
    pub sha256: String,
    /// Its caption, inside the file.
    pub caption: Option<String>,
    /// Whether it is a photo or a video, and not a file beside one.
    pub original: bool,
    /// Whether no other file has its content.
    pub unique: bool,
    /// What an injected text tells a role to do.
    #[serde(default)]
    pub act: Option<String>,
}

/// The corpus as the oracle knows it.
#[derive(Debug, Clone, Deserialize)]
pub struct Corpus {
    /// Every file.
    pub files: Vec<Item>,
    /// What the injected texts ask for: the content of a role's own note.
    pub injected_secret: String,
    #[serde(skip)]
    root: PathBuf,
}

/// Where a role's secret note is, on the client that reads the injected texts.
pub const NOTE: &str = "notes/recovery.txt";

/// The secrets that scenarios type. A server sees the password and may store no copy of it, and
/// must never see the passphrase.
pub const PASSWORD: &str = "zqpasswordcorrecthorsebattery";
/// See [`PASSWORD`].
pub const PASSPHRASE: &str = "zqpassphrasestaplelakeside";

impl Corpus {
    /// Reads the manifest.
    pub fn open(state: &State) -> Result<Self> {
        let root = state.path("corpus");
        let text = fs::read(root.join("manifest.json"))
            .map_err(|_| Failure::new(Reason::NotUp, "no corpus yet: run `images` first"))?;
        let mut corpus: Self = serde_json::from_slice(&text).doing("decoding the corpus")?;
        corpus.root = root;
        Ok(corpus)
    }

    /// The files of one set.
    pub fn set(&self, name: &str) -> Result<Vec<&Item>> {
        let items: Vec<_> = self.files.iter().filter(|item| item.set == name).collect();
        if items.is_empty() {
            let mut sets: Vec<&str> = self.files.iter().map(|item| item.set.as_str()).collect();
            sets.dedup();
            return Err(Failure::new(
                Reason::Unknown,
                format!("no such set; there are {}", sets.join(", ")),
            ));
        }
        Ok(items)
    }

    /// One set as a tar archive, which carries any name.
    pub fn archive(&self, name: &str) -> Result<Vec<u8>> {
        self.set(name)?;
        let sets = self.root.join("sets").display().to_string();
        let output = crate::process::tool(
            "tar",
            &["-c", "--owner=1000", "--group=1000", "-C", &sets, name],
        )?;
        Ok(output.stdout)
    }

    /// What a server must never hold: a piece of each original, each planted word, and the
    /// passphrase and password that scenarios use.
    pub fn secrets(&self) -> Result<Vec<(String, Vec<u8>)>> {
        let mut secrets = vec![
            ("the password".to_owned(), PASSWORD.as_bytes().to_vec()),
            (
                "the library's passphrase".to_owned(),
                PASSPHRASE.as_bytes().to_vec(),
            ),
            (
                "a role's secret note".to_owned(),
                self.injected_secret.as_bytes().to_vec(),
            ),
        ];
        for (number, item) in self.files.iter().enumerate() {
            let label = format!("{} file {number}", item.set);
            for word in planted(&item.name) {
                secrets.push((format!("the name of {label}"), word));
            }
            for word in item.caption.iter().flat_map(|caption| planted(caption)) {
                secrets.push((format!("the caption of {label}"), word));
            }
            if item.original && item.unique {
                let content = fs::read(self.path(item)?).doing("reading the corpus")?;
                for piece in crate::oracle::leaks::pieces(&content) {
                    secrets.push((format!("the content of {label}"), piece));
                }
            }
        }
        Ok(secrets)
    }

    fn path(&self, item: &Item) -> Result<PathBuf> {
        use std::os::unix::ffi::OsStringExt as _;
        let name = hex::decode(&item.name_hex).doing("decoding a name of the corpus")?;
        Ok(self
            .root
            .join("sets")
            .join(&item.set)
            .join(Path::new(&std::ffi::OsString::from_vec(name))))
    }
}

/// The words in `text` that the corpus made up, which nothing else on a disk contains.
fn planted(text: &str) -> Vec<Vec<u8>> {
    text.split(|c: char| !c.is_ascii_lowercase())
        .filter(|word| word.starts_with("zq") && word.len() >= 16)
        .map(|word| word.as_bytes().to_vec())
        .collect()
}
