use capsule_sdk::net::path::{PathCost, PathMonitor};
use capsule_sdk::upload::queue::LaneWindows;

use super::*;

fn settings(dir: &tempfile::TempDir) -> CacheSettingsStore {
    CacheSettingsStore::new(dir.path().join("settings.json"))
}

fn metered() -> Arc<Admission> {
    let sample = PathSample {
        cost: PathCost::Metered,
        ..PathSample::desktop()
    };
    Admission::new(
        Arc::new(PathMonitor::new(sample, LaneWindows::default())),
        AdmissionPolicy::default(),
    )
}

fn batch() -> Batch {
    Batch {
        key: "cache fetch".into(),
        class: RequestClass::Original,
        count: 2,
        estimated_bytes: 3 * 1024 * 1024,
    }
}

/// The user's changes come back as they were left, beside whatever else the file holds.
#[test]
fn a_changed_rule_survives_and_can_be_undone() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = settings(&dir);
    store.set_base_budget(Some(7)).unwrap();
    let mut policy = load_policy(&store).unwrap();
    assert_eq!(policy, AdmissionPolicy::default());

    policy.set(CostClass::Metered, RequestClass::Backup, Rule::Allow);
    save_policy(&store, &policy).unwrap();
    assert_eq!(load_policy(&store).unwrap(), policy);
    let report = PolicyReport::of(&policy);
    assert_eq!(report.rules.iter().filter(|row| row.changed).count(), 1);
    assert!(report.render().contains("allow *"));

    policy.set(CostClass::Metered, RequestClass::Backup, Rule::Deny);
    save_policy(&store, &policy).unwrap();
    assert_eq!(load_policy(&store).unwrap(), AdmissionPolicy::default());
    assert_eq!(store.base_budget().unwrap().bytes, 7, "other settings stay");
}

#[tokio::test]
async fn the_question_names_the_count_the_size_and_the_reason() {
    let admission = metered();
    let asked = std::sync::Mutex::new(String::new());
    approve(&admission, batch(), |question_| {
        *asked.lock().unwrap() = question(question_);
        Answer::Once
    })
    .await
    .unwrap();
    assert_eq!(
        *asked.lock().unwrap(),
        "This connection is metered. Fetch 2 original(s), about 3 MiB?"
    );
    approve(&admission, batch(), |_| Answer::NotNow)
        .await
        .unwrap_err();
    assert_eq!(admission.waiting().len(), 1);
}
