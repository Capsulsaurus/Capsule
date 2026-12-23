//! Which answers the server compresses (networking doc, Compression).
//!
//! [`crate::router`] mounts [`lists`] on two groups and nowhere else, so an operation is encoded
//! because it was put on the list and never because nobody thought about it. Each of the five is a
//! list or a feed in JSON: the sync feed, a pulled album's assets, an asset's receipts, the
//! account's upload sessions, and its sessions and device cohorts.
//!
//! Three other lists are left off on purpose, because an answer whose compressed length can be
//! watched must not hold a secret beside text somebody else chose:
//!
//! - the album key escrows are wrapped key material (C3);
//! - the drop inbox returns the filename a guest chose beside the key encapsulation of every drop;
//! - the activity log and the subscriptions are short, and repeat names other accounts and servers
//!   chose.
//!
//! A blob is octets that do not compress, and its range offsets name unencoded bytes (C2).

use kynos::middleware::compression::Compression;

/// The interceptor a group of listed operations mounts.
///
/// zstd before brotli before gzip, whichever the request accepts, and only for a body of 2 KiB or
/// more: below that the same packets are sent either way. Every answer it covers says
/// `Vary: Accept-Encoding`.
#[must_use]
pub fn lists() -> Compression {
    Compression::new()
}
