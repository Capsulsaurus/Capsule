//! The one registry of what a hybrid signature can be over (SSoT: [Signature Coverage]).
//!
//! A key signs several kinds of object: a device key signs manifests, rosters, MLS leaves,
//! backups and peering hellos. Two kinds that happen to share an encoding would share
//! signatures too, and different fields are an accident that nothing enforces for the next
//! kind. So the kind is part of the message. Signing and verifying both take a [`SignedKind`],
//! which has no default and no constructor, and a call that leaves it out does not compile:
//!
//! ```compile_fail,E0061
//! let key = capsule_core::crypto::keys::HybridSigningKey::generate();
//! key.sign(b"the bytes of some object");
//! ```
//!
//! What both halves of the signature cover is [`message`](SignedKind::message):
//!
//! ```text
//! context || 0x00 || signed bytes
//! ```
//!
//! No context holds a zero byte, so the first one always ends the context and no two kinds can
//! produce the same message, whatever the signed bytes are. ML-DSA has a context parameter of its
//! own, which stays empty: Ed25519 and ECDSA have none, and one construction for both halves is
//! what makes them cover the same bytes.
//!
//! What a key or a hash is *derived* under is a [`Label`](super::label::Label).
//!
//! [Signature Coverage]: https://docs/design/core/crypto/signature-coverage/

/// Declares the enum with its `ALL` list and its contexts, so that a kind cannot be in one and
/// missing from the other.
macro_rules! signed_kinds {
    (
        $(#[$meta:meta])*
        pub enum SignedKind {
            $($(#[$doc:meta])* $variant:ident = $context:literal,)+
        }
    ) => {
        $(#[$meta])*
        pub enum SignedKind {
            $($(#[$doc])* $variant,)+
        }

        impl SignedKind {
            /// Every kind of object a hybrid key signs.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The context that opens the signed message.
            #[must_use]
            pub const fn context(self) -> &'static str {
                match self {
                    $(Self::$variant => $context,)+
                }
            }
        }
    };
}

signed_kinds! {
    /// A kind of object a hybrid key signs, with its context. The version in a context is that of
    /// what is signed for the kind: it moves when the choice or the order of the signed bytes
    /// does. A version field of the object itself is inside those bytes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum SignedKind {
        /// An asset manifest, by the sealing device and by the epoch's write key.
        AssetManifest = "capsule/asset-manifest/v1",
        /// A derivative manifest, by the generating device and by the epoch's write key.
        DerivativeManifest = "capsule/derivative-manifest/v1",
        /// An asset's metadata sidecar.
        Sidecar = "capsule/sidecar/v1",
        /// An album's label record.
        AlbumDoc = "capsule/album-doc/v1",
        /// A stack's label record.
        StackDoc = "capsule/stack-doc/v1",
        /// An album-group assertion, together with the album that carries it.
        GroupAssertion = "capsule/group-assertion/v1",
        /// A user's device directory.
        DeviceDirectory = "capsule/device-directory/v1",
        /// The proof that ends every session of an account, over the server's challenge.
        RevokeAll = "capsule/revoke-all/v1",
        /// The registration of an address at a server, by the identity key the account is
        /// anchored to.
        Registration = "capsule/registration/v1",
        /// The move of an account that holds nothing to the id of a library that began offline.
        AccountId = "capsule/account-id/v1",
        /// The replacement of an account's identity key, by its recovery key.
        IdentityRotation = "capsule/identity-rotation/v1",
        /// The replacement of an account's recovery key, by the one in force.
        RecoveryKeyChange = "capsule/recovery-key-change/v1",
        /// The end of an account, by its identity key.
        AccountRevocation = "capsule/account-revocation/v1",
        /// A store of the wrapped master key, or of one album's sealed keys.
        EscrowWrite = "capsule/escrow-write/v1",
        /// One step of a sponsorship, by the sponsor's identity key.
        SponsorshipRecord = "capsule/sponsorship-record/v1",
        /// A sponsored account's request to be released, by its new identity key and by the device
        /// that asks.
        ReleaseRequest = "capsule/release-request/v1",
        /// An album's roster of members.
        AlbumRoster = "capsule/album-roster/v1",
        /// A proposal to move an album to another protocol version or suite.
        UpgradeIntent = "capsule/upgrade-intent/v1",
        /// A whole MLS leaf node, by the device it names.
        LeafNode = "capsule/mls-leaf-node/v1",
        /// A whole MLS KeyPackage, by the device its leaf names.
        KeyPackage = "capsule/mls-key-package/v1",
        /// An album admin key's attestation of one epoch's write key.
        EpochAttestation = "capsule/epoch-attestation/v1",
        /// The admission of a create that came after its epoch closed, by an admitting device and
        /// by the current epoch's write key.
        LateCreateAdmission = "capsule/late-create-admission/v1",
        /// The manifest of a backup artifact.
        BackupManifest = "capsule/backup-manifest/v1",
        /// A peering hello's proof of its device key, over the TLS exporter.
        PeeringHello = "capsule/peering-hello/v1",
        /// An origin's registration of an upload hand-off with the server.
        HandOffRegistration = "capsule/hand-off-registration/v1",
        /// A courier's start of a registered hand-off.
        HandOffStart = "capsule/hand-off-start/v1",
        /// An origin's withdrawal of a hand-off it registered.
        HandOffWithdrawal = "capsule/hand-off-withdrawal/v1",
        /// A share link's record, by the key made for that link alone.
        ShareRecord = "capsule/share-record/v1",
        /// A server's receipt for bytes it took custody of.
        CustodyReceipt = "capsule/custody-receipt/v1",
        /// A server's statement that it still stores what was asked about.
        StorageAttestation = "capsule/storage-attestation/v1",
        /// What an operator did to an account, as an entry of its moderation record.
        ModerationEntry = "capsule/moderation-entry/v1",
        /// The next attestation key of a server, by the key before it.
        AttestationKeySuccession = "capsule/attestation-key-succession/v1",
        /// An entry of a server's owner ledger.
        LedgerEntry = "capsule/ledger-entry/v1",
        /// A token a session is worked through, by the server's operational key.
        SessionToken = "capsule/session-token/v1",
        /// A capability a peer server pulls an album with.
        FederationCapability = "capsule/federation-capability/v1",
        /// A server's presentation of a capability on one request.
        FederationRequest = "capsule/federation-request/v1",
        /// A home server's hint that an album has news.
        FederationHint = "capsule/federation-hint/v1",
        /// A moderation report from one server to another.
        FederationReport = "capsule/federation-report/v1",
    }
}

impl SignedKind {
    /// The exact message both halves of a signature cover for `signed` bytes of this kind.
    #[must_use]
    pub fn message(self, signed: &[u8]) -> Vec<u8> {
        [self.context().as_bytes(), &[0], signed].concat()
    }
}

#[cfg(test)]
mod tests;
