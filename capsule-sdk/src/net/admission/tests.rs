//! Every request has a class, and the class, the path and the policy decide whether it leaves.

use std::sync::atomic::AtomicUsize;

use super::*;
use crate::net::TransferSignal;
use crate::net::path::{PathCost, PowerState, Reachability};
use crate::testmock::{MockResponse, MockServer};

fn sample(cost: PathCost) -> PathSample {
    PathSample {
        cost,
        ..PathSample::desktop()
    }
}

fn over(sample: PathSample) -> Arc<Admission> {
    Admission::new(
        Arc::new(PathMonitor::new(sample, LaneWindows::default())),
        AdmissionPolicy::default(),
    )
}

fn original(key: &str) -> Batch {
    Batch {
        key: key.into(),
        class: RequestClass::Original,
        count: 3,
        estimated_bytes: 30_000_000,
    }
}

fn client(server: &MockServer) -> rest::Client {
    rest::Client::with_backend(
        crate::net::backend(crate::net::http_client().unwrap()),
        &server.base_url(),
    )
    .unwrap()
    .with_bearer(secrecy::SecretString::from("t"))
}

async fn get_blob(client: &rest::Client) -> Result<rest::ByteStream, NotAdmitted> {
    client
        .get_blob_stream(
            "aa".repeat(32),
            rest::GetBlobParams::from(rest::GetBlobParamsRequired {
                x_capsule_protocol: crate::net::negotiation::PROTOCOL_VERSION.into(),
            }),
        )
        .await
        .map(|answer| answer.into_inner().into_body())
        .map_err(|error| not_admitted(&error).unwrap_or_else(|| panic!("{error:?}")))
}

/// The document the client is generated from has no operation without a class, so a new one is
/// classed on purpose.
#[test]
fn every_operation_has_one_class() {
    let document: serde_json::Value =
        serde_json::from_str(include_str!("../../../../capsule-server/openapi.json")).unwrap();
    let mut declared = std::collections::BTreeSet::new();
    for item in document["paths"].as_object().unwrap().values() {
        for operation in item.as_object().unwrap().values() {
            if let Some(id) = operation.get("operationId").and_then(|id| id.as_str()) {
                declared.insert(id.to_owned());
            }
        }
    }
    let listed: Vec<&str> = [INTERACTIVE, RECONCILIATION, BACKUP, PREFETCH]
        .into_iter()
        .flatten()
        .map(|operation| operation.id)
        .collect();
    for id in &declared {
        assert_eq!(
            listed.iter().filter(|listed| *listed == id).count(),
            1,
            "{id} needs exactly one class"
        );
    }
    assert_eq!(listed.len(), declared.len());
}

/// The table of design/networking-admission, row by row.
#[test]
fn the_default_policy_is_the_published_table() {
    use RequestClass as C;
    use Rule::{Allow, Ask, Deny};
    let table = [
        (C::Interactive, Allow, Allow),
        (C::Index, Allow, Allow),
        (C::Thumbnail, Allow, Allow),
        (C::Preview, Allow, Deny),
        (C::Original, Ask, Ask),
        (C::Prefetch, Deny, Deny),
        (C::Reconciliation, Deny, Deny),
        (C::Backup, Deny, Deny),
    ];
    let policy = AdmissionPolicy::default();
    for (class, metered, saver) in table {
        assert_eq!(policy.rule(CostClass::Metered, class), metered, "{class:?}");
        assert_eq!(policy.rule(CostClass::DataSaver, class), saver, "{class:?}");
    }
}

/// Unmetered allows everything, adverse holds bulk and offline holds everything, whatever the
/// policy says.
#[test]
fn the_policy_decides_only_where_the_path_costs_something() {
    let mut policy = AdmissionPolicy::default();
    for cost in CostClass::ALL {
        for class in RequestClass::ALL {
            policy.set(cost, class, Rule::Deny);
        }
    }
    let unmetered = over(sample(PathCost::Unmetered));
    unmetered.set_policy(policy.clone());
    let offline = over(PathSample {
        reachability: Reachability::Unreachable,
        ..PathSample::desktop()
    });
    let adverse = over(sample(PathCost::Unmetered));
    for _ in 0..8 {
        adverse.path().record(TransferSignal::Reset);
    }
    assert_eq!(adverse.path().plan().class, ConnectionClass::Adverse);
    for class in RequestClass::ALL {
        assert_eq!(unmetered.decide(class), Decision::Send, "{class:?}");
        assert_eq!(offline.decide(class), Decision::Hold(HeldReason::Offline));
        assert_eq!(
            adverse.decide(class),
            if class.is_bulk() {
                Decision::Hold(HeldReason::Adverse)
            } else {
                Decision::Send
            }
        );
    }
}

/// A user's "never" is a refusal for what they start and a wait for what they do not.
#[test]
fn a_deny_holds_bulk_and_refuses_the_rest() {
    let admission = over(sample(PathCost::Metered));
    let mut policy = AdmissionPolicy::default();
    policy.set(CostClass::Metered, RequestClass::Original, Rule::Deny);
    admission.set_policy(policy);
    assert_eq!(admission.decide(RequestClass::Original), Decision::Refuse);
    assert_eq!(
        admission.decide(RequestClass::Backup),
        Decision::Hold(HeldReason::Cost)
    );
}

/// A request without a permit does not leave the device, whichever code sent it.
#[tokio::test]
async fn a_request_the_path_does_not_allow_never_leaves() {
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&asked);
    let server = MockServer::start(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        MockResponse::new(200, "OK")
            .header("Content-Type", "application/octet-stream")
            .raw_body(vec![7; 16])
    })
    .await;
    let client = client(&server);
    let admission = over(sample(PathCost::Metered));

    let held = admission.run(get_blob(&client)).await.err();
    assert_eq!(held, Some(NotAdmitted::Held(HeldReason::Cost)));
    let held = admission
        .run(as_class(RequestClass::Original, get_blob(&client)))
        .await
        .err();
    assert_eq!(held, Some(NotAdmitted::Held(HeldReason::NeedsApproval)));
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    admission
        .run(as_class(RequestClass::Thumbnail, get_blob(&client)))
        .await
        .expect("a thumbnail in view is sent");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// One question names the whole batch, and a yes covers its requests on that path only.
#[tokio::test]
async fn a_yes_covers_one_batch_on_one_path() {
    let server = MockServer::start(move |_| {
        MockResponse::new(200, "OK")
            .header("Content-Type", "application/octet-stream")
            .raw_body(vec![7; 16])
    })
    .await;
    let client = client(&server);
    let admission = over(sample(PathCost::Metered));
    let mut questions = admission.questions();

    let (permit, question) = tokio::join!(admission.admit(original("trip")), async {
        let question = questions.recv().await.unwrap();
        assert!(admission.answer(question.id, Answer::Once));
        question
    });
    assert_eq!(question.batch, original("trip"));
    assert_eq!(question.cost, CostClass::Metered);
    let permit = permit.unwrap();
    permit.run(get_blob(&client)).await.expect("consented");
    assert!(
        !admission.answer(question.id, Answer::Once),
        "a question is answered once"
    );

    // Another batch asks again, and this one's consent ends with its path.
    assert_eq!(admission.decide(RequestClass::Original), Decision::Ask);
    admission.path().observe(PathSample {
        interface: crate::net::path::PathInterface::Cellular,
        ..sample(PathCost::Metered)
    });
    assert_eq!(
        permit.run(get_blob(&client)).await.err(),
        Some(NotAdmitted::Held(HeldReason::NeedsApproval))
    );
}

/// "Always" is a changed rule, which a settings page can undo.
#[tokio::test]
async fn an_always_is_a_rule_the_user_can_undo() {
    let admission = over(sample(PathCost::Metered));
    let mut questions = admission.questions();
    let (permit, ()) = tokio::join!(admission.admit(original("trip")), async {
        let question = questions.recv().await.unwrap();
        admission.answer(question.id, Answer::Always);
    });
    permit.unwrap();
    assert_eq!(admission.decide(RequestClass::Original), Decision::Send);
    let mut policy = admission.policy();
    assert_eq!(
        policy.changes().collect::<Vec<_>>(),
        [(CostClass::Metered, RequestClass::Original, Rule::Allow)]
    );
    policy.set(CostClass::Metered, RequestClass::Original, Rule::Ask);
    assert_eq!(policy, AdmissionPolicy::default());
}

/// Work that does not run is listed once with its reason, and leaves the list when it runs.
#[tokio::test]
async fn held_work_is_listed_until_it_runs() {
    let admission = over(sample(PathCost::Metered));
    for _ in 0..2 {
        assert_eq!(
            admission.admit(original("trip")).await.err(),
            Some(NotAdmitted::Held(HeldReason::NeedsApproval)),
            "nobody listens, so nothing hangs on an answer"
        );
    }
    let mut questions = admission.questions();
    let (refused, ()) = tokio::join!(admission.admit(original("trip")), async {
        let question = questions.recv().await.unwrap();
        admission.answer(question.id, Answer::NotNow);
    });
    refused.unwrap_err();
    assert_eq!(
        admission.waiting(),
        [Waiting {
            batch: original("trip"),
            reason: HeldReason::NeedsApproval
        }]
    );
    admission.path().observe(sample(PathCost::Unmetered));
    admission.admit(original("trip")).await.unwrap();
    assert!(admission.waiting().is_empty());
}

/// Two actions raise two questions one after the other, and a question whose path is gone closes
/// by itself.
#[tokio::test]
async fn questions_queue_and_close_with_their_path() {
    let admission = over(sample(PathCost::Metered));
    let mut questions = admission.questions();
    let (first, second, ()) = tokio::join!(
        admission.admit(original("one")),
        admission.admit(original("two")),
        async {
            let first = questions.recv().await.unwrap();
            tokio::task::yield_now().await;
            assert!(questions.try_recv().is_err(), "one question at a time");
            admission.answer(first.id, Answer::Once);
            let second = questions.recv().await.unwrap();
            admission.path().observe(sample(PathCost::Unmetered));
            tokio::task::yield_now().await;
            assert!(!admission.answer(second.id, Answer::Once));
        }
    );
    first.unwrap();
    assert_eq!(
        second.err(),
        Some(NotAdmitted::Held(HeldReason::NeedsApproval))
    );
}

/// Nothing asks from the background.
#[tokio::test]
async fn in_the_background_ask_is_hold() {
    let admission = over(PathSample {
        execution: Execution::Background {
            deadline: std::time::Duration::from_secs(600),
        },
        ..sample(PathCost::Metered)
    });
    let mut questions = admission.questions();
    admission.admit(original("trip")).await.unwrap_err();
    assert!(questions.try_recv().is_err());
}

/// Force-sync answers for every bulk class on this path, never for a tired device or the next
/// path.
#[test]
fn a_forced_sync_lasts_one_path_and_not_past_the_battery() {
    let admission = over(sample(PathCost::Metered));
    admission.force_sync();
    for class in RequestClass::ALL.into_iter().filter(|c| c.is_bulk()) {
        assert_eq!(admission.decide(class), Decision::Send, "{class:?}");
    }
    assert_eq!(admission.decide(RequestClass::Original), Decision::Ask);
    admission.path().observe(PathSample {
        power: PowerState::LowPower,
        ..sample(PathCost::Unmetered)
    });
    assert_eq!(
        admission.decide(RequestClass::Backup),
        Decision::Hold(HeldReason::Device)
    );
    admission.path().observe(sample(PathCost::Metered));
    assert_eq!(
        admission.decide(RequestClass::Backup),
        Decision::Hold(HeldReason::Cost),
        "a new path is a new question"
    );
}

/// The plan a push reads knows the user's rule and a forced sync, not only the path: either lifts
/// the hold on cost, and neither the one on power.
#[test]
fn the_plan_of_a_push_honours_the_rule_and_a_forced_sync() {
    let metered = sample(PathCost::Metered);
    let tired = PathSample {
        power: PowerState::LowPower,
        ..metered
    };
    let allowed = || {
        let admission = over(metered);
        let mut policy = AdmissionPolicy::default();
        policy.set(CostClass::Metered, RequestClass::Backup, Rule::Allow);
        admission.set_policy(policy);
        admission
    };
    let forced = || {
        let admission = over(metered);
        admission.force_sync();
        admission
    };
    assert!(over(metered).plan().defers_bulk());
    for admission in [allowed(), forced()] {
        assert!(!admission.plan().defers_bulk());
        assert_eq!(admission.plan().class, ConnectionClass::Metered);
        admission.path().observe(tired);
        assert_eq!(admission.plan().hold, Some(Hold::LowPower));
        assert_eq!(
            admission.decide(RequestClass::Backup),
            Decision::Hold(HeldReason::Device)
        );
    }
}

/// A request that did not leave is counted and listed until one like it is sent.
#[tokio::test]
async fn a_refused_request_is_listed_until_one_like_it_is_sent() {
    let server = MockServer::start(move |_| {
        MockResponse::new(200, "OK")
            .header("Content-Type", "application/octet-stream")
            .raw_body(vec![7; 16])
    })
    .await;
    let client = client(&server);
    let admission = over(sample(PathCost::Metered));
    for _ in 0..2 {
        admission.run(get_blob(&client)).await.err().unwrap();
    }
    let waiting = admission.waiting();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].batch.class, RequestClass::Prefetch);
    assert_eq!(waiting[0].batch.count, 2);
    assert_eq!(waiting[0].reason, HeldReason::Cost);
    admission.path().observe(sample(PathCost::Unmetered));
    admission.run(get_blob(&client)).await.unwrap();
    assert!(admission.waiting().is_empty());
}

/// What a person waits on, and what keeps the session alive, is not dropped with the transfer it
/// runs inside.
#[tokio::test]
async fn a_control_request_keeps_its_class_inside_a_transfer() {
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&asked);
    let server = MockServer::start(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        MockResponse::new(503, "Busy")
    })
    .await;
    let client = client(&server);
    let admission = over(sample(PathCost::Metered));
    let quota = client.get_quota(rest::GetQuotaParamsRequired {
        x_capsule_protocol: crate::net::negotiation::PROTOCOL_VERSION.into(),
    });
    admission
        .run(as_class(RequestClass::Backup, quota))
        .await
        .unwrap_err();
    assert!(asked.load(Ordering::SeqCst) > 0, "it left the device");
    for named in RequestClass::ALL {
        assert_eq!(
            class_of(Some(&ops::REFRESH_TOKEN), Some(named)),
            RequestClass::Interactive
        );
    }
    assert_eq!(
        class_of(Some(&ops::CREATE_UPLOAD), Some(RequestClass::Index)),
        RequestClass::Index
    );
}

/// When the path stops allowing a transfer, its body ends at once instead of at the next request.
#[tokio::test]
async fn a_body_in_flight_ends_when_the_path_narrows() {
    let server = MockServer::start(move |_| {
        MockResponse::new(200, "OK")
            .header("Content-Type", "application/octet-stream")
            .raw_body(vec![7; 8 * 1024 * 1024])
    })
    .await;
    let client = client(&server);
    let admission = over(sample(PathCost::Unmetered));
    let mut body = admission.run(get_blob(&client)).await.unwrap();
    body.next().await.unwrap().unwrap();
    admission.path().observe(sample(PathCost::Metered));
    let error = match body.next().await {
        Some(Ok(_)) => panic!("a byte arrived after the path narrowed"),
        Some(Err(error)) => error,
        None => panic!("the body ended as if it were whole"),
    };
    assert_eq!(
        not_admitted(&error),
        Some(NotAdmitted::Held(HeldReason::Cost))
    );
}

/// A queue of transfers that stand still never holds the connection a login waits for: each
/// request in flight has one of its own.
#[tokio::test]
async fn stalled_transfers_do_not_hold_up_a_control_request() {
    let server = MockServer::start(|request| {
        if request.path.contains("/blob/") {
            MockResponse::hold_open()
        } else {
            MockResponse::new(503, "Busy")
        }
    })
    .await;
    let client = client(&server);
    let stalled = futures_join((0..32).map(|_| get_blob(&client)));
    let control = client.get_quota(rest::GetQuotaParamsRequired {
        x_capsule_protocol: crate::net::negotiation::PROTOCOL_VERSION.into(),
    });
    tokio::select! {
        () = stalled => panic!("the transfers never answer"),
        answer = tokio::time::timeout(std::time::Duration::from_secs(20), control) => {
            answer.expect("answered while the transfers stand still").unwrap_err();
        }
    }
}

/// Drive every future at once.
async fn futures_join<F: Future>(work: impl Iterator<Item = F>) {
    let mut work: Vec<_> = work.map(Box::pin).collect();
    std::future::poll_fn(|context| {
        work.retain_mut(|one| one.as_mut().poll(context).is_pending());
        if work.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}
