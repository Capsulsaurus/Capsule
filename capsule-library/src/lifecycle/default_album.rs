//! Where an import goes that the user files nowhere, on this device (owner: [Organization — The
//! Default Album]).
//!
//! The owner's choice is a pointer on their server. This device keeps the last one it read in
//! `.library/default-album`, so an import offline goes where the last one did. The file grants
//! nothing and losing it costs a sync: an album it names that this library does not hold is passed
//! over, and the album every device derives is the answer.
//!
//! [Organization — The Default Album]: https://docs/design/organization/#the-default-album

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

use capsule_core::import::default_album::DefaultAlbumContext;
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace};
use crate::utils::paths::write_durable;

/// The pointer's file, below the library's root.
const POINTER: &str = ".library/default-album";

impl Workspace {
    fn pointer_path(&self) -> PathBuf {
        self.root.join(POINTER)
    }

    /// The album the owner pointed their imports at, as this device last read it. `None` for an
    /// owner who never did, and for an album this library does not hold.
    #[must_use]
    pub fn chosen_default_album(&self) -> Option<Uuid> {
        let kept = match fs::read_to_string(self.pointer_path()) {
            Ok(kept) => kept,
            Err(error) if error.kind() == ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(%error, "the default album chosen was not read; the derived one stands");
                return None;
            }
        };
        let album = Uuid::parse_str(kept.trim()).ok();
        let held = album.filter(|album| self.has_album(album));
        if held.is_none() {
            tracing::debug!(?album, "the default album chosen is none of this library's");
        }
        held
    }

    /// Keep `album` as the one the owner pointed their imports at, by their server's word.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when it cannot be written.
    pub fn keep_chosen_default_album(&self, album: Option<Uuid>) -> Result<()> {
        let kept = album.map_or_else(String::new, |album| album.to_string());
        write_durable(&self.pointer_path(), kept.as_bytes())
            .map_err(|error| LifecycleError::Io(format!("keeping the default album: {error}")))?;
        tracing::debug!(?album, "the owner's default album is kept");
        Ok(())
    }

    /// `context` with what this library knows of the owner's albums: the one they chose, unless
    /// the context names one, and the one their devices derive.
    #[must_use]
    pub fn default_albums(&self, context: &DefaultAlbumContext) -> DefaultAlbumContext {
        let mut bound = context.with_derived(self.default_album_id());
        if bound.owner_default_album_id.is_none() {
            bound.owner_default_album_id = self.chosen_default_album();
        }
        bound
    }
}

#[cfg(test)]
mod tests;
