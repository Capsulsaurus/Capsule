//! Search on the device: how text is compared, the query grammar, and how a query becomes the
//! predicate a smart album stores (SSoT: [Search]).
//!
//! Everything here is a pure function, so every client parses a query and matches an asset
//! alike. The index that finds candidates quickly is the library's; [`Predicate::matches`] is
//! what decides.
//!
//! [Search]: https://docs/design/search/
//! [`Predicate::matches`]: crate::sidecar::Predicate::matches

pub mod compile;
mod fold;
pub mod query;

pub use compile::{Compiled, Names, Resolution, compile};
pub use fold::fold;
pub use query::{
    Atom, Comparison, Diagnostic, DiagnosticKind, Expr, Feature, Period, Query, State,
};
