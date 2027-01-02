//! What a client written in Rust does with a local library, without a screen.
//!
//! The CLI, its TUI and the Linux app answer to one behaviour, so it is written once, here:
//!
//! - [`open`]: unlock a library, without harm to what a newer version of Capsule wrote;
//! - [`remember`]: let the computer's key store open it;
//! - [`recent`]: the libraries that were opened before, to open one again;
//! - [`catalogue`]: what is in it, in the order a screen lists it, read a page at a time;
//! - [`preview`]: which stored picture stands for a photo, and its pixels;
//! - [`cull`]: flag a selection and sweep the rejects, in one call, as `capsule cull` does;
//! - [`import_report`]: what an import did, or what its dry run says that it would do;
//! - [`logging`]: the log of a run, in a file of its own;
//! - [`pass`]: the pass from picture to picture, as a value;
//! - [`edit_folder`]: photos sent to a folder for another program, and what is collected from there;
//! - [`sent`]: what of a library may have left this device;
//! - [`docs`]: where the documentation of this version is;
//! - [`session`]: the one owner of an open library, writing in order on a thread of its own, while
//!   an import or an edit folder is at work too.
//!
//! Nothing here draws, prints or parses an argument. What is said to a person is the client's.
//! The rules are in [Organization — Culling](https://docs/design/organization/#culling).

pub mod catalogue;
pub mod cull;
pub mod docs;
pub mod edit_folder;
pub mod import_report;
pub mod logging;
pub mod open;
pub mod pass;
pub mod preview;
pub mod recent;
pub mod remember;
pub mod sent;
pub mod session;

#[cfg(test)]
mod testing;
