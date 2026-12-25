use super::*;

#[test]
fn a_typed_code_matches_however_it_is_spaced_and_nothing_else_does() {
    assert!(same_code("1234 5678 9012\n", "1234 5678 9012"));
    assert!(same_code("123456789012\r\n", "1234 5678 9012"));
    for typed in ["", "yes\n", "1234 5678 9013\n", "1234 5678\n"] {
        assert!(!same_code(typed, "1234 5678 9012"), "{typed:?}");
    }
}

/// What a script reads: one tagged object to a line.
#[test]
fn the_events_of_a_ceremony_are_pinned() {
    let device_id = Uuid::nil();
    let line = |event: &Event<'_>| serde_json::to_string(event).unwrap();
    assert_eq!(
        line(&Event::Code(&JoinCode {
            code: "c".into(),
            digits: "12345678".into()
        })),
        r#"{"event":"code","code":"c","digits":"12345678"}"#
    );
    assert_eq!(
        line(&Event::Compare(&Comparison {
            safety_code: "1234 5678 9012".into(),
            other_device: device_id
        })),
        r#"{"event":"compare","safety_code":"1234 5678 9012","other_device":"00000000-0000-0000-0000-000000000000"}"#
    );
    assert_eq!(
        line(&Event::Added(DeviceAdded {
            device_id,
            joined: true
        })),
        r#"{"event":"added","device_id":"00000000-0000-0000-0000-000000000000","joined":true}"#
    );
}

#[test]
fn a_listed_device_says_whether_it_is_this_one_or_gone() {
    let device = |this_device, removed_at: Option<&str>| ListedDevice {
        device_id: Uuid::nil(),
        this_device,
        added_at: "2026-01-01T00:00:00Z".into(),
        removed_at: removed_at.map(str::to_owned),
    };
    assert!(device_line(&device(true, None)).ends_with("this device"));
    assert!(device_line(&device(false, None)).ends_with("active"));
    assert!(device_line(&device(false, Some("then"))).ends_with("removed then"));
}
