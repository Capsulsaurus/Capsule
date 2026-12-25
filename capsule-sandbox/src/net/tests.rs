use super::*;

fn spec(name: &str) -> Spec {
    Spec::named(name).unwrap()
}

#[test]
fn a_shape_is_put_on_both_directions_of_one_port() {
    let shape = Shape {
        delay_ms: 40,
        loss: 5,
        rate_kbit: 800,
        ..Shape::default()
    };
    let script = shape.script(&spec("client-1")).unwrap();
    let port = spec("client-1").port();
    let netem = "netem limit 10000 delay 40ms 0ms loss 5% rate 800kbit";
    assert!(script.contains(&format!("dev eth{port} root {netem}")));
    assert!(script.contains(&format!("dev up{port} root {netem}")));
}

#[test]
fn an_impossible_percentage_is_refused() {
    let shape = Shape {
        loss: 101,
        ..Shape::default()
    };
    assert_eq!(
        shape.script(&spec("client-1")).unwrap_err().reason,
        Reason::Usage
    );
}

#[test]
fn a_partition_names_both_directions_of_the_two_ports() {
    let script = partition(&spec("client-1"), &spec("server-a"));
    let (a, b) = (spec("client-1").port(), spec("server-a").port());
    assert!(script.contains(&format!("iifname eth{a} oifname eth{b} drop")));
    assert!(script.contains(&format!("iifname eth{b} oifname eth{a} drop")));
}
