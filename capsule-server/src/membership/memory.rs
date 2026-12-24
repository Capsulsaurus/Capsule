//! [`InMemoryMembership`] — the deterministic double.
//!
//! One mutex over both maps, which is what makes [`MembershipStore::apply_roster`] one critical
//! section: the version comparison and the replacement happen under the same lock.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;

use super::{
    Block, BlockOutcome, Listing, MAX_BLOCKS, MemberRole, Membership, MembershipStore, Revocation,
    RosterOutcome, RosterRecord, grants, precheck,
};
use crate::moderation::{Standing, StandingFacts};
use crate::store::{AlbumId, StoreError, StoreFuture, UserId};

/// The deterministic membership store.
#[derive(Debug, Default)]
pub struct InMemoryMembership {
    inner: Mutex<Inner>,
    /// What an owner's roster is decided on. A store given none refuses every one.
    standing: Option<Arc<dyn StandingFacts>>,
}

/// One account's row for one album.
#[derive(Debug, Clone)]
struct MemberRow {
    role: MemberRole,
    granted_epoch: u64,
    revoked: Option<Revocation>,
}

#[derive(Debug, Default)]
pub(crate) struct Inner {
    rosters: BTreeMap<AlbumId, RosterRecord>,
    members: BTreeMap<(AlbumId, UserId), MemberRow>,
    /// Who owns an album, as the last roster published for it says.
    owners: BTreeMap<AlbumId, UserId>,
    /// Since when the first account blocks the second.
    blocks: BTreeMap<(UserId, UserId), Timestamp>,
}

impl InMemoryMembership {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same store, deciding an owner's roster on `standing`.
    #[must_use]
    pub fn with_standing(mut self, standing: Arc<dyn StandingFacts>) -> Self {
        self.standing = Some(standing);
        self
    }

    /// Every roster, with roster writes held off until the guard drops.
    pub(crate) fn held(&self) -> std::sync::MutexGuard<'_, Inner> {
        lock(&self.inner)
    }
}

impl Inner {
    /// [`MembershipStore::apply_roster`], with the lock already held and the owner's standing
    /// decided.
    fn apply(
        &mut self,
        roster: RosterRecord,
        members: Vec<(UserId, MemberRole)>,
        standing: &Standing,
        owner: Option<&UserId>,
    ) -> RosterOutcome {
        let album = roster.album_id.clone();
        let live: Vec<UserId> = self
            .members
            .iter()
            .filter(|((row_album, _), row)| row_album == &album && row.revoked.is_none())
            .map(|((_, user), _)| user.clone())
            .collect();
        if let Some(outcome) = precheck(self.rosters.get(&album), &live, &roster, &members) {
            return outcome;
        }
        let mut granted = members
            .iter()
            .filter(|(user, role)| grants(&self.listed(&album, user), *role))
            .peekable();
        if !standing.may_write() && granted.peek().is_some() {
            return RosterOutcome::Suspended;
        }
        if let Some(owner) = owner {
            if let Some((user, _)) =
                granted.find(|(user, _)| self.blocks(owner, user) || self.blocks(user, owner))
            {
                return RosterOutcome::Blocked { user: user.clone() };
            }
            self.owners.insert(album.clone(), owner.clone());
        }
        let listed: BTreeMap<UserId, MemberRole> = members.into_iter().collect();

        // Everyone live who is not on the new list vanished at this version and epoch.
        for ((row_album, user), row) in &mut self.members {
            if row_album == &album && row.revoked.is_none() && !listed.contains_key(user) {
                row.revoked = Some(Revocation {
                    at_version: roster.roster_version,
                    at_epoch: roster.amk_epoch,
                });
            }
        }
        for (user, role) in listed {
            let key = (album.clone(), user);
            match self.members.get_mut(&key) {
                // Continuing: the role may change, the grant does not.
                Some(row) if row.revoked.is_none() => row.role = role,
                // New, or re-admitted: a fresh grant at this roster's epoch.
                _ => {
                    self.members.insert(
                        key,
                        MemberRow {
                            role,
                            granted_epoch: roster.amk_epoch,
                            revoked: None,
                        },
                    );
                }
            }
        }
        tracing::info!(
            %album,
            roster_version = roster.roster_version,
            amk_epoch = roster.amk_epoch,
            "an album roster was applied"
        );
        self.rosters.insert(album, roster.clone());
        RosterOutcome::Applied(roster)
    }

    fn blocks(&self, blocker: &UserId, blocked: &UserId) -> bool {
        let pair = (blocker.clone(), blocked.clone());
        self.blocks.contains_key(&pair)
    }

    /// Whether the owner of `album` blocks `user`.
    fn shut_out(&self, album: &AlbumId, user: &UserId) -> bool {
        let owner = self.owners.get(album);
        owner.is_some_and(|owner| self.blocks(owner, user))
    }

    /// What `user` is to `album`: what its rosters say, unless its owner blocks them.
    pub(crate) fn membership(&self, album: &AlbumId, user: &UserId) -> Membership {
        let listed = self.listed(album, user);
        match (self.rosters.get(album), &listed) {
            (Some(roster), Membership::Member { .. }) if self.shut_out(album, user) => {
                Membership::Revoked(Revocation {
                    at_version: roster.roster_version,
                    at_epoch: roster.amk_epoch,
                })
            }
            _ => listed,
        }
    }

    /// What the rosters of `album` say of `user`, whoever is blocked.
    fn listed(&self, album: &AlbumId, user: &UserId) -> Membership {
        match self.members.get(&(album.clone(), user.clone())) {
            None => Membership::Never,
            Some(row) => match row.revoked {
                Some(revocation) => Membership::Revoked(revocation),
                None => Membership::Member {
                    role: row.role,
                    granted_epoch: row.granted_epoch,
                },
            },
        }
    }
}

/// Take the lock, recovering from a poisoned mutex.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl MembershipStore for InMemoryMembership {
    fn apply_roster(
        &self,
        roster: RosterRecord,
        members: Vec<(UserId, MemberRole)>,
    ) -> StoreFuture<'_, RosterOutcome> {
        Box::pin(
            async move { Ok(lock(&self.inner).apply(roster, members, &Standing::Active, None)) },
        )
    }

    fn apply_roster_by<'a>(
        &'a self,
        owner: &'a UserId,
        roster: RosterRecord,
        members: Vec<(UserId, MemberRole)>,
    ) -> StoreFuture<'a, RosterOutcome> {
        Box::pin(async move {
            let unread = || StoreError::Rejected {
                store: "membership",
                detail: "this store was given no standing to decide a roster on".to_owned(),
            };
            let standing = self.standing.as_ref().ok_or_else(unread)?;
            let mut submitted = Some((roster, members));
            let mut outcome = None;
            // The standing's lock, then this store's: the order the PostgreSQL adapter takes
            // them in.
            standing.while_held(owner, &mut |standing| {
                if let Some((roster, members)) = submitted.take() {
                    outcome = Some(lock(&self.inner).apply(roster, members, standing, Some(owner)));
                }
            })?;
            outcome.ok_or_else(unread)
        })
    }

    fn membership<'a>(
        &'a self,
        album: &'a AlbumId,
        user: &'a UserId,
    ) -> StoreFuture<'a, Membership> {
        Box::pin(async move { Ok(lock(&self.inner).membership(album, user)) })
    }

    fn current_roster<'a>(&'a self, album: &'a AlbumId) -> StoreFuture<'a, Option<RosterRecord>> {
        Box::pin(async move { Ok(lock(&self.inner).rosters.get(album).cloned()) })
    }

    fn listings<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Vec<Listing>> {
        Box::pin(async move {
            let inner = lock(&self.inner);
            Ok(inner
                .members
                .iter()
                .filter(|((_, listed), _)| listed == user)
                .map(|((album, _), row)| Listing {
                    album: album.clone(),
                    live: row.revoked.is_none() && !inner.shut_out(album, user),
                })
                .collect())
        })
    }

    fn set_block<'a>(
        &'a self,
        blocker: &'a UserId,
        blocked: &'a UserId,
        since: Timestamp,
    ) -> StoreFuture<'a, BlockOutcome> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            let held = inner.blocks.keys().filter(|(by, _)| by == blocker).count();
            if held >= MAX_BLOCKS && !inner.blocks(blocker, blocked) {
                return Ok(BlockOutcome::Full);
            }
            let pair = (blocker.clone(), blocked.clone());
            let since = *inner.blocks.entry(pair).or_insert(since);
            let albums = inner
                .members
                .iter()
                .filter(|((_, user), row)| user == blocked && row.revoked.is_none())
                .map(|((album, _), _)| album)
                .filter(|album| inner.owners.get(*album) == Some(blocker))
                .cloned()
                .collect();
            Ok(BlockOutcome::Blocked { since, albums })
        })
    }

    fn lift_block<'a>(&'a self, blocker: &'a UserId, blocked: &'a UserId) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            let pair = (blocker.clone(), blocked.clone());
            Ok(lock(&self.inner).blocks.remove(&pair).is_some())
        })
    }

    fn blocks_of<'a>(&'a self, blocker: &'a UserId) -> StoreFuture<'a, Vec<Block>> {
        Box::pin(async move {
            Ok(lock(&self.inner)
                .blocks
                .iter()
                .filter(|((by, _), _)| by == blocker)
                .map(|((_, user), since)| Block {
                    user: user.clone(),
                    since: *since,
                })
                .collect())
        })
    }
}
