use jiff::SignedDuration;

use super::*;
use crate::activity::{ActivityStore, InMemoryActivity};
use crate::auth::accounts_memory::{InMemoryAccounts, MAX_FAILED_ATTEMPTS};
use crate::auth::credential::Credentials;
use crate::auth::registry::AccountRegistry;
use crate::auth::totp::InMemoryTotp;
use crate::store::memory::{InMemoryAuthState, ManualClock};

struct Harness {
    operator: AccountAdministration,
    accounts: Arc<InMemoryAccounts>,
    activity: Arc<InMemoryActivity>,
}

fn harness() -> Harness {
    let clock = Arc::new(ManualClock::default());
    let accounts = Arc::new(InMemoryAccounts::new(
        Credentials::with_reduced_cost().expect("the platform hashes"),
        clock.clone(),
        MAX_FAILED_ATTEMPTS,
        SignedDuration::from_mins(15),
    ));
    let activity = Arc::new(InMemoryActivity::new());
    Harness {
        operator: AccountAdministration::new(AdministrationCollaborators {
            links: accounts.clone(),
            sessions: Arc::new(InMemoryAuthState::with_default_ttl(clock.clone())),
            second_factors: Arc::new(InMemoryTotp::new()),
            activity: ActivityContext::new(activity.clone(), clock.clone()),
            clock,
        }),
        accounts,
        activity,
    }
}

impl Harness {
    async fn register(&self, name: &str) -> UserId {
        let user = UserId::new(format!("user-{name}"));
        self.accounts
            .create(
                &format!("{name}@example.test"),
                "correct horse battery staple",
                &user,
                Timestamp::UNIX_EPOCH,
            )
            .await
            .expect("an account is created");
        user
    }

    async fn events(&self, user: &UserId) -> Vec<ActivityKind> {
        self.activity
            .recent(user, Timestamp::MIN, 100)
            .await
            .expect("the log answers")
            .into_iter()
            .map(|event| event.kind)
            .collect()
    }
}

fn identity(issuer: &str, subject: &str) -> ProviderIdentity {
    ProviderIdentity {
        issuer: issuer.to_owned(),
        subject: subject.to_owned(),
    }
}

#[tokio::test]
async fn a_dry_run_reports_the_link_and_writes_nothing() {
    let h = harness();
    let user = h.register("ada").await;
    let selector = AccountSelector::Email("ada@example.test".to_owned());
    let wanted = identity("https://idp.test", "sub-1");
    let expected = LinkReport::Linked {
        user: user.clone(),
        replaced: None,
    };

    let dry = h.operator.link(&selector, &wanted, Mode::DryRun).await;
    assert_eq!(dry.expect("the store answers"), expected);
    assert_eq!(h.accounts.holder(&wanted).await.expect("answers"), None);
    assert!(h.events(&user).await.is_empty());

    let applied = h.operator.link(&selector, &wanted, Mode::Apply).await;
    assert_eq!(applied.expect("the store answers"), expected);
    assert_eq!(h.events(&user).await, [ActivityKind::IdentityLinked]);

    let again = h.operator.link(&selector, &wanted, Mode::Apply).await;
    assert_eq!(
        again.expect("the store answers"),
        LinkReport::AlreadyLinked(user.clone())
    );
    assert_eq!(h.events(&user).await.len(), 1, "nothing changed twice");
}

#[tokio::test]
async fn an_identity_another_account_holds_is_a_collision() {
    let h = harness();
    let (ada, bob) = (h.register("ada").await, h.register("bob").await);
    let held = identity("https://idp.test", "sub-1");
    let link = |user: &UserId| {
        let selector = AccountSelector::User(user.clone());
        let (operator, held) = (h.operator.clone(), held.clone());
        async move {
            operator
                .link(&selector, &held, Mode::Apply)
                .await
                .expect("the store answers")
        }
    };
    link(&ada).await;
    assert_eq!(
        link(&bob).await,
        LinkReport::Collision {
            user: bob.clone(),
            holder: ada.clone()
        }
    );
    assert_eq!(h.accounts.holder(&held).await.expect("answers"), Some(ada));
    assert!(h.events(&bob).await.is_empty());
}

#[tokio::test]
async fn an_applied_rewrite_is_recorded_for_every_account_it_moved() {
    let h = harness();
    let (old, new) = ("https://old.test", "https://new.test");
    let mut users = Vec::new();
    for name in ["ada", "bob"] {
        let user = h.register(name).await;
        let selector = AccountSelector::User(user.clone());
        h.operator
            .link(&selector, &identity(old, name), Mode::Apply)
            .await
            .expect("the store answers");
        users.push(user);
    }
    for mode in [Mode::DryRun, Mode::Apply] {
        let report = h.operator.rewrite_issuer(old, new, mode).await;
        assert_eq!(
            report.expect("the store answers"),
            IssuerRewrite {
                accounts: users.clone(),
                collisions: Vec::new()
            }
        );
    }
    for user in &users {
        assert_eq!(h.events(user).await.len(), 2, "the link and the move");
    }
    assert_eq!(
        h.accounts
            .holder(&identity(new, "bob"))
            .await
            .expect("answers"),
        Some(users[1].clone())
    );
}
