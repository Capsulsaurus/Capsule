use super::*;

fn machine(dir: &Path) -> Machine {
    let state = State::at(dir.to_path_buf()).unwrap();
    Machine {
        run: RunDir::new(&state, state.path("runs/1")),
        state,
        record: Record {
            id: "1".to_owned(),
            seed: 7,
            draws: 0,
            guests: BTreeMap::from([("client-1".to_owned(), GuestRecord::default())]),
            image: "x".to_owned(),
        },
    }
}

#[test]
fn a_guest_that_the_run_does_not_have_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let machine = machine(dir.path());
    assert!(machine.guest("client-1").is_ok());
    assert_eq!(machine.guest("server-a").unwrap_err().reason, Reason::NotUp);
    assert_eq!(
        machine.guest("; reboot").unwrap_err().reason,
        Reason::Unknown
    );
}

#[test]
fn every_guest_is_let_go_whichever_step_of_a_snapshot_fails() {
    use std::cell::RefCell;
    let failure = |what: &str| Err(Failure::new(Reason::FaultFailed, what));
    for broken in ["", "hold 1", "body", "release 0", "release 1"] {
        let released = RefCell::new(Vec::new());
        let result = while_held(
            &[0, 1, 2],
            |guest| match broken {
                "hold 1" if *guest == 1 => failure(broken),
                _ => Ok(()),
            },
            || match broken {
                "body" => failure(broken),
                _ => Ok(()),
            },
            |guest| {
                released.borrow_mut().push(*guest);
                if broken == format!("release {guest}") {
                    failure(broken)
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(*released.borrow(), [0, 1, 2], "{broken}");
        let said = result.err().map(|failure| failure.message);
        assert_eq!(said.unwrap_or_default(), broken);
    }
}

#[test]
fn a_snapshots_name_is_never_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let machine = machine(dir.path());
    assert!(machine.snapshot_dir("before-push_2").is_ok());
    for name in ["", "..", "a/b", "a b", "/etc", "x\0y"] {
        assert_eq!(
            machine.snapshot_dir(name).unwrap_err().reason,
            Reason::Usage
        );
    }
}

#[test]
fn a_file_over_the_limit_is_refused_before_it_moves() {
    let dir = tempfile::tempdir().unwrap();
    let machine = machine(dir.path());
    let spec = Spec::named("client-1").unwrap();
    let error = machine
        .put(&spec, "x", &vec![0; FILE_LIMIT + 1], "644")
        .unwrap_err();
    assert_eq!(error.reason, Reason::TooLarge);
}

#[test]
fn each_decision_draws_its_own_chance_and_a_seed_repeats_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = machine(dir.path());
    let a = first.draw("power-cut").unwrap().next();
    let b = first.draw("power-cut").unwrap().next();
    assert_ne!(a, b);
    let mut again = machine(dir.path());
    assert_eq!(again.draw("power-cut").unwrap().next(), a);
    assert_eq!(again.draw("power-cut").unwrap().next(), b);
}

#[test]
fn a_namespace_that_shares_the_hosts_vsock_is_refused() {
    // The machine that runs the tests is not the container, so its namespace is the host's or has
    // no vsock at all. Either way no guest may start here.
    let mode = fs::read_to_string("/proc/sys/net/vsock/ns_mode").unwrap_or_default();
    assert_eq!(check_isolated().is_ok(), mode.trim() == "local");
    if mode.trim() != "local" {
        assert_eq!(check_isolated().unwrap_err().reason, Reason::HostUnfit);
    }
}
