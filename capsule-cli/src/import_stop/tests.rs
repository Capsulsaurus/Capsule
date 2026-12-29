use std::cell::Cell;
use std::future::ready;

use super::*;

/// How a run ends that hears nothing but interrupts, and how often it said that it is stopping.
async fn interrupted(stopper: &ImportStopper) -> (Ended, usize) {
    let told = Cell::new(0);
    let ended = stopper.ended(|| ready(Ok(())), || told.set(told.get() + 1));
    let ended = ended.await;
    (ended, told.get())
}

#[tokio::test]
async fn the_first_interrupt_stops_the_run_and_the_second_the_process() {
    let stopper = ImportStopper::default();
    stopper.importing.store(true, Ordering::Relaxed);
    assert_eq!(interrupted(&stopper).await, (Ended::CutOff, 1));
    assert!(stopper.cancel.is_cancelled());
}

#[tokio::test]
async fn an_interrupt_after_the_import_ends_the_process() {
    let stopper = ImportStopper::default();
    stopper.importing.store(true, Ordering::Relaxed);
    stopper.end();
    assert_eq!(interrupted(&stopper).await, (Ended::Late, 0));
    assert!(!stopper.cancel.is_cancelled());
}
