//! All of a Capsule client's local state, over the stateless `capsule-core`.
//!
//! This crate owns what `capsule-core` may not: the SQLite index ([`db`]), the on-disk library
//! and its lock ([`library`]), the [`Workspace`](lifecycle::Workspace) and its persistence
//! ([`lifecycle`]), import scanning and execution ([`import`]), sidecar and album-store file I/O,
//! backup file I/O, the decoder of the system ([`decoder`]), file-path EXIF reading ([`exif`]), offline place names ([`places`]), the desktop TPM signers ([`signers`]), the
//! record that rebinds a hardware-held device signing key on reopen ([`account`]) and
//! the system clock and random source core's identifiers are minted from ([`ambient`]).
//! Every cryptographic, codec and planning decision stays in `capsule-core`; the code here reads
//! and writes the bytes those decisions are made over. See [`capsule_core`] for the stateless
//! core's rule.

pub mod account;
pub mod album_store;
pub mod ambient;
mod at_once;
mod bounded;
pub mod db;
pub mod decoder;
pub mod exif;
pub mod export;
pub mod file_metadata;
pub mod import;
pub mod library;
pub mod lifecycle;
pub mod places;
pub mod progress;
pub mod sidecar_io;
pub mod signers;
mod stacks;
pub mod utils;

#[cfg(test)]
mod test_heap;
#[cfg(test)]
mod test_warnings;
