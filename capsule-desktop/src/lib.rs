//! The Linux app: a local library, on GTK 4 and libadwaita.
//!
//! - [`library`]: what a folder is, and how a library in it is made, unlocked or refused;
//! - [`link`]: how an open library gets an account on a server;
//! - [`strings`]: what the app says, from the catalogs, in the user's language;
//! - `window`: the screens, only with the `gtk` feature.
//!
//! The first three draw nothing, so they are built and tested where GTK is not installed. What an app
//! does with an open library is in `capsule-app`, which the CLI shares. The rules are in
//! [Clients — The Linux App](https://docs/design/clients/#the-linux-app).

pub mod library;
pub mod link;
pub mod strings;
#[cfg(feature = "gtk")]
pub mod window;
