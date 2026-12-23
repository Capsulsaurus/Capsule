//! What every [`ScrubPositions`] does.

use jiff::Timestamp;

use super::{DeepPosition, ScrubPositions};
use crate::blob::ContentAddress;

/// The position is absent until one is saved, and then the last one saved.
///
/// # Panics
///
/// When it is not, or the store cannot answer.
pub async fn the_last_saved_position_is_read_back(positions: &dyn ScrubPositions) {
    assert_eq!(positions.read().await.expect("read"), None);
    let at = |seconds| Timestamp::from_second(seconds).expect("an instant");
    let first = DeepPosition {
        after: Some(ContentAddress::parse(&"ab".repeat(32)).expect("an address")),
        round_started: at(1_000),
    };
    positions.save(first.clone()).await.expect("save");
    assert_eq!(positions.read().await.expect("read"), Some(first));
    let next = DeepPosition {
        after: None,
        round_started: at(2_000),
    };
    positions.save(next.clone()).await.expect("save again");
    assert_eq!(positions.read().await.expect("read"), Some(next));
}
