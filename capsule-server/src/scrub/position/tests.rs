use super::{InMemoryScrubPositions, conformance};

#[tokio::test]
async fn the_memory_positions_conform() {
    conformance::the_last_saved_position_is_read_back(&InMemoryScrubPositions::default()).await;
}
