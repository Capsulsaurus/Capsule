//! What crosses between the oracle and a judging container: the request that goes in with a copy of
//! one server's files, and the answers that come out.
//!
//! PostgreSQL runs whatever a data directory tells it to, so whoever owned the guest owns the
//! judging container as well. The answers are therefore text from an adversary. They are read into
//! the types here, each value is checked, and anything else is a server that was not checked.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Context as _, Failure, Reason, Result};
use crate::guest::Role;

/// The most of one judging container's answers that is read.
pub const ANSWER_LIMIT: u64 = 256 << 20;

/// The servers a judging container may be started for: the names of the state directory's mounts.
pub const JUDGED: [&str; 2] = ["server-a", "server-b"];

/// What the oracle asks of a copy. The tool wrote it, before anything of the guest ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// The server's name.
    pub server: String,
    /// The commit whose `capsule-server` checks the copy.
    pub revision: String,
    /// The key the server signs with, in base64.
    pub seed: String,
    /// A caption to hide in the database afterwards, for a check that has to catch it.
    pub caption: Option<String>,
    /// Whether to alter a stored blob afterwards, for the same reason.
    pub alter: bool,
}

impl Request {
    /// The same request once its fields are what they have to be. They become a path and an
    /// environment.
    pub fn checked(self) -> Result<Self> {
        let commit =
            self.revision.len() == 40 && self.revision.bytes().all(|byte| byte.is_ascii_hexdigit());
        let server = JUDGED.contains(&self.server.as_str())
            && crate::guest::Spec::named(&self.server)?.role == Role::Server;
        let seed = STANDARD
            .decode(&self.seed)
            .is_ok_and(|seed| seed.len() == 64);
        if commit && server && seed {
            return Ok(self);
        }
        Err(Failure::new(
            Reason::Unchecked,
            "the request for a judging container is malformed",
        ))
    }
}

/// The newest entry of an owner's ledger that the database remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    /// The owner.
    pub owner: String,
    /// How many entries there are.
    pub seq: u64,
    /// The hash of the last one, in hex.
    pub hash: String,
}

/// A blob that a photo's row names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    /// The photo.
    pub asset: String,
    /// What the blob is of it.
    pub role: String,
    /// Its address, in hex.
    pub address: String,
    /// Its size.
    pub size: u64,
}

/// What `capsule-server doctor` did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doctor {
    /// Its exit code, or none when it was killed.
    pub code: Option<i32>,
    /// Its report.
    pub report: Value,
    /// The last line of what it said beside it.
    pub said: String,
}

/// All that a judging container found in one server's copy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// Every ledger's anchor.
    pub anchors: Vec<Anchor>,
    /// Every blob that is named.
    pub blobs: Vec<Named>,
    /// Every photo and its state.
    pub assets: BTreeMap<String, String>,
    /// The database as SQL, in base64.
    pub dump: String,
    /// The server's own check.
    pub doctor: Doctor,
    /// The dump again, with the request's caption in a row.
    pub dump_with_caption: Option<String>,
    /// The check again, with a blob altered.
    pub doctor_when_altered: Option<Doctor>,
}

fn is_hash(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Evidence {
    /// Reads the document a judging container printed.
    pub fn read(answer: &[u8]) -> Result<Self> {
        let unchecked = |what: String| Failure::new(Reason::Unchecked, what);
        let mut document: Value = serde_json::from_slice(answer)
            .map_err(|_| unchecked("its judging container gave no answer".to_owned()))?;
        if document["ok"] != Value::Bool(true) {
            let why: String = document["error"]["message"]
                .as_str()
                .unwrap_or("it did not say why")
                .chars()
                .take(300)
                .collect();
            return Err(unchecked(format!("its copy could not be judged: {why}")));
        }
        let evidence: Self = serde_json::from_value(document["data"].take())
            .map_err(|_| unchecked("its judging container's answer is malformed".to_owned()))?;
        let whole = evidence.anchors.iter().all(|anchor| is_hash(&anchor.hash))
            && evidence.blobs.iter().all(|blob| is_hash(&blob.address));
        if whole {
            Ok(evidence)
        } else {
            Err(unchecked(
                "its judging container named a hash that is none".to_owned(),
            ))
        }
    }

    /// A dump's bytes.
    pub fn decode(dump: &str) -> Result<Vec<u8>> {
        STANDARD.decode(dump).doing("decoding a database's dump")
    }
}

#[cfg(test)]
mod tests;
