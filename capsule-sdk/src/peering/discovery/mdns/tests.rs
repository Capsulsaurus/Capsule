use super::*;
use crate::peering::{new_boot_id, rotation_epoch};

fn advert(port: u16) -> OpaqueAdvertisement {
    OpaqueAdvertisement::for_epoch(&[7; 32], rotation_epoch(new_boot_id(), 0), port)
}

#[test]
fn a_record_says_the_opaque_name_and_nothing_of_the_machine() {
    let advert = advert(7420);
    let info = record(&advert, "0.0.0.0:7420".parse().unwrap()).unwrap();
    let name = advert.advertised_name();
    assert_eq!(info.get_fullname(), format!("{name}.{SERVICE_TYPE}"));
    assert_eq!(info.get_hostname(), format!("{name}.local."));
    assert!(info.get_properties().is_empty());
    assert!(info.is_addr_auto());
    let info = record(&advert, "192.168.1.7:7420".parse().unwrap()).unwrap();
    assert!(!info.is_addr_auto());
    assert_eq!(info.get_addresses().len(), 1);
}

#[test]
fn an_answer_is_a_peer_only_with_an_opaque_name_and_a_local_address() {
    let name = "0123456789abcdef0123456789abcdef";
    let full = format!("{name}.{SERVICE_TYPE}");
    let ips =
        |list: &[&str]| -> Vec<IpAddr> { list.iter().map(|ip| ip.parse().unwrap()).collect() };
    let of = |full: &str, port, list: &[&str]| peer(full, port, ips(list).into_iter());
    let found = of(&full, 7420, &["fd00::1", "8.8.8.8", "192.168.1.9"]).unwrap();
    assert_eq!(found.instance_name, name);
    assert_eq!(found.addr, "192.168.1.9:7420".parse().unwrap());
    assert_eq!(of(&full, 1, &["8.8.8.8", "100.64.0.1", "fe80::1"]), None);
    assert_eq!(of(&full, 0, &["192.168.1.9"]), None);
    // A name that is not one of ours could put anything on the terminal.
    for hostile in ["\u{1b}[2J", "Justin's phone", &name.to_uppercase()] {
        let full = format!("{hostile}.{SERVICE_TYPE}");
        assert_eq!(of(&full, 1, &["192.168.1.9"]), None, "{hostile:?}");
    }
}

/// Two responders on this machine, on a port of their own so that no real one hears them.
#[test]
fn one_device_finds_another_and_forgets_it_when_it_leaves() {
    let port = 20_000 + (new_boot_id() % 20_000) as u16;
    let start = || {
        let daemon = ServiceDaemon::new_with_port(port).unwrap();
        MdnsDiscovery::over(daemon, Duration::from_secs(2))
    };
    let (here, there) = (start(), start());
    let (first, second) = (advert(7001), advert(7001));
    let addr = "127.0.0.1:7001".parse().unwrap();
    there.advertise(&first, addr).unwrap();
    let found = here.browse().unwrap();
    let expected = |advert: &OpaqueAdvertisement| DiscoveredPeer {
        instance_name: advert.advertised_name().to_owned(),
        addr,
    };
    assert_eq!(found, [expected(&first)]);
    assert_eq!(there.browse().unwrap(), [], "a device does not find itself");

    there.advertise(&second, addr).unwrap();
    assert_eq!(
        here.browse().unwrap(),
        [expected(&second)],
        "the rotated name replaces the old"
    );
    drop(there);
    assert_eq!(here.browse().unwrap(), []);
}
