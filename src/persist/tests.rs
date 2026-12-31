use super::*;
use std::os::unix::fs::PermissionsExt;

/// A CLI in a pane/module targets the injected socket (its own server), not
/// the home-derived default — so `luvus …` inside a dev pane reaches the dev
/// server, and a module action opening a pane hits the right instance.
#[test]
fn cli_socket_path_prefers_the_injected_socket() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let saved = std::env::var_os("LUVUS_SOCKET_PATH");

    std::env::set_var("LUVUS_SOCKET_PATH", "/tmp/injected-luvus.sock");
    assert_eq!(cli_socket_path(), PathBuf::from("/tmp/injected-luvus.sock"));

    // Empty is treated as unset → falls back to the home-derived socket.
    std::env::set_var("LUVUS_SOCKET_PATH", "");
    assert_eq!(cli_socket_path(), socket_path());

    std::env::remove_var("LUVUS_SOCKET_PATH");
    assert_eq!(cli_socket_path(), socket_path());

    match saved {
        Some(v) => std::env::set_var("LUVUS_SOCKET_PATH", v),
        None => std::env::remove_var("LUVUS_SOCKET_PATH"),
    }
}

#[test]
fn snapshot_uses_the_live_process_identity_before_sidebar_detection_catches_up() {
    let manifests = crate::detect::Manifests::builtin();
    let commands = vec![
        "/bin/zsh -l".to_string(),
        "codex --sandbox workspace-write".to_string(),
    ];

    assert_eq!(
        snapshot_agent(&manifests, Some(&commands), "zsh"),
        "codex",
        "a running resumable agent must not be snapshotted as its shell"
    );
    assert_eq!(
        snapshot_agent(&manifests, None, "zsh"),
        "zsh",
        "without a process scan, retain the existing safe fallback"
    );
}

#[test]
fn external_terminal_sessions_remain_claimed_for_restorable_panes() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let _env = test_env("external-session-claim");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let external = app.layout().focus;
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    )));
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::NONE,
    )));
    let restorable = app.layout().focus;
    assert_ne!(external, restorable);

    app.backend_non_restorable.insert(external);
    let external_status = app.status.get_mut(&external).unwrap();
    external_status.agent = "claude".into();
    external_status.agent_session = Some(crate::app::AgentSession {
        agent: "claude".into(),
        session_id: "external-session".into(),
    });
    app.status.get_mut(&restorable).unwrap().agent = "claude".into();

    let evidence = capture_session_evidence(&app);
    assert!(evidence
        .claimed
        .contains(&("claude".into(), "external-session".into())));
    assert!(!evidence.out.contains_key(&external));
    let cwd = app.panes[&restorable].cwd.clone();
    assert_eq!(
        evidence.unbound.get(&("claude".into(), cwd)),
        Some(&vec![restorable])
    );
}

#[test]
fn pane_screen_opt_out_removes_terminal_content_from_session_json() {
    let _env = test_env("pane-screen-opt-out");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[2J\x1b[HLUVUS-PRIVATE-SCREEN-MARKER");

    assert!(save(&app));
    let default_snapshot = fs::read_to_string(session_path()).unwrap();
    assert!(
        default_snapshot.contains("LUVUS-PRIVATE-SCREEN-MARKER"),
        "screen persistence remains enabled by default"
    );

    app.config.session.persist_pane_screen = false;
    assert!(save(&app));
    let private_snapshot = fs::read_to_string(session_path()).unwrap();
    assert!(!private_snapshot.contains("LUVUS-PRIVATE-SCREEN-MARKER"));
    assert!(
        !private_snapshot.contains("\"screen\""),
        "the field is omitted rather than serialized as null"
    );
    assert!(load().unwrap().workspaces.iter().all(|workspace| workspace
        .tabs
        .iter()
        .flat_map(|tab| &tab.panes)
        .all(|(_, pane)| pane.screen.is_none())));
}

// The control sockets grant command execution as the user, so the state
// dir must be owner-only (0700) and each bound socket 0600 — regardless of
// the process umask (see `ensure_config_dir` / `transport::bind`).
#[test]
fn closing_the_final_project_saves_the_home_terminal_replacement() {
    let _env = test_env("home-replacement-save");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(save(&app));
    assert!(session_path().exists(), "a live session snapshots");
    // Close the only pane. The project must not come back, but Luvus remains
    // usable through one neutral terminal rooted at home.
    let id = app.layout().focus;
    app.handle_event(crate::event::AppEvent::PtyExit(id));
    let home = crate::platform::home_dir().expect("test host has a home directory");
    assert_eq!(app.workspaces.len(), 1);
    assert!(crate::platform::same_path(&app.workspaces[0].cwd, &home));
    assert!(save(&app));
    let saved = load().expect("the replacement terminal is persisted");
    assert_eq!(saved.workspaces.len(), 1);
    assert!(crate::platform::same_path(&saved.workspaces[0].cwd, &home));
}

#[test]
fn session_directory_sync_requires_an_openable_directory() {
    let _env = test_env("session-directory-sync");
    let dir = ensure_session_dir();
    assert!(sync_session_directory(&dir));
    assert!(!sync_session_directory(&dir.join("missing")));
}

#[test]
fn save_reports_failure_when_the_atomic_temp_file_cannot_be_created() {
    let _env = test_env("save-failure");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = App::new(80, 24, tx).unwrap();
    let dir = session_path()
        .parent()
        .expect("session path has a parent")
        .to_path_buf();
    let _ = fs::remove_dir_all(&dir);
    fs::write(&dir, b"not-a-directory").unwrap();

    assert!(!save(&app), "the caller must retain its retry state");
    assert!(dir.is_file(), "the session directory was not recreated");
}

#[test]
fn resume_secrets_stay_out_of_a_precreated_temp_file() {
    let _env = test_env("resume-snapshot-private");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    let cwd = app.panes[&id].cwd.clone();
    let secret = "resume-secret-argument";
    app.panes[&id].resume().lock().unwrap().install_private(
        crate::terminal::program_resume::PrivateResume {
            argv: vec!["nvim".into(), secret.into()],
            reported_cwd: Some(cwd.clone()),
            owner_cwd: Some(cwd),
            owner: 1,
            start: "start".into(),
            user: "user".into(),
            reported_at: 1,
            direct: false,
            depth: 1,
        },
    );
    let planted = session_path().with_extension("json.tmp");
    fs::write(&planted, b"PLANTED").unwrap();
    fs::set_permissions(&planted, fs::Permissions::from_mode(0o666)).unwrap();

    assert!(save(&app));
    assert_eq!(fs::read(&planted).unwrap(), b"PLANTED");
    let saved = fs::read_to_string(session_path()).unwrap();
    assert!(saved.contains(secret));
    let mode = fs::metadata(session_path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "snapshot mode {mode:o}");
    let leftovers = fs::read_dir(planted.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("session-") && name.ends_with(".tmp")
        });
    assert!(!leftovers, "a private temp file was left behind");
}

#[test]
fn state_dir_and_sockets_are_owner_only() {
    let _env = test_env("perms");
    let dir = ensure_config_dir();
    let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "state dir is chmod 0700, got {mode:o}");

    let sock = dir.join("t.sock");
    let _listener = crate::ipc::transport::bind(&sock).unwrap();
    let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "socket is chmod 0600, got {mode:o}");
}
