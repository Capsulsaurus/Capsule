//! The one registry of domain-separation labels (SSoT: [Cryptography — Key Derivation]).
//!
//! Two derivations meet when they feed one function the same key and the same label. A label is
//! therefore declared here and nowhere else: every function that derives takes a [`Label`], which
//! has no constructor, and a test compares every pair. The registry covers each place a fixed
//! string separates one use from another — the HKDF `info`, a KEM combiner's label, a TLS or MLS
//! exporter label, and the first field of a tagged hash. What separates one *signature* from
//! another is [`SignedKind`](super::signed_kind::SignedKind).
//!
//! [Cryptography — Key Derivation]: https://docs/design/cryptography/primitives/#key-derivation

/// Declares the enum with its `ALL` list and its bytes, so that a label cannot be in one and
/// missing from the other.
macro_rules! labels {
    (
        $(#[$meta:meta])*
        pub enum Label {
            $($(#[$doc:meta])* $variant:ident = $text:literal,)+
        }
    ) => {
        $(#[$meta])*
        pub enum Label {
            $($(#[$doc])* $variant,)+
        }

        impl Label {
            /// Every label in use.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The label as text.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }
        }
    };
}

labels! {
    /// What a derived value is for. The text ends in a version, so a derivation that changes its
    /// salt, input or output takes a new label rather than a new meaning for this one.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum Label {
        // HKDF-SHA512, under the Argon2id output of the recovery secret and salted with the user id.
        /// The seed of the account's recovery key.
        RecoveryAnchor = "recovery-anchor/v1",

        // HKDF-SHA512, under an album key.
        /// The AES key of an asset file, salted with `file_id || nonce_prefix`.
        AssetFile = "asset-file/v1",
        /// The AES key of an asset's metadata blob, salted with `blob_id || nonce`.
        MetadataBlob = "metadata-blob/v1",
        /// The key that wraps an adopted drop's file key, salted with `file_id || wrap_nonce`.
        AssetKeywrap = "asset-keywrap/v1",
        /// The AES key of an album's label record, salted with `album_id || nonce`.
        AlbumDoc = "album-doc/v1",
        /// The AES key of a stack's label record, salted with `stack_id || nonce`.
        StackDoc = "stack-doc/v1",
        /// The AES key of an album-group assertion, salted with `album_id || nonce`.
        GroupAssertion = "group-assertion/v1",

        // HKDF-SHA512, under a blob's content key and salted with the start of its header.
        /// The AES key of one blob.
        BlobAead = "blob-aead/v1",
        /// The commitment to the content key that a blob's header carries.
        BlobCommit = "blob-commit/v1",

        // HKDF-SHA512, under the account master key.
        /// The default album's id. An identifier and not a key.
        DefaultAlbumId = "default-album-id/v1",
        /// A tag that shows a recovery secret still opens its escrow, compared on the device.
        RecoveryVerify = "capsule-recovery-verify/v1",
        /// Seals the user identity key in the account file.
        SealAccountIdentity = "master-seal/account-identity/v1",
        /// Seals the user identity key kept beside the master-key escrow.
        SealIdentityEscrow = "master-seal/identity-escrow/v1",
        /// Seals a device's software signing seeds.
        SealDeviceSigning = "master-seal/device-signing/v1",
        /// Seals a device's software encryption seed.
        SealDeviceEncryption = "master-seal/device-encryption/v1",
        /// Seals the ML-DSA seed of a hardware-bound signer.
        SealDeviceSignerSeed = "master-seal/device-signer-seed/v1",
        /// Seals a device's album store.
        SealAlbumStore = "master-seal/album-store/v1",
        /// Seals one album's escrowed keys.
        SealAlbumEscrow = "master-seal/album-escrow/v1",
        /// Seals the private half of an upload link's Drop Key, salted with the link's opaque id.
        SealDropKey = "master-seal/drop-key/v1",

        // HKDF-SHA512, under a share link's secret and salted with its opaque id.
        /// The key that wraps a share link's scope.
        ShareScopeWrap = "share-scope-wrap/v2",
        /// The key that seals a share link's metadata record.
        ShareMetadata = "share-metadata/v2",

        // HKDF-SHA512, under the KEM secret of a guest drop.
        /// The key that wraps a drop's file key and name, salted with the hash of the link and the
        /// descriptor.
        DropKeyWrap = "drop-key-wrap/v1",

        // HKDF-SHA512, under the KEM secret of a device enrollment.
        /// The key that seals the account's keys for a new device, salted with the hash of what the
        /// two devices compared.
        EnrollmentKeyTransfer = "enrollment-key-transfer/v1",

        // HMAC-SHA-256, under an upload link's passphrase verifier.
        /// Opens the message of a guest's proof that it knows the passphrase.
        DropPassphraseProof = "capsule/drop-passphrase-proof/v1",

        // HKDF-SHA512, under a backup artifact's wrap key.
        /// Seals the artifact's ledger of album keys.
        BackupLedgerSeal = "backup-ledger-seal/v1",
        /// Authenticates the artifact's manifest.
        BackupManifestMac = "backup-manifest-mac/v1",

        // HKDF, under a software signer's seed and salted with the key's alias.
        /// The Ed25519 key of a device with no secure element.
        SoftwareSignerEd25519 = "capsule/software-signer/ed25519/v1",
        /// The P-256 signing key of the native software signers, which derive it themselves.
        SoftwareSignerP256 = "capsule/software-signer/p256/v1",
        /// The P-256 agreement key of the Swift software signer, which derives it itself.
        SoftwareKeyAgreementP256 = "capsule/software-key-agreement/p256/v1",

        // HKDF-SHA256, under a server's own secrets.
        /// Authenticates a sync cursor.
        ServerSyncCursorMac = "capsule/sync-cursor-mac/v1",
        /// The seed of the attestation key, where none is configured.
        ServerAttestationSeed = "capsule/attestation-seed/v1",
        /// The ML-DSA-65 seed of the operational key, from its Ed25519 seed.
        ServerOperationalMlDsa = "capsule/operational-key/ml-dsa-65/v1",
        /// The account secret key, where none is configured.
        ServerAccountKey = "capsule/account-secret-key/v1",
        /// Seals a stored TOTP secret.
        ServerTotpSeal = "capsule/account/totp-seal/v1",
        /// Hashes a presented sign-in address.
        ServerAddressHash = "capsule/account/address-hash/v1",
        /// Authenticates a sign-in device token.
        ServerDeviceToken = "capsule/account/device-token/v1",

        // The associated data of a password wrap, under Argon2id of the password.
        /// Wraps the account master key under the recovery secret, for the server to keep.
        PasswordWrapEscrow = "password-wrap/recovery-escrow/v1",
        /// Wraps the account master key under the library passphrase, in the account file.
        PasswordWrapLibrary = "password-wrap/library-passphrase/v1",
        /// Wraps a share link's sealed scope under the link's passphrase.
        PasswordWrapShare = "password-wrap/share-scope/v1",

        // KEM combiners.
        /// The X-Wing combiner. The draft fixes these six characters, which carry no version.
        XWing = r"\.//^\",
        /// The MLKEM768-P256 combiner. The draft fixes this text, which carries no version.
        Mlkem768P256 = "MLKEM768-P256",

        // Exporters.
        /// The TLS exporter value a peering hello proves possession of.
        PeeringBinding = "EXPORTER-capsule-peering-hybrid-v1",
        /// The TLS exporter secret that seals a peering sync artifact.
        PeeringArtifact = "EXPORTER-capsule-peering-artifact-v1",
        /// The MLS exporter secret that is an album group's content key.
        MlsAmk = "capsule amk v1",
        /// The MLS `EncryptWithLabel` label that seals an epoch's write key to a writer's leaf.
        MlsWriteTier = "capsule write-tier v1",

        // Tagged SHA-256.
        /// The set of records an epoch of an album admitted. An earlier build put creates alone in it,
        /// and its name stays so that a stored set still has its closing.
        EpochCreates = "capsule epoch creates v1",
        /// The chain over what every earlier epoch of an album admitted.
        ClosingHistory = "capsule closing history v1",
        /// The chain over the keys of every earlier epoch of an album.
        KeyHistory = "capsule key history v1",
        /// The commitment to an epoch's content key inside that chain.
        AmkCommitment = "capsule amk commitment v1",
        /// The safety code two devices show during enrollment.
        SafetyCode = "capsule/enrollment/safety-code/v1",
        /// The safety number two accounts compare.
        ContactNumber = "capsule/contact/safety-number/v1",
        /// The enrollee's commitment to its keys.
        KeyCommitment = "capsule/enrollment/key-commitment/v1",
        /// The rotating name a device advertises on the local network.
        PeerAdvert = "capsule-peer-advert-v2",
        /// The id that recognizes a reinstalled device.
        DeviceCohort = "capsule-device-cohort/v1",
        /// A Linux machine id before it enters a device cohort.
        MachineIdPrehash = "capsule-machine-id-prehash/v1",
        /// The id of an import source.
        ImportScope = "capsule-import-scope/v1",
    }
}

impl Label {
    /// Beginnings held for keys that do not exist yet: no label may have one
    /// (<https://docs/design/cryptography/keys/#owner-group-keys-ogks>).
    pub const RESERVED_PREFIXES: &'static [&'static str] =
        &["owner-group/", "capsule ogk", "master-seal/ogk"];

    /// The bytes a derivation is given.
    #[must_use]
    pub const fn as_bytes(self) -> &'static [u8] {
        self.as_str().as_bytes()
    }
}

#[cfg(test)]
mod tests;
