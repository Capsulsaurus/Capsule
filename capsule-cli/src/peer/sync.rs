//! `capsule peer offer` and `capsule peer pull` — sync between two devices of one account over
//! the LAN peering channel ([Peering § Sync]).
//!
//! - **`peer offer`** (the device ahead): dials the other device's `peer pull --listen`, reads
//!   the receiver's offer ([`capsule_sdk::peering::PeerChannel::receive_offer`]), cuts a delta-scoped backup artifact
//!   from its managed assets ([`Workspace::peer_export`]) down to what that offer is missing
//!   ([`cut_to_missing`]), seals it under the session's artifact secret, and serves it over the
//!   channel, authorizing each of the peer's requests against the directory the server publishes
//!   at that moment.
//! - **`peer pull`** (the device behind): loads the tombstones this device persisted
//!   ([`crate::peering_state::load_tombstones`]) **before** anything touches the network, and
//!   refuses the run when they cannot be read (fail closed: an empty set would let a peer
//!   resurrect a purged asset). It then admits one verified session, offers the heads it holds
//!   and its sync cursor ([`PeerClient::open_offering`]), pulls every artifact the peer lists, ingests each through [`capsule_sdk::peering::ingest`] against this library's
//!   heads and those tombstones, and writes every applied asset
//!   ([`Workspace::apply_peer_restored`]).
//!
//! A receiver on an older peering protocol sends no offer: the offering device then sends every
//! managed asset (or the ones `--asset` names), and the receiver's ingest makes each one it
//! already holds at that head a no-op (`identical`).
//!
//! [Peering § Sync]: https://docs/design/peering/#sync

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::Signer;
use capsule_core::sidecar::library_version::CURRENT_LIBRARY_VERSION;
use capsule_library::lifecycle::Workspace;
use capsule_sdk::fetch::{FetchScope, partial_path};
use capsule_sdk::peering::delta::cut_to_missing;
use capsule_sdk::peering::{
    ArtifactSecret, Contents, DelegationError, DeltaExport, DirectoryVersions, HandshakeLimiter,
    LocalLibrary, LocalPeer, Offer, Offering, PeerClient, PeerRestore, PeeringError, PinnedTrust,
    TrustSource, build_delta_artifact, ingest, pull_over_channel_to, serve,
};
use serde::Serialize;
use tokio::net::TcpStream;
use tracing::instrument;
use uuid::Uuid;

use super::{
    Admission, Admitted, PeerError, PeerFailure, PeerListener, PublishedTrust, dial, pinned_trust,
};
use crate::db::LocalDb;
use crate::peering_state::{DbDirectoryVersions, load_tombstones};
use crate::remote::{self, RemoteConfig};
use crate::session::SessionStore;

// ─── peer offer ──────────────────────────────────────────────────────────────

/// What `capsule peer offer` sends, and to whom.
#[derive(Debug, Clone)]
pub struct OfferOptions {
    /// The receiving device's `capsule peer pull --listen` address, `HOST:PORT`.
    pub peer: String,
    /// The device the channel must verify, when named.
    pub to: Option<Uuid>,
    /// The assets to send; empty sends every managed asset.
    pub assets: BTreeSet<Uuid>,
}

/// The `capsule peer offer` run, as `--json` prints it.
#[derive(Debug, Clone, Serialize)]
pub struct OfferSummary {
    /// The `--peer` address dialed.
    pub peer: String,
    /// The device the channel verified (`null` when no channel was established).
    pub receiver: Option<Uuid>,
    /// The artifact's content address, once one was built and offered.
    pub artifact: Option<String>,
    /// The artifact's size in bytes (`0` when none was offered).
    pub bytes: u64,
    /// The assets the artifact carries.
    pub assets: Vec<Uuid>,
    /// How many of the chosen assets the receiver's offer excluded, because it already holds
    /// them at the same head (`0` when the receiver sent no offer).
    pub excluded: usize,
    /// How many bytes the receiver pulled.
    pub served_bytes: u64,
    /// What could not be offered, and why: a named asset this library does not hold
    /// (`not_held`), the library that could not be exported (`export`), the device at `--peer`
    /// that is not `--to` (`peer_mismatch`), or the channel's or artifact's [`PeeringError`].
    pub failed: Vec<PeerFailure>,
}

/// `capsule peer offer`.
///
/// # Errors
///
/// [`PeerError`] for a run that could not start: no session, or a directory that does not
/// verify or is below this device's floor.
#[instrument(skip_all, fields(peer = %options.peer, assets = options.assets.len()))]
pub async fn offer(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
    versions: &DbDirectoryVersions,
    options: &OfferOptions,
) -> Result<OfferSummary, PeerError> {
    let session = remote::resume_session(remote, store).await?;
    let outcome = async {
        let trust = pinned_trust(remote, workspace, session.clone(), versions).await?;
        let published = PublishedTrust {
            directory: capsule_sdk::directory::DirectoryClient::new(
                session.clone(),
                &remote.auth_endpoint,
            ),
            user_id: workspace.user_id(),
            user_ik: workspace.user_ik_public(),
            versions,
        };
        let local = LocalPeer {
            device_id: workspace.device_id(),
            signer: workspace.device_signer(),
            trust: &trust,
            versions,
        };
        Ok(offer_over_peer(workspace, local, &published, options).await)
    }
    .await;
    remote::checkpoint(store, &session).await;
    outcome
}

/// The content address a delta is expressed over: the head manifest's ciphertext hash.
fn delta_address(asset: &capsule_core::backup::BackupAsset) -> Option<Hash32> {
    asset
        .provenance
        .last()
        .map(|record| record.manifest.core.ciphertext_hash)
}

/// `peer offer`'s session: dial the receiver, cut the artifact under the session's secret, and
/// serve it, authorizing each request against `trust` now. A failure is reported in the summary;
/// a receiver whose session ends without a byte is still told the session is over.
pub(crate) async fn offer_over_peer<T: TrustSource>(
    workspace: &Workspace,
    local: LocalPeer<'_>,
    trust: &T,
    options: &OfferOptions,
) -> OfferSummary {
    let mut summary = OfferSummary {
        peer: options.peer.clone(),
        receiver: None,
        artifact: None,
        bytes: 0,
        assets: Vec::new(),
        excluded: 0,
        served_bytes: 0,
        failed: Vec::new(),
    };
    let export = match workspace.peer_export() {
        Ok(export) => export,
        Err(error) => {
            tracing::warn!(%error, "peer offer: the library could not be exported");
            summary
                .failed
                .push(PeerFailure::new("library", "export", error.to_string()));
            return summary;
        }
    };
    let held: BTreeSet<Uuid> = export.assets.iter().map(|asset| asset.asset_id).collect();
    for missing in options.assets.difference(&held) {
        summary.failed.push(PeerFailure::new(
            missing.to_string(),
            "not_held",
            "this library holds no such asset",
        ));
    }
    let chosen: Vec<_> = export
        .assets
        .into_iter()
        .filter(|asset| options.assets.is_empty() || options.assets.contains(&asset.asset_id))
        .collect();

    let mut channel = match dial(&options.peer, local).await {
        Ok(channel) => channel,
        Err(error) => {
            tracing::warn!(peer = %options.peer, %error, "peer offer: no verified channel");
            summary.failed.push(PeerFailure::new(
                &options.peer,
                error.kind(),
                error.to_string(),
            ));
            return summary;
        }
    };
    let receiver = channel.peer().device_id;
    summary.receiver = Some(receiver);

    let mut offering = Offering::new();
    // Removed when the session is over, which is when nobody can ask for it any more.
    let mut staged = None;
    if let Some(to) = options.to
        && to != receiver
    {
        let message = format!("the device at {} is {receiver}, not {to}", options.peer);
        tracing::warn!(%message, "peer offer: refusing to offer");
        summary
            .failed
            .push(PeerFailure::new(&options.peer, "peer_mismatch", message));
    } else {
        let offer = match channel.receive_offer().await {
            Ok(offer) => offer,
            Err(error) => {
                tracing::warn!(%error, "peer offer: the receiver's offer did not read");
                summary.failed.push(PeerFailure::new(
                    receiver.to_string(),
                    error.kind(),
                    error.to_string(),
                ));
                return summary;
            }
        };
        let chosen = if let Some(offer) = &offer {
            let (kept, excluded) = cut_to_missing(chosen, offer);
            summary.excluded = excluded;
            kept
        } else {
            tracing::info!("peer offer: the receiver sent no offer; sending every chosen asset");
            chosen
        };
        let delta: BTreeSet<Hash32> = chosen.iter().filter_map(delta_address).collect();
        let input = DeltaExport {
            assets: &chosen,
            delta: &delta,
            // A CLI library holds every original, and so takes a whole artifact.
            scope: FetchScope::MetadataThumbnailsOriginal,
            amks: &export.amks,
            exporter_device: local.device_id,
            source_library_version: CURRENT_LIBRARY_VERSION.to_string(),
            export_timestamp: jiff::Timestamp::now().to_string(),
        };
        let staging = staging_of(workspace);
        let built = stage_artifact(
            &staging,
            &input,
            &channel.peer().artifact_secret,
            local.signer,
        )
        .and_then(|(file, contents)| {
            let len = contents.len();
            offering.offer(contents).map(|address| (file, address, len))
        });
        match built {
            Ok((file, address, len)) => {
                staged = Some(file);
                tracing::info!(%address, len, assets = chosen.len(), excluded = summary.excluded, "peer offer: artifact built");
                summary.artifact = Some(address);
                summary.bytes = len;
                summary.assets = chosen.iter().map(|asset| asset.asset_id).collect();
            }
            Err(error) => {
                tracing::warn!(%error, "peer offer: the artifact could not be built");
                summary.failed.push(PeerFailure::new(
                    "artifact",
                    error.kind(),
                    error.to_string(),
                ));
            }
        }
    }

    // Served even when empty, so the receiver's session ends cleanly instead of waiting out its
    // timeout. A receiver acknowledges nothing here: an acknowledgement is a delegation's.
    let served = serve(&mut channel, &offering, trust, local.versions, |_| {
        Err(DelegationError::AckMismatch)
    })
    .await;
    match served {
        Ok(report) => {
            summary.served_bytes = report.served.iter().map(|range| range.len).sum();
        }
        Err(error) => {
            tracing::warn!(%error, "peer offer: the session ended early");
            summary.failed.push(PeerFailure::new(
                receiver.to_string(),
                error.kind(),
                error.to_string(),
            ));
        }
    }
    drop(staged);
    summary
}

// ─── peer pull ───────────────────────────────────────────────────────────────

/// The `capsule peer pull` run, as `--json` prints it. Every asset an artifact carried lands in
/// exactly one of `applied`, `quarantined`, `tombstoned`, `identical`, `incomplete`, or `failed`
/// (applied by the ingest but not written).
#[derive(Debug, Clone, Default, Serialize)]
pub struct PullSummary {
    /// The device the session verified (`null` when none did).
    pub peer: Option<Uuid>,
    /// The content address of each artifact pulled and verified.
    pub artifacts: Vec<String>,
    /// Assets written into this library: new ones, and forward updates of held ones.
    pub applied: Vec<Uuid>,
    /// Assets whose offered head this library has already superseded or diverged from: the
    /// peer sent stale state, and nothing was written.
    pub quarantined: Vec<Uuid>,
    /// Assets this device holds a purge tombstone for: refused, never resurrected.
    pub tombstoned: Vec<Uuid>,
    /// Assets already held at the offered head.
    pub identical: Vec<Uuid>,
    /// Assets that failed to restore or arrived without the metadata their manifest commits to.
    pub incomplete: Vec<Uuid>,
    /// What failed: an asset the ingest applied that could not be written (`not_written`), an
    /// artifact that could not be pulled or opened, no peer before the listen timeout, a
    /// verified session that did not open (no listing), or a listener that failed before a peer
    /// was verified.
    pub failed: Vec<PeerFailure>,
    /// The connections refused while listening (off the local network, over the handshake
    /// budget, or a handshake that failed), one entry per source address and kind.
    pub refused: Vec<PeerFailure>,
}

impl PullSummary {
    /// Whether anything did not arrive whole, so the run exits non-zero. A quarantined or
    /// tombstoned asset is the ingest refusing what a peer sent, and is reported, not failed.
    #[must_use]
    pub fn has_failures(&self) -> bool {
        !self.failed.is_empty() || !self.incomplete.is_empty()
    }

    fn absorb(&mut self, outcome: &PeerRestore) {
        self.quarantined.extend(&outcome.quarantined);
        self.tombstoned.extend(&outcome.tombstoned);
        self.identical.extend(&outcome.identical);
        self.incomplete.extend(&outcome.incomplete);
    }
}

/// The tombstone set a `peer pull` ingests against, or the run's refusal when it cannot be
/// read: the ingest never runs with an empty set in its place.
///
/// # Errors
///
/// [`PeerError::Tombstones`] when the store cannot be read or a row does not decode.
pub async fn ingest_tombstones(db: &LocalDb) -> Result<BTreeSet<Uuid>, PeerError> {
    load_tombstones(db).await.map_err(|error| {
        tracing::warn!(%error, "peer pull: the tombstones cannot be read; refusing the ingest");
        PeerError::Tombstones(error.to_string())
    })
}

/// `capsule peer pull`: load the tombstones first (refusing the run when they cannot be read),
/// then admit one verified session on `listener`, pull and ingest what the peer offers, and
/// write what applies.
///
/// # Errors
///
/// [`PeerError::Tombstones`] when the tombstones cannot be read (nothing touches the network),
/// or [`PeerError`] for a run that could not start: no session, or a directory that does not
/// verify or is below this device's floor.
#[instrument(skip_all)]
pub async fn pull(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    db: &LocalDb,
    versions: &DbDirectoryVersions,
    listener: &PeerListener,
) -> Result<PullSummary, PeerError> {
    let tombstones = ingest_tombstones(db).await?;
    let cursor = offer_cursor(db).await;
    let session = remote::resume_session(remote, store).await?;
    let outcome = match pinned_trust(remote, workspace, session.clone(), versions).await {
        Ok(trust) => Ok(receive(workspace, &trust, versions, &tombstones, cursor, listener).await),
        Err(error) => Err(error),
    };
    remote::checkpoint(store, &session).await;
    outcome
}

/// The sync cursor a `peer pull` offers: the highest `sync_seq` this device has reconciled from
/// the server's feed, over every album (`0` for a library that never synced). The cursor is
/// carried for parity with server sync; the offering device cuts its delta from the addresses,
/// so a store that cannot be read offers `0` rather than refusing the run.
async fn offer_cursor(db: &LocalDb) -> u64 {
    match crate::syncstore::load_sync_state(db).await {
        Ok(state) => state
            .high_water_marks()
            .map(|(_, seq)| seq)
            .max()
            .unwrap_or(0),
        Err(error) => {
            tracing::warn!(%error, "peer pull: the sync state did not read; offering cursor 0");
            0
        }
    }
}

/// This library's offer: the head of every asset it holds, and `cursor`.
fn library_offer(workspace: &Workspace, cursor: u64) -> Offer {
    Offer::new(workspace.local_heads().into_values().collect(), cursor)
}

/// Where a library keeps an artifact for the length of a session.
fn staging_of(workspace: &Workspace) -> PathBuf {
    workspace.root().join(".library").join("staging")
}

/// Seal the artifact `input` describes into a file in `staging`, and open it to be served. Each
/// original goes from the library to that file a chunk at a time.
fn stage_artifact(
    staging: &Path,
    input: &DeltaExport<'_>,
    secret: &ArtifactSecret,
    signer: &dyn Signer,
) -> Result<(StagedArtifact, Contents), PeeringError> {
    let staged = StagedArtifact::new(staging).map_err(|error| staging_failure(&error))?;
    let mut file = File::create_new(&staged.0)
        .map(BufWriter::new)
        .map_err(|error| staging_failure(&error))?;
    build_delta_artifact(input, secret, signer, &mut file)?;
    file.flush().map_err(|error| staging_failure(&error))?;
    drop(file);
    let contents = Contents::open(&staged.0).map_err(|error| staging_failure(&error))?;
    Ok((staged, contents))
}

/// An artifact in the library's staging directory: one pulled, or one sealed to be offered.
/// Dropped, it removes the file and whatever a failed pull left of it: the next session seals
/// another artifact, so neither can be resumed. A crash leaves them to the scrub every open of the
/// library runs.
struct StagedArtifact(PathBuf);

impl StagedArtifact {
    /// A name nothing in `staging` has, creating the directory if this library has none yet.
    fn new(staging: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(staging)?;
        Ok(Self(
            staging.join(format!("{}.artifact", Uuid::now_v7().simple())),
        ))
    }
}

impl Drop for StagedArtifact {
    fn drop(&mut self) {
        for path in [&self.0, &partial_path(&self.0)] {
            if let Err(error) = fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(path = %path.display(), %error, "peer: a staged artifact was not removed");
            }
        }
    }
}

/// A local file that could not take, or give back, an artifact.
fn staging_failure(error: &std::io::Error) -> PeeringError {
    PeeringError::Transfer(format!("staging the artifact: {error}"))
}

/// What one verified session yielded: the peer, and each artifact it listed, pulled or not.
struct Pulled {
    peer: Uuid,
    secret: ArtifactSecret,
    artifacts: Vec<(String, Result<StagedArtifact, PeeringError>)>,
}

/// `peer pull`'s session and ingest: admit one verified session on `listener` (connections from
/// off the local network, and failed handshakes, are refused and reported while it waits),
/// offer this library's heads and `cursor`, pull every artifact the peer lists, end the session,
/// then ingest each against this library's heads and `tombstones` and write what applies.
pub(crate) async fn receive(
    workspace: &mut Workspace,
    trust: &PinnedTrust,
    versions: &dyn DirectoryVersions,
    tombstones: &BTreeSet<Uuid>,
    cursor: u64,
    listener: &PeerListener,
) -> PullSummary {
    let mut summary = PullSummary::default();
    // The library's own purge tombstones join the store's: an asset purged through the
    // workspace is refused even where no sync sweep recorded it.
    let mut tombstones = tombstones.clone();
    tombstones.extend(workspace.tombstones());
    let tombstones = &tombstones;
    let offer = library_offer(workspace, cursor);
    let staging = staging_of(workspace);
    let pulled = {
        let local = LocalPeer {
            device_id: workspace.device_id(),
            signer: workspace.device_signer(),
            trust,
            versions,
        };
        session(listener, local, &offer, &staging, &mut summary).await
    };
    let Some(pulled) = pulled else {
        return summary;
    };
    summary.peer = Some(pulled.peer);
    let Some(exporter) = trust
        .directory
        .device(&pulled.peer)
        .map(|entry| entry.dsk_public.clone())
    else {
        // The handshake admitted the peer under this same directory, so this cannot happen;
        // refuse rather than ingest under no key.
        summary.failed.push(PeerFailure::new(
            pulled.peer.to_string(),
            "unknown_device",
            "the peer is not in the pinned device directory",
        ));
        return summary;
    };

    for (address, staged) in pulled.artifacts {
        let staged = match staged {
            Ok(staged) => staged,
            Err(error) => {
                tracing::warn!(%address, %error, "peer pull: an artifact was not pulled");
                summary
                    .failed
                    .push(PeerFailure::new(&address, error.kind(), error.to_string()));
                continue;
            }
        };
        // Read for each artifact, so one carrying an asset the previous one applied reconciles
        // against what this library now holds.
        let heads: BTreeMap<Uuid, Hash32> = workspace.local_heads();
        let local = LocalLibrary {
            heads: &heads,
            tombstones,
        };
        let ingested = File::open(&staged.0)
            .map_err(|error| staging_failure(&error))
            .and_then(|file| ingest(file, &pulled.secret, &exporter, local));
        let (outcome, mut artifact) = match ingested {
            Ok(ingested) => ingested,
            Err(error) => {
                tracing::warn!(%address, %error, "peer pull: the artifact did not open");
                summary
                    .failed
                    .push(PeerFailure::new(&address, error.kind(), error.to_string()));
                continue;
            }
        };
        summary.artifacts.push(address);
        summary.absorb(&outcome);
        for asset in &outcome.applied {
            match workspace.apply_peer_restored(asset, &mut artifact, &trust.directory) {
                Ok(()) => summary.applied.push(asset.asset_id),
                Err(error) => {
                    tracing::warn!(asset_id = %asset.asset_id, %error, "peer pull: an applied asset was not written");
                    summary.failed.push(PeerFailure::new(
                        asset.asset_id.to_string(),
                        "not_written",
                        error.to_string(),
                    ));
                }
            }
        }
    }
    tracing::info!(
        artifacts = summary.artifacts.len(),
        applied = summary.applied.len(),
        quarantined = summary.quarantined.len(),
        tombstoned = summary.tombstoned.len(),
        identical = summary.identical.len(),
        incomplete = summary.incomplete.len(),
        failed = summary.failed.len(),
        "peer pull: done"
    );
    summary
}

/// The session an admission got, or `None` with the reason recorded in `summary.failed`: the
/// listen timeout passed (`peering_timeout`), or the listener itself failed (`peering_io`,
/// whose detail the admission's refusals carry). Either way nothing was pulled, so the run
/// must exit non-zero.
fn admitted_client<T>(
    admitted: Admitted<T>,
    subject: &str,
    summary: &mut PullSummary,
) -> Option<T> {
    match admitted {
        Admitted::Session(source, client) => {
            tracing::debug!(%source, "peer pull: a handshake completed");
            Some(client)
        }
        Admitted::TimedOut => {
            summary.failed.push(PeerFailure::new(
                subject,
                "peering_timeout",
                "no peer connected and verified before the listen timeout",
            ));
            None
        }
        Admitted::Failed => {
            tracing::warn!(listening = %subject, "peer pull: the listener failed; nothing was pulled");
            summary.failed.push(PeerFailure::new(
                subject,
                "peering_io",
                "the listener failed before a peer was verified",
            ));
            None
        }
    }
}

/// Admit one verified session on `listener`, open it with `offer`, and pull every artifact its
/// peer lists into a file in `staging`, then end it. `None` when no session was verified before the listener's timeout,
/// or the verified session did not open (recorded in `summary`). A session is not resumed by a
/// later one: each session seals its artifact under its own secret, so a new session offers a
/// new artifact.
///
/// The listen timeout bounds the wait for a connection and its handshake, and nothing after: a
/// verified peer cuts and seals its artifact once it has read the offer, and that build is
/// bounded by the channel's listing allowance
/// ([`capsule_sdk::peering::channel::LISTING_BUILD_ALLOWANCE`]), not by what is left of the listen
/// timeout. Opening inside the admission would drop a verified session whose build outlasts it.
async fn session(
    listener: &PeerListener,
    local: LocalPeer<'_>,
    offer: &Offer,
    staging: &Path,
    summary: &mut PullSummary,
) -> Option<Pulled> {
    let subject = listener
        .local_addr()
        .map_or_else(|_| "the listener".to_owned(), |address| address.to_string());
    tracing::info!(listening = %subject, timeout = ?listener.timeout, "peer pull: listening for a peer");
    let limiter = HandshakeLimiter::default();
    let limiter = &limiter;
    let deadline = tokio::time::Instant::now() + listener.timeout;
    let handshake = |tcp: TcpStream, source: std::net::SocketAddr| async move {
        (
            source,
            capsule_sdk::peering::accept(tcp, local, limiter).await,
        )
    };
    let mut admission = Admission::new();
    let admitted = admission
        .next_session(&listener.listener, &subject, deadline, &handshake)
        .await;
    let channel = admitted_client(admitted, &subject, summary);
    summary.refused.extend(admission.into_refusals());
    let channel = channel?;
    let peer = channel.peer().device_id;
    tracing::info!(%peer, "peer pull: verified session");
    // Boxed, as the admission's handshake futures are: inline, the opening's state would grow
    // every future that awaits a pull.
    let client = match Box::pin(PeerClient::open_offering(channel, offer)).await {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%peer, %error, "peer pull: the verified session did not open");
            summary.peer = Some(peer);
            summary.failed.push(PeerFailure::new(
                peer.to_string(),
                error.kind(),
                error.to_string(),
            ));
            return None;
        }
    };

    let mut artifacts = Vec::new();
    for offered in client.listing().to_vec() {
        let pulled = match StagedArtifact::new(staging) {
            Ok(staged) => pull_over_channel_to(&client, &offered.address, offered.len, &staged.0)
                .await
                .map(|()| staged),
            Err(error) => Err(staging_failure(&error)),
        };
        artifacts.push((offered.address, pulled));
    }
    if let Err(error) = client.finish().await {
        tracing::debug!(%error, "peer pull: the peer was not told the session is over");
    }
    Some(Pulled {
        peer: client.peer().device_id,
        secret: client.peer().artifact_secret.clone(),
        artifacts,
    })
}

#[cfg(test)]
mod tests;
