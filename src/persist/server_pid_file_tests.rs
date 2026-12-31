use super::*;

#[test]
fn server_pid_file_reads_the_live_process() {
    let _env = test_env("server-pid-live");
    ensure_session_dir();
    let claimed = ServerPidFile::claim();
    assert_eq!(ServerPidFile::read(), Some(std::process::id()));
    drop(claimed);
    assert_eq!(ServerPidFile::read(), None);
}

#[test]
fn server_pid_file_rejects_a_mismatched_start_marker() {
    let _env = test_env("server-pid-mismatch");
    ensure_session_dir();
    let claimed = ServerPidFile::claim();
    let path = session_dir().join("server.pid");
    fs::write(&path, format!("{} not-a-live-marker", std::process::id())).unwrap();
    assert_eq!(ServerPidFile::read(), None);
    drop(claimed);
}

#[test]
fn server_pid_file_without_a_start_marker_removes_any_old_claim() {
    let _env = test_env("server-pid-no-marker");
    ensure_session_dir();
    let path = session_dir().join("server.pid");
    for previous in [None, Some("123"), Some("123 old-marker")] {
        if let Some(previous) = previous {
            fs::write(&path, previous).unwrap();
        }
        let claimed = ServerPidFile::claim_with_marker(std::process::id(), None);
        assert!(!path.exists(), "an unidentified claim must not remain");
        assert_eq!(ServerPidFile::read(), None);
        drop(claimed);
    }
}
