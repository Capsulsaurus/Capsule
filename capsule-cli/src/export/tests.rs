use capsule_library::export::Event;

use super::*;

#[test]
fn json_progress_is_one_event_per_line_and_plain_progress_is_sparse() {
    let planned = Event::Planned {
        job: Uuid::nil(),
        files: 2,
        parts: 1,
        bytes: 2048,
    };
    let finished = Event::EntryFinished {
        path: "a.jpg",
        failure: None,
    };
    let json = Reporter::new(true);
    let line = json.line(&planned).unwrap();
    assert!(!line.contains('\n'));
    let event: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        (&event["event"], &event["files"]),
        (&"planned".into(), &2.into())
    );
    let plain = Reporter::new(false);
    let line = plain.line(&planned).unwrap();
    assert_eq!(line, "Exporting 2 files, about 2 KiB");
    assert_eq!(plain.line(&Event::Bytes { written: 900 }), None);
    assert_eq!(plain.line(&finished), None);
    let shown = plain.shown.as_ref().unwrap().progress().snapshot().unwrap();
    assert_eq!(
        shown.done,
        Amount {
            files: 1,
            bytes: 900
        }
    );
    assert_eq!(shown.total.unwrap().files, 2);
}

/// The first Ctrl-C asks the run to stop and the second does not wait for it.
#[tokio::test]
async fn the_second_interrupt_ends_an_export_that_did_not_stop() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let stop = AtomicBool::new(false);
    let mut heard = 0;
    interrupted_twice(&stop, || {
        heard += 1;
        assert_eq!(stop.load(Ordering::Relaxed), heard == 2, "set by the first");
        async { Ok(()) }
    })
    .await;
    assert_eq!(heard, 2);

    let job = Uuid::nil();
    let failure = cut_off(&job, Path::new("/library"));
    assert_eq!(failure.kind.exit_status(), 8);
    assert!(failure.message.contains(&format!("export resume {job}")));
}
