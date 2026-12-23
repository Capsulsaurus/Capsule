//! **MLS resilience**: reconciliation over the server-authoritative commit chain, the
//! lost-commit retry primitive, and the group re-keying ceremony.
//!
//! SSoT: [MLS Resilience](https://docs/design/mls-resilience/).
//!
//! OpenMLS resolves ordinary concurrency (one commit wins, the other re-proposes — via the
//! `stage`/`merge`/`discard` primitives). This module owns the recovery contracts the base protocol
//! does *not* resolve on its own: a **lost commit**, **state divergence**, and a **whole-group
//! re-key** after a suspected compromise.
//!
//! **Recovery posture** (from the doc):
//! - *Server chain is authoritative.* Any local inconsistency is reconciled by replaying the
//!   server's chain; the server can order commits but holds no group secrets.
//! - *Re-bootstrap is always available.* A device whose MLS state is unrecoverable is removed and
//!   re-added — losing local MLS state never loses access to the data.
//! - *Quarantine, not silent acceptance.* Divergence is surfaced (an explicit
//!   [`ReconcileOutcome`]), never silently merged.
//!
//! **In-process transport.** This module makes no server changes: the server's authoritative
//! chain is supplied to [`reconcile_with_server`](OpenMlsAuthority::reconcile_with_server) as a
//! [`ServerChainView`] — the classification (behind / ahead / forked) that the real delivery
//! service would compute by comparing commit hashes against its persisted chain.

use std::collections::BTreeMap;

use openmls::prelude::MlsMessageOut;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::super::AlbumAuthority;
use super::commit::{CommitMessages, CommitPlan};
use super::identity::{self, LeafIdentity};
use super::messages::{SignedHandshake, SignedKeyPackage};
use super::{OpenMlsAuthority, OpenMlsAuthorityError, Result};
use crate::ambient::IdSource;
use crate::crypto::hash::{self, Hash32};
use crate::crypto::keys::VerifiedDirectories;

/// The content hash of an MLS commit message — its identity on the server-authoritative chain.
/// Suite-fixed SHA-256 over the commit's wire bytes; two applications of the same commit share a
/// hash (the idempotency identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitHash(pub Hash32);

/// The single "bring-me-current" reconciliation outcome (mls-resilience.md § Contract Skeleton).
/// Reconciliation is one entry point, not a per-failure-mode call; this enum reports which path was
/// taken, including the two that escalate to user action or re-bootstrap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Local state already matches the server head.
    UpToDate,
    /// Local was behind; the missing commits were replayed from the server's chain, in order.
    Reconciled {
        /// The commits applied, oldest first.
        applied_commits: Vec<CommitHash>,
    },
    /// Local diverged from the server in a way that is not a simple replay — surfaced to the user
    /// (quarantine), never silently merged.
    Diverged {
        /// This member's local MLS epoch.
        local_epoch: u64,
        /// The server's head MLS epoch.
        server_epoch: u64,
    },
    /// Local state is unrecoverable (a provable fork, or a commit that will not apply) — the member
    /// must discard its group state and re-bootstrap (be re-added by another device).
    Unrecoverable,
}

/// The server's authoritative commit chain **as seen relative to this member** — the classification
/// the real delivery service computes by comparing the member's head against its persisted chain.
/// This is the mock boundary: this module makes no server changes, so the caller supplies the
/// comparison result rather than this module querying a live server.
pub enum ServerChainView {
    /// The member's head equals the server head.
    UpToDate,
    /// The server is ahead: `missed_commits` are the wire bytes of the commits the member is
    /// missing, oldest first, for replay.
    Behind {
        /// The server's head MLS epoch.
        server_epoch: u64,
        /// The missing commits' wire bytes, oldest first.
        missed_commits: Vec<Vec<u8>>,
    },
    /// The member holds a commit whose hash is **absent** from the server's chain (it is ahead).
    /// `provable_fork` is `true` when the server has advanced past the local commit's parent with a
    /// *different* commit (re-submission can never land) — the discriminator between an honestly
    /// lost commit (retry) and a fork (re-bootstrap).
    LocalAhead {
        /// The server's head MLS epoch.
        server_epoch: u64,
        /// Whether the absence is a provable fork (vs. an honestly-lost commit still retryable).
        provable_fork: bool,
    },
}

/// Why a group re-key was triggered (mls-resilience.md § Group re-keying ceremony).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RekeyReason {
    /// An album admin manually initiated a full re-key.
    AdminInitiated,
    /// Response to a suspected compromise.
    SuspectedCompromise,
    /// Optional scheduled rotation for a long-lived album (deployment policy).
    ScheduledRotation,
}

impl RekeyReason {
    /// Whether the re-key replaces the leaf of every member. An attacker who holds a member's leaf
    /// secrets follows any commit that leaves that leaf in place, so only a schedule, which
    /// suspects nobody, does with less.
    #[must_use]
    pub fn replaces_every_leaf(self) -> bool {
        !matches!(self, Self::ScheduledRotation)
    }
}

/// The resume state of an in-flight re-keying ceremony (two phases: the re-key commit, then the
/// fresh-epoch broadcast). Persisted, so a crash between the phases resumes on restart — the
/// `intent_id` is the idempotency key it shares with the [upgrade](super::upgrade) ceremony.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RekeyState {
    /// The ceremony's idempotency key.
    pub intent_id: Uuid,
    /// Why the re-key was triggered.
    pub reason: RekeyReason,
    /// The commit, kept until the ceremony is finished: a member it removed has no other way back
    /// than the Welcome beside it.
    pub commit: SignedHandshake,
    /// The Welcome, when the commit replaced the leaves.
    pub welcome: Option<SignedHandshake>,
}

/// The artifacts a completed re-key produces, for delivery over the (out-of-scope) transport.
pub struct RekeyOutcome {
    /// The ceremony's idempotency key.
    pub intent_id: Uuid,
    /// Why the re-key was triggered.
    pub reason: RekeyReason,
    /// The re-key commit (phase 1), for delivery to the other members. When it replaced the leaves
    /// it evicts each of them, and is how they learn to look for the Welcome.
    pub commit: SignedHandshake,
    /// The `Welcome` by which every member comes back, when the re-key replaced the leaves. A
    /// member takes it with [`rejoin_via_welcome`](OpenMlsAuthority::rejoin_via_welcome).
    pub welcome: Option<SignedHandshake>,
    /// The fresh epoch's [`AlbumKeyDistribution`](super::AlbumKeyDistribution) (all members) and
    /// [`WriteTierDistribution`](super::WriteTierDistribution) (writers), and the history when the members come back by
    /// a Welcome — phase 2.
    pub key_delivery: Vec<MlsMessageOut>,
}

/// The lost-commit detection + backoff schedule (mls-resilience.md § Lost commit): a device that
/// doesn't see its committed epoch on the chain within the detection timeout re-submits, backing
/// off on each attempt, and after the budget is exhausted surfaces the change to the user (never
/// silently abandoned). Re-submission is idempotent — OpenMLS rejects a duplicate, so a retry that
/// *did* land is harmless.
///
/// Pure timing bookkeeping (no real sleeping) so it is deterministic under test.
#[derive(Clone, Debug)]
pub struct LostCommitTracker {
    attempts: u32,
    schedule: Vec<jiff::SignedDuration>,
}

impl Default for LostCommitTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl LostCommitTracker {
    /// A tracker with the defaults (owned here, not in the doc): detection timeout 30 s,
    /// backoff 30 s → 2 min → 10 min, 3 attempts.
    pub fn new() -> Self {
        Self {
            attempts: 0,
            schedule: vec![
                jiff::SignedDuration::from_secs(30),
                jiff::SignedDuration::from_secs(2 * 60),
                jiff::SignedDuration::from_secs(10 * 60),
            ],
        }
    }

    /// The detection timeout: a committed epoch not reflected on the chain within this is treated
    /// as lost.
    pub fn detection_timeout(&self) -> jiff::SignedDuration {
        jiff::SignedDuration::from_secs(30)
    }

    /// The maximum number of re-submission attempts before the change is surfaced to the user.
    pub fn max_attempts(&self) -> u32 {
        u32::try_from(self.schedule.len()).unwrap_or(u32::MAX)
    }

    /// Record a re-submission attempt; returns the backoff to wait before the next attempt, or
    /// `None` if the budget is now exhausted (the change must be surfaced to the user).
    pub fn record_attempt(&mut self) -> Option<jiff::SignedDuration> {
        let backoff = self.schedule.get(self.attempts as usize).copied();
        self.attempts = self.attempts.saturating_add(1);
        backoff
    }

    /// Whether the retry budget is exhausted.
    pub fn is_exhausted(&self) -> bool {
        self.attempts >= self.max_attempts()
    }

    /// How many attempts have been recorded.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }
}

impl OpenMlsAuthority {
    // ── Reconciliation ───────────────────────────────────────────────────────

    /// Bring this member current against the server-authoritative chain, reporting what happened as
    /// a [`ReconcileOutcome`]. The single reconciliation entry point (not a per-failure-mode call):
    ///
    /// - [`UpToDate`](ReconcileOutcome::UpToDate) — nothing to do;
    /// - [`Reconciled`](ReconcileOutcome::Reconciled) — the member was behind and replayed the
    ///   missed commits (the server-authoritative state);
    /// - [`Diverged`](ReconcileOutcome::Diverged) — the member is ahead with an honestly-lost
    ///   commit (surfaced to the user; the [`LostCommitTracker`] drives the actual re-submit),
    ///   never silently merged;
    /// - [`Unrecoverable`](ReconcileOutcome::Unrecoverable) — a provable fork, or a missed commit
    ///   that will not apply (e.g. this member was removed) — re-bootstrap.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, local_epoch = self.mls_epoch()))]
    pub fn reconcile_with_server(
        &mut self,
        view: ServerChainView,
        directories: &VerifiedDirectories,
    ) -> Result<ReconcileOutcome> {
        let local_epoch = self.mls_epoch();
        match view {
            ServerChainView::UpToDate => {
                tracing::debug!(album_id = %self.album_id, "reconcile: already up to date");
                Ok(ReconcileOutcome::UpToDate)
            }
            ServerChainView::Behind {
                server_epoch,
                missed_commits,
            } => {
                let mut applied = Vec::with_capacity(missed_commits.len());
                for bytes in missed_commits {
                    let commit_hash = CommitHash(hash::hash_bytes(&bytes));
                    let message = SignedHandshake::from_bytes(&bytes).map_err(|e| {
                        OpenMlsAuthorityError::Resilience(format!(
                            "missed commit failed to deserialize: {e}"
                        ))
                    })?;
                    match self.process_commit(&message, directories) {
                        Ok(_) => applied.push(commit_hash),
                        // The caller's to fetch, and no fault of the chain.
                        Err(e @ OpenMlsAuthorityError::NoDirectory(_)) => return Err(e),
                        Err(e) => {
                            // A missed commit that will not apply (evicted, corrupt) is unrecoverable
                            // by replay — the member re-bootstraps.
                            tracing::warn!(album_id = %self.album_id, error = %e, "reconcile: missed commit unapplicable; unrecoverable");
                            return Ok(ReconcileOutcome::Unrecoverable);
                        }
                    }
                }
                tracing::info!(album_id = %self.album_id, server_epoch, applied = applied.len(), "reconcile: replayed missed commits");
                Ok(ReconcileOutcome::Reconciled {
                    applied_commits: applied,
                })
            }
            ServerChainView::LocalAhead {
                server_epoch,
                provable_fork,
            } => {
                if provable_fork {
                    tracing::warn!(album_id = %self.album_id, local_epoch, server_epoch, "reconcile: provable fork; unrecoverable");
                    Ok(ReconcileOutcome::Unrecoverable)
                } else {
                    // Honestly-lost local commit: surface the divergence (the LostCommitTracker
                    // drives the re-submit within its budget). Never silently merged.
                    tracing::warn!(album_id = %self.album_id, local_epoch, server_epoch, "reconcile: local ahead (lost commit); diverged");
                    Ok(ReconcileOutcome::Diverged {
                        local_epoch,
                        server_epoch,
                    })
                }
            }
        }
    }

    // ── Group re-keying ceremony ─────────────────────────────────────────────

    /// The full group re-keying ceremony (mls-resilience.md § Group re-keying ceremony): mint a
    /// fresh epoch (new AMK + write-tier key) for the whole group as one `intent_id`-keyed
    /// operation, and prepare the fresh epoch's broadcast. Assets are **not** re-encrypted
    /// (content-addressed; prior AMKs are retained for reading history).
    ///
    /// `packages` holds one fresh KeyPackage for every other device in the album when `reason`
    /// [replaces every leaf](RekeyReason::replaces_every_leaf), and nothing otherwise.
    ///
    /// # Errors
    ///
    /// As [`begin_rekey`](Self::begin_rekey).
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, ?reason))]
    pub fn rekey_group(
        &mut self,
        ids: IdSource<'_>,
        reason: RekeyReason,
        packages: &[SignedKeyPackage],
        directories: &VerifiedDirectories,
    ) -> Result<RekeyOutcome> {
        self.begin_rekey(ids, reason, packages, directories)?;
        self.finish_rekey()
    }

    /// Phase 1 of the re-key: commit the fresh epoch and record the resume state, which keeps the
    /// commit for [`finish_rekey`](Self::finish_rekey). The single commit is the atomic cutover —
    /// until a member applies it, the album stays on the prior epoch, so a partial run never leaves
    /// two live write-tier keys. Export the state before anything of the outcome is sent.
    ///
    /// After a suspected compromise the commit removes every other leaf and adds each device again
    /// from its fresh KeyPackage, and this device's leaf takes a new signature key too. No secret
    /// an attacker took from any leaf then opens the new epoch.
    ///
    /// # Errors
    ///
    /// [`OpenMlsAuthorityError::NoFreshKeyPackage`] names every device that has none, before
    /// anything is committed: one leaf left in place would leave the attacker in.
    /// [`OpenMlsAuthorityError::NotEntitled`] when another than the owner replaces the leaves, or a
    /// package is of a device that has no leaf.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, ?reason))]
    pub fn begin_rekey(
        &mut self,
        ids: IdSource<'_>,
        reason: RekeyReason,
        packages: &[SignedKeyPackage],
        directories: &VerifiedDirectories,
    ) -> Result<Uuid> {
        self.ensure_not_tombstoned()?;
        let plan = if reason.replaces_every_leaf() {
            self.replacing_every_leaf(packages, directories)?
        } else {
            CommitPlan::default()
        };
        let intent_id = ids.uuid_v7();
        let CommitMessages { commit, welcome } = self.stage(plan)?;
        self.merge_staged()?;
        self.rekey_pending = Some(RekeyState {
            intent_id,
            reason,
            commit,
            welcome,
        });
        tracing::info!(album_id = %self.album_id, %intent_id, epoch = self.ceiling, "re-key phase 1 committed (fresh AMK + write-tier)");
        Ok(intent_id)
    }

    /// The commit that exchanges the leaf of every other member for the one in its package.
    fn replacing_every_leaf(
        &self,
        packages: &[SignedKeyPackage],
        directories: &VerifiedDirectories,
    ) -> Result<CommitPlan> {
        let mut fresh = BTreeMap::new();
        for package in packages {
            let add = identity::verify_key_package(package, &self.identity.provider, directories)?;
            fresh.insert(add.who, add);
        }
        let mut plan = CommitPlan {
            fresh_signer: true,
            ..CommitPlan::default()
        };
        let mut without = Vec::new();
        for (index, leaf) in self.group.treesync().full_leaves() {
            if index == self.group.own_leaf_index() {
                continue;
            }
            let who = LeafIdentity::of(leaf.credential())?;
            // A package made of the keys the leaf already has replaces nothing.
            let add = fresh.remove(&who).filter(|add| {
                let new = add.key_package.leaf_node();
                new.encryption_key() != leaf.encryption_key()
                    && new.signature_key() != leaf.signature_key()
            });
            match add {
                Some(add) => {
                    plan.adds.push(add);
                    plan.removals.push(index);
                }
                None => without.push(who.device_id),
            }
        }
        if !without.is_empty() {
            tracing::warn!(album_id = %self.album_id, devices = ?without, "re-key refused: members without a fresh KeyPackage");
            return Err(OpenMlsAuthorityError::NoFreshKeyPackage(without));
        }
        if let Some(stranger) = fresh.keys().next() {
            return Err(OpenMlsAuthorityError::NotEntitled(format!(
                "a re-key adds nobody, and device {} has no leaf",
                stranger.device_id
            )));
        }
        Ok(plan)
    }

    /// Phase 2 of the re-key: prepare the broadcast of the fresh epoch's keys, hand it back with
    /// what phase 1 committed, and clear the resume state. The commit is **not** made again (it
    /// merged in phase 1), so a resume after a crash never advances the epoch a second time.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id))]
    pub fn finish_rekey(&mut self) -> Result<RekeyOutcome> {
        let state = self.rekey_pending.take().ok_or_else(|| {
            OpenMlsAuthorityError::Resilience("no re-key in progress to finish".into())
        })?;
        let version = self.epoch_ceiling();
        let mut key_delivery = self.deliver_epoch(version)?;
        if state.welcome.is_some() {
            key_delivery.push(self.build_history_bundle(version)?);
        }
        self.completed_intents.insert(state.intent_id);
        tracing::info!(album_id = %self.album_id, intent_id = %state.intent_id, epoch = version.0, "group re-keyed");
        Ok(RekeyOutcome {
            intent_id: state.intent_id,
            reason: state.reason,
            commit: state.commit,
            welcome: state.welcome,
            key_delivery,
        })
    }

    /// Resume an interrupted re-key on restart (crash-resume): if a re-key was mid-flight
    /// ([`begin_rekey`](Self::begin_rekey) ran but [`finish_rekey`](Self::finish_rekey) did not),
    /// complete phase 2; otherwise `None`. The `intent_id` guarantees the epoch is never advanced a
    /// second time.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id))]
    pub fn resume_rekey(&mut self) -> Result<Option<RekeyOutcome>> {
        if self.rekey_pending.is_none() {
            return Ok(None);
        }
        tracing::info!(album_id = %self.album_id, "resuming interrupted re-key");
        self.finish_rekey().map(Some)
    }

    /// Whether a re-key is mid-flight (its commit merged but its broadcast not yet sent).
    pub fn rekey_in_progress(&self) -> bool {
        self.rekey_pending.is_some()
    }
}

#[cfg(test)]
mod tests;
