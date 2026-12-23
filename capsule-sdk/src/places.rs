//! Fetching place-name datasets from public mirrors (SSoT: design/places, rules N7 and N8).
//!
//! [`fetch_datasets`] is the only code that does. A mirror belongs to someone else, so a request
//! carries no session, no cookie, no referrer and none of Capsule's protocol headers, and it
//! never goes to the user's own server. Which hashes are accepted is
//! [`Catalogue::pinned`](capsule_library::places::datasets::Catalogue::pinned)'s to say, and
//! looking a place up never leads here.

use std::fs::{self, File, TryLockError};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use capsule_library::places::PlaceError;
use capsule_library::places::datasets::{Dataset, DatasetStore, Plan};
use futures_core::Stream as _;

use crate::fetch::{BlobSource, FetchError, RangeOutcome, RangedFetcher};
use crate::net::{ConnectionClass, ensure_crypto_provider, trust_roots};

/// How long a mirror may take to accept a connection, and then to send the next bytes.
const PATIENCE: Duration = Duration::from_secs(30);

/// The file whose lock says that a fetch is running.
const LOCK: &str = ".lock";

/// How far a fetch has come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetProgress {
    /// The dataset being fetched.
    pub dataset: String,
    /// The bytes on this device so far, of every missing dataset.
    pub received: u64,
    /// The bytes of every missing dataset.
    pub total: u64,
}

/// Why datasets could not be fetched. What has arrived is kept, and the next fetch goes on from
/// there.
#[derive(Debug, thiserror::Error)]
pub enum DatasetError {
    /// The connection is metered, and the user has not said to use it.
    #[error("fetching {bytes} bytes on a metered connection needs the user's confirmation")]
    Metered {
        /// What the fetch would transfer.
        bytes: u64,
    },
    /// There is no connection.
    #[error("there is no connection")]
    Offline,
    /// Another fetch into the same directory is running.
    #[error("another fetch of place-name data is running")]
    Busy,
    /// No mirror gave the dataset.
    #[error("no mirror gave the {dataset} dataset; the last one: {last}")]
    Unavailable {
        /// The dataset.
        dataset: String,
        /// What the last mirror did.
        last: FetchError,
    },
    /// This device could not store it.
    #[error("cannot store place-name data: {0}")]
    Storage(#[from] io::Error),
    /// The fetched data could not be put in use.
    #[error(transparent)]
    Place(#[from] PlaceError),
}

/// Fetch what `plan` is missing into `store`, trying `mirrors` in order for each file, and then
/// remove the files of an older release.
///
/// `metered_confirmed` says that the user has agreed to this transfer on a connection that
/// counts bytes. Without it a `class` other than unmetered or adverse is refused before any
/// request.
///
/// # Errors
///
/// See [`DatasetError`]. A file is put in place only when its SHA-256 is the plan's.
#[tracing::instrument(skip_all, fields(version = %plan.version, missing = plan.missing.len(), ?class))]
pub async fn fetch_datasets(
    plan: &Plan,
    mirrors: &[String],
    store: &DatasetStore,
    class: ConnectionClass,
    metered_confirmed: bool,
    on_progress: impl Fn(DatasetProgress) + Sync,
) -> Result<(), DatasetError> {
    let client = mirror_builder().https_only(true).build();
    let client = client.map_err(|e| DatasetError::Storage(io::Error::other(e)))?;
    fetch_with(
        &client,
        plan,
        mirrors,
        store,
        class,
        metered_confirmed,
        on_progress,
    )
    .await
}

/// The client mirrors are asked with: the SDK's trust anchors and nothing that names the user or
/// Capsule, so it is not [`http_builder`](crate::net::http_builder).
fn mirror_builder() -> reqwest::ClientBuilder {
    ensure_crypto_provider();
    reqwest::Client::builder()
        .tls_certs_only(trust_roots())
        .http1_only()
        // Every request names a range of the file as it is.
        .no_gzip()
        .no_zstd()
        .referer(false)
        .connect_timeout(PATIENCE)
        .read_timeout(PATIENCE)
}

async fn fetch_with(
    client: &reqwest::Client,
    plan: &Plan,
    mirrors: &[String],
    store: &DatasetStore,
    class: ConnectionClass,
    metered_confirmed: bool,
    on_progress: impl Fn(DatasetProgress) + Sync,
) -> Result<(), DatasetError> {
    if plan.missing.is_empty() {
        return Ok(());
    }
    let total = plan.download_bytes();
    match class {
        ConnectionClass::Offline => return Err(DatasetError::Offline),
        ConnectionClass::Metered | ConnectionClass::Constrained if !metered_confirmed => {
            return Err(DatasetError::Metered { bytes: total });
        }
        _ => {}
    }
    fs::create_dir_all(store.root())?;
    let lock = File::create(store.root().join(LOCK))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(DatasetError::Busy),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    let fetcher = RangedFetcher::new(class);
    let mut mirrors: Vec<&str> = mirrors.iter().map(String::as_str).collect();
    let mut before = 0;
    for dataset in &plan.missing {
        let report = |received: u64| {
            on_progress(DatasetProgress {
                dataset: dataset.name.clone(),
                received: before + received,
                total,
            });
        };
        let served = fetch_one(client, &fetcher, dataset, &mirrors, store, &report).await?;
        // The next file starts with the mirror that worked.
        mirrors[..=served].rotate_right(1);
        report(dataset.size_bytes);
        before += dataset.size_bytes;
    }
    store.remove_superseded()?;
    tracing::info!(bytes = total, "places: datasets fetched");
    Ok(())
}

/// Fetch one file, and say which mirror gave it.
async fn fetch_one(
    client: &reqwest::Client,
    fetcher: &RangedFetcher,
    dataset: &Dataset,
    mirrors: &[&str],
    store: &DatasetStore,
    report: &(dyn Fn(u64) + Sync),
) -> Result<usize, DatasetError> {
    let dest = store.path(dataset);
    let mut last = FetchError::Gone;
    for (i, mirror) in mirrors.iter().enumerate() {
        let source = Mirror {
            client,
            url: format!("{}/{}", mirror.trim_end_matches('/'), dataset.file),
            report,
            last: i + 1 == mirrors.len(),
            answered: AtomicBool::new(false),
        };
        match fetcher
            .fetch_to_file(&source, &dataset.sha256, dataset.size_bytes, &dest)
            .await
        {
            Ok(_) => return Ok(i),
            // Another mirror would not help this device's disk.
            Err(FetchError::Sink(error) | FetchError::LocalStorage(error)) => {
                return Err(error.into());
            }
            Err(error) => {
                tracing::warn!(dataset = %dataset.name, mirror, %error, "places: mirror failed");
                last = error;
            }
        }
    }
    Err(DatasetError::Unavailable {
        dataset: dataset.name.clone(),
        last,
    })
}

/// One file on one mirror.
struct Mirror<'a> {
    client: &'a reqwest::Client,
    url: String,
    /// Told how much of the file this device has.
    report: &'a (dyn Fn(u64) + Sync),
    /// No mirror is left to try after this one.
    last: bool,
    /// It has sent something.
    answered: AtomicBool,
}

impl Mirror<'_> {
    /// A failed request, as the fetch loop is to take it. The loop is patient with a host that
    /// is down, for minutes; one that never answered is given up at once while there is another.
    fn failed(&self, status: u16) -> RangeOutcome {
        let down = status == 0 || status >= 500;
        let give_up = down && !self.last && !self.answered.load(Ordering::Relaxed);
        RangeOutcome::Status {
            status: if give_up { 410 } else { status },
            code: None,
        }
    }
}

impl BlobSource for Mirror<'_> {
    async fn get_range(&self, _hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        (self.report)(start);
        let end = max_len.map_or_else(String::new, |len| (start + len.max(1) - 1).to_string());
        let request = self
            .client
            .get(&self.url)
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                tracing::debug!(%error, "places: a mirror did not answer");
                return self.failed(0);
            }
        };
        let status = response.status().as_u16();
        // A host that ignores `Range` sends the file from its start. That serves the first
        // window; after it, reading all of it again for each window would cost the user more
        // than the next mirror does.
        if !(status == 206 || (status == 200 && start == 0)) {
            return self.failed(if status == 200 { 416 } else { status });
        }
        self.answered.store(true, Ordering::Relaxed);
        // Never more than was asked for, whatever the host sends.
        let limit = max_len.map_or(usize::MAX, |len| usize::try_from(len).unwrap_or(usize::MAX));
        let mut bytes = Vec::new();
        let mut body = std::pin::pin!(response.bytes_stream());
        while let Some(chunk) = std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await {
            let Ok(chunk) = chunk else {
                return RangeOutcome::Partial { bytes };
            };
            bytes.extend_from_slice(&chunk[..chunk.len().min(limit - bytes.len())]);
            if bytes.len() == limit {
                break;
            }
        }
        RangeOutcome::Complete { bytes }
    }
}

#[cfg(test)]
mod tests;
