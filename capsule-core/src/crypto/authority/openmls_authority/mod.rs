//! The live [`AlbumAuthority`] backed by a real OpenMLS group (RFC 9420), pinned to the
//! X-Wing PQ ciphersuite `MLS_256_XWING_CHACHA20POLY1305_SHA256_Ed25519` (`0x004D`) via the
//! formally-verified libcrux provider. This is the design-target authority the offline
//! [`ReferenceAuthority`](super::ReferenceAuthority) stands in for — it drops in behind the same
//! `&dyn AlbumAuthority` seam without touching [`verify_asset`](crate::crypto::verify_asset::verify_asset).
//!
//! The backend/authority layer provides single-member (self) group creation and the
//! epoch-ledger semantics `verify_asset` consumes (monotonic ceiling, per-epoch write-tier key,
//! AMK export, `has_amk` pending window). The membership layer (this module) adds:
//!
//! - the four lifecycle ceremonies — [add member](OpenMlsAuthority::add_member),
//!   [remove member](OpenMlsAuthority::remove_member), [self-update /
//!   rotate](OpenMlsAuthority::rotate_epoch), and [join via Welcome](OpenMlsAuthority::join_via_welcome)
//!   — every one driven through OpenMLS commits/Welcome processing, never server-asserted state;
//! - in-band [`AlbumKeyDistribution`] AMK delivery and per-album [`HistoryPolicy`] history batches
//!   ([messages]);
//! - **minted-and-distributed write-tier keys**: the committer of every epoch-advancing commit
//!   mints the epoch's hybrid write-tier keypair; the *public* half is in the [album
//!   context](context) the commit puts in place, and the *private* half is delivered over an MLS
//!   [`WriteTierDistribution`] application message. It is **never derivable from group secrets**;
//! - **roles**: the [album context](context) names the owner and every other account's role, and
//!   every member judges a commit by it before merging ([accept]);
//! - the device's **hybrid signature over every whole leaf and KeyPackage** ([identity]), verified
//!   before a leaf enters the group;
//! - durable group **persistence** via an [export](OpenMlsAuthority::export_state) /
//!   [import](OpenMlsAuthority::import_state) blob over an owned, serializable storage
//!   [provider].
//!
//! The [upgrade] and [resilience] submodules add the album **upgrade ceremony** and **MLS
//! resilience**:
//!
//! - the **tombstone-plus-fork** upgrade ceremony ([upgrade]): a version-pinned album is frozen by
//!   an `AlbumTombstone` commit and re-founded as a fork at a target `protocol_version` /
//!   `crypto_suite_id`, with an `upgraded_from` continuity pointer. Suite-parametric (the general
//!   vehicle for a future move off the `0x004D` X-Wing suite), `intent_id`-keyed and resumable;
//! - the **group re-keying ceremony** ([resilience]): a compromise/scheduled response that mints a
//!   fresh AMK + write-tier key for every member as one `intent_id`-keyed, resumable operation;
//! - **reconciliation** ([`ReconcileOutcome`]): the single "bring-me-current" entry point over
//!   the server-authoritative commit chain, plus the lost-commit retry primitive.
//!
//! SSoT: [Cryptography — MLS](https://docs/design/cryptography/mls/),
//! [Write Authorization](https://docs/design/cryptography/write-authorization/),
//! [MLS Resilience](https://docs/design/mls-resilience/),
//! [Versioning — Album Upgrade Ceremony](https://docs/design/versioning/#album-upgrade-ceremony).

mod accept;
mod commit;
mod context;
mod delivery;
mod history;
mod identity;
mod messages;
mod provider;
mod resilience;
mod upgrade;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use accept::{Accepted, Expected};
use commit::CommitPlan;
use context::{ALBUM_CONTEXT, AlbumContext};
use history::{HistoryHeads, PastEpoch};
use identity::LeafIdentity;
pub use identity::MlsDeviceIdentity;
use messages::LeafSignatures;
pub use messages::{
    AlbumHistoryBundle, AlbumKeyDistribution, AmkHistoryEntry, HistoryPolicy, SignedHandshake,
    SignedKeyPackage, WriteTierDistribution,
};
use openmls::group::{GroupId, MlsGroup, MlsGroupJoinConfig, StagedWelcome};
use openmls::prelude::{
    Capabilities, Ciphersuite, CredentialType, LeafNodeIndex, LeafNodeParameters, MlsMessageBodyIn,
    MlsMessageIn, MlsMessageOut, ProcessedMessageContent,
};
use openmls_basic_credential::SignatureKeyPair;
use openmls_traits::OpenMlsProvider;
use provider::CapsuleMlsProvider;
use resilience::RekeyState;
pub use resilience::{
    CommitHash, LostCommitTracker, ReconcileOutcome, RekeyOutcome, RekeyReason, ServerChainView,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use upgrade::Quiescence;
pub use upgrade::{
    AlbumStateSummary, DEFAULT_UPGRADE_DEADLINE, SignedUpgradeIntent, TombstoneOutcome,
    UpgradeIntent, UpgradeLineage, UpgradeProposal,
};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::AlbumAuthority;
use super::admission::{Admission, Admissions, AdmittedCreates, EpochClosing};
use crate::ambient::IdSource;
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{
    AmkVersion, HybridSigningKey, HybridVerifyingKey, Signer, VerifiedDirectories,
};
use crate::crypto::label::Label;
use crate::crypto::membership::MemberRole;

/// The MLS ciphersuite Capsule pins every album group to: X-Wing (ML-KEM-768 + X25519) KEM,
/// ChaCha20-Poly1305 AEAD, SHA-256, Ed25519 signatures — codepoint `0x004D`. The suite ships
/// today in OpenMLS via its libcrux provider (SSoT: [Cryptography — MLS](https://docs/design/cryptography/mls/)).
pub(crate) const PINNED_CIPHERSUITE: Ciphersuite =
    Ciphersuite::MLS_256_XWING_CHACHA20POLY1305_SHA256_Ed25519;

/// The wire codepoint of `PINNED_CIPHERSUITE`. Asserted in tests so an upstream re-pin can
/// never silently change the suite Capsule negotiates.
pub const PINNED_CIPHERSUITE_ID: u16 = 0x004D;

/// The leaf-node capabilities every Capsule key package and founding leaf advertises: exactly
/// [`PINNED_CIPHERSUITE`], the basic credential that names the device and the [album
/// context](context), with no other extension and no proposal beyond what RFC 9420 requires of
/// everyone.
///
/// Set explicitly so that OpenMLS checks the leaf against this list and refuses to build one that
/// uses anything else. Capabilities left unset are widened to whatever the leaf happens to use.
/// Member commits keep the leaf's existing capabilities, so the key package and the founder are
/// the only two sites.
pub(crate) fn pinned_capabilities() -> Capabilities {
    Capabilities::builder()
        .ciphersuites(vec![PINNED_CIPHERSUITE])
        .credentials(vec![CredentialType::Basic])
        .extensions(vec![ALBUM_CONTEXT])
        .build()
}

/// The AMK content-key length (32 bytes), matching [`Amk`](crate::crypto::keys::Amk).
pub(crate) const AMK_LEN: usize = 32;

/// The version of the form [`OpenMlsAuthority::export_state`] writes. OpenMLS's own storage is
/// inside, so a release of it that stores a group differently raises this too.
const GROUP_STATE_VERSION: u16 = 1;

/// The seed length of a hybrid write-tier signing key (32-byte Ed25519 seed ‖ 32-byte ML-DSA ξ).
/// The per-epoch write-tier keypair is **minted** by the committer (never derived from group
/// secrets) and its private half distributed via [`WriteTierDistribution`]; this is the length
/// that message and the persistence blob carry.
pub(crate) const WRITE_TIER_SEED_LEN: usize = 64;

/// Errors from constructing, advancing, or running a membership ceremony on an
/// [`OpenMlsAuthority`]. OpenMLS/libcrux error details are captured as English strings
/// (server-internal diagnostics, not user-facing).
#[derive(Debug, Error)]
pub enum OpenMlsAuthorityError {
    /// The libcrux crypto provider failed to initialise.
    #[error("libcrux provider init failed: {0}")]
    Provider(String),
    /// The MLS leaf signature keypair could not be created or stored.
    #[error("mls signature keypair: {0}")]
    Signature(String),
    /// The MLS group could not be created at the pinned ciphersuite.
    #[error("mls group create failed: {0}")]
    GroupCreate(String),
    /// A re-key replaces every leaf, and these devices have no fresh KeyPackage. Nothing was
    /// committed.
    #[error("no fresh KeyPackage for devices {0:?}")]
    NoFreshKeyPackage(Vec<Uuid>),
    /// This member's own commit could not be built, signed, staged or merged.
    #[error("mls commit failed: {0}")]
    Commit(String),
    /// The RFC 9420 exporter failed to derive the AMK for the current epoch.
    #[error("mls exporter failed: {0}")]
    Export(String),
    /// The exporter returned an AMK of the wrong length (never expected under a fixed suite).
    #[error("exported AMK wrong length: expected {AMK_LEN}, got {0}")]
    AmkLength(usize),
    /// A KeyPackage could not be built for a joining device.
    #[error("mls key package build failed: {0}")]
    KeyPackage(String),
    /// Processing an incoming MLS message (commit / application) failed.
    #[error("mls process-message failed: {0}")]
    ProcessMessage(String),
    /// A received message was not the kind the ceremony expected (e.g. a proposal where a commit
    /// or application message was required).
    #[error("unexpected mls message: {0}")]
    UnexpectedMessage(String),
    /// A `Welcome` could not be processed into a joined group.
    #[error("mls welcome processing failed: {0}")]
    Welcome(String),
    /// A leaf or a KeyPackage is not vouched for by the device it names.
    #[error("mls leaf identity binding: {0}")]
    Binding(String),
    /// A leaf names an account whose verified device directory the caller did not supply. Fetch it
    /// and present the message again.
    #[error("no verified device directory for account {0}")]
    NoDirectory(Uuid),
    /// A leaf names a device its account's directory marks revoked.
    #[error("the directory marks device {0} revoked")]
    RevokedDevice(Uuid),
    /// The album context of the group, or of the epoch a commit opens, is missing or malformed.
    #[error("mls album context: {0}")]
    Context(String),
    /// A member did what its role does not allow. The commit or proposal is refused.
    #[error("not entitled: {0}")]
    NotEntitled(String),
    /// The commit just processed removed this device. The group is over for it.
    #[error("this device was removed from the album")]
    Evicted,
    /// A key delivery came from a leaf that may not send it.
    #[error("key delivery from the wrong sender: {0}")]
    WrongSender(String),
    /// Two different keys claim one epoch. What this member holds stays.
    #[error("the keys of epoch {0} diverge from the ones this member holds or was told of")]
    KeyDivergence(u32),
    /// The history a joiner was handed is not the one the album commits to, or gives it more than
    /// the album's policy does. None of it is taken.
    #[error("album history refused: {0}")]
    History(String),
    /// An in-band key-delivery message could not be encoded/decoded or applied.
    #[error("mls key-delivery message: {0}")]
    Message(String),
    /// Durable group-state export/import failed.
    #[error("mls persistence: {0}")]
    Persist(String),
    /// The group state is of a format this build does not read.
    #[error("mls group state of format version {0}, which this build does not read")]
    StateVersion(u16),
    /// A write / ceremony was attempted on a **tombstoned** (frozen) album: the album has been
    /// upgraded and all activity has moved to the fork. Reads are unaffected — only writes refuse.
    #[error("album is tombstoned under upgrade intent {0}")]
    Tombstoned(Uuid),
    /// A step of the tombstone-plus-fork upgrade ceremony failed (intent signature,
    /// quiescence conflict, or fork construction).
    #[error("album upgrade ceremony: {0}")]
    Upgrade(String),
    /// A received `AlbumTombstone`'s `frozen_state_hash` disagrees with this member's own recomputed
    /// hash — at least one member's album view diverges. The upgrade aborts and the album returns to
    /// normal operation (each member independently).
    #[error("frozen-state hash mismatch: at least one member's album view diverges")]
    FrozenStateMismatch,
    /// A resilience operation (reconciliation / re-keying) failed.
    #[error("mls resilience: {0}")]
    Resilience(String),
    /// [`block_user`](OpenMlsAuthority::block_user) was asked to block the **local** user. A device
    /// cannot evict itself from its own group, and returning success would tell the caller a block
    /// took effect when nothing was removed.
    #[error(
        "refusing to block the local user {0}: a device cannot remove itself from its own album"
    )]
    BlockSelf(Uuid),
}

impl From<crate::crypto::upgrade::UpgradeError> for OpenMlsAuthorityError {
    /// The ceremony's wire vocabulary is ungated, so its errors arrive from outside
    /// this module and are folded into the one variant that already names this ceremony.
    fn from(error: crate::crypto::upgrade::UpgradeError) -> Self {
        Self::Upgrade(error.to_string())
    }
}

type Result<T> = std::result::Result<T, OpenMlsAuthorityError>;

/// Per-epoch write authority + content key.
///
/// The write-tier keypair is **minted by the epoch's committer** and explicitly distributed —
/// never derived from group secrets — so what a member holds depends on what was delivered to it:
///
/// - `write_tier_pub`: attested by the album context of the epoch, or by a join-time history entry.
/// - `write_tier_priv`: `Some` only for an epoch whose [`WriteTierDistribution`] this member
///   received (or that it minted itself as committer). This is the **only** way signing capability
///   exists — pending semantics analogous to `has_amk`: a member that has not received the
///   distribution has no sign-capable handle for the epoch and cannot produce a `write_sig`.
struct EpochState {
    write_tier_pub: HybridVerifyingKey,
    write_tier_priv: Option<HybridSigningKey>,
    /// The content key. `None` for an earlier epoch the album's history policy withholds.
    amk: Option<[u8; AMK_LEN]>,
    amk_commitment: Hash32,
}

/// How a member who did not found the album came to it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Joined {
    /// The epoch its Welcome opened.
    epoch: u32,
    /// The device that signed that Welcome, which alone hands it the history.
    invited_by: LeafIdentity,
}

/// The authenticated data of every commit: what is said of the commit and does not stay with the
/// group, as the [album context](context) does.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitAad {
    /// What the epoch this commit closes admitted.
    closing: EpochClosing,
    /// On the one commit that freezes an album for an upgrade: the freeze every receiving member
    /// recomputes and checks.
    tombstone: Option<upgrade::TombstoneMark>,
}

impl CommitAad {
    /// Decode a commit's authenticated data, which every commit of an album carries.
    fn parse(aad: &[u8]) -> Result<Self> {
        crate::cbor::from_slice(aad).map_err(|e| {
            OpenMlsAuthorityError::ProcessMessage(format!(
                "commit carries no valid Capsule data: {e}"
            ))
        })
    }
}

/// The outcome of an [`add_member`](OpenMlsAuthority::add_member) ceremony: the artifacts the
/// caller relays over the (out-of-scope, server-side) delivery service.
pub struct AddOutcome {
    /// The `Add` commit, for delivery to the **existing** members so they advance to the new epoch.
    pub commit: SignedHandshake,
    /// The `Welcome`, for delivery to the **joining** device(s).
    pub welcome: SignedHandshake,
    /// In-band key-delivery application messages: the new epoch's [`AlbumKeyDistribution`] (read
    /// capability, all members), its [`WriteTierDistribution`] (write capability, the
    /// [writers](OpenMlsAuthority::writers) set), and the joiner's [`AlbumHistoryBundle`] per the
    /// album's [`HistoryPolicy`]. Recipients apply the ones addressed to their role (application
    /// is idempotent). Deliver **after** the commit/welcome so recipients are at the new epoch.
    pub key_delivery: Vec<MlsMessageOut>,
}

/// The role of every account of an album but the owner's.
type Roles = BTreeMap<Uuid, MemberRole>;

/// A change a member asks for to its own account's devices.
#[derive(Clone, Copy, Debug)]
pub enum OwnChange<'a> {
    /// Add this device of the account.
    Add(&'a SignedKeyPackage),
    /// Remove the account's device with this id.
    Remove(Uuid),
    /// Give this device a fresh leaf.
    Refresh,
}

/// The outcome of [`commit_proposals`](OpenMlsAuthority::commit_proposals).
pub struct ProposalsOutcome {
    /// The commit, for the members who were in the group.
    pub commit: SignedHandshake,
    /// The `Welcome`, when a proposal added a device.
    pub welcome: Option<SignedHandshake>,
    /// The fresh epoch's keys, and the history for a device that joins.
    pub key_delivery: Vec<MlsMessageOut>,
}

/// The outcome of a [`remove_member`](OpenMlsAuthority::remove_member) ceremony.
pub struct RemoveOutcome {
    /// The `Remove` commit, for delivery to the **remaining** members. The removed device cannot
    /// process it (it is evicted), so it never advances past its removal epoch.
    pub commit: SignedHandshake,
    /// The fresh (re-keyed) epoch's [`AlbumKeyDistribution`] (all remaining members) and
    /// [`WriteTierDistribution`] (the remaining [writers](OpenMlsAuthority::writers)).
    pub key_delivery: Vec<MlsMessageOut>,
}

/// The outcome of a [`block_user`](OpenMlsAuthority::block_user) ceremony.
///
/// Deliberately distinguishes "removed them" from "they were not here", because the two have
/// different consequences for the caller: only the first produces a commit to deliver and a new
/// epoch to publish keys for.
pub struct BlockOutcome {
    /// The user that was blocked.
    pub user_id: Uuid,
    /// The leaf indices removed — one per device the blocked user had in this album. Empty iff
    /// they were not a member.
    pub removed_leaves: Vec<u32>,
    /// The epoch new writes are authorized under after the block. Bumped by exactly one when a
    /// removal happened; the unchanged ceiling otherwise.
    pub amk_version: AmkVersion,
    /// The `Remove` commit + the fresh epoch's key delivery, or `None` when the blocked user held
    /// no leaves in this album (nothing to commit, no epoch burnt).
    pub removal: Option<RemoveOutcome>,
}

impl BlockOutcome {
    /// Whether the blocked user was already absent from this album, so no MLS commit was produced
    /// and the epoch did not move.
    pub fn already_absent(&self) -> bool {
        self.removal.is_none()
    }
}

/// An [`AlbumAuthority`] backed by a live OpenMLS group pinned to `PINNED_CIPHERSUITE`.
///
/// One instance owns one album's group **as seen by one device**. Its epoch ledger is produced by
/// real MLS commits (self-update, add, remove) and Welcome processing; every `verify_asset` answer
/// is read from live MLS state, never a server assertion.
pub struct OpenMlsAuthority {
    album_id: Uuid,
    /// This device's MLS participation identity: the owned provider (crypto + rand + serializable
    /// storage), the MLS leaf signer, and the DSK that signs its leaves.
    identity: MlsDeviceIdentity,
    /// The live MLS group. Its epoch (`u64`) maps to `amk_version = epoch + 1`.
    group: MlsGroup,
    /// The album context in force: owner, roles, history policy and the epoch's write key.
    context: AlbumContext,
    /// Per-epoch write authority + AMK, keyed by `amk_version`.
    epochs: BTreeMap<u32, EpochState>,
    /// The epochs whose AMK content key is considered locally delivered. `has_amk` reads this,
    /// modelling the pending window: a commit can attest an epoch (bumping the ceiling) before its
    /// in-band [`AlbumKeyDistribution`] broadcast arrives locally.
    amk_held: BTreeSet<u32>,
    /// The monotonic epoch ceiling (`= max attested amk_version`).
    ceiling: u32,
    /// The device whose commit opened the current epoch, which alone delivers its write key.
    opened_by: LeafIdentity,
    /// How this member came to the album, unless it founded it.
    joined: Option<Joined>,
    /// What each epoch admitted.
    pub(super) admissions: Admissions,
    /// This member's own commit while it is staged and not yet merged.
    staged: Option<commit::StagedEpoch>,
    /// The device signature of every leaf in the tree, kept to hand on to whoever joins next.
    leaf_sigs: LeafSignatures,
    /// The signatures of the leaves that kept proposals would bring.
    proposed_leaves: LeafSignatures,
    // ── upgrade ceremony + resilience state ────────────────────────────
    /// If this group is a **fork** produced by an upgrade ceremony, the continuity pointer back to
    /// the album it forked from (the manifest `upgraded_from` field). `None` for an original album.
    upgraded_from: Option<UpgradeLineage>,
    /// Set once this album has been **tombstoned** (frozen by an `AlbumTombstone` commit) — carries
    /// the upgrade `intent_id`. A tombstoned album refuses new write ceremonies (see
    /// [`ensure_not_tombstoned`](Self::ensure_not_tombstoned)); reads/`verify_asset` are unaffected.
    tombstoned: Option<Uuid>,
    /// Upgrade **quiescence**: set on issuing/receiving an [`UpgradeIntent`], so a second intent
    /// under a *different* `intent_id` is rejected (only one upgrade in flight) and new writes are
    /// queued locally rather than sent.
    quiescence: Option<Quiescence>,
    /// Writes queued locally during upgrade quiescence (`pending_until_upgrade`), replayed into the
    /// fork after cutover. Opaque encoded payloads — the caller owns the manifest re-encode against
    /// `to_version` (an application-layer concern outside this authority).
    pending_writes: Vec<Vec<u8>>,
    /// Idempotency ledger of completed ceremony `intent_id`s (re-key, upgrade fork). A duplicate
    /// intent is a no-op — the crash-resume guarantee both ceremonies share.
    completed_intents: BTreeSet<Uuid>,
    /// An in-flight re-keying ceremony's resume state (two-phase: commit, then broadcast). Persisted
    /// so a crash between the two phases resumes on restart.
    rekey_pending: Option<RekeyState>,
}

impl OpenMlsAuthority {
    // ── Construction ────────────────────────────────────────────────────────

    /// Found a new album: create the MLS group for `album_id` with `identity` as its first
    /// member and its account as the owner, at the pinned X-Wing ciphersuite, and attest the genesis epoch
    /// (`amk_version = 1`, MLS epoch 0). Mints the epoch-1 write-tier key and AMK; the AMK is held
    /// locally (the founder authored the epoch). `history_policy` is fixed for the album here.
    #[tracing::instrument(skip_all, fields(album_id = %album_id, ciphersuite = PINNED_CIPHERSUITE_ID, ?history_policy))]
    pub fn create_album(
        identity: MlsDeviceIdentity,
        album_id: Uuid,
        history_policy: HistoryPolicy,
    ) -> Result<Self> {
        identity.store_signer()?;
        let credential = identity.credential_with_key()?;
        // The founder mints the first epoch's write-tier key, as every committer does its own.
        let write_tier = HybridSigningKey::generate();
        let context = AlbumContext {
            owner: identity.user_id,
            roles: BTreeMap::new(),
            history_policy,
            amk_version: 1,
            write_tier_pub: write_tier.verifying_key(),
            history: HistoryHeads::genesis(),
        };
        let group = MlsGroup::builder()
            .ciphersuite(PINNED_CIPHERSUITE)
            .with_group_context_extensions(context.to_extensions()?)
            .with_capabilities(pinned_capabilities())
            .use_ratchet_tree_extension(true)
            .with_group_id(GroupId::from_slice(album_id.as_bytes()))
            .build(&identity.provider, &identity.mls_signer, credential)
            .map_err(|e| OpenMlsAuthorityError::GroupCreate(format!("{e:?}")))?;

        let opened_by = identity.leaf_identity();
        let mut authority = Self {
            album_id,
            identity,
            group,
            context: context.clone(),
            epochs: BTreeMap::new(),
            amk_held: BTreeSet::new(),
            ceiling: 0,
            opened_by,
            joined: None,
            admissions: Admissions::default(),
            staged: None,
            leaf_sigs: LeafSignatures::default(),
            proposed_leaves: LeafSignatures::default(),
            upgraded_from: None,
            tombstoned: None,
            quiescence: None,
            pending_writes: Vec::new(),
            completed_intents: BTreeSet::new(),
            rekey_pending: None,
        };
        let own_leaf = authority
            .group
            .own_leaf_node()
            .ok_or_else(|| OpenMlsAuthorityError::GroupCreate("the group has no leaf".into()))?;
        let signature = authority.identity.sign_leaf(own_leaf)?;
        authority.leaf_sigs.extend([signature]);
        authority.enter_epoch(context, opened_by, Some(write_tier), true)?;
        tracing::info!(album_id = %album_id, epoch = authority.ceiling, "OpenMLS album founded");
        Ok(authority)
    }

    /// Create a fresh **single-member (self) album group** with a freshly-generated device
    /// identity and the default [`HistoryPolicy::Full`]. This is the single-member entry point,
    /// kept for the offline/parity surface; multi-member ceremonies use
    /// [`create_album`](Self::create_album) with an explicit [`MlsDeviceIdentity`]. The identity's
    /// user and device ids are UUIDv7s minted from `ids`.
    #[tracing::instrument(skip_all, fields(album_id = %album_id, ciphersuite = PINNED_CIPHERSUITE_ID))]
    pub fn create_self_group(ids: IdSource<'_>, album_id: Uuid) -> Result<Self> {
        let identity = MlsDeviceIdentity::generate(ids.uuid_v7(), ids.uuid_v7())?;
        Self::create_album(identity, album_id, HistoryPolicy::Full)
    }

    // ── Ceremony 1/2: add member / add device ────────────────────────────────

    /// **Add** a device of an account and give the account its `role`: the act of the owner, who
    /// invites. An account that already has a role keeps the one it has or is refused; see
    /// [`set_role`](Self::set_role).
    ///
    /// Verifies the hybrid signatures over the whole KeyPackage and its leaf against the joiner's
    /// entry in `directories` first: a package any byte of which its device did not sign, with
    /// Ed25519 **and** ML-DSA, is refused before any group mutation. Then runs the MLS `Add`
    /// proposal + commit, producing the `Welcome`, and prepares the in-band key delivery.
    ///
    /// The commit advances the epoch, so the joiner is entitled to everything the album's
    /// fixed [`HistoryPolicy`] grants at the new ceiling, and never to more by whoever added it.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, from_epoch = self.ceiling))]
    pub fn add_member(
        &mut self,
        key_package: &SignedKeyPackage,
        role: MemberRole,
        directories: &VerifiedDirectories,
    ) -> Result<AddOutcome> {
        let add = identity::verify_key_package(key_package, &self.identity.provider, directories)?;
        let user = add.who.user_id;
        let mut roles = self.context.roles.clone();
        if user == self.context.owner || *roles.entry(user).or_insert(role) != role {
            return Err(OpenMlsAuthorityError::NotEntitled(format!(
                "account {user} already has another role in this album"
            )));
        }
        self.add(CommitPlan {
            adds: vec![add],
            roles: Some(roles),
            ..CommitPlan::default()
        })
    }

    /// **Add** another device of an account that is already in the album. A writer does this for
    /// its own account and the owner for any. A reader's device asks with
    /// [`propose_own_change`](Self::propose_own_change).
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, from_epoch = self.ceiling))]
    pub fn add_device(
        &mut self,
        key_package: &SignedKeyPackage,
        directories: &VerifiedDirectories,
    ) -> Result<AddOutcome> {
        let add = identity::verify_key_package(key_package, &self.identity.provider, directories)?;
        self.add(CommitPlan {
            adds: vec![add],
            ..CommitPlan::default()
        })
    }

    /// The one add ceremony: commit `plan`, merge, and prepare what the joiner needs.
    fn add(&mut self, plan: CommitPlan) -> Result<AddOutcome> {
        self.ensure_not_tombstoned()?;
        let prior_ceiling = self.ceiling;
        let messages = self.stage(plan)?;
        let welcome = messages.welcome.ok_or_else(|| {
            OpenMlsAuthorityError::Commit("an adding commit made no Welcome".into())
        })?;
        let new_version = self.merge_staged()?;

        // Key delivery for the fresh epoch: the AMK broadcast (read, all members), the write-tier
        // private half (write, the writers set — includes the joiner today), and the joiner's
        // history batch (read-only prior epochs it is entitled to).
        let mut key_delivery = self.deliver_epoch(new_version)?;
        key_delivery.push(self.build_history_bundle(new_version)?);

        tracing::info!(
            album_id = %self.album_id,
            from_epoch = prior_ceiling, to_epoch = new_version.0,
            "OpenMLS member added"
        );
        Ok(AddOutcome {
            commit: messages.commit,
            welcome,
            key_delivery,
        })
    }

    // ── Ceremony 3: remove member / remove device ────────────────────────────

    /// **Remove** a device from the album by its leaf index and re-key: the MLS `Remove` +
    /// `Commit` advances to a fresh epoch whose new AMK and write-tier key the removed device does
    /// not hold, so it cannot read or write future epochs. The removed device cannot even process
    /// the commit (it is evicted). Prepares the fresh AMK's [`AlbumKeyDistribution`] for the
    /// remaining members (SSoT: MLS § Remove user).
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, from_epoch = self.ceiling, leaf = leaf.u32()))]
    pub fn remove_member(&mut self, leaf: LeafNodeIndex) -> Result<RemoveOutcome> {
        self.remove_leaves(&[leaf])
    }

    /// The one remove ceremony, over **one or more** leaves in a single `Remove` + `Commit`.
    ///
    /// A per-device removal passes one leaf; a [per-user block](Self::block_user) passes all of
    /// that user's leaves, which is what the design's "MLS `Remove` proposal + `Commit` removing
    /// **all** Charlie's devices" means — one commit, therefore exactly **one** epoch bump, not
    /// one per device. Both spellings share this body so there is a single re-key path to reason
    /// about.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, from_epoch = self.ceiling, leaves = leaves.len()))]
    fn remove_leaves(&mut self, leaves: &[LeafNodeIndex]) -> Result<RemoveOutcome> {
        self.ensure_not_tombstoned()?;
        let messages = self.stage(CommitPlan {
            removals: leaves.to_vec(),
            roles: self.roles_without(leaves)?,
            ..CommitPlan::default()
        })?;
        let new_version = self.merge_staged()?;
        let key_delivery = self.deliver_epoch(new_version)?;
        tracing::info!(album_id = %self.album_id, to_epoch = new_version.0, removed = leaves.len(), "OpenMLS member removed + re-keyed");
        Ok(RemoveOutcome {
            commit: messages.commit,
            key_delivery,
        })
    }

    /// The role map once `leaves` are gone, when that changes it: the owner who removes an
    /// account's last device takes its role too. Nobody else changes a role.
    fn roles_without(&self, leaves: &[LeafNodeIndex]) -> Result<Option<Roles>> {
        if self.identity.user_id != self.context.owner {
            return Ok(None);
        }
        let mut roles = self.context.roles.clone();
        for leaf in leaves {
            let user = self.device_at(*leaf)?.user_id;
            if self
                .leaf_indices_of_user(user)
                .iter()
                .all(|l| leaves.contains(l))
            {
                roles.remove(&user);
            }
        }
        Ok((roles != self.context.roles).then_some(roles))
    }

    /// Give an account of the album another role, which only the owner may. It opens an epoch, so
    /// an account that stops writing never holds the next write key.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, %user_id, ?role))]
    pub fn set_role(&mut self, user_id: Uuid, role: MemberRole) -> Result<RemoveOutcome> {
        let mut roles = self.context.roles.clone();
        match roles.get_mut(&user_id) {
            Some(held) => *held = role,
            None => {
                return Err(OpenMlsAuthorityError::NotEntitled(format!(
                    "account {user_id} has no role in this album to change"
                )));
            }
        }
        self.rotate(CommitPlan {
            roles: Some(roles),
            ..CommitPlan::default()
        })
    }

    // ── Proposals: a reader's change to its own devices ───────────────────────

    /// Ask for a change to this account's own devices, for a member who may write to commit. The
    /// result goes to every member ([`receive_proposal`](Self::receive_proposal)). Until the next
    /// commit this device sends nothing else, because MLS sends no message over an open proposal.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id))]
    pub fn propose_own_change(
        &mut self,
        change: OwnChange<'_>,
        directories: &VerifiedDirectories,
    ) -> Result<SignedHandshake> {
        self.ensure_not_tombstoned()?;
        self.atomically(|group| group.try_propose(change, directories))
    }

    fn try_propose(
        &mut self,
        change: OwnChange<'_>,
        directories: &VerifiedDirectories,
    ) -> Result<SignedHandshake> {
        let failed =
            |e: &dyn std::fmt::Debug| OpenMlsAuthorityError::Commit(format!("propose: {e:?}"));
        let me = self.identity.user_id;
        let own_only = |user: Uuid| {
            (user == me).then_some(()).ok_or_else(|| {
                OpenMlsAuthorityError::NotEntitled(format!(
                    "a proposal of account {me} changes the devices of account {user}"
                ))
            })
        };
        let provider = &self.identity.provider;
        let signer = &self.identity.mls_signer;
        let (message, leaves) = match change {
            OwnChange::Add(key_package) => {
                let add = identity::verify_key_package(key_package, provider, directories)?;
                own_only(add.who.user_id)?;
                let (message, _) = self
                    .group
                    .propose_add_member(provider, signer, &add.key_package)
                    .map_err(|e| failed(&e))?;
                (message, LeafSignatures::from([add.leaf_sig]))
            }
            OwnChange::Remove(device_id) => {
                let leaf = self.leaf_index_of_device(device_id).ok_or_else(|| {
                    OpenMlsAuthorityError::NotEntitled(format!("device {device_id} has no leaf"))
                })?;
                own_only(self.device_at(leaf)?.user_id)?;
                let (message, _) = self
                    .group
                    .propose_remove_member(provider, signer, leaf)
                    .map_err(|e| failed(&e))?;
                (message, LeafSignatures::default())
            }
            OwnChange::Refresh => {
                let (message, reference) = self
                    .group
                    .propose_self_update(provider, signer, LeafNodeParameters::default())
                    .map_err(|e| failed(&e))?;
                let queued = self
                    .group
                    .pending_proposals()
                    .find(|queued| queued.proposal_reference_ref() == &reference)
                    .and_then(|queued| accept::proposed_leaf(queued.proposal()))
                    .ok_or_else(|| {
                        OpenMlsAuthorityError::Commit("the update proposes no leaf".into())
                    })?;
                (message, [self.identity.sign_leaf(queued)?].into())
            }
        };
        self.proposed_leaves.extend(leaves.clone().into_entries());
        SignedHandshake::new(&message, leaves)
    }

    /// Commit the proposals this member holds. Any member who may write can, for a proposal
    /// changes only its author's own devices and was judged when it arrived.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, from_epoch = self.ceiling))]
    pub fn commit_proposals(&mut self) -> Result<ProposalsOutcome> {
        self.ensure_not_tombstoned()?;
        let messages = self.stage(CommitPlan {
            proposals: true,
            ..CommitPlan::default()
        })?;
        let version = self.merge_staged()?;
        let mut key_delivery = self.deliver_epoch(version)?;
        if messages.welcome.is_some() {
            key_delivery.push(self.build_history_bundle(version)?);
        }
        Ok(ProposalsOutcome {
            commit: messages.commit,
            welcome: messages.welcome,
            key_delivery,
        })
    }

    /// The leaf index of the member whose credential names `device_id`, or `None`.
    /// Convenience for driving a [`remove_member`](Self::remove_member) by device rather than by
    /// raw leaf index.
    pub fn leaf_index_of_device(&self, device_id: Uuid) -> Option<LeafNodeIndex> {
        self.group.members().find_map(|m| {
            (LeafIdentity::of(&m.credential).ok()?.device_id == device_id).then_some(m.index)
        })
    }

    /// Every leaf index whose credential names `user_id` — a user's **whole device set** in
    /// this album, which is the unit a per-user block removes. Sorted, so the removal is
    /// deterministic; empty when the user is not a member.
    ///
    /// Every leaf in the tree passed `verify_leaf` on its way in, so the names are the devices'.
    pub fn leaf_indices_of_user(&self, user_id: Uuid) -> Vec<LeafNodeIndex> {
        let mut leaves: Vec<LeafNodeIndex> = self
            .group
            .members()
            .filter_map(|m| {
                (LeafIdentity::of(&m.credential).ok()?.user_id == user_id).then_some(m.index)
            })
            .collect();
        leaves.sort_by_key(LeafNodeIndex::u32);
        leaves
    }

    // ── Ceremony 3b: per-user block (moderation) ─────────────────────────────

    /// **Block a user** from this album: remove *all* of their devices in one MLS
    /// `Remove` + `Commit` and bump the AMK epoch, so the blocked user loses read access to every
    /// future epoch and their write-tier capability is rotated out from under them.
    ///
    /// This is the crypto half of the [moderation doc's per-user block]; the server-visible half
    /// (revoking the blocker's `album_share` rows) is enforced independently, so a block is
    /// complete only when both have run. Per the design, prior epochs' keys the blocked user
    /// already holds are **not** clawed back — assets they could already read stay readable, which
    /// is the same removal semantics as any [`remove_member`](Self::remove_member).
    ///
    /// Blocking a user who is not a member is a **no-op**, not an error: it reports
    /// [`BlockOutcome::already_absent`] with the unchanged epoch and no commit. That makes the
    /// ceremony idempotent, which matters because the server-side block row is itself idempotent
    /// and a retry must not burn an epoch (and a spurious epoch bump would strand every honest
    /// concurrent uploader in the pending window for nothing).
    ///
    /// Refuses to block the **local** user: a device cannot evict itself from its own group, and
    /// silently succeeding would leave the caller believing a block took effect.
    ///
    /// [moderation doc's per-user block]: https://docs/design/moderation/#blocklists
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, from_epoch = self.ceiling, blocked = %user_id))]
    pub fn block_user(&mut self, user_id: Uuid) -> Result<BlockOutcome> {
        self.ensure_not_tombstoned()?;
        if user_id == self.identity.user_id() {
            return Err(OpenMlsAuthorityError::BlockSelf(user_id));
        }

        let leaves = self.leaf_indices_of_user(user_id);
        if leaves.is_empty() {
            tracing::info!(
                album_id = %self.album_id,
                blocked = %user_id,
                "per-user block: not a member of this album; no MLS Remove, no epoch bump"
            );
            return Ok(BlockOutcome {
                user_id,
                removed_leaves: Vec::new(),
                amk_version: AmkVersion(self.ceiling),
                removal: None,
            });
        }

        let removed_leaves: Vec<u32> = leaves.iter().map(LeafNodeIndex::u32).collect();
        let removal = self.remove_leaves(&leaves)?;
        let amk_version = AmkVersion(self.ceiling);
        tracing::info!(
            album_id = %self.album_id,
            blocked = %user_id,
            devices = removed_leaves.len(),
            to_epoch = amk_version.0,
            "per-user block: every device removed in one commit; AMK epoch bumped and write-tier \
             key rotated"
        );
        Ok(BlockOutcome {
            user_id,
            removed_leaves,
            amk_version,
            removal: Some(removal),
        })
    }

    // ── Ceremony 4: self-update / scheduled rotation ─────────────────────────

    /// Advance to a fresh epoch via a self-update commit (the scheduled-rotation ceremony): the
    /// RFC 9420 ratchet moves forward (new epoch secrets ⇒ new AMK + write-tier key), the ceiling
    /// bumps by one. `amk_present` records whether this epoch's AMK is locally delivered — `true`
    /// in the committer's own view. Returns the new `amk_version`.
    ///
    /// This is the single-member rotation. For the multi-member rotation that also broadcasts
    /// the fresh AMK to the other members, use [`rotate_epoch`](Self::rotate_epoch).
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, amk_present))]
    pub fn advance_epoch(&mut self, amk_present: bool) -> Result<AmkVersion> {
        self.ensure_not_tombstoned()?;
        self.stage(CommitPlan::default())?;
        let version = self.merge_staged()?;
        if !amk_present {
            self.amk_held.remove(&version.0);
        }
        tracing::info!(album_id = %self.album_id, epoch = version.0, "OpenMLS epoch advanced");
        Ok(version)
    }

    /// Scheduled rotation as a ceremony: [`advance_epoch(true)`](Self::advance_epoch) plus the
    /// commit and the fresh epoch's [`AlbumKeyDistribution`] for the other members.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id))]
    pub fn rotate_epoch(&mut self) -> Result<RemoveOutcome> {
        self.rotate(CommitPlan::default())
    }

    /// Open the next epoch of a group this device is the only member of, so that nothing has to be
    /// delivered. `user_id` is the account the device belongs to now: a library gets its account id
    /// from the server after it founded its first album, and its leaf and the album's owner follow
    /// here. `creates` are the ones the closed epoch admitted.
    ///
    /// # Errors
    ///
    /// [`OpenMlsAuthorityError::NotEntitled`] when the group has another member. The epoch and the
    /// account stay as they were on every error.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, %user_id))]
    pub fn advance_alone(
        &mut self,
        user_id: Uuid,
        creates: &AdmittedCreates,
    ) -> Result<AmkVersion> {
        self.ensure_not_tombstoned()?;
        if self.member_count() != 1 {
            return Err(OpenMlsAuthorityError::NotEntitled(
                "the group has other members, who need the commit".into(),
            ));
        }
        self.admissions.record(creates.iter());
        let from = std::mem::replace(&mut self.identity.user_id, user_id);
        let rebind = from != user_id;
        let plan = CommitPlan {
            rebind,
            fresh_signer: rebind,
            ..CommitPlan::default()
        };
        if let Err(error) = self.stage(plan) {
            self.identity.user_id = from;
            return Err(error);
        }
        let version = self.merge_staged()?;
        tracing::info!(album_id = %self.album_id, epoch = version.0, rebind, "OpenMLS epoch advanced by the only member");
        Ok(version)
    }

    /// Commit a `plan` that adds nobody, and prepare the new epoch's keys for the members.
    fn rotate(&mut self, plan: CommitPlan) -> Result<RemoveOutcome> {
        self.ensure_not_tombstoned()?;
        let messages = self.stage(plan)?;
        let version = self.merge_staged()?;
        let key_delivery = self.deliver_epoch(version)?;
        Ok(RemoveOutcome {
            commit: messages.commit,
            key_delivery,
        })
    }

    // ── Concurrent-commit resolution (two members commit against one epoch) ───
    //
    // These are the OpenMLS convergence primitives: a member *stages* a self-update commit
    // without merging it, then either merges it (its commit won the delivery-service ordering) or
    // discards it and processes the winning peer's commit (it lost, and rebases). This is how two
    // parallel commits against the same epoch converge with no group split. The full partition /
    // reconciliation ceremony (`ReconcileOutcome`, tombstone-fork) lives in `resilience`/`upgrade`.

    /// Stage a self-update commit **without merging** it, returning the commit for the other
    /// members. Mints (and stashes) the prospective epoch's write-tier keypair; the group holds
    /// the pending commit until [`merge_pending`](Self::merge_pending) (won) or
    /// [`discard_pending_and_process`](Self::discard_pending_and_process) (lost — the stashed
    /// keypair is dropped with the commit).
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, epoch = self.ceiling))]
    pub fn stage_self_update(&mut self) -> Result<SignedHandshake> {
        self.ensure_not_tombstoned()?;
        Ok(self.stage(CommitPlan::default())?.commit)
    }

    /// Merge this member's own staged pending commit — the "my commit won" path. Advances the
    /// epoch, holds the fresh AMK, and installs the write-tier keypair minted at staging.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id))]
    pub fn merge_pending(&mut self) -> Result<AmkVersion> {
        self.merge_staged()
    }

    /// Discard this member's own staged pending commit and process the winning peer's commit
    /// instead — the "my commit lost, rebase" path. Leaves this member converged on the peer's
    /// epoch with no divergence; the write-tier keypair minted at staging is dropped (its epoch
    /// never existed on the chain).
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id))]
    pub fn discard_pending_and_process(
        &mut self,
        winning_commit: &SignedHandshake,
        directories: &VerifiedDirectories,
    ) -> Result<AmkVersion> {
        self.discard_staged()?;
        self.process_commit(winning_commit, directories)
    }

    // ── Receive side: process a peer's commit / key delivery ─────────────────

    /// Process a peer's commit (add / remove / self-update) delivered over the group channel:
    /// judge it and merge it, advancing this member's view to the new epoch. The album context it
    /// puts in place attests the epoch's write-tier **public** key, so `verify_asset` can check
    /// the epoch's manifests at once; the AMK and the write-tier **private** half are both
    /// **pending** until their [`AlbumKeyDistribution`] / [`WriteTierDistribution`] deliveries
    /// arrive via [`process_key_delivery`](Self::process_key_delivery). Returns the new
    /// `amk_version`.
    ///
    /// Everything about the commit is judged before it is merged ([accept]): what its committer
    /// may do, the epoch it attests, and every leaf it brings, against `directories`. A refused
    /// commit changes nothing and may be presented again.
    ///
    /// # Errors
    ///
    /// [`OpenMlsAuthorityError::Evicted`] when the commit removed this device: it is merged, and
    /// the group is over for it. Any other error is a refusal.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, from_epoch = self.ceiling))]
    pub fn process_commit(
        &mut self,
        handshake: &SignedHandshake,
        directories: &VerifiedDirectories,
    ) -> Result<AmkVersion> {
        match self.accept_commit(handshake, directories, Expected::Ordinary)? {
            Accepted::Epoch(version, _) => Ok(version),
            Accepted::Evicted => Err(OpenMlsAuthorityError::Evicted),
        }
    }

    // ── Ceremony 4 (join side): adopt a Welcome ──────────────────────────────

    /// Join an album as a new member by processing a `Welcome`. Adopts the group, learns the
    /// album's **current epoch as its monotonic ceiling from the commit chain** (never the
    /// server), derives + holds the current epoch's AMK, then applies the committer's
    /// `history_messages` (the [`AlbumHistoryBundle`] and the current epoch's keys) to populate the
    /// prior epochs its [`HistoryPolicy`] entitles it to.
    ///
    /// Every leaf in the group, the joiner's own included, is verified against `directories` before
    /// the group is adopted, and one that fails refuses the Welcome.
    ///
    /// The owner, the roles, the history policy and the epoch's write-tier public key all come
    /// from the album context the group agrees on, and nothing of the sort from the invite. The
    /// member who signed the Welcome must be one who may commit.
    #[tracing::instrument(skip_all, fields(ciphersuite = PINNED_CIPHERSUITE_ID))]
    pub fn join_via_welcome(
        identity: MlsDeviceIdentity,
        welcome: &SignedHandshake,
        history_messages: Vec<MlsMessageIn>,
        directories: &VerifiedDirectories,
    ) -> Result<Self> {
        // `into_welcome` is `test-utils`-gated upstream; `extract` (the public body accessor) is not.
        let MlsMessageBodyIn::Welcome(message) = welcome.message()?.extract() else {
            return Err(OpenMlsAuthorityError::Welcome(
                "message is not a Welcome".into(),
            ));
        };
        let join_config = MlsGroupJoinConfig::builder()
            .use_ratchet_tree_extension(true)
            .build();
        let staged =
            StagedWelcome::new_from_welcome(&identity.provider, &join_config, message, None)
                .map_err(|e| OpenMlsAuthorityError::Welcome(format!("{e:?}")))?;
        let inviter = staged.welcome_sender_index();
        let group = staged
            .into_group(&identity.provider)
            .map_err(|e| OpenMlsAuthorityError::Welcome(format!("into_group: {e:?}")))?;

        let album_id = uuid_from_group_id(group.group_id())?;
        for (index, leaf) in group.treesync().full_leaves() {
            identity::verify_leaf(leaf, &welcome.leaves, directories).inspect_err(|error| {
                tracing::warn!(%album_id, leaf = index.u32(), %error, "welcome refused: a member's leaf does not verify");
            })?;
        }
        let context = AlbumContext::of(group.extensions())?;
        let opened_by = group
            .member(inviter)
            .ok_or_else(|| OpenMlsAuthorityError::Welcome("its signer has no leaf".into()))
            .and_then(LeafIdentity::of)?;
        let mut authority = Self {
            album_id,
            identity,
            group,
            context: context.clone(),
            epochs: BTreeMap::new(),
            amk_held: BTreeSet::new(),
            ceiling: 0,
            opened_by,
            joined: None,
            admissions: Admissions::default(),
            staged: None,
            leaf_sigs: LeafSignatures::default(),
            proposed_leaves: LeafSignatures::default(),
            upgraded_from: None,
            tombstoned: None,
            quiescence: None,
            pending_writes: Vec::new(),
            completed_intents: BTreeSet::new(),
            rekey_pending: None,
        };
        authority.judge_welcome()?;
        authority.keep_leaf_signatures(welcome.leaves.clone())?;
        // The joiner is a full member at the current epoch: derive + hold its AMK, and take the
        // ceiling from the group. It cannot sign until the epoch's `WriteTierDistribution` arrives.
        let current = authority.enter_epoch(context, opened_by, None, true)?;
        authority.joined = Some(Joined {
            epoch: current.0,
            invited_by: opened_by,
        });
        tracing::info!(album_id = %album_id, epoch = current.0, "OpenMLS joined via Welcome");

        for message in history_messages {
            authority.process_key_delivery(message)?;
        }
        Ok(authority)
    }

    /// Judge the group a Welcome puts this device in: the inviter may commit, every leaf belongs
    /// to an account with a role, and the context is of the group's own epoch.
    fn judge_welcome(&self) -> Result<()> {
        let inviter = self.opened_by;
        if !self.context.can_write(inviter.user_id) {
            return Err(OpenMlsAuthorityError::NotEntitled(format!(
                "account {} may not write, so it may not invite",
                inviter.user_id
            )));
        }
        for member in self.group.members() {
            let user = LeafIdentity::of(&member.credential)?.user_id;
            if !self.context.is_member(user) {
                return Err(OpenMlsAuthorityError::NotEntitled(format!(
                    "account {user} has a leaf and no role"
                )));
            }
        }
        if self.context.amk_version != self.current_version()? {
            return Err(OpenMlsAuthorityError::Context(
                "the album context is of another epoch than the group".into(),
            ));
        }
        Ok(())
    }

    /// Come back into an album whose re-key replaced this device's leaf: join by the Welcome as a
    /// new member, and carry over what this device held as the old one. That is every AMK, whatever
    /// the album's history policy gives a newcomer, the creates of the epochs it saw closed, and
    /// the writes it had queued. `identity` is the one whose KeyPackage the re-key used.
    ///
    /// # Errors
    ///
    /// As [`join_via_welcome`](Self::join_via_welcome), and
    /// [`OpenMlsAuthorityError::KeyDivergence`] when the album's history is not the one this
    /// device was in. `self` is left as it was.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, from_epoch = self.ceiling))]
    pub fn rejoin_via_welcome(
        &self,
        identity: MlsDeviceIdentity,
        welcome: &SignedHandshake,
        history_messages: Vec<MlsMessageIn>,
        directories: &VerifiedDirectories,
    ) -> Result<Self> {
        let mut joined = Self::join_via_welcome(identity, welcome, history_messages, directories)?;
        if joined.album_id != self.album_id {
            return Err(OpenMlsAuthorityError::Welcome(format!(
                "it is of album {}",
                joined.album_id
            )));
        }
        for (version, held) in &self.epochs {
            // The history came with the Welcome and is what the group commits to.
            let state = joined
                .epochs
                .get_mut(version)
                .filter(|state| {
                    state.write_tier_pub == held.write_tier_pub
                        && state.amk_commitment == held.amk_commitment
                })
                .ok_or(OpenMlsAuthorityError::KeyDivergence(*version))?;
            state.amk = state.amk.or(held.amk);
            if self.amk_held.contains(version) {
                joined.amk_held.insert(*version);
            }
            if let Some(creates) = self.admissions.creates_of(*version) {
                joined.admissions.learn(*version, creates.clone());
            }
        }
        joined
            .admissions
            .learn(self.ceiling, self.admissions.open().clone());
        joined.upgraded_from.clone_from(&self.upgraded_from);
        joined.pending_writes.clone_from(&self.pending_writes);
        joined.completed_intents.clone_from(&self.completed_intents);
        tracing::info!(album_id = %joined.album_id, epoch = joined.ceiling, "OpenMLS rejoined after a re-key");
        Ok(joined)
    }

    // ── Write-path guard ─────────────────────────────────────────────────────

    /// Refuse a write-producing ceremony on a [tombstoned](Self::is_tombstoned) (frozen) album. The
    /// album has been upgraded; all new activity belongs on the fork. Reads are never gated here —
    /// only commit-producing entry points call this, so `verify_asset` stays byte-for-byte untouched.
    fn ensure_not_tombstoned(&self) -> Result<()> {
        match self.tombstoned {
            Some(intent_id) => Err(OpenMlsAuthorityError::Tombstoned(intent_id)),
            None => Ok(()),
        }
    }

    // ── Epoch ingestion + derivation ─────────────────────────────────────────

    /// The `amk_version` of the group's current epoch: the MLS epoch plus one.
    fn current_version(&self) -> Result<u32> {
        self.group
            .epoch()
            .as_u64()
            .checked_add(1)
            .and_then(|version| u32::try_from(version).ok())
            .ok_or_else(|| {
                OpenMlsAuthorityError::Export("mls epoch overflows u32 amk_version".into())
            })
    }

    /// The `amk_version` the next commit opens.
    fn next_version(&self) -> Result<u32> {
        self.current_version()?.checked_add(1).ok_or_else(|| {
            OpenMlsAuthorityError::Export("mls epoch overflows u32 amk_version".into())
        })
    }

    /// Record the group's *current* epoch: export its AMK from the live MLS epoch secrets, take
    /// its public write key from `context` and the private one when this member `minted` it, and
    /// raise the ceiling. `opened_by` made the commit. `amk_present` marks whether the AMK
    /// content key is held locally (the pending window seam). The proposals of the epoch before are gone with it.
    fn enter_epoch(
        &mut self,
        context: AlbumContext,
        opened_by: LeafIdentity,
        minted: Option<HybridSigningKey>,
        amk_present: bool,
    ) -> Result<AmkVersion> {
        let version = self.current_version()?;
        let amk = self.export_current_amk()?;
        self.epochs.insert(
            version,
            EpochState {
                write_tier_pub: context.write_tier_pub.clone(),
                write_tier_priv: minted,
                amk: Some(amk),
                amk_commitment: history::amk_commitment(self.album_id, version, &amk),
            },
        );
        if amk_present {
            self.amk_held.insert(version);
        }
        self.ceiling = self.ceiling.max(version);
        self.context = context;
        self.opened_by = opened_by;
        self.proposed_leaves = LeafSignatures::default();
        Ok(AmkVersion(version))
    }

    /// The commitment to the album's past once the current epoch is closed too, with `closing`.
    fn history_after(&self, closing: EpochClosing) -> Result<HistoryHeads> {
        let current = self.epochs.get(&self.ceiling).ok_or_else(|| {
            OpenMlsAuthorityError::Context(format!("no state for epoch {}", self.ceiling))
        })?;
        Ok(self.context.history.extended(
            self.album_id,
            &PastEpoch {
                version: self.ceiling,
                write_tier_pub: &current.write_tier_pub,
                amk_commitment: current.amk_commitment,
                closing,
            },
        ))
    }

    /// Export the AMK content key for the group's **current** epoch from the RFC 9420 exporter.
    /// Deterministic for a fixed epoch; the album id is the exporter context so two albums never
    /// collide at the same epoch.
    pub fn export_current_amk(&self) -> Result<[u8; AMK_LEN]> {
        let secret = self
            .group
            .export_secret(
                self.identity.provider.crypto(),
                Label::MlsAmk.as_str(),
                self.album_id.as_bytes(),
                AMK_LEN,
            )
            .map_err(|e| OpenMlsAuthorityError::Export(format!("{e:?}")))?;
        let bytes = secret.as_slice();
        bytes
            .try_into()
            .map_err(|_| OpenMlsAuthorityError::AmkLength(bytes.len()))
    }

    // ── Accessors ────────────────────────────────────────────────────────────

    /// This device's MLS participation identity.
    pub fn identity(&self) -> &MlsDeviceIdentity {
        &self.identity
    }

    /// The album's fixed history policy.
    pub fn history_policy(&self) -> HistoryPolicy {
        self.context.history_policy
    }

    /// The account that owns the album.
    pub fn owner(&self) -> Uuid {
        self.context.owner
    }

    /// What `user_id` may do here, or `None` for the owner, who may do everything, and for an
    /// account that is not in the album.
    pub fn role_of(&self, user_id: Uuid) -> Option<MemberRole> {
        self.context.roles.get(&user_id).copied()
    }

    /// The number of members currently in the group.
    pub fn member_count(&self) -> usize {
        self.group.members().count()
    }

    /// The epoch's **writer set**: the leaves of the owner and of every account that may write.
    pub fn writers(&self) -> Vec<LeafNodeIndex> {
        self.group
            .members()
            .filter(|m| {
                LeafIdentity::of(&m.credential).is_ok_and(|who| self.context.can_write(who.user_id))
            })
            .map(|m| m.index)
            .collect()
    }

    /// The cached AMK content key for `epoch`, or `None` if this member does not hold it.
    pub fn amk(&self, epoch: AmkVersion) -> Option<[u8; AMK_LEN]> {
        self.epochs.get(&epoch.0).and_then(|e| e.amk)
    }

    /// Mark an epoch's AMK content key as locally delivered — mirrors
    /// [`ReferenceAuthority::mark_amk_present`](super::ReferenceAuthority::mark_amk_present).
    pub fn mark_amk_present(&mut self, epoch: AmkVersion) {
        if self.epochs.contains_key(&epoch.0) {
            self.amk_held.insert(epoch.0);
        }
    }

    /// The write-tier **signing** key for `epoch` — the private half a writer signs manifests
    /// with. `None` unless this member minted the key (committer) or received the epoch's
    /// [`WriteTierDistribution`]: signing capability is **never derivable from group state** —
    /// no distribution, no sign-capable handle. Also `None` for a read-only prior epoch delivered
    /// through a join-time history bundle.
    pub fn write_tier_signing_key(&self, epoch: AmkVersion) -> Option<&HybridSigningKey> {
        self.epochs
            .get(&epoch.0)
            .and_then(|e| e.write_tier_priv.as_ref())
    }

    /// The current (ceiling) epoch's write-tier signing key — the one new writes are signed under.
    ///
    /// Panics if this member holds no signing capability for the current epoch (its
    /// [`WriteTierDistribution`] has not arrived) — committer-side convenience; a receive-side
    /// caller must use [`write_tier_signing_key`](Self::write_tier_signing_key) and treat `None`
    /// as "cannot write yet" (pending, analogous to `has_amk`).
    pub fn current_write_tier(&self) -> &HybridSigningKey {
        self.epochs
            .get(&self.ceiling)
            .and_then(|e| e.write_tier_priv.as_ref())
            .expect("current epoch write-tier distribution not yet received: no signing capability")
    }

    /// The live MLS group epoch (`u64`). `amk_version` is always this plus one.
    pub fn mls_epoch(&self) -> u64 {
        self.group.epoch().as_u64()
    }

    /// The ciphersuite the group is actually running — asserted `== PINNED_CIPHERSUITE` in tests.
    pub fn ciphersuite(&self) -> Ciphersuite {
        self.group.ciphersuite()
    }

    // ── Durable persistence (export / import) ────────────────────────────────

    /// Export the full durable group state to a self-contained byte blob: the OpenMLS storage
    /// keyspace (ratchet tree, epoch secrets, queued proposals, the leaf signer, key-package
    /// bundles) plus Capsule's epoch ledger and which device this is. The device's own key is not in
    /// it: it belongs to the keystore or to a hardware element. Round-trips through
    /// [`import_state`](Self::import_state). *Where* the blob is stored (a `library.sqlite` row, a
    /// file) is the caller's lifecycle concern.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id, epoch = self.ceiling))]
    pub fn export_state(&self) -> Result<Vec<u8>> {
        let epochs = self
            .epochs
            .iter()
            .map(|(version, state)| PersistedEpoch {
                version: *version,
                write_tier_priv_seed64: state
                    .write_tier_priv
                    .as_ref()
                    .map(|k| serde_bytes::ByteBuf::from(k.to_seed_bytes().to_vec())),
                write_tier_pub: state.write_tier_pub.clone(),
                amk: state.amk,
                amk_commitment: state.amk_commitment,
                held: self.amk_held.contains(version),
            })
            .collect();
        let persisted = PersistedState {
            version: GROUP_STATE_VERSION,
            album_id: self.album_id,
            user_id: self.identity.user_id,
            device_id: self.identity.device_id,
            // Only the *public* MLS signer key is persisted here; the keypair itself lives in the
            // OpenMLS storage blob (it was `store`d on create/join), so it round-trips there and is
            // read back with `SignatureKeyPair::read` on import (the `private()` accessor is
            // `test-utils`-gated upstream, so we never touch the private bytes directly).
            mls_signer_public: serde_bytes::ByteBuf::from(
                self.identity.mls_signer.public().to_vec(),
            ),
            group_id: serde_bytes::ByteBuf::from(self.group.group_id().to_vec()),
            leaf_sigs: self.leaf_sigs.clone(),
            proposed_leaves: self.proposed_leaves.clone(),
            storage_blob: serde_bytes::ByteBuf::from(self.identity.provider.export_bytes()?),
            epochs,
            ceiling: self.ceiling,
            opened_by: self.opened_by,
            joined: self.joined,
            admissions: self.admissions.clone(),
            upgraded_from: self.upgraded_from.clone(),
            tombstoned: self.tombstoned,
            quiescence: self.quiescence.clone(),
            pending_writes: self
                .pending_writes
                .iter()
                .map(|w| serde_bytes::ByteBuf::from(w.clone()))
                .collect(),
            completed_intents: self.completed_intents.iter().copied().collect(),
            rekey_pending: self.rekey_pending.clone(),
        };
        crate::cbor::to_canonical_vec(&persisted)
            .map_err(|e| OpenMlsAuthorityError::Persist(format!("encode: {e}")))
    }

    /// Reconstruct an authority from an [`export_state`](Self::export_state) blob, for the device
    /// whose key `dsk` is.
    #[tracing::instrument(skip_all)]
    pub fn import_state(bytes: &[u8], dsk: Arc<dyn Signer>) -> Result<Self> {
        let decode =
            |e: crate::cbor::CanonicalError| OpenMlsAuthorityError::Persist(format!("decode: {e}"));
        // Read on its own: another version's fields need not be this one's.
        let StateVersion { version } = crate::cbor::from_slice(bytes).map_err(decode)?;
        if version != GROUP_STATE_VERSION {
            return Err(OpenMlsAuthorityError::StateVersion(version));
        }
        let persisted: PersistedState = crate::cbor::from_slice(bytes).map_err(decode)?;

        let provider = CapsuleMlsProvider::import_bytes(&persisted.storage_blob)?;
        // Recover the MLS leaf signer from the storage keyspace by its public key.
        let mls_signer = SignatureKeyPair::read(
            <CapsuleMlsProvider as OpenMlsProvider>::storage(&provider),
            &persisted.mls_signer_public,
            PINNED_CIPHERSUITE.signature_algorithm(),
        )
        .ok_or_else(|| OpenMlsAuthorityError::Persist("mls signer not found in storage".into()))?;
        let identity = MlsDeviceIdentity {
            user_id: persisted.user_id,
            device_id: persisted.device_id,
            dsk,
            mls_signer,
            provider,
        };
        let group = MlsGroup::load(
            <CapsuleMlsProvider as OpenMlsProvider>::storage(&identity.provider),
            &GroupId::from_slice(&persisted.group_id),
        )
        .map_err(|e| OpenMlsAuthorityError::Persist(format!("group load: {e:?}")))?
        .ok_or_else(|| OpenMlsAuthorityError::Persist("group not found in storage".into()))?;

        let context = AlbumContext::of(group.extensions())?;

        let mut epochs = BTreeMap::new();
        let mut amk_held = BTreeSet::new();
        for pe in persisted.epochs {
            if pe.held {
                amk_held.insert(pe.version);
            }
            let write_tier_priv = pe
                .write_tier_priv_seed64
                .map(|s| {
                    Ok::<_, OpenMlsAuthorityError>(HybridSigningKey::from_seed64(&*seed64(&s)?))
                })
                .transpose()?;
            epochs.insert(
                pe.version,
                EpochState {
                    write_tier_pub: pe.write_tier_pub,
                    write_tier_priv,
                    amk: pe.amk,
                    amk_commitment: pe.amk_commitment,
                },
            );
        }
        Ok(Self {
            album_id: persisted.album_id,
            identity,
            group,
            context,
            epochs,
            amk_held,
            ceiling: persisted.ceiling,
            opened_by: persisted.opened_by,
            joined: persisted.joined,
            admissions: persisted.admissions,
            staged: None,
            leaf_sigs: persisted.leaf_sigs,
            proposed_leaves: persisted.proposed_leaves,
            upgraded_from: persisted.upgraded_from,
            tombstoned: persisted.tombstoned,
            quiescence: persisted.quiescence,
            pending_writes: persisted
                .pending_writes
                .into_iter()
                .map(serde_bytes::ByteBuf::into_vec)
                .collect(),
            completed_intents: persisted.completed_intents.into_iter().collect(),
            rekey_pending: persisted.rekey_pending,
        })
    }
}

/// Convert a persisted seed byte string back into a fixed 64-byte seed pair.
fn seed64(bytes: &[u8]) -> Result<Zeroizing<[u8; WRITE_TIER_SEED_LEN]>> {
    bytes
        .try_into()
        .map(Zeroizing::new)
        .map_err(|_| OpenMlsAuthorityError::Persist("persisted seed is not 64 bytes".into()))
}

/// One epoch's ledger row in a [`PersistedState`].
#[derive(Serialize, Deserialize)]
struct PersistedEpoch {
    version: u32,
    write_tier_priv_seed64: Option<serde_bytes::ByteBuf>,
    write_tier_pub: HybridVerifyingKey,
    amk: Option<[u8; AMK_LEN]>,
    amk_commitment: Hash32,
    held: bool,
}

/// The one field every version of a [`PersistedState`] has.
#[derive(Deserialize)]
struct StateVersion {
    version: u16,
}

/// The durable state blob for an [`OpenMlsAuthority`].
#[derive(Serialize, Deserialize)]
struct PersistedState {
    version: u16,
    album_id: Uuid,
    user_id: Uuid,
    device_id: Uuid,
    mls_signer_public: serde_bytes::ByteBuf,
    group_id: serde_bytes::ByteBuf,
    leaf_sigs: LeafSignatures,
    proposed_leaves: LeafSignatures,
    storage_blob: serde_bytes::ByteBuf,
    epochs: Vec<PersistedEpoch>,
    ceiling: u32,
    opened_by: LeafIdentity,
    joined: Option<Joined>,
    admissions: Admissions,
    // ── Upgrade ceremony state ───────────────────────────────────────────────
    upgraded_from: Option<UpgradeLineage>,
    tombstoned: Option<Uuid>,
    quiescence: Option<Quiescence>,
    pending_writes: Vec<serde_bytes::ByteBuf>,
    completed_intents: Vec<Uuid>,
    rekey_pending: Option<RekeyState>,
}

/// Recover an album [`Uuid`] from an MLS [`GroupId`] set to the album id's 16 bytes.
fn uuid_from_group_id(group_id: &GroupId) -> Result<Uuid> {
    let bytes: [u8; 16] = group_id
        .as_slice()
        .try_into()
        .map_err(|_| OpenMlsAuthorityError::Welcome("group id is not a 16-byte album id".into()))?;
    Ok(Uuid::from_bytes(bytes))
}

/// A short human label for an unexpected processed-message content, for error diagnostics.
fn describe_content(content: &ProcessedMessageContent) -> &'static str {
    match content {
        ProcessedMessageContent::ApplicationMessage(_) => "application message",
        ProcessedMessageContent::ProposalMessage(_) => "proposal",
        ProcessedMessageContent::ExternalJoinProposalMessage(_) => "external-join proposal",
        ProcessedMessageContent::StagedCommitMessage(_) => "commit",
        ProcessedMessageContent::OwnPendingCommit => "own pending commit",
        ProcessedMessageContent::OwnPrivateMessage => "own private message",
    }
}

/// Turn an incoming MLS message into a [`ProtocolMessage`](openmls::prelude::ProtocolMessage) (a
/// commit or application message) or a typed error. Uses OpenMLS's public
/// `try_into_protocol_message` (the `into_protocol_message` convenience is `test-utils`-gated
/// upstream).
fn protocol_message(message: MlsMessageIn) -> Result<openmls::prelude::ProtocolMessage> {
    message.try_into_protocol_message().map_err(|e| {
        OpenMlsAuthorityError::UnexpectedMessage(format!("not a protocol message: {e:?}"))
    })
}

impl AlbumAuthority for OpenMlsAuthority {
    fn album_id(&self) -> Uuid {
        self.album_id
    }

    fn epoch_ceiling(&self) -> AmkVersion {
        AmkVersion(self.ceiling)
    }

    fn write_tier_pubkey(&self, epoch: AmkVersion) -> Option<HybridVerifyingKey> {
        self.epochs.get(&epoch.0).map(|e| e.write_tier_pub.clone())
    }

    fn admission(&self, epoch: AmkVersion, asset_id: &Uuid, create_hash: &Hash32) -> Admission {
        self.admissions
            .judge(self.ceiling, epoch.0, asset_id, create_hash)
    }

    fn has_amk(&self, epoch: AmkVersion) -> bool {
        self.amk_held.contains(&epoch.0)
    }

    fn admin_chain_verifies(&self) -> bool {
        // The live group *is* the admin-signed commit chain: OpenMLS validated every commit as it
        // was processed, so a group we hold is trusted iff it is the pinned suite, still active
        // (not evicted), and has attested at least the genesis epoch with a consistent ceiling.
        self.group.ciphersuite() == PINNED_CIPHERSUITE
            && self.group.is_active()
            && self.ceiling >= 1
            && self.ceiling == self.epochs.keys().copied().max().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests;
