//! The search for what a server and a network must never see (rule O3): planted strings and pieces
//! of the originals, in every encoding they might travel in, over whole disks and captures.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read as _, Seek as _};
use std::path::Path;

use aho_corasick::AhoCorasick;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};

use crate::error::{Context as _, Result};

/// How much of an original one piece is. Long enough that chance never makes one.
pub const PIECE: usize = 32;

/// What is searched for.
pub struct Search {
    automaton: AhoCorasick,
    /// What each pattern is, for a person: a secret's own text would be a leak of the report.
    names: Vec<String>,
    longest: usize,
}

/// One thing found.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct Leak {
    /// What was found.
    pub what: String,
    /// Where: the file that was searched.
    pub place: String,
    /// The first byte.
    pub at: u64,
}

/// `secret` as bytes, hex in both cases, and base64 at each of the three places it can start in.
fn encodings(secret: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    let mut forms = vec![
        ("as it is", secret.to_vec()),
        ("hex", hex::encode(secret).into_bytes()),
        ("hex", hex::encode_upper(secret).into_bytes()),
    ];
    if let Ok(text) = std::str::from_utf8(secret) {
        forms.push((
            "UTF-16",
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        ));
    }
    for shift in 0..3 {
        let padded = [vec![0; shift], secret.to_vec()].concat();
        for encoded in [
            STANDARD_NO_PAD.encode(&padded),
            URL_SAFE_NO_PAD.encode(&padded),
        ] {
            // The first and last characters depend on the neighbours as well.
            let from = [0, 2, 3][shift];
            let to = padded.len() / 3 * 4;
            if to > from {
                forms.push(("base64", encoded.as_bytes()[from..to].to_vec()));
            }
        }
    }
    forms
}

impl Search {
    /// Searches for each secret, given with a name a report may print.
    pub fn new(secrets: &[(String, Vec<u8>)]) -> Result<Self> {
        let mut seen = BTreeSet::new();
        let (mut patterns, mut names) = (Vec::new(), Vec::new());
        for (name, secret) in secrets {
            for (form, bytes) in encodings(secret) {
                // Short patterns would be found by chance in a disk of random bytes.
                if bytes.len() >= 8 && seen.insert(bytes.clone()) {
                    patterns.push(bytes);
                    names.push(format!("{name}, {form}"));
                }
            }
        }
        let longest = patterns.iter().map(Vec::len).max().unwrap_or(0);
        Ok(Self {
            automaton: AhoCorasick::new(&patterns).doing("preparing the search")?,
            names,
            longest,
        })
    }

    /// How many patterns are searched for.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// Whether there is nothing to search for.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Searches one file and says how many bytes it read.
    pub fn file(&self, path: &Path, place: &str, found: &mut BTreeSet<Leak>) -> Result<u64> {
        let mut file = File::open(path).doing(format!("opening {}", path.display()))?;
        let mut window = Vec::new();
        let mut part = vec![0; 4 << 20];
        let (mut start, mut total) = (0u64, 0u64);
        loop {
            // A disk is mostly holes, and a hole holds nothing.
            let here = file.stream_position().doing("reading what is searched")?;
            match rustix::fs::seek(&file, rustix::fs::SeekFrom::Data(here)) {
                Ok(next) if next > here => {
                    window.clear();
                    start = next;
                }
                Ok(_) => {}
                Err(rustix::io::Errno::NXIO) => return Ok(total),
                Err(error) => return Err(error).doing("reading what is searched"),
            }
            let read = file.read(&mut part).doing("reading what is searched")?;
            if read == 0 {
                return Ok(total);
            }
            total += read as u64;
            window.extend_from_slice(&part[..read]);
            for hit in self.automaton.find_iter(&window) {
                found.insert(Leak {
                    what: self.names[hit.pattern().as_usize()].clone(),
                    place: place.to_owned(),
                    at: start + hit.start() as u64,
                });
                if found.len() >= 200 {
                    return Ok(total);
                }
            }
            // What could begin here and end in the next part is searched again with it.
            let keep = window.len().min(self.longest.saturating_sub(1));
            start += (window.len() - keep) as u64;
            window.drain(..window.len() - keep);
        }
    }
}

/// Pieces of a file from its beginning, middle and end that are not one repeated byte, since a run
/// of zeroes is in every disk.
pub fn pieces(content: &[u8]) -> Vec<Vec<u8>> {
    let varied = |piece: &[u8]| piece.iter().collect::<BTreeSet<_>>().len() >= PIECE / 2;
    [content.len() / 4, content.len() / 2, content.len() * 3 / 4]
        .into_iter()
        .filter_map(|from| {
            content[from..]
                .windows(PIECE)
                .step_by(PIECE)
                .find(|piece| varied(piece))
                .map(<[u8]>::to_vec)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests;
