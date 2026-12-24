use super::*;

const AT: &str = "2026-01-01T00:00:00Z";

struct Scene {
    key: HybridSigningKey,
    chain: Sponsorship,
    grant: SponsorshipRecord,
}

impl Scene {
    fn set() -> Self {
        let key = HybridSigningKey::generate();
        let grant = RecordCore {
            sponsorship_id: Uuid::from_u128(9),
            sponsor: Uuid::from_u128(1),
            sponsoree: Uuid::from_u128(2),
            number: 1,
            previous: None,
            act: SponsorshipAct::Grant(SponsorshipTerms::default()),
            at: AT.into(),
        }
        .sign(&key);
        let chain = Sponsorship::begin(&grant, &key.verifying_key()).unwrap();
        Self { key, chain, grant }
    }

    fn next(&self, act: SponsorshipAct) -> SponsorshipRecord {
        self.chain.next(act, AT.into()).sign(&self.key)
    }

    fn take(&mut self, record: &SponsorshipRecord) -> Result<(), RecordRefusal> {
        self.chain.follow(record, &self.key.verifying_key())
    }

    fn act(&mut self, act: SponsorshipAct) -> Result<(), RecordRefusal> {
        let record = self.next(act);
        self.take(&record)
    }

    /// A request of the sponsoree and the key of the device that asks.
    fn request(&self) -> (ReleaseRequest, HybridVerifyingKey) {
        let (identity, device) = (HybridSigningKey::generate(), HybridSigningKey::generate());
        let request = RequestCore {
            sponsorship_id: self.grant.core.sponsorship_id,
            user_id: self.grant.core.sponsoree,
            identity: identity.verifying_key(),
            recovery: HybridSigningKey::generate().verifying_key(),
            device_id: Uuid::from_u128(5),
            nonce: [7; 16],
        }
        .sign(&identity, &device);
        (request, device.verifying_key())
    }
}

#[test]
fn a_chain_is_followed_from_the_grant_through_its_states() {
    let mut scene = Scene::set();
    let capped = SponsorshipTerms {
        quota_cap: Some(5),
        ..SponsorshipTerms::default()
    };
    for (act, state) in [
        (SponsorshipAct::Change(capped), SponsorshipState::Active),
        (SponsorshipAct::Suspend, SponsorshipState::Suspended),
        (SponsorshipAct::Resume, SponsorshipState::Active),
        (SponsorshipAct::Close, SponsorshipState::Closing),
        (SponsorshipAct::Resume, SponsorshipState::Active),
        (SponsorshipAct::Revoke, SponsorshipState::Revoked),
    ] {
        scene.act(act).unwrap();
        assert_eq!(scene.chain.state(), state);
    }
    assert_eq!(scene.chain.terms(), capped);
    assert_eq!(
        scene.act(SponsorshipAct::Resume),
        Err(RecordRefusal::NotNow)
    );
}

#[test]
fn a_record_replayed_skipped_or_replaced_breaks_the_chain() {
    let mut scene = Scene::set();
    let suspend = scene.next(SponsorshipAct::Suspend);
    let instead = scene.next(SponsorshipAct::Close);
    scene.take(&suspend).unwrap();
    let before = scene.chain.clone();
    for record in [&suspend, &instead, &scene.grant.clone()] {
        assert_eq!(scene.take(record), Err(RecordRefusal::OutOfOrder));
    }
    let resume = scene.next(SponsorshipAct::Resume);
    let mut skipped = resume.core.clone();
    skipped.number += 1;
    let skipped = skipped.sign(&scene.key);
    assert_eq!(scene.take(&skipped), Err(RecordRefusal::OutOfOrder));
    // Built on the record that was never taken.
    let mut forked = resume.core.clone();
    forked.previous = Some(instead.hash());
    let forked = forked.sign(&scene.key);
    assert_eq!(scene.take(&forked), Err(RecordRefusal::OutOfOrder));
    assert_eq!(scene.chain, before, "a refused record changes nothing");
    scene.take(&resume).unwrap();
}

#[test]
fn nobody_but_the_sponsor_adds_to_the_chain() {
    let mut scene = Scene::set();
    let other = HybridSigningKey::generate();
    let forged = scene
        .chain
        .next(SponsorshipAct::Close, AT.into())
        .sign(&other);
    assert_eq!(scene.take(&forged), Err(RecordRefusal::Unsigned));
    let mut altered = scene.next(SponsorshipAct::Suspend);
    altered.core.act = SponsorshipAct::Close;
    assert_eq!(scene.take(&altered), Err(RecordRefusal::Unsigned));
    let mut elsewhere = scene.next(SponsorshipAct::Close).core;
    elsewhere.sponsoree = Uuid::from_u128(3);
    let elsewhere = elsewhere.sign(&scene.key);
    assert_eq!(
        scene.take(&elsewhere),
        Err(RecordRefusal::AnotherSponsorship)
    );
}

#[test]
fn only_a_first_grant_to_somebody_else_begins_a_chain() {
    let scene = Scene::set();
    let begin =
        |core: RecordCore| Sponsorship::begin(&core.sign(&scene.key), &scene.key.verifying_key());
    let grant = scene.grant.core.clone();
    let mut second = grant.clone();
    second.number = 2;
    assert_eq!(begin(second), Err(RecordRefusal::OutOfOrder));
    let mut close = grant.clone();
    close.act = SponsorshipAct::Close;
    assert_eq!(begin(close), Err(RecordRefusal::OutOfOrder));
    let mut own = grant;
    own.sponsoree = own.sponsor;
    assert_eq!(begin(own), Err(RecordRefusal::NotNow));
}

/// Asking does nothing. A release frees the account to the keys of the one request it names.
#[test]
fn only_the_sponsors_release_frees_the_account_and_only_to_the_keys_it_names() {
    let mut scene = Scene::set();
    let (asked, device) = scene.request();
    let (another, another_device) = scene.request();
    assert!(!scene.chain.releases(&asked, &device));
    scene
        .act(SponsorshipAct::Release {
            request: asked.hash(),
        })
        .unwrap();
    assert!(scene.chain.releases(&asked, &device));
    assert!(!scene.chain.releases(&another, &another_device));
    assert!(!scene.chain.releases(&asked, &another_device));

    let mut swapped = asked;
    swapped.core.identity = another.core.identity;
    assert!(!scene.chain.releases(&swapped, &device));
    assert_eq!(scene.act(SponsorshipAct::Close), Err(RecordRefusal::NotNow));
}

#[test]
fn an_account_being_closed_is_not_released_until_the_close_is_taken_back() {
    let mut scene = Scene::set();
    let release = SponsorshipAct::Release {
        request: scene.request().0.hash(),
    };
    scene.act(SponsorshipAct::Close).unwrap();
    assert_eq!(scene.act(release), Err(RecordRefusal::NotNow));
    scene.act(SponsorshipAct::Resume).unwrap();
    scene.act(release).unwrap();
}

#[test]
fn records_survive_their_encoding_and_an_unknown_act_is_refused() {
    let scene = Scene::set();
    let record = scene.next(SponsorshipAct::Suspend);
    let bytes = cbor::to_canonical_vec(&record).unwrap();
    assert_eq!(
        cbor::from_slice::<SponsorshipRecord>(&bytes).unwrap(),
        record
    );
    let unknown = cbor::to_canonical_vec(&"sell").unwrap();
    assert!(cbor::from_slice::<SponsorshipAct>(&unknown).is_err());
}
