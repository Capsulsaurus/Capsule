//! `capsule-server account …`: the operator's acts on one account, or on all of them.
//!
//! Every act is a dry run without `--apply`, and what it would do is what the applied run does.

use std::fmt::Write as _;

use clap::{Args, Subcommand};
use color_eyre::eyre::{Result, eyre};

use super::BackendArgs;
use crate::auth::administration::{
    AccountAdministration, AccountSelector, IssuerRewrite, LinkReport, ProviderIdentity,
    RemovalReport, Revoked,
};
use crate::gc::Mode;
use crate::store::UserId;

/// The acts an operator performs on accounts.
#[derive(Debug, Subcommand)]
pub enum AccountAction {
    /// Make an identity-provider identity the one that signs in to an account.
    ///
    /// For an account that existed before single sign-on, or a person whose new provider names
    /// them differently. The account keeps its password, sessions and data. An identity it had
    /// before stops signing in to it. Refused when the identity already signs in to another
    /// account.
    Link {
        /// Which account.
        #[command(flatten)]
        account: OneAccount,

        /// The provider's issuer, exactly as `OIDC_ISSUER` holds it.
        #[arg(long, value_name = "URL")]
        issuer: String,

        /// The provider's stable id for the person, the `sub` of its ID tokens. A refused
        /// sign-in logs it.
        #[arg(long, value_name = "SUB")]
        subject: String,

        /// How it runs.
        #[command(flatten)]
        run: RunArgs,
    },

    /// Move every account linked at one issuer to another, keeping each subject.
    ///
    /// For a provider whose address changed. A different provider has different subjects, so use
    /// `link` for each account instead. Moves all of them, or none if one would collide.
    RewriteIssuer {
        /// The issuer the accounts are linked at now.
        #[arg(long, value_name = "URL")]
        from: String,

        /// The issuer to link them at.
        #[arg(long, value_name = "URL")]
        to: String,

        /// How it runs.
        #[command(flatten)]
        run: RunArgs,
    },

    /// End every session of one account, or of every account.
    ///
    /// For a lost device, a person who has left, or a suspected break-in. A device that is signed
    /// out keeps what it holds and has to sign in again. No key, device or data is touched, and
    /// the account can still sign in.
    RevokeSessions {
        /// Whose sessions.
        #[command(flatten)]
        account: SomeAccounts,

        /// How it runs.
        #[command(flatten)]
        run: RunArgs,
    },

    /// Remove the second factor of an account whose owner lost their authenticator.
    ///
    /// Ends every session of the account too. Be sure who is asking: afterwards the password, or
    /// the provider, is enough to sign in. It opens no encrypted data.
    RemoveSecondFactor {
        /// Which account.
        #[command(flatten)]
        account: OneAccount,

        /// How it runs.
        #[command(flatten)]
        run: RunArgs,
    },
}

/// One account by its id or its address, or every account.
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct SomeAccounts {
    /// The account, by its user id.
    #[arg(long, value_name = "USER_ID")]
    user: Option<String>,

    /// The account, by the email address it holds.
    #[arg(long, value_name = "ADDRESS")]
    email: Option<String>,

    /// Every account on this server.
    #[arg(long)]
    all: bool,
}

/// One account, by its id or its address.
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct OneAccount {
    /// The account, by its user id.
    #[arg(long, value_name = "USER_ID")]
    user: Option<String>,

    /// The account, by the email address it holds.
    #[arg(long, value_name = "ADDRESS")]
    email: Option<String>,
}

/// The selector a clap group guarantees one of.
fn selector(user: Option<&str>, email: Option<&str>) -> Result<AccountSelector> {
    match (user, email) {
        (Some(user), _) => Ok(AccountSelector::User(UserId::new(user))),
        (None, Some(email)) => Ok(AccountSelector::Email(email.to_owned())),
        (None, None) => Err(eyre!("name the account with --user or --email")),
    }
}

impl OneAccount {
    pub(super) fn selector(&self) -> Result<AccountSelector> {
        selector(self.user.as_deref(), self.email.as_deref())
    }
}

/// How an act runs, and over what.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// Carry it out. Without this nothing is written.
    #[arg(long)]
    apply: bool,

    /// Where state lives.
    #[command(flatten)]
    backend: BackendArgs,
}

impl RunArgs {
    /// Where state lives.
    pub(super) fn backend(&self) -> &BackendArgs {
        &self.backend
    }

    /// Whether this run writes.
    pub(super) fn mode(&self) -> Mode {
        super::mode(self.apply)
    }
}

impl AccountAction {
    fn run_args(&self) -> &RunArgs {
        match self {
            Self::Link { run, .. }
            | Self::RewriteIssuer { run, .. }
            | Self::RevokeSessions { run, .. }
            | Self::RemoveSecondFactor { run, .. } => run,
        }
    }

    /// Where state lives, whichever act.
    pub(super) fn backend(&self) -> &BackendArgs {
        self.run_args().backend()
    }

    /// Whether this run writes.
    fn mode(&self) -> Mode {
        self.run_args().mode()
    }
}

/// What an act came to: the text for stdout, and whether it was refused.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Outcome {
    /// The report.
    pub(super) report: String,
    /// Whether the act was refused with nothing written.
    pub(super) refused: bool,
}

impl Outcome {
    pub(super) fn done(report: String) -> Self {
        Self {
            report,
            refused: false,
        }
    }

    pub(super) fn refused(report: String) -> Self {
        Self {
            report,
            refused: true,
        }
    }
}

/// The last line of a dry run that found something to do.
const DRY_RUN: &str = "dry run: nothing was written. Run it again with --apply to carry it out.\n";

/// Perform `action`.
pub(super) async fn perform(
    accounts: &AccountAdministration,
    action: &AccountAction,
) -> Result<Outcome> {
    let mode = action.mode();
    match action {
        AccountAction::Link {
            account,
            issuer,
            subject,
            ..
        } => {
            let selector = account.selector()?;
            let identity = ProviderIdentity {
                issuer: issuer.clone(),
                subject: subject.clone(),
            };
            let report = accounts
                .link(&selector, &identity, mode)
                .await
                .map_err(|error| eyre!("the account could not be linked: {error}"))?;
            Ok(render_link(&selector, &identity, &report, mode))
        }
        AccountAction::RewriteIssuer { from, to, .. } => {
            if from == to {
                return Err(eyre!("--from and --to name the same issuer"));
            }
            let report = accounts
                .rewrite_issuer(from, to, mode)
                .await
                .map_err(|error| eyre!("the issuer could not be rewritten: {error}"))?;
            Ok(render_rewrite(from, to, &report, mode))
        }
        AccountAction::RevokeSessions { account, .. } if account.all => {
            let revoked = accounts
                .revoke_every_session(mode)
                .await
                .map_err(|error| eyre!("the sessions could not all be ended: {error}"))?;
            Ok(render_revoked(&revoked, mode))
        }
        AccountAction::RevokeSessions { account, .. } => {
            let selector = selector(account.user.as_deref(), account.email.as_deref())?;
            let revoked = accounts
                .revoke_sessions(&selector, mode)
                .await
                .map_err(|error| eyre!("the sessions could not be ended: {error}"))?;
            Ok(match revoked {
                Some(revoked) => render_revoked(&[revoked], mode),
                None => no_such_account(&selector),
            })
        }
        AccountAction::RemoveSecondFactor { account, .. } => {
            let selector = account.selector()?;
            let report = accounts
                .remove_second_factor(&selector, mode)
                .await
                .map_err(|error| eyre!("the second factor could not be removed: {error}"))?;
            Ok(render_removal(&selector, &report, mode))
        }
    }
}

fn render_revoked(revoked: &[Revoked], mode: Mode) -> Outcome {
    let sessions: usize = revoked.iter().map(|account| account.sessions).sum();
    if sessions == 0 {
        return Outcome::done("no live session\n".to_owned());
    }
    let mut text = String::new();
    for Revoked { user, sessions } in revoked {
        let _ = writeln!(
            text,
            "{}: {sessions} of {user}",
            verb(mode, "sessions ended", "would end sessions")
        );
    }
    closed(text, mode)
}

fn render_removal(selector: &AccountSelector, report: &RemovalReport, mode: Mode) -> Outcome {
    match report {
        RemovalReport::NoSuchAccount => no_such_account(selector),
        RemovalReport::NoSecondFactor(user) => {
            Outcome::done(format!("no second factor: {user}. Nothing was changed.\n"))
        }
        RemovalReport::Removed(Revoked { user, sessions }) => closed(
            format!(
                "{}: {user}\n{}: {sessions}\n",
                verb(mode, "second factor removed", "would remove second factor"),
                verb(mode, "sessions ended", "would end sessions"),
            ),
            mode,
        ),
    }
}

/// `done` once applied, and what it would be before.
pub(super) fn verb(mode: Mode, done: &'static str, would: &'static str) -> &'static str {
    match mode {
        Mode::Apply => done,
        Mode::DryRun => would,
    }
}

/// Append the dry-run line, when this was one.
pub(super) fn closed(mut report: String, mode: Mode) -> Outcome {
    if mode == Mode::DryRun {
        report.push_str(DRY_RUN);
    }
    Outcome::done(report)
}

pub(super) fn no_such_account(selector: &AccountSelector) -> Outcome {
    Outcome::refused(format!("no account: {selector}\n"))
}

fn render_link(
    selector: &AccountSelector,
    identity: &ProviderIdentity,
    report: &LinkReport,
    mode: Mode,
) -> Outcome {
    let ProviderIdentity { issuer, subject } = identity;
    match report {
        LinkReport::NoSuchAccount => no_such_account(selector),
        LinkReport::AlreadyLinked(user) => Outcome::done(format!(
            "already linked: {subject} at {issuer} signs in to {user}\n"
        )),
        LinkReport::Collision { user, holder } => Outcome::refused(format!(
            "refused: {subject} at {issuer} already signs in to {holder}, so it cannot be linked \
             to {user}. Nothing was written.\n"
        )),
        LinkReport::Linked { user, replaced } => {
            let mut text = format!(
                "{}: {subject} at {issuer} signs in to {user}\n",
                verb(mode, "linked", "would link")
            );
            if let Some(ProviderIdentity { issuer, subject }) = replaced {
                let _ = writeln!(
                    text,
                    "{}: {subject} at {issuer} no longer signs in to it",
                    verb(mode, "replaced", "would replace")
                );
            }
            closed(text, mode)
        }
    }
}

fn render_rewrite(from: &str, to: &str, report: &IssuerRewrite, mode: Mode) -> Outcome {
    if !report.collisions.is_empty() {
        let mut text = format!(
            "refused: {} of {} accounts linked at {from} have a subject that already signs in to \
             another account at {to}. Nothing was written.\n",
            report.collisions.len(),
            report.accounts.len()
        );
        for user in &report.collisions {
            let _ = writeln!(text, "  {user}");
        }
        return Outcome::refused(text);
    }
    if report.accounts.is_empty() {
        return Outcome::done(format!("no account is linked at {from}\n"));
    }
    let mut text = format!(
        "{}: {} accounts from {from} to {to}\n",
        verb(mode, "moved", "would move"),
        report.accounts.len()
    );
    for user in &report.accounts {
        let _ = writeln!(text, "  {user}");
    }
    closed(text, mode)
}
