//! What the files that describe the system are read as.

use super::*;

#[test]
fn a_value_is_read_without_its_quotes() {
    let toolbox = "engine=\"podman-5.7\"\nname=\"fedora-toolbox-45\"\nid=\"1\"\n";
    assert_eq!(value(toolbox, "name"), "fedora-toolbox-45");
    assert_eq!(
        value("NAME=Arch\nPRETTY_NAME='Arch Linux'", "PRETTY_NAME"),
        "Arch Linux"
    );
    assert_eq!(value("", "name"), "");
}
