//! `capsule network`: what may spend the user's data, and the question asked before it does
//! (SSoT: design/networking-admission § Admission and Priority).
//!
//! The policy is `capsule-sdk`'s; this module keeps the user's changes to it in the CLI's
//! `settings.json`, reports the path the flags describe, and answers the one question a run can
//! raise, from the terminal or from `--spend-data`.

use std::fmt::Write as _;
use std::sync::Arc;

use capsule_sdk::net::admission::{
    Admission, AdmissionPolicy, Answer, ApprovalRequired, Batch, CostClass, NotAdmitted, Permit,
    RequestClass, Rule,
};
use capsule_sdk::net::path::PathSample;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::cache::{CacheSettingsStore, SettingsError};
use crate::cli::{CostArg, RequestClassArg, RuleArg};

/// The settings key holding the rules the user changed.
pub const RULES_KEY: &str = "network_rules";

/// One rule, as `settings.json` keeps it and `--json` prints it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleRow {
    /// What the data is for.
    pub class: RequestClass,
    /// What the connection costs.
    pub cost: CostClass,
    /// What the class may do there.
    pub rule: Rule,
}

/// The policy the user left in `settings`, or the default.
///
/// # Errors
///
/// The settings file cannot be read, or its rules are not rules.
pub fn load_policy(settings: &CacheSettingsStore) -> Result<AdmissionPolicy, SettingsError> {
    let mut policy = AdmissionPolicy::default();
    for row in settings
        .read_key::<Vec<RuleRow>>(RULES_KEY)?
        .unwrap_or_default()
    {
        policy.set(row.cost, row.class, row.rule);
    }
    Ok(policy)
}

/// Keep what the user changed in `policy`.
///
/// # Errors
///
/// The settings file cannot be read or written.
pub fn save_policy(
    settings: &CacheSettingsStore,
    policy: &AdmissionPolicy,
) -> Result<(), SettingsError> {
    let rows: Vec<RuleRow> = policy
        .changes()
        .map(|(cost, class, rule)| RuleRow { class, cost, rule })
        .collect();
    settings.write_key(RULES_KEY, (!rows.is_empty()).then_some(&rows))
}

/// Every class on every cost, as `capsule network policy` prints it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PolicyReport {
    /// One row per class and cost.
    pub rules: Vec<PolicyRow>,
}

/// One line of [`PolicyReport`].
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PolicyRow {
    /// The rule in force.
    #[serde(flatten)]
    pub rule: RuleRow,
    /// Whether the user changed it.
    pub changed: bool,
}

impl PolicyReport {
    /// The report of `policy`.
    #[must_use]
    pub fn of(policy: &AdmissionPolicy) -> Self {
        let rules = RequestClass::ALL
            .into_iter()
            .flat_map(|class| CostClass::ALL.map(|cost| (class, cost)))
            .map(|(class, cost)| {
                let rule = policy.rule(cost, class);
                PolicyRow {
                    rule: RuleRow { class, cost, rule },
                    changed: rule != AdmissionPolicy::default_rule(cost, class),
                }
            })
            .collect();
        Self { rules }
    }

    /// The table a person reads.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = format!("{:<16}{:<12}{:<12}\n", "", "metered", "data saver");
        for rows in self.rules.chunks(CostClass::ALL.len()) {
            let cell = |row: &PolicyRow| {
                let name = match row.rule.rule {
                    Rule::Allow => "allow",
                    Rule::Ask => "ask",
                    Rule::Deny => "deny",
                };
                format!("{name}{}", if row.changed { " *" } else { "" })
            };
            let _ = write!(out, "{:<16}", rows[0].rule.class.name());
            for row in rows {
                let _ = write!(out, "{:<12}", cell(row));
            }
            out.push('\n');
        }
        if self.rules.iter().any(|row| row.changed) {
            out.push_str("* changed by you\n");
        }
        out
    }
}

/// Report `sample` as this process's path, and bring in the user's policy.
///
/// # Errors
///
/// The settings file cannot be read.
pub fn report_path(
    settings: &CacheSettingsStore,
    sample: PathSample,
) -> Result<&'static Arc<Admission>, SettingsError> {
    let admission = Admission::process();
    admission.set_policy(load_policy(settings)?);
    admission.path().observe(sample);
    Ok(admission)
}

/// What the user is asked.
#[must_use]
pub fn question(asked: &ApprovalRequired) -> String {
    let cost = match asked.cost {
        CostClass::Metered => "This connection is metered",
        CostClass::DataSaver => "The data saver is on",
    };
    format!(
        "{cost}. Fetch {} original(s), about {}?",
        asked.batch.count,
        humansize::format_size(asked.batch.estimated_bytes, humansize::BINARY)
    )
}

/// Ask to run `batch`, answering the question it may raise with `answer`.
///
/// # Errors
///
/// The batch waits or is refused.
pub async fn approve(
    admission: &Arc<Admission>,
    batch: Batch,
    answer: impl Fn(&ApprovalRequired) -> Answer,
) -> Result<Permit, NotAdmitted> {
    let mut questions = admission.questions();
    let answering = async {
        while let Ok(asked) = questions.recv().await {
            let given = answer(&asked);
            info!(id = asked.id, ?given, "network: answered a question");
            admission.answer(asked.id, given);
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        permit = admission.admit(batch) => permit,
        () = answering => unreachable!("the answering side never ends"),
    }
}

impl From<RequestClassArg> for RequestClass {
    fn from(class: RequestClassArg) -> Self {
        match class {
            RequestClassArg::Interactive => Self::Interactive,
            RequestClassArg::Index => Self::Index,
            RequestClassArg::Thumbnail => Self::Thumbnail,
            RequestClassArg::Preview => Self::Preview,
            RequestClassArg::Original => Self::Original,
            RequestClassArg::Prefetch => Self::Prefetch,
            RequestClassArg::Reconciliation => Self::Reconciliation,
            RequestClassArg::Backup => Self::Backup,
        }
    }
}

impl From<CostArg> for CostClass {
    fn from(cost: CostArg) -> Self {
        match cost {
            CostArg::Metered => Self::Metered,
            CostArg::DataSaver => Self::DataSaver,
        }
    }
}

impl From<RuleArg> for Rule {
    fn from(rule: RuleArg) -> Self {
        match rule {
            RuleArg::Allow => Self::Allow,
            RuleArg::Ask => Self::Ask,
            RuleArg::Deny => Self::Deny,
        }
    }
}

#[cfg(test)]
mod tests;
