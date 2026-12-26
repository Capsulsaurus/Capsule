//! Tests of the `capsule` binary's own code; the library's are beside its modules.

use tracing_subscriber::filter::LevelFilter;

use super::log_filter;

#[test]
fn a_release_build_logs_only_warnings_unless_it_is_asked() {
    let level = |asked, debug_build| log_filter(asked, debug_build).max_level_hint();
    assert_eq!(level(None, false), Some(LevelFilter::WARN));
    assert_eq!(level(None, true), Some(LevelFilter::DEBUG));
    assert_eq!(level(Some("info"), false), Some(LevelFilter::INFO));
    assert_eq!(level(Some("off"), true), Some(LevelFilter::OFF));
    // One that does not read is as good as none.
    assert_eq!(level(Some("capsule=loud"), false), Some(LevelFilter::WARN));
}
