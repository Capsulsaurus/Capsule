//! Which claimed sessions a finisher in **this process** is driving.
//!
//! A finalization claim lives in the session store and outlives whoever took it. When its
//! finisher ends without writing a terminal status — the store would not take the write — the
//! session stays claimed with nobody behind it. [`super::upkeep`] drives it again, and has to
//! tell it from a claim whose finisher is merely slow. One process serves a blob root and holds
//! its lock ([`crate::blob::RootLock`]), so this process's own finishers are all there are.
//!
//! Every finisher registers **before** it claims, and stays registered until it is done, so a
//! claimed session nobody is registered for has no finisher.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use crate::store::UploadId;

/// How many finishers are registered per session.
static DRIVEN: LazyLock<Mutex<BTreeMap<UploadId, usize>>> = LazyLock::new(Mutex::default);

fn driven() -> MutexGuard<'static, BTreeMap<UploadId, usize>> {
    DRIVEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One finisher's registration. Dropping it ends it, however the finisher ended.
#[derive(Debug)]
pub struct Driving(UploadId);

impl Drop for Driving {
    fn drop(&mut self) {
        let mut driven = driven();
        if let Some(count) = driven.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                driven.remove(&self.0);
            }
        }
    }
}

/// Register a finisher that is about to claim `upload`. The claim itself decides which of
/// several goes on.
pub fn register(upload: &UploadId) -> Driving {
    *driven().entry(upload.clone()).or_insert(0) += 1;
    Driving(upload.clone())
}

/// Register as the finisher of an already claimed `upload`, unless one is registered.
///
/// The claim must be read again **after** this succeeds: a finisher that was registered a
/// moment ago may have ended the session since the caller last looked.
pub fn take_over(upload: &UploadId) -> Option<Driving> {
    let mut driven = driven();
    if driven.contains_key(upload) {
        return None;
    }
    driven.insert(upload.clone(), 1);
    Some(Driving(upload.clone()))
}

#[cfg(test)]
mod tests;
