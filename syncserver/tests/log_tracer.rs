//! Runs in its own process: the global subscriber and `log` logger can be set only once, so this
//! file has a single test.

use syncserver::logging::init_logging;
use tracing_log::log::{self, Level, LevelFilter};

/// Whether the global `log` logger takes a record at `level` from `target`.
fn enabled(level: Level, target: &str) -> bool {
    log::logger().enabled(&log::Metadata::builder().level(level).target(target).build())
}

#[test]
fn log_records_go_through_the_rust_log_filter() {
    let _guard = temp_env::with_var("RUST_LOG", Some("warn,noisy_crate=error"), || {
        init_logging(false)
    });

    // Capped at the filter's level, so `log` skips finer records before formatting them.
    assert_eq!(log::max_level(), LevelFilter::Warn);
    // The default `log` logger takes nothing.
    assert!(enabled(Level::Warn, "some_crate"));
    assert!(!enabled(Level::Info, "some_crate"));
    // Filtered by the record's own target.
    assert!(!enabled(Level::Warn, "noisy_crate::module"));
    assert!(enabled(Level::Error, "noisy_crate::module"));
}
