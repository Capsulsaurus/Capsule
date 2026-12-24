//! What may spend the user's data, across the FFI boundary: the policy a settings page edits,
//! the questions the app's dialog answers, and the work that waits
//! (`crate::net::admission`).

use std::sync::Arc;

use tokio::sync::Mutex;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::broadcast::{self};

use super::{FfiError, FfiSession, check_content_address};
use crate::net::admission::{
    Answer, ApprovalRequired, Batch, CostClass, HeldReason, NotAdmitted, RequestClass, Rule,
};

/// FFI mirror of [`RequestClass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiRequestClass {
    /// A person waits on it: sign-in, a feed page, a control operation.
    Interactive,
    /// The sealed records and thumbnails that publish an asset.
    Index,
    /// A thumbnail in or near view.
    Thumbnail,
    /// A preview in or near view.
    Preview,
    /// An original the user asked for.
    Original,
    /// Something the user may look at later.
    Prefetch,
    /// Checking or repairing many blobs against the server.
    Reconciliation,
    /// Sending previews and originals.
    Backup,
}

/// FFI mirror of [`CostClass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiCostClass {
    /// The path is counted or billed.
    Metered,
    /// The system's data saver is on.
    DataSaver,
}

/// FFI mirror of [`Rule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiAdmissionRule {
    /// Send it.
    Allow,
    /// Ask first.
    Ask,
    /// Hold bulk work, refuse the rest.
    Deny,
}

/// FFI mirror of [`Answer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiApprovalAnswer {
    /// This batch, on this path.
    Once,
    /// This class, whenever the path costs this.
    Always,
    /// Keep it waiting.
    NotNow,
}

/// FFI mirror of [`HeldReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiHeldReason {
    /// No path.
    Offline,
    /// The path costs money or the data saver is on.
    Cost,
    /// It costs money and the user has not said yes.
    NeedsApproval,
    /// The link keeps failing.
    Adverse,
    /// Low power, heat, or a background task about to end.
    Device,
}

macro_rules! mirror {
    ($ffi:ident, $core:ident: $($variant:ident),+) => {
        impl From<$core> for $ffi {
            fn from(value: $core) -> Self {
                match value { $($core::$variant => Self::$variant),+ }
            }
        }
        impl From<$ffi> for $core {
            fn from(value: $ffi) -> Self {
                match value { $($ffi::$variant => Self::$variant),+ }
            }
        }
    };
}

mirror!(FfiRequestClass, RequestClass: Interactive, Index, Thumbnail, Preview, Original, Prefetch, Reconciliation, Backup);
mirror!(FfiCostClass, CostClass: Metered, DataSaver);
mirror!(FfiAdmissionRule, Rule: Allow, Ask, Deny);
mirror!(FfiApprovalAnswer, Answer: Once, Always, NotNow);
mirror!(FfiHeldReason, HeldReason: Offline, Cost, NeedsApproval, Adverse, Device);

/// One line of the settings page: what a class may do on a path that costs something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiAdmissionRow {
    /// What the data is for.
    pub class: FfiRequestClass,
    /// What the path costs.
    pub cost: FfiCostClass,
    /// What it may do.
    pub rule: FfiAdmissionRule,
    /// What it may do when the user has changed nothing.
    pub default_rule: FfiAdmissionRule,
}

/// A question for the user, shown as the platform's standard dialog.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiApprovalRequired {
    /// Names the question to [`FfiSession::answer_approval`].
    pub id: u64,
    /// What the data is for.
    pub class: FfiRequestClass,
    /// How many files.
    pub count: u64,
    /// About how many bytes.
    pub estimated_bytes: u64,
    /// What the path costs.
    pub cost: FfiCostClass,
}

/// Work that is not running.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiWaitingWork {
    /// What names the work: for an original, its content address.
    pub key: String,
    /// What the data is for.
    pub class: FfiRequestClass,
    /// How many files.
    pub count: u64,
    /// About how many bytes.
    pub estimated_bytes: u64,
    /// Why it waits.
    pub reason: FfiHeldReason,
}

/// What became of an original the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiOriginalFetch {
    /// It is at the path asked for.
    Fetched,
    /// Nothing was sent; the same call works once the reason is gone.
    Waiting {
        /// Why.
        reason: FfiHeldReason,
    },
    /// The user's settings refuse it on this kind of path.
    Refused,
}

/// A live subscription to a session's questions, from [`FfiSession::approval_requests`].
#[derive(uniffi::Object)]
pub struct FfiApprovalSubscription {
    receiver: Mutex<broadcast::Receiver<ApprovalRequired>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl FfiApprovalSubscription {
    /// The next question; `None` once the session is gone. Waits when none is open.
    pub async fn next(&self) -> Option<FfiApprovalRequired> {
        let mut receiver = self.receiver.lock().await;
        loop {
            match receiver.recv().await {
                Ok(question) => {
                    return Some(FfiApprovalRequired {
                        id: question.id,
                        class: question.batch.class.into(),
                        count: question.batch.count,
                        estimated_bytes: question.batch.estimated_bytes,
                        cost: question.cost.into(),
                    });
                }
                // Only one question is open at a time, so what was missed is already closed.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return None,
            }
        }
    }
}

#[uniffi::export]
impl FfiSession {
    /// Every class's rule on each kind of path that costs something, for a settings page.
    #[must_use]
    pub fn admission_policy(&self) -> Vec<FfiAdmissionRow> {
        let policy = self.admission.policy();
        CostClass::ALL
            .into_iter()
            .flat_map(|cost| RequestClass::ALL.map(|class| (cost, class)))
            .map(|(cost, class)| FfiAdmissionRow {
                class: class.into(),
                cost: cost.into(),
                rule: policy.rule(cost, class).into(),
                default_rule: crate::net::admission::AdmissionPolicy::default_rule(cost, class)
                    .into(),
            })
            .collect()
    }

    /// Change one rule for this session. The app keeps it and sets it again on the next one.
    pub fn set_admission_rule(
        &self,
        class: FfiRequestClass,
        cost: FfiCostClass,
        rule: FfiAdmissionRule,
    ) {
        let mut policy = self.admission.policy();
        policy.set(cost.into(), class.into(), rule.into());
        self.admission.set_policy(policy);
    }

    /// The questions this session raises from now on. While nobody subscribes, work that needs
    /// one waits instead.
    #[must_use]
    pub fn approval_requests(&self) -> Arc<FfiApprovalSubscription> {
        Arc::new(FfiApprovalSubscription {
            receiver: Mutex::new(self.admission.questions()),
        })
    }

    /// Answer a question. `false` when it is no longer open: the path changed, the work was
    /// given up, or it was answered already. After [`FfiApprovalAnswer::Always`] the changed
    /// rule is in [`admission_policy`](Self::admission_policy).
    pub fn answer_approval(&self, id: u64, answer: FfiApprovalAnswer) -> bool {
        self.admission.answer(id, answer.into())
    }

    /// The work that waits, and why.
    #[must_use]
    pub fn waiting_work(&self) -> Vec<FfiWaitingWork> {
        self.admission
            .waiting()
            .into_iter()
            .map(|waiting| FfiWaitingWork {
                key: waiting.batch.key,
                class: waiting.batch.class.into(),
                count: waiting.batch.count,
                estimated_bytes: waiting.batch.estimated_bytes,
                reason: waiting.reason.into(),
            })
            .collect()
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl FfiSession {
    /// [`fetch_blob_to_path`](Self::fetch_blob_to_path) for an original the user asked for: on a
    /// path that costs something the policy decides, asking through
    /// [`approval_requests`](Self::approval_requests) when it says to.
    pub async fn fetch_original_to_path(
        &self,
        blob_base_url: String,
        hash: String,
        size: u64,
        path: String,
    ) -> Result<FfiOriginalFetch, FfiError> {
        check_content_address(&hash)?;
        let batch = Batch {
            key: hash.clone(),
            class: RequestClass::Original,
            count: 1,
            estimated_bytes: size,
        };
        let permit = match self.admission.admit(batch).await {
            Ok(permit) => permit,
            Err(NotAdmitted::Held(reason)) => {
                return Ok(FfiOriginalFetch::Waiting {
                    reason: reason.into(),
                });
            }
            Err(NotAdmitted::Refused) => return Ok(FfiOriginalFetch::Refused),
        };
        permit
            .run(self.fetch_blob(blob_base_url, hash, size, path))
            .await?;
        Ok(FfiOriginalFetch::Fetched)
    }
}
