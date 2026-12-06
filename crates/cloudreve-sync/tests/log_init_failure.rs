//! File logging must not prevent the sync service from starting.
use cloudreve_sync::{LogConfig, logging};

#[test]
fn unusable_log_directory_falls_back_to_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("logs");
    std::fs::write(&blocked, b"not a directory").unwrap();
    let guard = logging::init_logging(LogConfig {
        log_dir: blocked,
        file_prefix: "test".into(),
        retention_days: 7,
        log_to_file: true,
        log_level: "info".into(),
    })
    .expect("sync should start even if log files are unavailable");
    assert!(!logging::is_file_logging_enabled());
    drop(guard);
}
