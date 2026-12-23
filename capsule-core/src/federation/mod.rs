//! Aggregated federated albums — the album-group **view** (SSoT: [Federation — Federated Shared
//! Albums] and [Organization — views]).
//!
//! An *aggregated album* is N ordinary container albums — one per contributor, each homed on
//! its contributor's own server and single-writer-domain as always — that clients present as
//! **one logical album**. There is **zero new server surface**: servers never learn a group
//! exists. The group is client-side metadata, asserted per constituent:
//!
//! - The creator mints a `group_id` (UUIDv7) and shares it in the invite ([`AlbumGroupInvite`]).
//! - Each contributor's client writes an [`AlbumGroupAssertion`] into *their own* container
//!   album's encrypted collaborative-metadata stream (the [operation path]) — a device-signed,
//!   AMK-sealed operation, so the assertion is never legible to any server.
//!
//! There is deliberately **no shared mutable group object**: a union of per-album assertions
//! needs no cross-server consensus. The aggregate is a **computed view** ([`render_aggregate`]),
//! holding no keys and forming no access-control boundary, exactly like every [view album].
//!
//! # Inclusion is injection-proof by construction
//!
//! A constituent appears in the local aggregate **only if** the local user is a *member* of that
//! album (holds its AMK) **and** it asserts the `group_id` ([`Constituent::admits`]). A stranger's
//! album cannot inject itself into anyone's view: without an invite its assertion is never even
//! decryptable, so it is never a member; `member_hint` only tells the client where to *ask*,
//! membership does the admitting.
//!
//! [Federation — Federated Shared Albums]: https://docs/design/federation/#federated-shared-albums-aggregated-albums
//! [Organization — views]: https://docs/design/organization/#system--smart-albums-views
//! [operation path]: https://docs/design/metadata/#how-operations-travel
//! [view album]: https://docs/design/organization/#system--smart-albums-views

use std::collections::BTreeMap;

use ciborium::Value;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ambient::IdSource;
use crate::cbor;
use crate::cbor::OpenMap;
use crate::crypto::CryptoError;
use crate::crypto::hash::{Hash32, hash_bytes};
use crate::crypto::keys::{Author, DeviceDirectory, HybridSignature, Signer};
use crate::crypto::signed_kind::SignedKind;
use crate::metadata::crdt::{Lww, Stamp};
use crate::sidecar::signed_doc::{
    DocError, Merged, REPLACES_KEY, SIGNED_BY_DEVICE, SIGNED_BY_USER, SeenVersions, VERSION_KEY,
    Versioned, check_history, merge_unknown, next_version, settle,
};

/// A sibling/member hint: where a constituent of the group is *claimed* to live. **Advisory
/// discovery only, never trusted** — it tells a client where to *ask* for an album, but
/// membership (holding the AMK) is what admits a constituent into the view. A hint can name an
/// album a stranger controls and it changes nothing: without an invite that album is not a
/// member, so it is never rendered.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemberHint {
    /// The constituent album id the hint points at.
    pub album_id: Uuid,
    /// The home server that album is claimed to live on.
    pub home_server: String,
    /// Keys a newer writer added that this build does not know, preserved verbatim and signed
    /// over. Empty (and so wire-absent) on everything this build writes.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

// `Value` holds floats, so it is only `PartialEq`; see `provenance::ManifestCore`.
impl Eq for MemberHint {}

impl<'de> Deserialize<'de> for MemberHint {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let mut m = OpenMap::deserialize("album-group member hint", d)?;
        Ok(Self {
            album_id: m.take("album_id")?,
            home_server: m.take("home_server")?,
            unknown: m.into_unknown(),
        })
    }
}

/// The album-group assertion — client-side group metadata, asserted **per constituent** and
/// written into that album's collaborative-metadata stream. This type owns the schema (SSoT:
/// [Federation — The Album-Group Assertion]).
///
/// The union of per-album assertions *is* the group; there is no shared mutable group object.
/// Only the group's creator names it: a contributor's assertion carries a copy of the name it was
/// invited under, and the view shows the creator's ([`render_aggregate`]). The assertions of two
/// albums have two histories, so no order between two contributors' names could be checked.
///
/// [Federation — The Album-Group Assertion]: https://docs/design/federation/#the-album-group-assertion
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlbumGroupAssertion {
    /// The group this constituent asserts membership of (UUIDv7, minted by the creator).
    pub group_id: Uuid,
    /// The account that created the group, the only one that names it.
    pub creator: Uuid,
    /// The group's display name, a register that converges across the devices of the album's
    /// contributor (SSoT: Metadata — Collaborative Metadata).
    pub group_name: Lww<String>,
    /// Advisory sibling hints — where the *other* constituents are claimed to live. Never
    /// trusted for admission; only used to know where to ask.
    pub member_hint: Vec<MemberHint>,
    /// The version of the album's assertion, counted from 1.
    pub version: u64,
    /// The hash of the version this one replaces, absent on the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Hash32>,
    /// The account whose device signed. Covered by the signature, and absent with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_by_user: Option<Uuid>,
    /// The device that signed. Covered by the signature, and absent with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_by_device: Option<Uuid>,
    /// Device signature over the assertion's canonical bytes — the assertion is a device-signed
    /// operation on the collaborative-metadata op path, provenance-tracked like a
    /// `metadata-update`. `None` until [`sign`](Self::sign) is called.
    pub signature: Option<HybridSignature>,
    /// Keys a newer writer added that this build does not know, preserved verbatim and signed
    /// over. Empty (and so wire-absent) on everything this build writes.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

// `Value` holds floats, so it is only `PartialEq`; see `provenance::ManifestCore`.
impl Eq for AlbumGroupAssertion {}

impl<'de> Deserialize<'de> for AlbumGroupAssertion {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let mut m = OpenMap::deserialize("album-group assertion", d)?;
        // Signed but not stored (`signing_bytes`): a stored one would sign under the same name.
        if m.contains("album_id") {
            return Err(serde::de::Error::custom(
                "an album-group assertion does not carry its album id",
            ));
        }
        let group_name: Lww<String> = m.take("group_name")?;
        let version = m.take(VERSION_KEY)?;
        let replaces: Option<Hash32> = m.take_opt(REPLACES_KEY)?;
        check_history(version, replaces.as_ref(), group_name.deepest())
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            group_id: m.take("group_id")?,
            creator: m.take("creator")?,
            group_name,
            version,
            replaces,
            member_hint: m.take("member_hint")?,
            signed_by_user: m.take_opt(SIGNED_BY_USER)?,
            signed_by_device: m.take_opt(SIGNED_BY_DEVICE)?,
            signature: m.take_opt("signature")?,
            unknown: m.into_unknown(),
        })
    }
}

/// The signature-excluded canonical view of an assertion (what [`AlbumGroupAssertion::sign`]
/// covers). A separate struct keeps the covered bytes byte-stable and independent of the
/// `signature` field's presence.
#[derive(Serialize)]
struct AssertionSigningView<'a> {
    album_id: &'a Uuid,
    group_id: &'a Uuid,
    creator: &'a Uuid,
    group_name: &'a Lww<String>,
    member_hint: &'a [MemberHint],
    version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    replaces: Option<&'a Hash32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signed_by_user: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signed_by_device: Option<Uuid>,
    #[serde(flatten)]
    unknown: &'a BTreeMap<String, Value>,
}

impl AlbumGroupAssertion {
    /// A fresh assertion for `group_id`, created by the account `creator`, naming the group
    /// `name` (written by `device` at `ts`) with the given advisory sibling hints. Unsigned — the
    /// caller [`sign`](Self::sign)s it.
    pub fn new(
        group_id: Uuid,
        creator: Uuid,
        name: impl Into<String>,
        ts: impl Into<String>,
        device: Uuid,
        member_hint: Vec<MemberHint>,
    ) -> Self {
        let mut group_name = Lww::new();
        group_name.set(name.into(), Stamp::new(1, ts, device));
        Self {
            group_id,
            creator,
            group_name,
            member_hint: sorted_dedup(member_hint),
            version: 1,
            replaces: None,
            signed_by_user: None,
            signed_by_device: None,
            signature: None,
            unknown: BTreeMap::new(),
        }
    }

    /// The canonical bytes the signature covers (everything except `signature`).
    ///
    /// `album_id` is the album that carries the assertion. It is signed but not stored: the reader
    /// supplies the album it read the assertion from, so one signed for another album does not verify.
    pub fn signing_bytes(&self, album_id: &Uuid) -> Vec<u8> {
        cbor::to_canonical_vec(&AssertionSigningView {
            album_id,
            group_id: &self.group_id,
            creator: &self.creator,
            group_name: &self.group_name,
            member_hint: &self.member_hint,
            version: self.version,
            replaces: self.replaces.as_ref(),
            signed_by_user: self.signed_by_user,
            signed_by_device: self.signed_by_device,
            unknown: &self.unknown,
        })
        .expect("assertion signing view serializes")
    }

    /// Who the assertion says signed it: a claim until [`verify`](Self::verify) resolves it.
    #[must_use]
    pub fn author(&self) -> Option<Author> {
        Some(Author {
            user_id: self.signed_by_user?,
            device_id: self.signed_by_device?,
        })
    }

    /// Sign as `by`, whose device key `key` is. Every change drops the signature, so whoever
    /// emits a changed assertion signs it again as itself.
    ///
    /// # Errors
    ///
    /// [`CryptoError`] when a hardware key refuses. The assertion is then unsigned.
    pub fn sign(
        &mut self,
        album_id: &Uuid,
        by: Author,
        key: &dyn Signer,
    ) -> Result<(), CryptoError> {
        self.signed_by_user = Some(by.user_id);
        self.signed_by_device = Some(by.device_id);
        self.signature = None;
        match key.sign(SignedKind::GroupAssertion, &self.signing_bytes(album_id)) {
            Ok(signature) => self.signature = Some(signature),
            Err(e) => {
                self.unsign();
                return Err(e);
            }
        }
        Ok(())
    }

    /// Drop the signature and the author it names, as every change to the assertion must.
    pub fn unsign(&mut self) {
        self.signed_by_user = None;
        self.signed_by_device = None;
        self.signature = None;
    }

    /// Verify under the device `directory` lists for the author the assertion names. An unsigned
    /// assertion never verifies.
    #[must_use]
    pub fn verify(&self, album_id: &Uuid, directory: &DeviceDirectory) -> bool {
        directory.verify_authored(
            self.author().as_ref(),
            SignedKind::GroupAssertion,
            &self.signing_bytes(album_id),
            self.signature.as_ref(),
        )
    }

    /// The converged group name, if any writer has set one.
    pub fn name(&self) -> Option<&str> {
        self.group_name.get().map(String::as_str)
    }

    /// Whether this assertion asserts `group_id` — the *asserts-group* half of the inclusion
    /// rule. An assertion for a different group id (or none) never pulls its album into `group_id`'s
    /// view.
    pub fn asserts(&self, group_id: Uuid) -> bool {
        self.group_id == group_id
    }

    /// Merge another version of the **same album's** assertion into this one: the name by its
    /// register, the union of the advisory hints, both sides' unknown keys. What the two make of
    /// each other is [`Merged`]: `seen` is the versions verified before, and a combined assertion is a new, unsigned version. `None`, and
    /// nothing changed, when `other` asserts another group, or when the combined assertion would
    /// need a version past the last.
    pub fn merge(&mut self, other: &Self, seen: &SeenVersions) -> Option<Merged> {
        if self.group_id != other.group_id || self.creator != other.creator {
            return None;
        }
        let mut joined = self.clone();
        joined.group_name.merge(&other.group_name);
        joined.member_hint.extend(other.member_hint.iter().cloned());
        joined.member_hint = sorted_dedup(joined.member_hint);
        merge_unknown(&mut joined.unknown, &other.unknown);
        let (settled, merged) = settle(self, other, joined, seen).ok()?;
        *self = settled;
        Some(merged)
    }

    /// The hash that names this version, over its whole encoding.
    #[must_use]
    pub fn version_hash(&self) -> Hash32 {
        hash_bytes(&cbor::to_canonical_vec(self).expect("an assertion serializes"))
    }

    /// Begin a change: the assertion becomes the next version, on the signed one it was. One that
    /// was never signed is still its first version.
    ///
    /// # Errors
    ///
    /// [`DocError::History`] when no version can follow this one; nothing is changed.
    pub fn revise(&mut self) -> Result<(), DocError> {
        if self.signature.is_some() {
            let next = next_version(self.version)?;
            self.place(next, self.hash());
        }
        Ok(())
    }

    /// Name the group, as `device` at `ts`: a new version (the caller signs it). Only the
    /// group's creator does this, which the caller checks.
    ///
    /// # Errors
    ///
    /// As [`revise`](Self::revise).
    pub fn rename(
        &mut self,
        name: impl Into<String>,
        ts: impl Into<String>,
        device: Uuid,
    ) -> Result<(), DocError> {
        self.revise()?;
        self.group_name
            .set(name.into(), Stamp::new(self.version, ts, device));
        self.unsign();
        Ok(())
    }
}

impl Versioned for AlbumGroupAssertion {
    fn version(&self) -> u64 {
        self.version
    }

    fn replaces(&self) -> Option<Hash32> {
        self.replaces
    }

    fn hash(&self) -> Hash32 {
        self.version_hash()
    }

    fn place(&mut self, version: u64, replaces: Hash32) {
        self.unsign();
        self.version = version;
        self.replaces = Some(replaces);
    }

    fn same_content(&self, other: &Self) -> bool {
        self.group_id == other.group_id
            && self.creator == other.creator
            && self.group_name == other.group_name
            && self.member_hint == other.member_hint
            && self.unknown == other.unknown
    }
}

/// Mint a fresh `group_id` — a UUIDv7 from `ids`, per the assertion schema. The creator mints it
/// once and carries it in the [`AlbumGroupInvite`].
pub fn mint_group_id(ids: IdSource<'_>) -> Uuid {
    ids.uuid_v7()
}

/// Group-aware invite **data** riding the existing album invite: the `group_id` plus the sibling
/// hints a joiner seeds its own assertion from. This carries the group facts as data; the
/// interactive membership ceremony (delivering the AMK, the MLS `Welcome`) belongs to the
/// MLS authority's membership layer and is blocked — same caveat as the organization doc's
/// invitation surface. A joiner turns this into its own constituent's [`AlbumGroupAssertion`] with [`to_assertion`](Self::to_assertion).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumGroupInvite {
    /// The group being joined.
    pub group_id: Uuid,
    /// The account that created the group: whose name for it is shown.
    pub creator: Uuid,
    /// The group name at invite time.
    pub group_name: String,
    /// The sibling constituents the joiner should try to read (advisory; membership still admits).
    pub siblings: Vec<MemberHint>,
}

impl AlbumGroupInvite {
    /// Build the assertion a joining contributor writes into **their own** constituent
    /// (`own_album` / `own_server`): asserts the invited `group_id`, seeds the group name, and
    /// carries the invite's siblings plus the joiner's own constituent as advisory hints. Unsigned
    /// — the caller signs it before sealing it onto the op path.
    pub fn to_assertion(
        &self,
        own_album: Uuid,
        own_server: impl Into<String>,
        ts: impl Into<String>,
        device: Uuid,
    ) -> AlbumGroupAssertion {
        let mut hints = self.siblings.clone();
        hints.push(MemberHint {
            album_id: own_album,
            home_server: own_server.into(),
            unknown: Default::default(),
        });
        AlbumGroupAssertion::new(
            self.group_id,
            self.creator,
            self.group_name.clone(),
            ts,
            device,
            hints,
        )
    }
}

fn sorted_dedup(mut hints: Vec<MemberHint>) -> Vec<MemberHint> {
    hints.sort_by_cached_key(|hint| {
        (
            hint.album_id,
            hint.home_server.clone(),
            cbor::to_canonical_vec(hint).expect("a member hint serializes"),
        )
    });
    hints.dedup();
    hints
}

// ── The aggregate view renderer ─────────────────────────────────────────────────────────────
//
// The aggregate is a *computed view*: merged ordering is `capture_timestamp` with `asset_id` as
// the tiebreak, computed at render, nothing stored — so it is idempotent under the
// grouping-convergence requirement by definition. It holds no keys and is no access-control
// boundary, exactly like every view album.

/// One asset a constituent contributes, as the local index (or federated breadcrumb index) holds
/// it. `capture_timestamp` is the merge-ordering key; `asset_id` breaks ties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggregateAsset {
    /// The asset id.
    pub asset_id: Uuid,
    /// Capture time (Unix seconds) — the primary merge-ordering key.
    pub capture_timestamp: i64,
}

/// One constituent album's contribution to an aggregate, as the local client sees it. Built from
/// the local library for own albums and from a federated read for remote ones; the renderer
/// applies the inclusion rule uniformly.
#[derive(Debug, Clone)]
pub struct Constituent {
    /// The constituent album id.
    pub album_id: Uuid,
    /// The account whose album it is, as the viewer knows it and not as the assertion says.
    pub contributor: Uuid,
    /// The home server this constituent lives on (the per-origin identity).
    pub home_server: String,
    /// Whether the local user is a **member** (holds this album's AMK) — the admitting fact.
    /// A non-member's assertion is undecryptable, so this is `false` and the album is dropped.
    pub is_member: bool,
    /// The reconciled assertion this constituent carries, if the local user can read it.
    pub assertion: Option<AlbumGroupAssertion>,
    /// Whether the constituent's origin is currently reachable. When `false` its entries still
    /// render (from the local index) but are flagged degraded — nothing is removed.
    pub reachable: bool,
    /// Whether the viewer has moderation-**blocked** this origin. A blocked origin's constituent
    /// is dropped from the viewer's aggregate (per-origin moderation), independently of others.
    pub blocked: bool,
    /// This constituent's assets, from the local index / breadcrumb index.
    pub assets: Vec<AggregateAsset>,
}

impl Constituent {
    /// Whether this constituent is admitted into `group_id`'s aggregate: the local user is a
    /// member (holds the AMK) **and** the origin is not moderation-blocked **and** the constituent
    /// asserts `group_id`. This is the injection-proof `member-of ∧ asserts-group` rule (with the
    /// per-origin moderation drop folded in): a stranger's album — not a member — can never inject
    /// itself, and an album that does not assert the group cannot be pulled into the view.
    pub fn admits(&self, group_id: Uuid) -> bool {
        self.is_member
            && !self.blocked
            && self.assertion.as_ref().is_some_and(|a| a.asserts(group_id))
    }
}

/// One merged entry in the rendered aggregate. Carries its origin so a client can group by
/// server and honor the per-origin degraded indicator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggregateEntry {
    /// The asset id.
    pub asset_id: Uuid,
    /// The constituent album the asset lives in.
    pub album_id: Uuid,
    /// The origin server the asset is homed on.
    pub home_server: String,
    /// Capture time (Unix seconds) — the merge-ordering key.
    pub capture_timestamp: i64,
    /// `true` when this entry's origin is currently unreachable: it renders from the local index
    /// but the client shows the per-origin "currently unavailable" indicator. Never removed.
    pub degraded: bool,
}

/// The per-origin partial-view indicator for one included constituent. Structured data — the
/// client formats the localized "photos from {home_server} currently unavailable" string from an
/// i18n key; the core never carries the user-facing string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginStatus {
    /// The origin server.
    pub home_server: String,
    /// The constituent album on that origin.
    pub album_id: Uuid,
    /// Whether the origin is currently reachable.
    pub reachable: bool,
}

/// The computed aggregate view over the constituents of one group. Nothing here is stored: it is
/// recomputed at render and is identical across devices given the same inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggregateView {
    /// The group rendered.
    pub group_id: Uuid,
    /// The name the group's creator gave it, from an included album of theirs. `None` when the
    /// view includes none; the name a contributor was invited under is on their own assertion.
    pub group_name: Option<String>,
    /// Merged, capture-time-ordered entries (`asset_id` tiebreak) from every included
    /// constituent — including unreachable origins, whose entries are flagged `degraded`.
    pub entries: Vec<AggregateEntry>,
    /// Per-origin reachability for the included constituents (the partial-view indicator).
    pub origins: Vec<OriginStatus>,
    /// The cover asset: the per-viewer override when it names an included asset, else the newest
    /// included asset (max `(capture_timestamp, asset_id)`); `None` for an empty aggregate.
    pub cover: Option<Uuid>,
    /// `true` when at least one included origin is currently unreachable — the aggregate is a
    /// partial view.
    pub partial: bool,
}

/// Render the aggregate for `group_id` over `constituents`, honoring the per-viewer `cover_override`
/// (a `group_id → asset_id` choice from the library-settings document; `None` falls back to the
/// newest included asset).
///
/// Pure and deterministic: membership + assertion admit each constituent, entries merge by
/// `(capture_timestamp, asset_id)`, and the group name is the one `creator` gave, the account the
/// viewer's own assertion or invite names. Recomputation is idempotent and identical across devices (grouping-convergence).
#[tracing::instrument(skip(constituents), fields(group_id = %group_id, constituents = constituents.len()))]
pub fn render_aggregate(
    group_id: Uuid,
    creator: Uuid,
    constituents: &[Constituent],
    cover_override: Option<Uuid>,
) -> AggregateView {
    let included: Vec<&Constituent> = constituents.iter().filter(|c| c.admits(group_id)).collect();

    // The creator's name for the group. Two albums of theirs have two histories, so the album id
    // decides between the two.
    let group_name = included
        .iter()
        .filter(|c| c.contributor == creator)
        .min_by_key(|c| c.album_id)
        .and_then(|c| c.assertion.as_ref()?.name())
        .map(str::to_owned);

    // Merge entries; an unreachable origin's entries render degraded, never removed.
    let mut entries: Vec<AggregateEntry> = included
        .iter()
        .flat_map(|c| {
            c.assets.iter().map(move |asset| AggregateEntry {
                asset_id: asset.asset_id,
                album_id: c.album_id,
                home_server: c.home_server.clone(),
                capture_timestamp: asset.capture_timestamp,
                degraded: !c.reachable,
            })
        })
        .collect();
    entries.sort_by_key(|e| (e.capture_timestamp, e.asset_id));

    let mut origins: Vec<OriginStatus> = included
        .iter()
        .map(|c| OriginStatus {
            home_server: c.home_server.clone(),
            album_id: c.album_id,
            reachable: c.reachable,
        })
        .collect();
    // Sort so the view is identical regardless of constituent arrival order (grouping-convergence).
    origins.sort_by(|a, b| (&a.home_server, a.album_id).cmp(&(&b.home_server, b.album_id)));
    let partial = origins.iter().any(|o| !o.reachable);

    // Cover: the per-viewer override iff it names an included asset, else the newest included one.
    let cover = cover_override
        .filter(|id| entries.iter().any(|e| e.asset_id == *id))
        .or_else(|| {
            entries
                .iter()
                .max_by_key(|e| (e.capture_timestamp, e.asset_id))
                .map(|e| e.asset_id)
        });

    AggregateView {
        group_id,
        group_name,
        entries,
        origins,
        cover,
        partial,
    }
}

#[cfg(test)]
mod tests;
