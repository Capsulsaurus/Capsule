//! The signed records of a sponsored account (SSoT: [Sponsored Accounts]).
//!
//! A sponsored account belongs to its sponsor. Everything that happens to the sponsorship is one
//! chain of [`SponsorshipRecord`]s under the sponsor's identity key, from the grant to a release, a
//! close or a revocation. [`Sponsorship`] follows a chain and refuses a record that does not belong
//! next.
//!
//! The sponsoree can only ask: a [`ReleaseRequest`] carries the keys it made for its independent
//! account, and changes nothing until the sponsor signs a release that names that request's hash.
//!
//! Nothing calls this yet. The feature around it is deferred.
//!
//! [Sponsored Accounts]: https://docs/design/protocol/identity/sponsored-accounts/

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::hash::{Hash32, hash_bytes};
use super::keys::{HybridSignature, HybridSigningKey, HybridVerifyingKey};
use super::signed_kind::SignedKind;
use crate::cbor;

/// What the sponsor lets the account do beyond what no sponsor can take away: reading, exporting,
/// deleting and asking for a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SponsorshipTerms {
    /// It may upload.
    pub upload: bool,
    /// It may be listed on other people's albums.
    pub join_albums: bool,
    /// It may issue share links.
    pub share_links: bool,
    /// It may provision upload links.
    pub upload_links: bool,
    /// The most bytes it may store, within the sponsor's own limit. `None` for that limit alone.
    pub quota_cap: Option<u64>,
}

impl Default for SponsorshipTerms {
    fn default() -> Self {
        Self {
            upload: true,
            join_albums: true,
            share_links: false,
            upload_links: false,
            quota_cap: None,
        }
    }
}

/// One thing a sponsor does. The set is closed: a reader that does not know an act refuses the
/// record, and with it whatever follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SponsorshipAct {
    /// Begin the sponsorship.
    Grant(SponsorshipTerms),
    /// Replace the terms.
    Change(SponsorshipTerms),
    /// Stop the account's growth.
    Suspend,
    /// Lift a suspension, or take back a close.
    Resume,
    /// Begin the export window, after which the data is purged.
    Close,
    /// Make the account independent under the keys of one request.
    Release {
        /// [`ReleaseRequest::hash`].
        request: Hash32,
    },
    /// End it at once, because its keys are compromised.
    Revoke,
}

/// What a record says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordCore {
    /// The sponsorship.
    pub sponsorship_id: Uuid,
    /// The account that pays and signs.
    pub sponsor: Uuid,
    /// The account it owns.
    pub sponsoree: Uuid,
    /// The place in the chain, from 1.
    pub number: u64,
    /// [`SponsorshipRecord::hash`] of the one before, or `None` for the grant.
    pub previous: Option<Hash32>,
    /// What is done.
    pub act: SponsorshipAct,
    /// When, by the sponsor's clock, RFC 3339. A window is measured by whoever receives the record
    /// and never by this.
    pub at: String,
}

/// A signed step of a sponsorship.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SponsorshipRecord {
    /// What is signed.
    pub core: RecordCore,
    /// The sponsor's identity key's.
    pub signature: HybridSignature,
}

impl RecordCore {
    /// Sign with the sponsor's identity key.
    ///
    /// # Panics
    ///
    /// Never: a record always encodes.
    #[must_use]
    pub fn sign(self, sponsor: &HybridSigningKey) -> SponsorshipRecord {
        let signature = sponsor.sign(SignedKind::SponsorshipRecord, &encoded(&self));
        SponsorshipRecord {
            core: self,
            signature,
        }
    }
}

impl SponsorshipRecord {
    /// What the next record names. Over the signed content, since a signature is not deterministic.
    #[must_use]
    pub fn hash(&self) -> Hash32 {
        hash_bytes(&encoded(&self.core))
    }
}

/// Where a sponsorship stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SponsorshipState {
    /// In use.
    Active,
    /// Its growth is stopped.
    Suspended,
    /// Closed, with the export window open.
    Closing,
    /// Over: the account is its own, under the keys of this request.
    Released {
        /// [`ReleaseRequest::hash`].
        request: Hash32,
    },
    /// Over: its keys were compromised.
    Revoked,
}

/// Why a record is not the next one of a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordRefusal {
    /// The sponsor's identity key did not sign it.
    #[error("the sponsor did not sign this record")]
    Unsigned,
    /// It is of another sponsorship, or names other accounts.
    #[error("this record is of another sponsorship")]
    AnotherSponsorship,
    /// It does not follow the last record: one is missing, repeated or replaced.
    #[error("this record does not follow the last one")]
    OutOfOrder,
    /// The sponsorship does not allow it as it stands.
    #[error("this cannot be done to the sponsorship as it stands")]
    NotNow,
}

/// A sponsorship, followed record by record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sponsorship {
    last: RecordCore,
    last_hash: Hash32,
    terms: SponsorshipTerms,
    state: SponsorshipState,
}

impl Sponsorship {
    /// Begin with the grant.
    ///
    /// `sponsor` is the identity key the reader knows for the account the record names as the
    /// sponsor.
    ///
    /// # Errors
    ///
    /// [`RecordRefusal`].
    pub fn begin(
        grant: &SponsorshipRecord,
        sponsor: &HybridVerifyingKey,
    ) -> Result<Self, RecordRefusal> {
        require_signed(grant, sponsor)?;
        let core = &grant.core;
        if core.number != 1 || core.previous.is_some() {
            return Err(RecordRefusal::OutOfOrder);
        }
        let SponsorshipAct::Grant(terms) = core.act else {
            return Err(RecordRefusal::OutOfOrder);
        };
        if core.sponsor == core.sponsoree {
            return Err(RecordRefusal::NotNow);
        }
        Ok(Self {
            last: core.clone(),
            last_hash: grant.hash(),
            terms,
            state: SponsorshipState::Active,
        })
    }

    /// Take the next record. Nothing changes when it is refused.
    ///
    /// `sponsor` is the sponsor's identity key in force when the record was made: a rotation in
    /// between is the reader's to follow.
    ///
    /// # Errors
    ///
    /// [`RecordRefusal`].
    pub fn follow(
        &mut self,
        record: &SponsorshipRecord,
        sponsor: &HybridVerifyingKey,
    ) -> Result<(), RecordRefusal> {
        use SponsorshipAct as Act;
        use SponsorshipState as State;

        require_signed(record, sponsor)?;
        let (last, core) = (&self.last, &record.core);
        if (core.sponsorship_id, core.sponsor, core.sponsoree)
            != (last.sponsorship_id, last.sponsor, last.sponsoree)
        {
            return Err(RecordRefusal::AnotherSponsorship);
        }
        if Some(core.number) != last.number.checked_add(1) || core.previous != Some(self.last_hash)
        {
            return Err(RecordRefusal::OutOfOrder);
        }
        if matches!(self.state, State::Released { .. } | State::Revoked) {
            return Err(RecordRefusal::NotNow);
        }
        let state = match (core.act, self.state) {
            (Act::Change(_), state) => state,
            (Act::Suspend, State::Active) => State::Suspended,
            (Act::Resume, State::Suspended | State::Closing) => State::Active,
            (Act::Close, State::Active | State::Suspended) => State::Closing,
            (Act::Release { request }, State::Active | State::Suspended) => {
                State::Released { request }
            }
            (Act::Revoke, _) => State::Revoked,
            _ => return Err(RecordRefusal::NotNow),
        };
        if let Act::Change(terms) = core.act {
            self.terms = terms;
        }
        self.state = state;
        self.last_hash = record.hash();
        self.last = core.clone();
        Ok(())
    }

    /// The next record's core, doing `act` at `at`, for the sponsor to sign.
    #[must_use]
    pub fn next(&self, act: SponsorshipAct, at: String) -> RecordCore {
        RecordCore {
            number: self.last.number + 1,
            previous: Some(self.last_hash),
            act,
            at,
            ..self.last.clone()
        }
    }

    /// Where it stands.
    #[must_use]
    pub fn state(&self) -> SponsorshipState {
        self.state
    }

    /// The terms in force.
    #[must_use]
    pub fn terms(&self) -> SponsorshipTerms {
        self.terms
    }

    /// Whether the sponsor released the account to the keys of `request`, which the account's
    /// `device` key signed. Only then may its identity key be replaced.
    #[must_use]
    pub fn releases(&self, request: &ReleaseRequest, device: &HybridVerifyingKey) -> bool {
        self.state
            == SponsorshipState::Released {
                request: request.hash(),
            }
            && request.core.sponsorship_id == self.last.sponsorship_id
            && request.core.user_id == self.last.sponsoree
            && request.verify(device)
    }
}

/// What a sponsoree asks for: independence, under keys the sponsor never held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestCore {
    /// The sponsorship.
    pub sponsorship_id: Uuid,
    /// The account.
    pub user_id: Uuid,
    /// Its identity key once released.
    pub identity: HybridVerifyingKey,
    /// Its recovery key once released.
    pub recovery: HybridVerifyingKey,
    /// The device that asks.
    pub device_id: Uuid,
    /// 16 random bytes, so that asking again is another request.
    pub nonce: [u8; 16],
}

/// A signed [`RequestCore`]. It changes nothing by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRequest {
    /// What is signed.
    pub core: RequestCore,
    /// The new identity key's, which shows that whoever asks holds it.
    pub identity_signature: HybridSignature,
    /// The device key's, which shows that the request comes from the account.
    pub device_signature: HybridSignature,
}

impl RequestCore {
    /// Sign with the new identity key, whose public half the request then names, and with the
    /// device's key.
    ///
    /// # Panics
    ///
    /// Never: a request always encodes.
    #[must_use]
    pub fn sign(
        mut self,
        identity: &HybridSigningKey,
        device: &HybridSigningKey,
    ) -> ReleaseRequest {
        self.identity = identity.verifying_key();
        let bytes = encoded(&self);
        ReleaseRequest {
            identity_signature: identity.sign(SignedKind::ReleaseRequest, &bytes),
            device_signature: device.sign(SignedKind::ReleaseRequest, &bytes),
            core: self,
        }
    }
}

impl ReleaseRequest {
    /// Whether the identity key it names and `device`, the key of the device it names, signed it.
    #[must_use]
    pub fn verify(&self, device: &HybridVerifyingKey) -> bool {
        let bytes = encoded(&self.core);
        let signed = |key: &HybridVerifyingKey, signature| {
            key.verify(SignedKind::ReleaseRequest, &bytes, signature)
        };
        signed(&self.core.identity, &self.identity_signature)
            && signed(device, &self.device_signature)
    }

    /// What a release names.
    #[must_use]
    pub fn hash(&self) -> Hash32 {
        hash_bytes(&encoded(&self.core))
    }
}

fn require_signed(
    record: &SponsorshipRecord,
    sponsor: &HybridVerifyingKey,
) -> Result<(), RecordRefusal> {
    let signed = sponsor.verify(
        SignedKind::SponsorshipRecord,
        &encoded(&record.core),
        &record.signature,
    );
    signed.then_some(()).ok_or(RecordRefusal::Unsigned)
}

fn encoded<T: Serialize>(core: &T) -> Vec<u8> {
    cbor::to_canonical_vec(core).expect("a sponsorship record encodes")
}

#[cfg(test)]
mod tests;
