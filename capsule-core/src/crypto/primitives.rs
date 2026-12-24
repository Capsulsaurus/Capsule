//! The single source of truth, in code, for Capsule's cryptographic primitive set.
//!
//! Mirrors the inventory in [Cryptography — Primitives]. Every on-disk and on-wire
//! structure that depends on a primitive carries a [`SuiteId`] (`crypto_suite_id`), so two
//! structures encrypted under different suite versions can coexist without a flag day.
//! Retiring a primitive does not edit a row — it adds a new [`SuiteId`] variant.
//!
//! [Cryptography — Primitives]: https://docs/design/cryptography/primitives/

/// `crypto_suite_id` of the current primitive bundle (the [`SuiteId::V1`] inventory).
pub const CRYPTO_SUITE_ID: u16 = 0x0001;

/// The date-based wire `protocol_version` this build writes. Pinned per album at creation.
pub const PROTOCOL_VERSION: &str = "2026-05-31";

/// What a protocol date is to this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolDate {
    /// [`PROTOCOL_VERSION`] or an earlier date: what it promises, this build implements.
    Implemented,
    /// A later date. What a structure of it means is not known here.
    Newer(jiff::civil::Date),
    /// Not a `YYYY-MM-DD` date.
    Malformed,
}

impl ProtocolDate {
    /// Judge `date` against [`PROTOCOL_VERSION`].
    pub fn of(date: &str) -> Self {
        // The grammar first: the parser below also takes other spellings, and one date has one name.
        if !is_protocol_date(date) {
            return Self::Malformed;
        }
        match date.parse() {
            Ok(newer) if date > PROTOCOL_VERSION => Self::Newer(newer),
            Ok(_) => Self::Implemented,
            Err(_) => Self::Malformed,
        }
    }
}

/// Whether `date` is spelled `YYYY-MM-DD`, the only grammar a protocol date has. Two dates so
/// spelled order as their text does.
pub fn is_protocol_date(date: &str) -> bool {
    let b = date.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(at, byte)| match at {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// Identifies a complete bundle of cryptographic primitives.
///
/// A structure declaring a `crypto_suite_id` outside this closed set is rejected
/// (fail-closed), never best-effort-parsed under a guessed suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SuiteId {
    /// `0x0001`: SHA-256 · HKDF-SHA512 · Argon2id · AES-256-GCM(+STREAM) ·
    /// Ed25519+ML-DSA-65 · X-Wing · MLS X-Wing/SHA-256 suite (`0x004D`).
    V1,
}

impl SuiteId {
    /// The suite new writes use.
    pub const CURRENT: SuiteId = SuiteId::V1;

    /// Map a wire `crypto_suite_id` to its suite, or `None` if this build does not
    /// implement it (the caller then fails closed — see invariant 2).
    pub fn from_u16(id: u16) -> Option<Self> {
        match id {
            CRYPTO_SUITE_ID => Some(SuiteId::V1),
            _ => None,
        }
    }

    /// The wire `crypto_suite_id` for this suite.
    pub fn as_u16(self) -> u16 {
        match self {
            SuiteId::V1 => CRYPTO_SUITE_ID,
        }
    }

    /// SHA-256 digest length under this suite (content-hash / `hash` field length).
    pub fn hash_len(self) -> usize {
        match self {
            SuiteId::V1 => 32,
        }
    }
}

/// Device hardware tier, selecting Argon2id cost parameters at *wrap* time. The chosen
/// parameters are recorded in the wrapped blob, so unwrap works on any tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTier {
    /// ≤ 2 GiB total RAM (entry-level Android / embedded).
    LowRam,
    /// Default for phones and laptops.
    Normal,
    /// ≥ 8 GiB; used when wrapping new escrow blobs from a desktop.
    Desktop,
}

/// Argon2id cost parameters: memory in KiB, iteration count `t`, parallelism `p`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Argon2Params {
    /// Memory cost in KiB.
    pub mem_kib: u32,
    /// Iteration (time) cost `t`.
    pub t_cost: u32,
    /// Degree of parallelism `p`.
    pub p_cost: u32,
}

impl Argon2Params {
    /// The cheapest cost a password derivation accepts.
    pub const FLOOR: Self = Self {
        mem_kib: 128 * 1024,
        t_cost: 3,
        p_cost: 1,
    };

    /// The dearest cost a password derivation accepts: what an opener can be made to pay.
    pub const CEILING: Self = Self {
        mem_kib: 1024 * 1024,
        t_cost: 8,
        p_cost: 4,
    };

    /// Whether every parameter lies between [`FLOOR`](Self::FLOOR) and
    /// [`CEILING`](Self::CEILING).
    #[must_use]
    pub const fn within_bounds(self) -> bool {
        self.mem_kib >= Self::FLOOR.mem_kib
            && self.mem_kib <= Self::CEILING.mem_kib
            && self.t_cost >= Self::FLOOR.t_cost
            && self.t_cost <= Self::CEILING.t_cost
            && self.p_cost >= Self::FLOOR.p_cost
            && self.p_cost <= Self::CEILING.p_cost
    }
}

impl DeviceTier {
    /// Canonical Argon2id parameters for this tier (see the primitives doc's table).
    pub fn params(self) -> Argon2Params {
        match self {
            DeviceTier::LowRam => Argon2Params {
                mem_kib: 128 * 1024,
                t_cost: 3,
                p_cost: 1,
            },
            DeviceTier::Normal => Argon2Params {
                mem_kib: 256 * 1024,
                t_cost: 3,
                p_cost: 1,
            },
            DeviceTier::Desktop => Argon2Params {
                mem_kib: 512 * 1024,
                t_cost: 4,
                p_cost: 1,
            },
        }
    }
}

#[cfg(test)]
mod tests;
