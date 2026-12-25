//! The test sandbox (development/sandbox): virtual machines in which the shipped binaries are used,
//! attacked and upgraded, and an oracle that judges what is left on their disks.
//!
//! ```text
//! cli       the verbs, the context file made from them, and the one document each prints
//! machine   a run: guests, disks, keys, power, clocks, snapshots   (guest, qmp, replay, process)
//! net disk  faults, all from outside the binaries under test
//! install   builds of a revision on a guest
//! corpus    the synthetic library
//! oracle    the verdict, from disks and captures alone
//! scenario  goals, faults and verdicts in order, from a seed        (drill: the same for upgrades)
//! state     what the tool made, and the journal
//! ```
//!
//! It depends on no `capsule-*` crate: the oracle would otherwise share the bugs it looks for
//! (rule O4). `mise run architecture-check` enforces it.

pub mod cli;
pub mod corpus;
pub mod disk;
pub mod error;
pub mod guest;
pub mod images;
pub mod install;
pub mod machine;
pub mod net;
pub mod oracle;
pub mod process;
pub mod qmp;
pub mod replay;
pub mod scenario;
pub mod seed;
pub mod state;
