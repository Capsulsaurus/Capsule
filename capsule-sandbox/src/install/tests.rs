use super::*;

#[test]
fn a_client_trusts_the_runs_authority_and_names_one_server() {
    let text = client_environment(&Spec::named("server-b").unwrap());
    assert!(text.contains("CAPSULE_ENDPOINT=https://server-b.sandbox\n"));
    assert!(text.contains("CAPSULE_CA_FILE=/etc/sandbox/tls/authority.crt\n"));
}

#[test]
fn a_server_has_no_client_and_a_client_no_server() {
    assert!(!programs(Role::Server).1.contains(&"capsule"));
    assert_eq!(programs(Role::Client).1, ["capsule"]);
}
