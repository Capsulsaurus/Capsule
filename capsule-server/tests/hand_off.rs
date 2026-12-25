//! Upload hand-offs on the real server: the origin registers one, the courier starts it, and the
//! server decides on its own clock when the upload is the origin's again.

mod support;

use capsule_core::crypto::hand_off::{Registration, Signed, Start, Statement, Withdrawal};
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use jiff::SignedDuration;
use kynos::http::StatusCode;
use kynos::test::TestResponse;
use support::{Fixture, create_request, device, device_key, payload, two_chunks, user};
use uuid::Uuid;

const COURIER: Uuid = Uuid::from_u128(0xC0_0E1E);
const STRANGER: Uuid = Uuid::from_u128(0x57_4A46);
/// The asset the fixture's create request is for.
const ASSET: Uuid = Uuid::from_u128(0x018f3f1e_4b7a_7c9d_8e2f_1a2b3c4d5e61);
const START_WITHIN: u64 = 600;
const LIVENESS: u64 = 120;

/// A server, an account with an origin and a courier, and the original they hand off.
struct Case {
    fixture: Fixture,
    bearer: String,
    whole: Vec<u8>,
    registration: Registration,
}

impl Case {
    async fn new() -> Self {
        let fixture = Fixture::working();
        fixture.authority.add_device(&user(), COURIER);
        let bearer = fixture.bearer().await;
        let whole = payload(b'h', 8192);
        let registration = Registration {
            hand_off_id: Uuid::now_v7(),
            asset_id: ASSET,
            origin_device: device(),
            courier_device: COURIER,
            address: Hash32([7; 32]),
            members: vec![hash_bytes(&whole)],
            start_within_secs: START_WITHIN,
            liveness_secs: LIVENESS,
        };
        Self {
            fixture,
            bearer,
            whole,
            registration,
        }
    }

    fn path(&self, tail: &str) -> String {
        format!(
            "/v1/upload/hand-offs/{}{tail}",
            self.registration.hand_off_id
        )
    }

    async fn send<T: Statement>(&self, tail: &str, statement: T, signer: Uuid) -> TestResponse {
        let body = Signed::new(statement, &device_key(signer))
            .expect("signs")
            .encode();
        let path = self.path(tail);
        let request = if tail.is_empty() {
            self.fixture.client.put(&path)
        } else {
            self.fixture.client.post(&path)
        };
        request
            .header("authorization", &self.bearer)
            .body("application/cbor", body)
            .send()
            .await
    }

    async fn register(&self) -> TestResponse {
        self.send("", self.registration.clone(), device()).await
    }

    fn start_statement(&self) -> Start {
        Start {
            hand_off_id: self.registration.hand_off_id,
            courier_device: COURIER,
            address: self.registration.address,
        }
    }

    async fn start(&self) -> TestResponse {
        self.send("/start", self.start_statement(), COURIER).await
    }

    async fn withdraw(&self) -> TestResponse {
        let withdrawal = Withdrawal {
            hand_off_id: self.registration.hand_off_id,
            origin_device: device(),
        };
        self.send("/withdraw", withdrawal, device()).await
    }

    async fn state(&self) -> serde_json::Value {
        self.fixture
            .client
            .get(&self.path(""))
            .header("authorization", &self.bearer)
            .send()
            .await
            .assert_status(StatusCode::OK)
            .json()
    }

    /// The courier's create, naming the hand-off.
    async fn create(&self) -> TestResponse {
        let mut request = create_request(&self.fixture.clock, &self.whole, "original");
        request["hand_off_id"] = self.registration.hand_off_id.to_string().into();
        self.fixture
            .client
            .post("/v1/upload")
            .header("authorization", &self.bearer)
            .json(&request)
            .send()
            .await
    }

    fn wait(&self, secs: u64) {
        self.fixture
            .clock
            .advance(SignedDuration::from_secs(secs.cast_signed()));
    }
}

fn refused(response: TestResponse, status: StatusCode, code: &str) {
    let body: serde_json::Value = response.assert_status(status).json();
    assert_eq!(body["code"], code, "{body}");
}

#[tokio::test]
async fn a_started_hand_off_completes_when_its_last_member_is_held() {
    let case = Case::new().await;
    let registered: serde_json::Value = case.register().await.assert_status(StatusCode::OK).json();
    assert_eq!(registered["state"], "registered");
    assert_eq!(registered["lapses_in"], START_WITHIN);
    // A lost answer is asked for again.
    case.register().await.assert_status(StatusCode::OK);

    let started: serde_json::Value = case.start().await.assert_status(StatusCode::OK).json();
    assert_eq!(started["state"], "started");
    assert_eq!(started["lapses_in"], LIVENESS);
    case.start().await.assert_status(StatusCode::OK);

    let created: serde_json::Value = case
        .create()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let id = created["id"].as_str().expect("a session");
    let (first, second) = two_chunks(&case.whole);
    let mut offset = 0;
    for chunk in [&first, &second] {
        case.fixture
            .chunk(id, offset, chunk, &case.bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
        offset += chunk.len() as u64;
    }
    let done = case.state().await;
    assert_eq!(done["state"], "completed");
    assert_eq!(done["members_held"], 1);
    assert!(done["lapses_in"].is_null());
    refused(
        case.withdraw().await,
        StatusCode::CONFLICT,
        "error.upload.handoff_closed",
    );
    case.fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_courier_that_starts_too_late_is_refused_and_so_is_its_create() {
    let case = Case::new().await;
    case.register().await.assert_status(StatusCode::OK);
    refused(
        case.create().await,
        StatusCode::CONFLICT,
        "error.upload.handoff_closed",
    );
    case.wait(START_WITHIN + 1);
    assert_eq!(case.state().await["state"], "forfeited");
    refused(
        case.start().await,
        StatusCode::CONFLICT,
        "error.upload.handoff_closed",
    );
    refused(
        case.create().await,
        StatusCode::CONFLICT,
        "error.upload.handoff_closed",
    );
}

#[tokio::test]
async fn a_started_courier_forfeits_only_when_it_stops_making_progress() {
    let case = Case::new().await;
    case.register().await.assert_status(StatusCode::OK);
    case.start().await.assert_status(StatusCode::OK);
    let created: serde_json::Value = case
        .create()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let id = created["id"].as_str().expect("a session");
    let (first, second) = two_chunks(&case.whole);

    // A range that arrives inside the window opens the next one.
    case.wait(LIVENESS - 1);
    case.fixture
        .chunk(id, 0, &first, &case.bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    case.wait(LIVENESS - 1);
    let running = case.state().await;
    assert_eq!(running["state"], "started", "{running}");
    assert_eq!(running["lapses_in"], 1);

    case.wait(2);
    assert_eq!(case.state().await["state"], "forfeited");
    refused(
        case.create().await,
        StatusCode::CONFLICT,
        "error.upload.handoff_closed",
    );
    // The session it opened is not taken from it: its bytes are the ones the origin signed for.
    case.fixture
        .chunk(id, first.len() as u64, &second, &case.bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

/// Q5: a hand-off admits the asset it was signed for and no other. The create for its own asset
/// passes afterwards, so what was refused is the asset and not the hand-off.
#[tokio::test]
async fn a_hand_off_admits_no_create_of_another_asset() {
    let case = Case::new().await;
    case.register().await.assert_status(StatusCode::OK);
    case.start().await.assert_status(StatusCode::OK);

    let mut request = create_request(&case.fixture.clock, &case.whole, "original");
    request["hand_off_id"] = case.registration.hand_off_id.to_string().into();
    request["manifest_envelope"]["file_id"] =
        Uuid::from_u128(ASSET.as_u128() + 1).to_string().into();
    let answer = case
        .fixture
        .client
        .post("/v1/upload")
        .header("authorization", &case.bearer)
        .json(&request)
        .send()
        .await;
    refused(answer, StatusCode::CONFLICT, "error.upload.handoff_closed");
    case.create().await.assert_status(StatusCode::CREATED);
}

/// The session's progress is not the record's, so the two have to be told apart when the record is
/// replaced.
#[tokio::test]
async fn a_courier_part_way_through_its_upload_is_withdrawn() {
    let case = Case::new().await;
    case.register().await.assert_status(StatusCode::OK);
    case.start().await.assert_status(StatusCode::OK);
    case.wait(5);
    let created: serde_json::Value = case
        .create()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let id = created["id"].as_str().expect("a session");
    case.wait(5);
    case.fixture
        .chunk(id, 0, &two_chunks(&case.whole).0, &case.bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let withdrawn = tokio::time::timeout(std::time::Duration::from_secs(20), case.withdraw())
        .await
        .expect("a withdrawal is answered");
    let withdrawn: serde_json::Value = withdrawn.assert_status(StatusCode::OK).json();
    assert_eq!(withdrawn["state"], "withdrawn");
    assert_eq!(case.state().await["state"], "withdrawn");
}

#[tokio::test]
async fn a_hand_off_that_changes_under_every_withdrawal_is_answered() {
    let case = Case::new().await;
    case.register().await.assert_status(StatusCode::OK);
    case.fixture.hand_offs.set_contended(true);
    refused(
        case.withdraw().await,
        StatusCode::SERVICE_UNAVAILABLE,
        "error.upload.unavailable",
    );
    case.fixture.hand_offs.set_contended(false);
    case.withdraw().await.assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_withdrawn_or_revoked_courier_no_longer_uploads() {
    for revoked in [false, true] {
        let case = Case::new().await;
        case.register().await.assert_status(StatusCode::OK);
        case.start().await.assert_status(StatusCode::OK);
        if revoked {
            case.fixture.authority.revoke_device(&user(), COURIER);
            assert_eq!(case.state().await["state"], "forfeited");
        } else {
            let withdrawn: serde_json::Value =
                case.withdraw().await.assert_status(StatusCode::OK).json();
            assert_eq!(withdrawn["state"], "withdrawn");
            case.withdraw().await.assert_status(StatusCode::OK);
        }
        refused(
            case.create().await,
            StatusCode::CONFLICT,
            "error.upload.handoff_closed",
        );
        // The origin's own upload names no hand-off, and goes on.
        case.fixture
            .open_session(&case.whole, "original", &case.bearer)
            .await;
    }
}

/// No device of an ended account signs anything new, a hand-off as little as an upload.
#[tokio::test]
async fn an_ended_account_hands_nothing_off() {
    let case = Case::new().await;
    case.register().await.assert_status(StatusCode::OK);
    case.start().await.assert_status(StatusCode::OK);
    case.fixture.authority.end_account(&user());
    assert_eq!(case.state().await["state"], "forfeited");
    for answer in [
        case.register().await,
        case.start().await,
        case.withdraw().await,
    ] {
        refused(
            answer,
            StatusCode::FORBIDDEN,
            "error.upload.device_not_authorized",
        );
    }
}

#[tokio::test]
async fn only_the_devices_named_may_speak_for_a_hand_off() {
    let case = Case::new().await;
    // Signed by another device than the origin it names.
    refused(
        case.send("", case.registration.clone(), COURIER).await,
        StatusCode::FORBIDDEN,
        "error.upload.device_not_authorized",
    );
    // For a courier that is no device of the account.
    let stranger = Registration {
        courier_device: STRANGER,
        ..case.registration.clone()
    };
    refused(
        case.send("", stranger, device()).await,
        StatusCode::FORBIDDEN,
        "error.upload.device_not_authorized",
    );
    case.register().await.assert_status(StatusCode::OK);
    // A start by the origin, and one for other bytes than were registered.
    let by_origin = Start {
        courier_device: device(),
        ..case.start_statement()
    };
    refused(
        case.send("/start", by_origin, device()).await,
        StatusCode::BAD_REQUEST,
        "error.upload.handoff_invalid",
    );
    let other_bytes = Start {
        address: Hash32([8; 32]),
        ..case.start_statement()
    };
    refused(
        case.send("/start", other_bytes, COURIER).await,
        StatusCode::BAD_REQUEST,
        "error.upload.handoff_invalid",
    );
    // The same id for another registration.
    let other = Registration {
        liveness_secs: LIVENESS + 1,
        ..case.registration.clone()
    };
    refused(
        case.send("", other, device()).await,
        StatusCode::BAD_REQUEST,
        "error.upload.handoff_invalid",
    );
    assert_eq!(case.state().await["state"], "registered");
}

#[tokio::test]
async fn a_hand_off_nobody_registered_is_not_found_and_admits_no_create() {
    let case = Case::new().await;
    refused(
        case.start().await,
        StatusCode::NOT_FOUND,
        "error.upload.handoff_not_found",
    );
    refused(
        case.create().await,
        StatusCode::CONFLICT,
        "error.upload.handoff_closed",
    );
}
