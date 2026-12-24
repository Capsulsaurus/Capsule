use super::conformance::{Harness, address, at, record, run_all};
use super::*;

#[derive(Debug, Default)]
struct MemoryHarness(InMemoryHandOffs);

impl Harness for MemoryHarness {
    fn hand_offs(&self) -> &dyn HandOffStore {
        &self.0
    }
}

#[tokio::test]
async fn the_in_memory_store_conforms() {
    run_all(&MemoryHarness::default()).await;
}

#[test]
fn every_state_reads_back_from_its_spelling() {
    for state in [
        HandOffState::Registered,
        HandOffState::Started,
        HandOffState::Completed,
        HandOffState::Forfeited,
        HandOffState::Withdrawn,
    ] {
        assert_eq!(HandOffState::parse(state.as_str()), Some(state));
    }
    assert_eq!(HandOffState::parse("paused"), None);
}

#[test]
fn an_open_hand_off_lapses_and_a_closed_one_does_not() {
    let registered = record("user", 1);
    assert_eq!(registered.lapses_at(), Some(at(10)));
    let started = registered.moved(HandOffState::Started, at(3));
    assert_eq!(started.lapses_at(), Some(at(8)));
    let completed = started.moved(HandOffState::Completed, at(4));
    assert_eq!(completed.lapses_at(), None);
    assert_eq!(completed.address, address("bundle"));
}
