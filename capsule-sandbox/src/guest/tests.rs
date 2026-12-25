use super::*;

fn arguments_of(name: &str) -> Vec<String> {
    let files = Files {
        dir: PathBuf::from("/state/runs/1/guests/x"),
    };
    arguments(
        &Spec::named(name).unwrap(),
        &Boot {
            files: &files,
            images: Path::new("/state/images"),
            sockets: Path::new("/run/sandbox"),
            key: Path::new("/state/runs/1/key.pub"),
            clock: None,
        },
    )
}

/// Every option that names a device or a backend, for all machines.
fn every_option() -> Vec<String> {
    SPECS
        .iter()
        .flat_map(|spec| arguments_of(spec.name))
        .collect()
}

#[test]
fn all_machines_together_are_under_the_ceiling_and_one_more_is_not() {
    let mut machines: Vec<Spec> = SPECS.to_vec();
    assert!(check_ceiling(&machines).is_ok());
    machines.push(SPECS[5]);
    assert_eq!(
        check_ceiling(&machines).unwrap_err().reason,
        Reason::OverCeiling
    );
}

#[test]
fn no_guest_has_a_network_that_leads_out() {
    let options = every_option();
    for backend in options
        .iter()
        .filter(|option| option.contains("id=port") || option.contains("id=segment"))
    {
        if backend.starts_with("virtio-net") {
            continue;
        }
        assert!(
            backend.starts_with("stream,") && backend.contains("addr.type=unix"),
            "{backend}"
        );
    }
    let text = options.join(" ");
    for way_out in ["user,", "tap", "bridge,", "passt", "-nic", "hostfwd"] {
        assert!(!text.contains(way_out), "{way_out}");
    }
    assert!(arguments_of("client-1").contains(&"-nodefaults".to_owned()));
}

#[test]
fn no_host_directory_is_mounted_in_a_guest() {
    let text = every_option().join(" ");
    for share in [
        "9p",
        "virtiofs",
        "-virtfs",
        "fsdev",
        "vhost-user-fs",
        "usb",
        "vfio",
    ] {
        assert!(!text.contains(share), "{share}");
    }
}

#[test]
fn the_logged_disk_never_gets_a_merged_request() {
    let options = every_option();
    let logged = |option: &&String| option.contains("drive=data");
    assert!(options.iter().any(|option| logged(&option)));
    assert!(
        options
            .iter()
            .filter(logged)
            .all(|option| option.contains("request-merging=off"))
    );
}

#[test]
fn every_machine_has_its_own_numbers() {
    let mut cids: Vec<u32> = SPECS.iter().map(Spec::cid).collect();
    cids.dedup();
    assert_eq!(cids.len(), SPECS.len());
    let ports: Vec<usize> = SPECS[1..].iter().map(Spec::port).collect();
    assert_eq!(ports, [0, 1, 2, 3, 4]);
}

#[test]
fn an_unknown_guest_is_refused_with_the_names_there_are() {
    let error = Spec::named("server-c").unwrap_err();
    assert_eq!(error.reason, Reason::Unknown);
    assert!(error.message.contains("server-b"));
}
