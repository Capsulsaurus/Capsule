//! What an operator may do to an account from the server's own command line.
//!
//! `capsule-server account …` (`crate::cli`) is the only caller: nothing here has a route, so no
//! credential of any kind reaches it over the network. Every act takes a [`Mode`] and a dry run
//! reports what the applied one would do. None of them touches a key, a device directory or an
//! encrypted byte.
//!
//! # Linking is the operator's act, never a guess
//!
//! An account is found by the provider's `(issuer, subject)` and is never linked by address
//! (design/oidc.md, O11 and O12), because whoever controls an address at the provider would then
//! take the account. The person who runs the server can know that two identities are one person,
//! so [`AccountAdministration::link`] and [`AccountAdministration::rewrite_issuer`] let them say
//! so. An identity that already signs in to another account is a **collision** and is refused:
//! moving it would lock that account's owner out in turn.
//!
//! # What an act leaves behind
//!
//! Each applied act is one event per account in the owner's activity log, and an `INFO` line.
//! The event is written after the act, like every other one, so a log that is down never blocks
//! an incident response.

use std::fmt;
use std::sync::Arc;

use jiff::Timestamp;

pub mod postgres;

pub use self::postgres::PostgresAccountLinks;
use super::directory::{DirectoryError, DirectoryFuture};
use super::totp::SecondFactorRemoval;
use crate::activity::{ActivityContext, ActivityKind};
use crate::gc::Mode;
use crate::store::{AuthStateStore, Clock, StoreError, UserId};

/// How an operator names an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountSelector {
    /// By its id.
    User(UserId),
    /// By the address it holds, compared verbatim as every sign-in compares it.
    Email(String),
}

impl fmt::Display for AccountSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User(user) => write!(f, "{user}"),
            Self::Email(email) => f.write_str(email),
        }
    }
}

/// A provider identity: the pair an account is keyed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderIdentity {
    /// The provider's issuer, exactly as its ID tokens carry it.
    pub issuer: String,
    /// The provider's stable id for the person.
    pub subject: String,
}

/// An account as these commands see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountEntry {
    /// Its id.
    pub user_id: UserId,
    /// The provider identity that signs in to it, if one does.
    pub identity: Option<ProviderIdentity>,
}

/// What an issuer rewrite moves, or what stops it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssuerRewrite {
    /// The accounts linked at the old issuer, in id order.
    pub accounts: Vec<UserId>,
    /// Those of them whose subject already signs in to a different account at the new issuer.
    /// Any at all, and nothing is written.
    pub collisions: Vec<UserId>,
}

/// The provider links of the accounts, as an operator reads and corrects them.
///
/// Apart from [`FederatedAccounts`](super::oidc::FederatedAccounts) because a route holds that
/// one, and nothing a request can reach may move a link.
pub trait AccountLinks: fmt::Debug + Send + Sync {
    /// The account `selector` names, or `None`.
    fn find<'a>(
        &'a self,
        selector: &'a AccountSelector,
    ) -> DirectoryFuture<'a, Option<AccountEntry>>;

    /// The account `identity` signs in to, or `None`.
    fn holder<'a>(&'a self, identity: &'a ProviderIdentity) -> DirectoryFuture<'a, Option<UserId>>;

    /// Make `identity` the one that signs in to `user`, replacing any it had.
    ///
    /// `false`, with nothing written, when another account holds `identity` or `user` is not an
    /// account. The check and the write are one operation.
    fn link<'a>(
        &'a self,
        user: &'a UserId,
        identity: &'a ProviderIdentity,
        at: Timestamp,
    ) -> DirectoryFuture<'a, bool>;

    /// What moving every link at `from` to `to` would do. Writes nothing.
    fn plan_rewrite<'a>(&'a self, from: &'a str, to: &'a str)
    -> DirectoryFuture<'a, IssuerRewrite>;

    /// Move every link at `from` to `to`, all of them or none.
    ///
    /// Any collision leaves every link as it was, and the answer names them.
    fn rewrite_issuer<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        at: Timestamp,
    ) -> DirectoryFuture<'a, IssuerRewrite>;
}

/// What [`AccountAdministration::link`] did, or would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkReport {
    /// No account answers to the selector.
    NoSuchAccount,
    /// The identity already signs in to this account. Nothing to do.
    AlreadyLinked(UserId),
    /// The identity signs in to another account, `holder`. Refused.
    Collision {
        /// The account asked for.
        user: UserId,
        /// The account that holds the identity.
        holder: UserId,
    },
    /// The identity now signs in to `user`, or would.
    Linked {
        /// The account.
        user: UserId,
        /// The identity that signed in to it before and no longer does.
        replaced: Option<ProviderIdentity>,
    },
}

/// One account whose sessions an operator ended, or would end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revoked {
    /// The account.
    pub user: UserId,
    /// How many live sessions it had.
    pub sessions: usize,
}

/// What [`AccountAdministration::remove_second_factor`] did, or would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemovalReport {
    /// No account answers to the selector.
    NoSuchAccount,
    /// The account has no second factor, confirmed or pending. Nothing was done.
    NoSecondFactor(UserId),
    /// The factor is gone and the account's sessions with it, or would be.
    Removed(Revoked),
}

/// The stores an [`AccountAdministration`] acts on. Named rather than ordered, as
/// [`AuthCollaborators`](crate::auth::AuthCollaborators) is.
#[derive(Debug, Clone)]
pub struct AdministrationCollaborators {
    /// The provider links.
    pub links: Arc<dyn AccountLinks>,
    /// The session ledger.
    pub sessions: Arc<dyn AuthStateStore>,
    /// The second factors, without their secrets.
    pub second_factors: Arc<dyn SecondFactorRemoval>,
    /// Where each act is recorded for the account's owner.
    pub activity: ActivityContext,
    /// The clock a write is stamped from.
    pub clock: Arc<dyn Clock>,
}

/// The operator's acts on accounts.
#[derive(Debug, Clone)]
pub struct AccountAdministration {
    links: Arc<dyn AccountLinks>,
    sessions: Arc<dyn AuthStateStore>,
    second_factors: Arc<dyn SecondFactorRemoval>,
    activity: ActivityContext,
    clock: Arc<dyn Clock>,
}

/// A session store that cannot answer, in the vocabulary every act here fails in.
fn sessions_unavailable(error: StoreError) -> DirectoryError {
    DirectoryError::Unavailable {
        detail: error.to_string(),
    }
}

impl AccountAdministration {
    /// The acts over the stores the server serves from.
    pub fn new(collaborators: AdministrationCollaborators) -> Self {
        let AdministrationCollaborators {
            links,
            sessions,
            second_factors,
            activity,
            clock,
        } = collaborators;
        Self {
            links,
            sessions,
            second_factors,
            activity,
            clock,
        }
    }

    /// End every session of `user`: the one path every act that signs an account out takes.
    ///
    /// It touches no key, directory or data, so the owner signs in again with what they have.
    async fn end_sessions(&self, user: &UserId, mode: Mode) -> Result<Revoked, DirectoryError> {
        let sessions = match mode {
            Mode::DryRun => self.sessions.sessions_for_user(user).await,
            Mode::Apply => self.sessions.close_all_for_user(user).await,
        }
        .map_err(sessions_unavailable)?
        .len();
        if mode == Mode::Apply && sessions > 0 {
            tracing::warn!(%user, sessions, "an operator ended every session of an account");
            self.activity
                .record(user, ActivityKind::SessionsRevokedByOperator, None, None)
                .await;
        }
        Ok(Revoked {
            user: user.clone(),
            sessions,
        })
    }

    /// End every session of the account `selector` names. `None` when there is no such account.
    ///
    /// # Errors
    ///
    /// [`DirectoryError::Unavailable`] when a store cannot answer.
    pub async fn revoke_sessions(
        &self,
        selector: &AccountSelector,
        mode: Mode,
    ) -> Result<Option<Revoked>, DirectoryError> {
        match self.links.find(selector).await? {
            Some(account) => self.end_sessions(&account.user_id, mode).await.map(Some),
            None => Ok(None),
        }
    }

    /// End every session of every account, one account at a time, in id order.
    ///
    /// # Errors
    ///
    /// [`DirectoryError::Unavailable`] when a store cannot answer. The accounts before the
    /// failure stay signed out, and running it again reaches the rest.
    pub async fn revoke_every_session(&self, mode: Mode) -> Result<Vec<Revoked>, DirectoryError> {
        let users = self
            .sessions
            .users_with_sessions()
            .await
            .map_err(sessions_unavailable)?;
        let mut revoked = Vec::with_capacity(users.len());
        for user in &users {
            revoked.push(self.end_sessions(user, mode).await?);
        }
        Ok(revoked)
    }

    /// Remove the second factor of the account `selector` names, and end its sessions.
    ///
    /// The sessions go first, so a run that fails between the two is finished by running it
    /// again: a factor that is still there still says there is something to do.
    ///
    /// # Errors
    ///
    /// [`DirectoryError::Unavailable`] when a store cannot answer.
    pub async fn remove_second_factor(
        &self,
        selector: &AccountSelector,
        mode: Mode,
    ) -> Result<RemovalReport, DirectoryError> {
        let Some(account) = self.links.find(selector).await? else {
            return Ok(RemovalReport::NoSuchAccount);
        };
        let user = account.user_id;
        if self.second_factors.state(&user).await?.is_none() {
            return Ok(RemovalReport::NoSecondFactor(user));
        }
        let revoked = self.end_sessions(&user, mode).await?;
        if mode == Mode::Apply {
            self.second_factors.remove(&user).await?;
            tracing::warn!(%user, "an operator removed an account's second factor");
            self.activity
                .record(&user, ActivityKind::TotpRemovedByOperator, None, None)
                .await;
        }
        Ok(RemovalReport::Removed(revoked))
    }

    /// The account `selector` names, or `None`.
    ///
    /// # Errors
    ///
    /// [`DirectoryError::Unavailable`] when the store cannot answer.
    pub async fn find(
        &self,
        selector: &AccountSelector,
    ) -> Result<Option<AccountEntry>, DirectoryError> {
        self.links.find(selector).await
    }

    /// Make `identity` the one that signs in to the account `selector` names.
    ///
    /// The account keeps its password, its sessions and its data. An identity it had before
    /// stops signing in to it, which is what a move to another provider needs: a new provider
    /// names the same person by another subject.
    ///
    /// # Errors
    ///
    /// [`DirectoryError::Unavailable`] when the store cannot answer.
    pub async fn link(
        &self,
        selector: &AccountSelector,
        identity: &ProviderIdentity,
        mode: Mode,
    ) -> Result<LinkReport, DirectoryError> {
        let Some(account) = self.links.find(selector).await? else {
            return Ok(LinkReport::NoSuchAccount);
        };
        let user = account.user_id;
        if account.identity.as_ref() == Some(identity) {
            return Ok(LinkReport::AlreadyLinked(user));
        }
        if let Some(holder) = self.links.holder(identity).await? {
            tracing::warn!(%user, %holder, issuer = %identity.issuer, "an operator's link was refused: another account holds the identity");
            return Ok(LinkReport::Collision { user, holder });
        }
        if mode == Mode::Apply {
            if !self.links.link(&user, identity, self.clock.now()).await? {
                return Err(DirectoryError::Unavailable {
                    detail: "the account or the identity changed during the act; run it again"
                        .to_owned(),
                });
            }
            tracing::info!(%user, issuer = %identity.issuer, subject = %identity.subject, "an operator linked an account to a provider identity");
            self.activity
                .record(&user, ActivityKind::IdentityLinked, None, None)
                .await;
        }
        Ok(LinkReport::Linked {
            user,
            replaced: account.identity,
        })
    }

    /// Move every account linked at the issuer `from` to the issuer `to`, keeping each subject.
    ///
    /// For a provider whose address changed. A different provider mints different subjects, so
    /// moving to one is a [`Self::link`] per account.
    ///
    /// # Errors
    ///
    /// [`DirectoryError::Unavailable`] when the store cannot answer.
    pub async fn rewrite_issuer(
        &self,
        from: &str,
        to: &str,
        mode: Mode,
    ) -> Result<IssuerRewrite, DirectoryError> {
        if mode == Mode::DryRun {
            return self.links.plan_rewrite(from, to).await;
        }
        let report = self
            .links
            .rewrite_issuer(from, to, self.clock.now())
            .await?;
        if !report.collisions.is_empty() {
            tracing::warn!(
                from,
                to,
                collisions = report.collisions.len(),
                "an operator's issuer rewrite was refused"
            );
            return Ok(report);
        }
        tracing::info!(
            from,
            to,
            accounts = report.accounts.len(),
            "an operator moved every link from one issuer to another"
        );
        for user in &report.accounts {
            self.activity
                .record(user, ActivityKind::IdentityLinked, None, None)
                .await;
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests;
