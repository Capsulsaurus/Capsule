//! The app uses the system's GTK 4 and libadwaita, which the licensing page asks for (rule L5): a
//! user can replace them, and Capsule ships neither.

/// A library that is linked dynamically is named in the binary by the file to load. One that is
/// linked statically is not.
#[test]
fn the_app_loads_gtk_and_libadwaita_from_the_system() {
    let app = std::fs::read(env!("CARGO_BIN_EXE_capsule-desktop")).unwrap();
    for library in [&b"\0libgtk-4.so.1\0"[..], b"\0libadwaita-1.so.0\0"] {
        let named = app.windows(library.len()).any(|bytes| bytes == library);
        assert!(named, "{} is not loaded", library.escape_ascii());
    }
}
