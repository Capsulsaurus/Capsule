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
    let mut json = Reporter::new(true);
    let line = json.line(&planned).unwrap();
    assert!(!line.contains('\n'));
    let event: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        (&event["event"], &event["files"]),
        (&"planned".into(), &2.into())
    );
    let mut plain = Reporter::new(false);
    let line = plain.line(&planned).unwrap();
    assert_eq!(line, "Exporting 2 files, about 2 KiB");
    assert_eq!(plain.line(&finished), None);
    plain.said = Instant::now().checked_sub(EVERY).unwrap();
    let line = plain.line(&finished).unwrap();
    assert_eq!(line, "2 of 2 files, 0 B written");
}
