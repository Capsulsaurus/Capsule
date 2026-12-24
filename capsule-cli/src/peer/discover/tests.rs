use super::*;

#[test]
fn the_report_lists_addresses_to_dial_and_dials_none() {
    let window = Duration::from_secs(3);
    let peer = |name: &str, addr: &str| DiscoveredPeer {
        instance_name: name.to_owned(),
        addr: addr.parse().unwrap(),
    };
    let found = vec![peer("ff", "192.168.1.9:7420"), peer("0a", "[fd00::1]:7421")];
    let report = DiscoverReport::new(window, found);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "service_type": "_capsule-peer._tcp.local.",
            "window_seconds": 3,
            "peers": [
                {"name": "0a", "address": "[fd00::1]:7421"},
                {"name": "ff", "address": "192.168.1.9:7420"},
            ],
        })
    );
    let lines = report.lines();
    assert_eq!(lines[1], "  [fd00::1]:7421  0a");
    assert!(lines[3].contains("Any device on this network can answer"));
    let nobody = DiscoverReport::new(window, Vec::new()).lines();
    assert!(nobody[0].starts_with("No device answered within 3 s"));
}
