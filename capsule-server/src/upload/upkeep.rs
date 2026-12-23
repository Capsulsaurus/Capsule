//! What keeps a running server's upload sessions ending: the periodic pass over what no request
//! will come back for.
//!
//! Every step repairs something a request, a crash or an outage can leave behind, and each is
//! independent of the others: one that fails is logged and tried again by the next pass.
//!
//! 1. **Stranded claims.** A claimed session whose finisher ended without a terminal status —
//!    the session store refused the write — is driven again ([`super::driving`] tells it from a
//!    slow one). The steps are the ones boot recovery runs, and each resumes.
//! 2. **Orphaned stages.** A stage whose session expired is abandoned, and a guest drop's link
//!    gets its caps back. Creating a session opens
//!    the stage first, so a stage is an orphan only once two looks [`ORPHAN_GRACE`] apart both
//!    found no session for it.
//! 3. **Expired reservations.** The quota an expired session held goes back
//!    ([`reservation::ReservationSweep`]).
//! 4. **Pressure.** Stale sessions are discarded while the blob store is full
//!    ([`reservation::relieve_pressure`]).

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};

use super::{UploadContext, finalize, reservation};
use crate::attestation::AttestationContext;
use crate::drop::DropContext;
use crate::store::UploadId;

/// How often `serve` runs a pass: about as long as a client refused for a full store waits
/// before it asks again.
pub const UPKEEP_TICK: std::time::Duration = std::time::Duration::from_mins(1);

/// How long a stage must have gone without a session before it is abandoned. Far longer than a
/// create takes between opening the stage and recording the session.
pub const ORPHAN_GRACE: SignedDuration = SignedDuration::from_mins(10);

/// The upkeep of one server's upload sessions, with what it remembers between passes.
#[derive(Debug)]
pub struct Upkeep {
    uploads: UploadContext,
    drops: DropContext,
    attestation: AttestationContext,
    /// The stages with no session, and when each was first seen without one.
    orphans: BTreeMap<UploadId, Timestamp>,
}

impl Upkeep {
    /// Upkeep over the stores the request path uses.
    pub fn new(
        uploads: UploadContext,
        drops: DropContext,
        attestation: AttestationContext,
    ) -> Self {
        Self {
            uploads,
            drops,
            attestation,
            orphans: BTreeMap::new(),
        }
    }

    /// Run one pass.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn pass(&mut self) {
        self.resume_stranded().await;
        self.abandon_orphans().await;
        self.release_expired().await;
        if let Err(error) = reservation::relieve_pressure(&self.uploads, self.drops.drops()).await {
            tracing::error!(%error, "a pressure relief pass failed; the next pass retries");
        }
    }

    /// Drive every claim no finisher holds to a terminal state.
    async fn resume_stranded(&self) {
        let claimed = match self.uploads.sessions().claimed().await {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!(%error, "could not list the claimed sessions; the next pass retries");
                return;
            }
        };
        if claimed.is_empty() {
            return;
        }
        finalize::recover(&self.uploads, &self.attestation, claimed.clone()).await;
        crate::drop::deposit::recover(&self.drops, claimed).await;
    }

    /// Abandon every stage that has had no session for [`ORPHAN_GRACE`].
    async fn abandon_orphans(&mut self) {
        let staged = match self.uploads.blobs().staged().await {
            Ok(staged) => staged,
            Err(error) => {
                tracing::error!(%error, "could not list the staged uploads; the next pass retries");
                return;
            }
        };
        let now = self.uploads.clock().now();
        let mut orphans = BTreeMap::new();
        for upload in staged {
            match self.uploads.sessions().read(&upload).await {
                Ok(None) => {}
                Ok(Some(_)) => continue,
                Err(error) => {
                    tracing::error!(%error, upload_id = %upload, "could not read a stage's session; the stage is kept");
                    continue;
                }
            }
            let since = self.orphans.get(&upload).copied().unwrap_or(now);
            if now.duration_since(since) < ORPHAN_GRACE {
                orphans.insert(upload, since);
                continue;
            }
            // A guest drop's link first: once the stage is gone nothing names the session again.
            reservation::refund_link_logged(self.drops.drops(), &upload).await;
            match self.uploads.blobs().abandon(&upload).await {
                Ok(_) => {
                    tracing::info!(upload_id = %upload, "abandoned the stage of a session that is gone");
                }
                Err(error) => {
                    tracing::error!(%error, upload_id = %upload, "an orphaned stage could not be abandoned; the next pass retries");
                    orphans.insert(upload, since);
                }
            }
        }
        self.orphans = orphans;
    }

    /// Give back the quota expired sessions held.
    async fn release_expired(&self) {
        let now = self.uploads.clock().now();
        if let Err(error) = self.uploads.reservation_sweep().sweep(now).await {
            tracing::error!(%error, "the expired upload reservations could not be swept; the next pass retries");
        }
    }
}
