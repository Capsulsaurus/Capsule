use super::{Harness, run_all};
use crate::escrow::{EscrowStore, InMemoryEscrow};

/// The deterministic store.
#[derive(Debug, Default)]
struct MemoryHarness {
    escrows: InMemoryEscrow,
}

impl Harness for MemoryHarness {
    fn escrows(&self) -> &dyn EscrowStore {
        &self.escrows
    }
}

/// Declares one `#[tokio::test]` per conformance case, on a fresh store each.
macro_rules! conformance_cases {
    ($($case:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $case() {
                super::$case(&MemoryHarness::default()).await;
            }
        )+
    };
}

conformance_cases! {
    an_account_with_no_escrow_fetches_none,
    a_second_escrow_replaces_the_first_and_the_old_one_is_gone,
    an_escrow_over_a_slot_that_moved_on_is_refused,
    a_lost_escrow_comes_back_at_its_generation,
    a_waiting_escrow_takes_effect_at_its_instant,
    a_waiting_escrow_can_be_replaced_and_cancelled,
    escrows_do_not_leak_between_accounts,
    the_stored_instant_reads_back_at_microsecond_precision,
    an_account_with_no_album_keys_lists_none,
    album_keys_replace_per_album_and_list_in_album_order,
    album_keys_that_do_not_follow_the_slot_are_refused,
    album_keys_do_not_leak_and_leave_the_other_slots_alone,
    the_album_keys_instant_reads_back_at_microsecond_precision,
    album_keys_are_bounded_per_account,
}

/// The whole suite, in one pass on one store — the entry point the container case uses.
#[tokio::test]
async fn the_in_memory_store_conforms() {
    run_all(&MemoryHarness::default()).await;
}
