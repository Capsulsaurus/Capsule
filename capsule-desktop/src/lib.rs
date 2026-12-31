//! The Linux app: a local library, on GTK 4 and libadwaita.
//!
//! - [`library`]: what a folder is, and how a library in it is made, unlocked or refused;
//! - [`link`]: how an open library gets an account on a server;
//! - [`browse`]: the photos by date, album or search, the culling pass over them, and which is the
//!   current one;
//! - [`keys`]: the keys of that pass;
//! - [`details`]: what there is to say of one photo, beside its picture;
//! - [`import`]: what an import is asked for, its dry run, and how far it is;
//! - [`pictures`]: their pixels, decoded ahead of the user on other threads, in a bounded cache;
//! - [`play`]: a video, copied for the system's player so that its original stays as it is;
//! - [`zoom`]: how large the single view draws one;
//! - [`remember`]: a library that this computer opens without its passphrase;
//! - [`strings`]: what the app says, from the catalogs, in the user's language;
//! - `window`: the screens, only with the `gtk` feature.
//!
//! All but the last draw nothing, so they are built and tested where GTK is not installed. What an app
//! does with an open library is in `capsule-app`, which the CLI shares. The rules are in
//! [Clients — The Linux App](https://docs/design/clients/#the-linux-app).

pub mod browse;
pub mod details;
pub mod import;
pub mod keys;
pub mod library;
pub mod link;
pub mod pictures;
pub mod play;
pub mod remember;
pub mod strings;
#[cfg(feature = "gtk")]
pub mod window;
pub mod zoom;
