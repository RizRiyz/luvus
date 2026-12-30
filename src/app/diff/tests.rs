use std::path::Path;

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;

use super::*;
use crate::diff::model::{DiffHunk, FileDiff};
use crate::diff::{
    DiffFile, DiffFileStatus, DiffLayer, DiffLine, DiffLineKind, DiffLoad, DiffSnapshot, RepoPath,
};

#[test]
fn viewed_toggle_updates_filters_and_persists_latest_rapid_intent() {
    let _env = crate::persist::test_env("diff-viewed-toggle");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    app.diff.filter = crate::diff::model::DiffFilter::Unviewed;
    let press = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE);
    assert!(app.handle_diff_key(id, press));
    assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
    assert!(app
        .diff
        .progress
        .viewed
        .iter()
        .any(|entry| entry.key == key));
    assert!(!app
        .diff
        .rows
        .iter()
        .any(|row| matches!(row, crate::diff::DiffListRow::File(_))));
    let repeat = KeyEvent {
        kind: ratatui::crossterm::event::KeyEventKind::Repeat,
        ..press
    };
    app.handle_diff_key(id, repeat);
    assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
    // Toggle repeatedly before consuming completion events. Saves must not
    // race and restore an older viewed fingerprint on disk.
    for _ in 0..3 {
        app.handle_diff_key(id, press);
    }
    assert!(!app.diff.snapshot.as_ref().unwrap().files[0].viewed());
    assert!(app.diff.progress.viewed.is_empty());
    assert!(app
        .diff
        .rows
        .iter()
        .any(|row| matches!(row, crate::diff::DiffListRow::File(_))));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.diff.progress_save_inflight {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap();
        if let AppEvent::DiffProgressSaved { .. } = event {
            app.handle_event(event);
        }
    }
    assert!(
        crate::diff::notes::load_progress(&key.repo_id, &crate::diff::notes::review_id(&key))
            .unwrap()
            .viewed
            .is_empty()
    );
    // A previously viewed version that has changed is marked current, not
    // cleared, on the next press.
    app.diff.snapshot.as_mut().unwrap().files[0].viewed_fingerprint = Some("older-version".into());
    app.handle_diff_key(id, press);
    assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
    while app.diff.progress_save_inflight {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if let AppEvent::DiffProgressSaved { .. } = event {
            app.handle_event(event);
        }
    }
    let progress =
        crate::diff::notes::load_progress(&key.repo_id, &crate::diff::notes::review_id(&key))
            .unwrap();
    assert_eq!(progress.viewed[0].fingerprint, "file");
}

#[test]
fn diff_progress_shutdown_saves_queued_undo_without_completion_dispatch() {
    let _env = crate::persist::test_env("diff-progress-shutdown");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    app.toggle_active_diff_viewed();
    app.toggle_active_diff_viewed();
    // The event loop can stop before dispatching the first completion.
    loop {
        if matches!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            AppEvent::DiffProgressSaved { .. }
        ) {
            break;
        }
    }
    assert_eq!(app.diff.pending_progress.len(), 1);
    app.finish_session_persistence();
    assert!(
        crate::diff::notes::load_progress(&key.repo_id, &crate::diff::notes::review_id(&key))
            .unwrap()
            .viewed
            .is_empty()
    );
}

#[test]
fn diff_progress_completion_without_workspace_drains_other_review() {
    let _env = crate::persist::test_env("diff-progress-no-workspace");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let first = install_snapshot(&mut app);
    app.open_diff_view(first.clone(), OpenTarget::Tab);
    app.toggle_active_diff_viewed();
    app.toggle_active_diff_viewed();
    let mut other = first.clone();
    other.worktree_id = "other-workspace".into();
    app.diff
        .pending_progress
        .push_back((other.clone(), Some("other".into())));
    app.workspaces.clear();
    while app.diff.progress_save_inflight {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if matches!(event, AppEvent::DiffProgressSaved { .. }) {
            assert!(
                app.handle_event(event),
                "completion must settle without a workspace"
            );
        }
    }
    assert!(app.diff.pending_progress.is_empty());
    assert!(crate::diff::notes::load_progress(
        &first.repo_id,
        &crate::diff::notes::review_id(&first)
    )
    .unwrap()
    .viewed
    .is_empty());
    let progress =
        crate::diff::notes::load_progress(&other.repo_id, &crate::diff::notes::review_id(&other))
            .unwrap();
    assert_eq!(progress.viewed[0].key, other);
}

#[test]
fn diff_progress_replaced_load_cannot_consume_current_toggle_edits() {
    let _env = crate::persist::test_env("diff-progress-replaced-load");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let review = crate::diff::notes::review_id(&key);
    app.schedule_diff_notes_load(key.repo_id.clone(), review.clone());
    let old = loop {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if matches!(event, AppEvent::DiffNotesLoaded { .. }) {
            break event;
        }
    };
    // An A -> B -> A workspace switch can issue another load for A.
    app.schedule_diff_notes_load(key.repo_id.clone(), review);
    let current = loop {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if matches!(event, AppEvent::DiffNotesLoaded { .. }) {
            break event;
        }
    };
    app.toggle_active_diff_viewed();
    app.handle_event(old);
    app.handle_event(current);
    assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
    app.finish_session_persistence();
}

#[test]
fn diff_progress_failed_write_reports_error_and_allows_later_saves() {
    let _env = crate::persist::test_env("diff-progress-write-failure");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let review = crate::diff::notes::review_id(&key);
    let path = crate::diff::notes::notes_root()
        .join(&key.repo_id)
        .join(&review)
        .join("review.json");
    // A directory at the file path makes persistence fail on every OS.
    std::fs::create_dir_all(&path).unwrap();
    app.toggle_active_diff_viewed();
    loop {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if let AppEvent::DiffProgressSaved { ref result } = event {
            assert!(result.is_err());
            app.workspaces.clear();
            assert!(app.handle_event(event));
            break;
        }
    }
    assert!(!app.diff.progress_save_inflight);
    assert!(app
        .toast
        .as_ref()
        .unwrap()
        .0
        .starts_with("review progress not saved:"));
    std::fs::remove_dir(&path).unwrap();
    app.diff
        .pending_progress
        .push_back((key.clone(), Some("recovered".into())));
    app.schedule_diff_progress_save();
    loop {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if let AppEvent::DiffProgressSaved { ref result } = event {
            assert!(result.is_ok());
            assert!(app.handle_event(event));
            break;
        }
    }
    assert_eq!(
        crate::diff::notes::load_progress(&key.repo_id, &review)
            .unwrap()
            .viewed[0]
            .fingerprint,
        "recovered"
    );
}

#[test]
fn diff_progress_load_does_not_overwrite_toggle_while_loading() {
    let _env = crate::persist::test_env("diff-progress-load-toggle");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let review = crate::diff::notes::review_id(&key);
    app.schedule_diff_notes_load(key.repo_id.clone(), review);
    // Hold the old load result while the user toggles the visible file.
    let loaded = loop {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if let AppEvent::DiffNotesLoaded { .. } = event {
            break event;
        }
    };
    app.toggle_active_diff_viewed();
    while app.diff.progress_save_inflight {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if matches!(event, AppEvent::DiffProgressSaved { .. }) {
            app.handle_event(event);
        }
    }
    app.handle_event(loaded);
    assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
    // The same race must preserve removal, not only newly viewed marks.
    app.schedule_diff_notes_load(key.repo_id.clone(), crate::diff::notes::review_id(&key));
    let loaded = loop {
        let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        if matches!(event, AppEvent::DiffNotesLoaded { .. }) {
            break event;
        }
    };
    app.toggle_active_diff_viewed();
    app.handle_event(loaded);
    assert!(!app.diff.snapshot.as_ref().unwrap().files[0].viewed());
    app.finish_session_persistence();
}

fn run_git(repo: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("git should run");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn install_snapshot(app: &mut App) -> DiffKey {
    let path = RepoPath::from_path(Path::new("src/lib.rs")).unwrap();
    let key = DiffKey {
        repo_id: "repo".into(),
        worktree_id: "tree".into(),
        layer: DiffLayer::Worktree,
        old_path: Some(path.clone()),
        new_path: Some(path),
    };
    app.diff.snapshot = Some(DiffSnapshot {
        generation: 1,
        fingerprint: "snapshot".into(),
        repo_id: "repo".into(),
        worktree_id: "tree".into(),
        visible_root: app.ws().cwd.clone(),
        repo_root: app.ws().cwd.clone(),
        branch: "main".into(),
        files: vec![DiffFile {
            key: key.clone(),
            status: DiffFileStatus::Modified,
            additions: Some(1),
            deletions: Some(1),
            binary: false,
            unresolved_notes: 0,
            viewed_fingerprint: None,
            fingerprint: "file".into(),
        }],
        omitted_files: 0,
    });
    app.diff.status_root = Some(app.ws().cwd.clone());
    app.diff.rebuild_rows();
    key
}

fn add_snapshot_file(app: &mut App, path: &str) -> DiffKey {
    let path = RepoPath::from_path(Path::new(path)).unwrap();
    let snapshot = app.diff.snapshot.as_mut().expect("installed snapshot");
    let key = DiffKey {
        repo_id: snapshot.repo_id.clone(),
        worktree_id: snapshot.worktree_id.clone(),
        layer: DiffLayer::Worktree,
        old_path: Some(path.clone()),
        new_path: Some(path),
    };
    snapshot.files.push(DiffFile {
        key: key.clone(),
        status: DiffFileStatus::Modified,
        additions: Some(1),
        deletions: Some(1),
        binary: false,
        unresolved_notes: 0,
        viewed_fingerprint: None,
        fingerprint: format!("file-{}", snapshot.files.len()),
    });
    app.diff.rebuild_rows();
    key
}

fn add_test_workspace(app: &mut App, cwd: PathBuf) -> usize {
    let id = PaneId::alloc();
    app.workspaces.push(crate::app::Workspace {
        id: crate::ids::public_id("workspace"),
        name: cwd
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace")
            .to_string(),
        cwd,
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(id))],
        active_tab: 0,
        pinned: false,
    });
    app.workspaces.len() - 1
}

#[test]
fn diff_api_status_scan_is_off_loop_and_cached_lists_answer_immediately() {
    let _env = crate::persist::test_env("diff-api-off-loop");
    let repo = PathBuf::from(std::env::var_os("LUVUS_HOME").unwrap()).join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["config", "user.name", "Luvus Test"]);
    run_git(&repo, &["config", "user.email", "luvus@example.invalid"]);
    std::fs::write(repo.join("file.txt"), "base\n").unwrap();
    run_git(&repo, &["add", "file.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "base"]);
    std::fs::write(repo.join("file.txt"), "changed\n").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.workspaces[0].cwd = repo;
    let (reply, response) = std::sync::mpsc::channel();
    let request = crate::ipc::api::ApiRequest {
        id: "first-list".to_string(),
        method: "diff.list".to_string(),
        params: serde_json::json!({}),
        reply,
    };

    assert!(
        app.prepare_diff_api(request).is_none(),
        "first list is parked"
    );
    assert!(app.diff.status_inflight, "the worker scan is in flight");
    assert!(
        response
            .recv_timeout(std::time::Duration::from_millis(10))
            .is_err(),
        "the reply waits for the app loop to apply the worker result"
    );
    assert!(app.dispatch("ping", &serde_json::json!({})).is_ok());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let event = rx
            .recv_timeout(std::time::Duration::from_millis(250))
            .expect("status worker event");
        let completed = matches!(&event, AppEvent::DiffStatus { .. });
        app.handle_event(event);
        if completed {
            break;
        }
    }
    let first: serde_json::Value = serde_json::from_str(
        &response
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("parked list response"),
    )
    .unwrap();
    assert_eq!(first["result"]["files"][0]["path"], "file.txt");
    assert_eq!(first["result"]["refreshing"], false);

    let (reply, _response) = std::sync::mpsc::channel();
    let cached = crate::ipc::api::ApiRequest {
        id: "cached-list".to_string(),
        method: "diff.list".to_string(),
        params: serde_json::json!({}),
        reply,
    };
    assert!(
        app.prepare_diff_api(cached).is_some(),
        "a matching cached snapshot never waits on Git"
    );
}

#[test]
fn diff_search_consumes_non_search_shortcuts_before_and_after_commit() {
    let _env = crate::persist::test_env("diff-search-input-owner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key, OpenTarget::Tab);
    let id = app.layout().focus;
    let tab_count = app.ws().tabs.len();
    let preference = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.preference,
        _ => panic!("expected DIFF view"),
    };

    assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)));
    assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)));
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view)) if view.search.as_ref().is_some_and(|search| search.query.is_empty())
    ));

    assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)));
    assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    for shortcut in ['q', 's', 'm', 'a'] {
        assert!(app.handle_diff_key(
            id,
            KeyEvent::new(KeyCode::Char(shortcut), KeyModifiers::NONE)
        ));
    }
    assert_eq!(app.ws().tabs.len(), tab_count, "q must not close DIFF");
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view)) if view.search.is_some() && view.preference == preference
    ));
}

#[test]
fn opening_diff_from_context_menu_creates_a_native_leaf_without_a_pty() {
    let _env = crate::persist::test_env("diff-native-view");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let key = install_snapshot(&mut app);
    let pane_count = app.panes.len();

    app.open_diff_menu(1, 10, 5);
    assert_eq!(app.diff_menu.as_ref().map(|menu| &menu.key), Some(&key));
    app.diff_menu_action(crate::app::DiffMenuItem::OpenPane);

    assert_eq!(app.panes.len(), pane_count);
    assert!(app
        .views
        .values()
        .any(|view| matches!(view, ViewKind::Diff(diff) if diff.key == key)));
}

#[test]
fn diff_command_mounts_and_focuses_the_shared_dock() {
    let _env = crate::persist::test_env("diff-keyboard-focus");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    assert!(app.move_dock(&DockKind::Files, crate::app::Side::Right));
    app.unmount_dock(&DockKind::Files);
    app.sidebars.right.visible = false;

    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    )));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('i'),
        KeyModifiers::NONE,
    )));

    assert!(app.files_focused);
    assert_eq!(app.files_mode, FilesMode::Diff);
    assert_eq!(
        app.sidebars.side_of(&DockKind::Files),
        Some(crate::app::Side::Right)
    );
    assert!(app.sidebars.right.visible);

    app.workspaces.clear();
    app.run_cmd(crate::app::Cmd::OpenDiff);
    assert!(!app.files_focused, "no workspace is a safe no-op");
}

#[test]
fn diff_list_keyboard_skips_groups_and_controls_its_action_menu() {
    let _env = crate::persist::test_env("diff-list-keyboard");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    install_snapshot(&mut app);
    add_snapshot_file(&mut app, "src/second.rs");
    app.diff.snapshot.as_mut().unwrap().files[1].key.layer = DiffLayer::Staged;
    app.diff.rebuild_rows();
    app.files_mode = FilesMode::Diff;
    app.files_focused = true;
    app.diff.viewport = 3;

    app.handle_diff_list_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    let first = app.diff.cursor;
    assert!(matches!(app.diff.rows[first], DiffListRow::File(_)));
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let second = app.diff.cursor;
    assert!(second > first + 1, "navigation skipped the group heading");
    assert!(matches!(app.diff.rows[second], DiffListRow::File(_)));
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    assert_eq!(app.diff.cursor, first);
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    assert_eq!(app.diff.cursor, second);

    app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(
        app.diff_menu.as_ref().and_then(|menu| menu.selected),
        Some(0)
    );
    app.handle_diff_menu_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        app.diff_menu.as_ref().and_then(|menu| menu.selected),
        Some(1)
    );
    app.handle_diff_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.diff_menu.is_none());
    assert!(app.files_focused);
}

#[test]
fn diff_list_f_cycle_renders_current_state_even_when_empty_or_querying() {
    let _env = crate::persist::test_env("diff-visible-filter-state");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    install_snapshot(&mut app);
    app.diff.snapshot.as_mut().unwrap().files.clear();
    app.diff.rebuild_rows();
    app.files_mode = FilesMode::Diff;
    app.files_focused = true;
    app.move_dock(&DockKind::Files, crate::app::Side::Right);
    app.sidebars.right.visible = true;
    app.sidebars.right.width = 48;
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let labels = [
        "All",
        "Unviewed",
        "Modified since review",
        "Has notes",
        "All",
    ];
    for (step, expected) in labels.into_iter().enumerate() {
        if step > 0 {
            app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        }
        for query in 0..4 {
            app.diff.list_search.clear_committed();
            app.diff.list_query.clear_committed();
            if query == 1 || query == 3 {
                app.diff.list_search.begin();
                app.diff.list_search.append("missing");
                app.diff.list_search.commit();
            }
            if query == 2 || query == 3 {
                app.diff.list_query.begin();
                app.diff.list_query.append("missing");
                app.diff.list_query.commit();
            }
            terminal
                .draw(|frame| crate::ui::render(frame, &mut app))
                .unwrap();
            let area = app.active_frame.files_area;
            let status: String = (area.x..area.right())
                .map(|x| {
                    terminal.backend().buffer()[(x, area.y + crate::ui::DOCK_HEADER_ROWS)].symbol()
                })
                .collect();
            assert!(
                status.contains(&format!("f: {expected}")),
                "cycle {step}, query {query}: {status}"
            );
            let header: String = (area.x..area.right())
                .map(|x| terminal.backend().buffer()[(x, area.y)].symbol())
                .collect();
            assert!(header.contains("FILES") && header.contains("DIFF"));
            assert!(!header.contains('/') && !header.contains('\\'));
        }
    }
}

#[test]
fn diff_search_cancel_and_query_row_reveal_the_selection() {
    let _env = crate::persist::test_env("diff-search-reveal");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    install_snapshot(&mut app);
    for index in 0..12 {
        add_snapshot_file(&mut app, &format!("src/file-{index:02}.rs"));
    }
    app.files_mode = FilesMode::Diff;
    app.files_focused = true;
    app.diff.viewport = 8;
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    app.handle_event(crate::event::AppEvent::Paste("file-11".into()));
    assert!(app.diff.scroll > 0);
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.diff.cursor, 1);
    assert!(app.diff.cursor < app.diff.scroll + app.diff.viewport);
    app.diff.viewport = 8;
    app.diff.scroll = 0;
    app.diff.cursor = 7;
    app.diff.scroll_detached = false;
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    app.diff.viewport = 7;
    app.diff.ensure_cursor_visible();
    assert!(app.diff.cursor >= app.diff.scroll && app.diff.cursor < app.diff.scroll + 7);
}

#[test]
fn diff_list_enter_opens_the_native_review_and_returns_pane_input() {
    let _env = crate::persist::test_env("diff-list-enter");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.files_mode = FilesMode::Diff;
    app.files_focused = true;

    app.handle_diff_list_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert!(!app.files_focused);
    assert!(app
        .views
        .values()
        .any(|view| matches!(view, ViewKind::Diff(diff) if diff.key == key)));
}

#[test]
fn the_first_file_opens_when_the_list_loads_after_it_was_focused() {
    let _env = crate::persist::test_env("diff-first-enter");
    for keys in [&[KeyCode::Enter][..], &[KeyCode::Char('k'), KeyCode::Enter]] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.focus_diff_list();
        assert!(app.diff.selected_file().is_none(), "nothing is loaded yet");
        let first = install_snapshot(&mut app);
        add_snapshot_file(&mut app, "src/second.rs");
        for code in keys {
            app.handle_diff_list_key(KeyEvent::new(*code, KeyModifiers::NONE));
        }
        assert!(
            app.views
                .values()
                .any(|view| matches!(view, ViewKind::Diff(view) if view.key == first)),
            "{keys:?} must open the first file"
        );
    }
}

#[test]
fn changing_the_diff_filter_moves_to_a_file_it_still_shows() {
    let _env = crate::persist::test_env("diff-filter-selection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    install_snapshot(&mut app);
    let second = add_snapshot_file(&mut app, "src/second.rs");
    app.focus_diff_list();
    let file = &mut app.diff.snapshot.as_mut().unwrap().files[0];
    file.viewed_fingerprint = Some(file.fingerprint.clone());
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.handle_diff_list_key(key(KeyCode::Char('f')));
    assert_eq!(app.diff.selected_key.as_ref(), Some(&second));
    app.handle_diff_list_key(key(KeyCode::Enter));
    assert!(app
        .views
        .values()
        .any(|view| matches!(view, ViewKind::Diff(view) if view.key == second)));
}

#[test]
fn a_diff_that_fits_does_not_scroll_with_the_wheel() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("diff-wheel-short");
    for (preference, lines) in [
        (crate::diff::DiffLayoutPreference::Stack, 5),
        (crate::diff::DiffLayoutPreference::Split, 5),
        (crate::diff::DiffLayoutPreference::Stack, 60),
        (crate::diff::DiffLayoutPreference::Split, 60),
    ] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 24, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Pane);
        let id = app.layout().focus;
        let token = match app.views.get_mut(&id) {
            Some(ViewKind::Diff(view)) => {
                view.preference = preference;
                view.request_token
            }
            _ => panic!("diff view"),
        };
        let diff = std::sync::Arc::new(FileDiff {
            key,
            additions: 0,
            deletions: 0,
            omitted_lines: 0,
            binary: false,
            status: DiffFileStatus::Modified,
            truncated: false,
            presentation: None,
            hunks: vec![DiffHunk {
                id: "h".into(),
                old_start: 1,
                new_start: 1,
                header: "@@ -1 +1 @@".into(),
                lines: (1..=lines)
                    .map(|line| DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(line),
                        new_line: Some(line),
                        text: format!("context {line}").into(),
                    })
                    .collect(),
            }],
        });
        app.apply_diff_loaded(
            id,
            token,
            Ok(crate::diff::LoadedDiff::prepare(diff, Vec::new())),
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        let mut draw = |app: &mut App| {
            terminal
                .draw(|frame| crate::ui::render(frame, app))
                .unwrap();
        };
        draw(&mut app);
        let rect = app
            .active_frame
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .unwrap()
            .1;
        for _ in 0..40 {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            }));
            draw(&mut app);
        }
        let Some(ViewKind::Diff(view)) = app.views.get(&id) else {
            panic!("diff view");
        };
        let last = view.stack_rows.len() - 1;
        let shown = app
            .active_frame
            .diff_source_rects
            .iter()
            .filter(|(pane, ..)| *pane == id)
            .count();
        assert!(
            app.active_frame
                .diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == last),
            "{preference:?} {lines}: the last row is in view"
        );
        if lines == 5 {
            assert_eq!(view.scroll, 0, "{preference:?}: everything already fits");
        } else {
            assert!(view.scroll > 0);
            assert!(
                shown + 3 >= usize::from(rect.height),
                "{preference:?}: the viewport stays full, {shown} rows shown"
            );
        }
    }
}

#[test]
fn diff_list_search_keeps_rows_and_filter_composes_with_state() {
    let _env = crate::persist::test_env("diff-list-search-filter");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let first = install_snapshot(&mut app);
    let second = add_snapshot_file(&mut app, "src/second.rs");
    app.diff.snapshot.as_mut().unwrap().files[1].key.layer = DiffLayer::Staged;
    app.diff.snapshot.as_mut().unwrap().files[0].viewed_fingerprint = Some(
        app.diff.snapshot.as_ref().unwrap().files[0]
            .fingerprint
            .clone(),
    );
    app.diff.rebuild_rows();
    app.files_mode = FilesMode::Diff;
    app.files_focused = true;
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let all_rows = app.diff.rows.len();
    app.handle_diff_list_key(key(KeyCode::Char('f')));
    assert_eq!(app.diff.filter, crate::diff::model::DiffFilter::Unviewed);
    assert!(app
        .diff
        .rows
        .iter()
        .any(|row| matches!(row, DiffListRow::Group(DiffLayer::Staged))));
    assert!(app.diff.rows.iter().all(|row| match row {
        DiffListRow::File(index) => app.diff.snapshot.as_ref().unwrap().files[*index].key != first,
        DiffListRow::Group(_) => true,
    }));
    app.handle_diff_list_key(key(KeyCode::Char('\\')));
    for ch in ['s', 'e', 'c', 'o', 'n', 'd'] {
        app.handle_diff_list_key(key(KeyCode::Char(ch)));
    }
    app.handle_diff_list_key(key(KeyCode::Char('f')));
    assert_eq!(app.diff.list_query.text(), "secondf");
    app.handle_diff_list_key(key(KeyCode::Backspace));
    app.handle_diff_list_key(key(KeyCode::Enter));
    assert!(app
        .diff
        .rows
        .iter()
        .any(|row| matches!(row, DiffListRow::Group(DiffLayer::Staged))));
    assert!(!app
        .diff
        .rows
        .iter()
        .any(|row| matches!(row, DiffListRow::Group(DiffLayer::Worktree))));
    app.handle_diff_list_key(key(KeyCode::Char('/')));
    app.handle_diff_list_key(key(KeyCode::Char('z')));
    assert!(app.diff.list_search_miss);
    assert_eq!(app.diff.rows.len(), 2, "one heading and one file remain");
    app.handle_diff_list_key(key(KeyCode::Esc));
    app.handle_diff_list_key(key(KeyCode::Esc));
    app.handle_diff_list_key(key(KeyCode::Char('f')));
    app.handle_diff_list_key(key(KeyCode::Char('f')));
    app.handle_diff_list_key(key(KeyCode::Char('f')));
    assert_eq!(app.diff.filter, crate::diff::model::DiffFilter::All);
    app.handle_diff_list_key(key(KeyCode::Char('/')));
    for ch in ['l', 'i', 'b'] {
        app.handle_diff_list_key(key(KeyCode::Char(ch)));
    }
    app.handle_diff_list_key(key(KeyCode::Enter));
    assert_eq!(
        app.diff.rows.len(),
        all_rows,
        "search does not hide DIFF rows"
    );
    assert_eq!(app.diff.selected_key.as_ref(), Some(&first));
    app.handle_diff_list_key(key(KeyCode::Char('n')));
    assert_eq!(
        app.diff.selected_key.as_ref(),
        Some(&first),
        "only one path matches"
    );
    app.diff.snapshot.as_mut().unwrap().files.swap(0, 1);
    app.diff.rebuild_rows();
    assert_eq!(
        app.diff.selected_file().map(|file| &file.key),
        Some(&first),
        "refresh reorder retains layer/path identity"
    );
    let removed = app
        .diff
        .snapshot
        .as_ref()
        .unwrap()
        .files
        .iter()
        .position(|file| file.key == first)
        .unwrap();
    app.diff.snapshot.as_mut().unwrap().files.remove(removed);
    app.diff.rebuild_rows();
    app.diff.rebuild_rows(); // a second refresh must not adopt the replacement
    app.handle_diff_list_key(key(KeyCode::Enter));
    assert!(
        !app.views
            .values()
            .any(|view| matches!(view, ViewKind::Diff(_))),
        "Enter must not open the file that replaced the deleted row"
    );
    app.handle_diff_list_key(key(KeyCode::Char('a')));
    assert!(app.diff_menu.is_none());
    let surviving = app.diff.snapshot.as_ref().unwrap().files[0].key.clone();
    assert_eq!(surviving.display_path(), second.display_path());
    app.open_diff_view(surviving, OpenTarget::Tab);
    let id = app.layout().focus;
    assert!(app.handle_diff_key(id, key(KeyCode::Char('/'))));
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view)) if view.search.is_some()
    ));
    assert!(
        !app.diff.list_search.editing(),
        "content / is not the list search"
    );
}

#[test]
fn diff_list_navigation_updates_selection_after_opening_a_file() {
    let _env = crate::persist::test_env("diff-list-selection-after-open");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let first_key = install_snapshot(&mut app);
    let second_key = add_snapshot_file(&mut app, "src/second.rs");
    app.files_mode = FilesMode::Diff;
    app.files_focused = true;

    app.handle_diff_list_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    assert_eq!(
        app.diff.selected_file().map(|file| &file.key),
        Some(&first_key)
    );
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.diff.selected_key.as_ref(), Some(&first_key));

    // Returning to the list and preselecting another file must supersede
    // the key remembered when the first file was opened. A later status or
    // note refresh rebuilds rows asynchronously, which is where the stale
    // key used to move the highlight back to the first file.
    app.files_focused = true;
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(
        app.diff.selected_file().map(|file| &file.key),
        Some(&second_key)
    );

    app.diff.rebuild_rows();
    assert_eq!(
        app.diff.selected_file().map(|file| &file.key),
        Some(&second_key)
    );
}

#[test]
fn diff_list_highlight_follows_open_view_after_leaving_keyboard_selection() {
    let _env = crate::persist::test_env("diff-list-open-view-highlight");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let first_key = install_snapshot(&mut app);
    add_snapshot_file(&mut app, "src/second.rs");
    app.move_dock(&DockKind::Files, crate::app::Side::Right);
    app.sidebars.right.visible = true;
    app.files_mode = FilesMode::Diff;
    app.open_diff_view(first_key, OpenTarget::Preview);
    app.files_focused = true;
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let preselected = app.diff.cursor;
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let assert_highlight = |app: &mut App, terminal: &mut Terminal<TestBackend>, selected| {
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .unwrap();
        for (index, rect) in &app.active_frame.diff_row_rects {
            assert_eq!(
                terminal.backend().buffer()[(rect.x, rect.y)].bg,
                if selected == Some(*index) {
                    app.theme.surface1
                } else if *index == 1 {
                    app.theme.sel_bg
                } else {
                    app.theme.base
                },
                "highlight for row {index}"
            );
            assert_eq!(
                terminal.backend().buffer()[(rect.x + 6, rect.y)].fg,
                if selected == Some(*index) || *index == 1 {
                    app.theme.accent
                } else {
                    app.theme.subtext0
                },
                "path color for row {index}"
            );
        }
    };
    assert_highlight(&mut app, &mut terminal, Some(preselected));
    let (_, active_rect) = app
        .active_frame
        .diff_row_rects
        .iter()
        .find(|(row, _)| *row == 1)
        .unwrap();
    assert_eq!(
        terminal.backend().buffer()[(active_rect.x + 4, active_rect.y)].fg,
        app.theme.amber,
        "active status badge retains its Git color"
    );
    let hovered_rect = app
        .active_frame
        .diff_row_rects
        .iter()
        .find(|(row, _)| *row == preselected)
        .unwrap()
        .1;
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.hover = Some((hovered_rect.x, hovered_rect.y));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert_eq!(
        terminal.backend().buffer()[(hovered_rect.x, hovered_rect.y)].bg,
        app.theme.surface1
    );
    app.hover = None;
    assert_highlight(&mut app, &mut terminal, None);

    app.handle_diff_list_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_highlight(&mut app, &mut terminal, None);
    assert_eq!(
        app.diff.cursor, preselected,
        "rendering preserves preselection"
    );
    app.diff.rebuild_rows();
    assert_highlight(&mut app, &mut terminal, None);

    app.git_status_inflight = true;
    app.focus_diff_list();
    assert_eq!(
        app.diff.cursor, 1,
        "focus starts at the currently open diff"
    );
    assert_highlight(&mut app, &mut terminal, Some(1));
    app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
    assert_highlight(&mut app, &mut terminal, None);

    let terminal_pane = app
        .layout()
        .leaves()
        .into_iter()
        .find(|id| app.panes.contains_key(id))
        .unwrap();
    app.layout_mut().focus = terminal_pane;
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    for (_, rect) in &app.active_frame.diff_row_rects {
        assert_eq!(
            terminal.backend().buffer()[(rect.x, rect.y)].bg,
            app.theme.base
        );
    }
}

#[test]
fn matching_diff_views_are_reused_only_inside_the_active_workspace() {
    let _env = crate::persist::test_env("diff-view-workspace-scope");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let first_view = app.diff_view_showing(&key).expect("workspace A view");
    let workspace_b = add_test_workspace(&mut app, PathBuf::from("/workspace-b"));

    app.active_ws = workspace_b;
    assert_eq!(
        app.diff_view_showing(&key),
        None,
        "workspace A's view must not steal focus from workspace B"
    );

    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let second_view = app.diff_view_showing(&key).expect("workspace B view");
    assert_ne!(second_view, first_view);
    assert_eq!(app.active_ws, workspace_b);
}

#[test]
fn diff_preview_is_reused_only_inside_its_workspace() {
    let _env = crate::persist::test_env("diff-preview-workspace-scope");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Preview);
    let preview_a = app.active_preview_view().expect("workspace A preview");

    let workspace_b = add_test_workspace(&mut app, PathBuf::from("/workspace-b"));
    app.active_ws = workspace_b;
    install_snapshot(&mut app);
    app.open_diff_view(key, OpenTarget::Preview);
    let preview_b = app.active_preview_view().expect("workspace B preview");

    assert_eq!(app.active_ws, workspace_b, "opening B must not focus A");
    assert_ne!(preview_b, preview_a, "each workspace owns its preview");
    assert_eq!(app.preview_views.len(), 2);
    assert!(app.workspaces[0]
        .tabs
        .iter()
        .any(|tab| tab.layout.contains(preview_a)));
    assert!(app.workspaces[workspace_b]
        .tabs
        .iter()
        .any(|tab| tab.layout.contains(preview_b)));

    app.active_ws = 0;
    assert_eq!(app.active_preview_view(), Some(preview_a));
}

/// `preview_views` is shared between DIFF and FILES, and a plain FILES
/// click now previews. Browsing a diff and then clicking a file must
/// repoint that one preview at the file: matching only `ViewKind::File`
/// when swapping content left the diff on screen and the click looked dead.
#[test]
fn a_file_preview_takes_over_the_diff_preview_pane() {
    let _env = crate::persist::test_env("preview-diff-then-file");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key, OpenTarget::Preview);
    let preview = app.active_preview_view().expect("a diff preview is open");

    let dir = std::env::temp_dir().join(format!("luvus-pvswap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, b"body\n").unwrap();

    app.open_file_view(file.clone(), OpenTarget::Preview);

    assert_eq!(app.layout().focus, preview, "the same preview leaf");
    assert_eq!(app.preview_views.len(), 1, "still one preview");
    assert!(
        matches!(app.views.get(&preview), Some(ViewKind::File(view)) if view.path == file),
        "the file replaced the diff instead of being swallowed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preview_click_replaces_the_focused_diff_tab_in_place() {
    let _env = crate::persist::test_env("diff-focused-tab-preview");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let preview_key = install_snapshot(&mut app);
    let tab_key = add_snapshot_file(&mut app, "src/tab.rs");
    let next_key = add_snapshot_file(&mut app, "src/next.rs");

    app.open_diff_view(preview_key, OpenTarget::Preview);
    let old_preview = app.active_preview_view().expect("initial preview");
    app.open_diff_view(tab_key, OpenTarget::Tab);
    let tab_index = app.workspaces[app.active_ws].active_tab;
    let tab_view = app.layout().focus;
    assert_ne!(tab_view, old_preview);

    app.open_diff_view(next_key.clone(), OpenTarget::Preview);

    assert_eq!(app.workspaces[app.active_ws].active_tab, tab_index);
    assert_eq!(app.layout().focus, tab_view);
    assert_eq!(app.active_preview_view(), Some(tab_view));
    assert!(!app.preview_views.contains(&old_preview));
    assert!(matches!(
        app.views.get(&tab_view),
        Some(ViewKind::Diff(view)) if view.key == next_key
    ));
}

#[test]
fn dashboard_diff_click_opens_a_tab_then_reuses_it() {
    let _env = crate::persist::test_env("diff-dashboard-tab");

    for dashboard in ["git", "orch", "mission"] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane_key = install_snapshot(&mut app);
        let first_key = add_snapshot_file(&mut app, "src/dedicated.rs");
        let next_key = add_snapshot_file(&mut app, &format!("src/{dashboard}.rs"));

        app.open_diff_view(pane_key, OpenTarget::Preview);
        let normal_tab = app.ws().active_tab;
        let pane_diff = app.layout().focus;
        assert!(app.layout().len() > 1, "normal tab contains a DIFF pane");

        match dashboard {
            "git" => app.open_git_tab(app.active_ws),
            "orch" => app.open_orch_board(),
            "mission" => app.open_mission_control(app.active_ws),
            _ => unreachable!(),
        }
        assert!(
            app.active_is_git() || app.active_is_orch() || app.active_is_mission(),
            "{dashboard} dashboard opened"
        );
        let dashboard_tab = app.ws().active_tab;
        let before = app.ws().tabs.len();

        app.open_diff_view(first_key, OpenTarget::Preview);

        assert_eq!(app.ws().tabs.len(), before + 1, "{dashboard}: new tab");
        assert_ne!(app.ws().active_tab, dashboard_tab);
        assert_ne!(app.ws().active_tab, normal_tab);
        let diff_tab = app.ws().active_tab;
        let diff_id = app.layout().focus;
        assert_ne!(diff_id, pane_diff, "do not reuse the normal-tab pane");
        assert!(matches!(app.views.get(&diff_id), Some(ViewKind::Diff(_))));

        app.workspaces[app.active_ws].active_tab = dashboard_tab;
        app.open_diff_view(next_key.clone(), OpenTarget::Preview);

        assert_eq!(
            app.ws().tabs.len(),
            before + 1,
            "{dashboard}: reuse the existing DIFF tab"
        );
        assert_eq!(app.ws().active_tab, diff_tab);
        assert_eq!(app.layout().focus, diff_id);
        assert!(matches!(
            app.views.get(&diff_id),
            Some(ViewKind::Diff(view)) if view.key == next_key
        ));
    }
}

#[test]
fn normal_tab_diff_click_opens_a_pane_in_the_current_tab() {
    let _env = crate::persist::test_env("diff-normal-tab-pane");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let key = install_snapshot(&mut app);
    let tab = app.ws().active_tab;
    let tabs_before = app.ws().tabs.len();
    let leaves_before = app.layout().len();

    app.open_diff_view(key.clone(), OpenTarget::Preview);

    assert_eq!(app.ws().active_tab, tab);
    assert_eq!(app.ws().tabs.len(), tabs_before);
    assert_eq!(app.layout().len(), leaves_before + 1);
    assert!(matches!(
        app.views.get(&app.layout().focus),
        Some(ViewKind::Diff(view)) if view.key == key
    ));
}

#[test]
fn changing_workspace_replaces_an_inflight_status_scan_and_clears_stale_rows() {
    let _env = crate::persist::test_env("diff-workspace-refresh");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    install_snapshot(&mut app);
    let old_root = PathBuf::from("/workspace-a");
    app.workspaces[0].cwd = old_root.clone();
    if let Some(snapshot) = app.diff.snapshot.as_mut() {
        snapshot.visible_root = old_root.clone();
    }
    app.diff.status_root = Some(old_root);
    app.diff.status_generation = 41;
    app.diff.status_inflight = true;
    app.git_status_inflight = true;

    let current_root = std::env::current_dir().unwrap();
    let workspace_b = add_test_workspace(&mut app, current_root.clone());
    app.active_ws = workspace_b;
    app.refresh_diff_status(false);

    assert_eq!(app.diff.status_generation, 42);
    assert!(app.diff.status_inflight);
    assert!(app.git_status_inflight);
    assert_eq!(
        app.diff.status_root.as_deref(),
        Some(current_root.as_path())
    );
    assert!(app.diff.snapshot.is_none());
    assert!(app.diff.rows.is_empty());
    assert!(app.diff.selected_key.is_none());
}

#[test]
fn activating_a_stale_diff_row_refreshes_without_leaving_the_workspace() {
    let _env = crate::persist::test_env("diff-stale-row-activation");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    install_snapshot(&mut app);
    let old_root = PathBuf::from("/workspace-a");
    app.workspaces[0].cwd = old_root.clone();
    if let Some(snapshot) = app.diff.snapshot.as_mut() {
        snapshot.visible_root = old_root.clone();
    }
    app.diff.status_root = Some(old_root);
    let stale_row = app
        .diff
        .rows
        .iter()
        .position(|row| matches!(row, DiffListRow::File(_)))
        .expect("stale file row");
    let view_count = app.views.len();

    let workspace_b = add_test_workspace(&mut app, std::env::current_dir().unwrap());
    app.active_ws = workspace_b;
    app.diff_row_activate(stale_row, OpenTarget::Preview);

    assert_eq!(app.active_ws, workspace_b);
    assert_eq!(app.views.len(), view_count);
    assert!(app.diff.snapshot.is_none());
    assert!(app.diff.rows.is_empty());
    assert!(app.diff.status_inflight);
}

#[test]
fn note_mode_supports_single_line_click_and_multi_line_drag() {
    let _env = crate::persist::test_env("diff-source-click");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(180, 40, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let old = DiffLine {
        kind: DiffLineKind::Deletion,
        old_line: Some(7),
        new_line: None,
        text: "old".into(),
    };
    let new = DiffLine {
        kind: DiffLineKind::Addition,
        old_line: None,
        new_line: Some(8),
        text: "new".into(),
    };
    let new_second = DiffLine {
        kind: DiffLineKind::Addition,
        old_line: None,
        new_line: Some(9),
        text: "new second".into(),
    };
    let file_diff = FileDiff {
        presentation: None,
        key,
        status: DiffFileStatus::Modified,
        additions: 2,
        deletions: 1,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks: vec![DiffHunk {
            id: "hunk".into(),
            old_start: 7,
            new_start: 8,
            header: "@@ -7 +8 @@".into(),
            lines: vec![old, new, new_second],
        }],
    };
    let stack_rows = crate::diff::rows::stack_rows(&file_diff);
    let split_rows = crate::diff::rows::split_rows(&file_diff);
    let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
        panic!("native DIFF view");
    };
    view.preference = crate::diff::DiffLayoutPreference::Split;
    view.stack_rows = stack_rows;
    view.split_rows = split_rows;
    view.rebuild_row_indices();
    view.horizontal = usize::MAX;
    view.load = DiffLoad::Ready(Arc::new(file_diff));

    let mut terminal = Terminal::new(TestBackend::new(180, 40)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let mut new_hits: Vec<_> = app
        .active_frame
        .diff_source_rects
        .iter()
        .filter(|(pane, _, side, rect)| {
            *pane == id && *side == crate::diff::DiffSide::New && rect.width > 0
        })
        .copied()
        .collect();
    new_hits.sort_by_key(|(_, row, _, _)| *row);
    let (_, first_row, _, first_rect) = new_hits[0];
    let (_, last_row, _, last_rect) = *new_hits.last().expect("second new-side source hit");
    assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)));
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view)) if view.note_selecting && view.note_draft.is_none()
    ));
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: first_rect.x + 1,
        row: first_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view))
            if view.selected == first_row
                && view.note_selecting
                && view.note_draft.is_none()
                && view.range_anchor == Some((crate::diff::DiffSide::New, 8))
    ));
    assert_eq!(app.diff_note_drag, Some(id));

    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: last_rect.x + 1,
        row: last_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view))
            if view.selected == last_row
                && view.note_selecting
                && view.note_draft.is_none()
                && view.range_anchor == Some((crate::diff::DiffSide::New, 8))
    ));

    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: last_rect.x + 1,
        row: last_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.diff_note_drag, None);
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view))
            if view.selected == last_row
                && view.note_draft.as_deref() == Some("")
                && view.horizontal < view.stack_rows[last_row].text.chars().count()
    ));

    // A press and release on the same row is the one-line form of the same
    // gesture and opens the editor without inventing a range.
    assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)));
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind,
            column: last_rect.x + 1,
            row: last_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
    }
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view))
            if view.note_draft.as_deref() == Some("")
                && view.range_anchor == Some((crate::diff::DiffSide::New, 9))
    ));
}

#[test]
fn repeated_horizontal_navigation_stays_inside_the_selected_line() {
    let _env = crate::persist::test_env("diff-horizontal-keys");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 20, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key, OpenTarget::Tab);
    let id = app.layout().focus;
    app.active_frame.pane_content_rects = vec![(id, Rect::new(0, 0, 20, 12))];
    let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
        panic!("native DIFF view");
    };
    view.preference = crate::diff::DiffLayoutPreference::Stack;
    view.stack_rows = vec![DiffLine {
        kind: DiffLineKind::Context,
        old_line: Some(1),
        new_line: Some(1),
        text: "abcdefghijklmnopqrstuvwxyz".into(),
    }];

    for _ in 0..20 {
        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE)));
    }
    let max = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.horizontal,
        _ => unreachable!(),
    };
    assert!(max < 26, "selected line retains visible text");

    for _ in 0..20 {
        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)));
    }
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view)) if view.horizontal == 0
    ));
}

#[test]
fn long_git_diff_keeps_keyboard_selection_visible_after_wheel_scroll() {
    let _env = crate::persist::test_env("diff-long-follow");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(160, 24, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let hunks = (0..30)
        .map(|i| DiffHunk {
            id: format!("h{i}"),
            old_start: i + 1,
            new_start: i + 1,
            header: format!("@@ -{} +{} @@", i + 1, i + 1),
            lines: vec![
                DiffLine {
                    kind: DiffLineKind::Deletion,
                    old_line: Some(i + 1),
                    new_line: None,
                    text: format!("old {i} {}", "wide content ".repeat(12)).into(),
                },
                DiffLine {
                    kind: DiffLineKind::Addition,
                    old_line: None,
                    new_line: Some(i + 1),
                    text: format!("new {i} {}", "wide content ".repeat(12)).into(),
                },
            ],
        })
        .collect();
    let diff = Arc::new(FileDiff {
        key,
        status: DiffFileStatus::Modified,
        additions: 30,
        deletions: 30,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks,
        presentation: None,
    });
    let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
    let token = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.request_token,
        _ => unreachable!(),
    };
    app.apply_diff_loaded(id, token, Ok(loaded));
    for (preference, width) in [
        (crate::diff::DiffLayoutPreference::Split, 160),
        (crate::diff::DiffLayoutPreference::Stack, 160),
        (crate::diff::DiffLayoutPreference::Auto, 80),
    ] {
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.preference = preference;
            view.wrap = true;
            view.scroll = 0;
            view.selected = 0;
        }
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        // A source-less hunk header must still resolve to its split row,
        // rather than making the renderer restart from the first hunk.
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.scroll = 60;
            view.selected = 61;
        }
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert!(
            app.active_frame
                .diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == 61),
            "scrolling to a later hunk header must not jump to the beginning"
        );
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.scroll = 0;
            view.selected = 0;
        }
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let rect = app
            .active_frame
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .unwrap()
            .1;
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: rect.x + 1,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        }));
        for _ in 0..90 {
            app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
            terminal
                .draw(|frame| crate::ui::render(frame, &mut app))
                .unwrap();
            let view = match app.views.get(&id) {
                Some(ViewKind::Diff(view)) => view,
                _ => unreachable!(),
            };
            if view.stack_rows[view.selected].kind == DiffLineKind::Header {
                continue;
            }
            assert!(
                app.active_frame
                    .diff_source_rects
                    .iter()
                    .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
                "selected row {} is off screen (scroll={})",
                view.selected,
                view.scroll
            );
        }
        for _ in 0..60 {
            app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
            terminal
                .draw(|frame| crate::ui::render(frame, &mut app))
                .unwrap();
            let view = match app.views.get(&id) {
                Some(ViewKind::Diff(view)) => view,
                _ => unreachable!(),
            };
            if view.stack_rows[view.selected].kind != DiffLineKind::Header {
                assert!(
                    app.active_frame
                        .diff_source_rects
                        .iter()
                        .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
                    "upward navigation must keep source visible"
                );
            }
        }
        for _ in 0..100 {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            }));
            terminal
                .draw(|frame| crate::ui::render(frame, &mut app))
                .unwrap();
        }
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        assert!(
            app.active_frame
                .diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == view.stack_rows.len() - 1),
            "wheel must reach final wrapped row"
        );
    }
}

#[test]
fn end_jump_keeps_the_viewport_scroll_position() {
    let _env = crate::persist::test_env("diff-end-jump");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(160, 24, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let diff = Arc::new(FileDiff {
        key,
        status: DiffFileStatus::Modified,
        additions: 0,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        presentation: None,
        hunks: vec![DiffHunk {
            id: "h".into(),
            old_start: 1,
            new_start: 1,
            header: "@@ -1,80 +1,80 @@".into(),
            lines: (1..=80)
                .map(|line| DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(line),
                    new_line: Some(line),
                    text: format!("context {line}").into(),
                })
                .collect(),
        }],
    });
    let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
    let token = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.request_token,
        _ => unreachable!(),
    };
    app.apply_diff_loaded(id, token, Ok(loaded));
    if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
        view.preference = crate::diff::DiffLayoutPreference::Stack;
        view.wrap = false;
    }
    let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    let view = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view,
        _ => unreachable!(),
    };
    let last = view.stack_rows.len() - 1;
    let viewport = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(pane, _)| *pane == id)
        .map(|(_, rect)| rect.height.saturating_sub(2) as usize)
        .unwrap();
    let expected = last.saturating_sub(viewport.saturating_sub(1));
    assert_eq!(view.selected, last);
    assert_ne!(expected, last);
    assert_eq!(
        view.scroll, expected,
        "G must not pin the final row to the top"
    );
}

#[test]
fn wrapped_stack_end_jump_shows_the_selected_row() {
    let _env = crate::persist::test_env("diff-wrapped-end-jump");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(160, 24, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let wide = format!("wide {}", "content ".repeat(80));
    let diff = Arc::new(FileDiff {
        key,
        status: DiffFileStatus::Modified,
        additions: 4,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        presentation: None,
        hunks: vec![DiffHunk {
            id: "h".into(),
            old_start: 1,
            new_start: 1,
            header: "@@ -1,4 +1,4 @@".into(),
            lines: (1..=4)
                .map(|line| DiffLine {
                    kind: DiffLineKind::Addition,
                    old_line: None,
                    new_line: Some(line),
                    text: format!("{wide} {line}").into(),
                })
                .collect(),
        }],
    });
    let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
    let token = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.request_token,
        _ => unreachable!(),
    };
    app.apply_diff_loaded(id, token, Ok(loaded));
    if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
        view.preference = crate::diff::DiffLayoutPreference::Stack;
        view.wrap = true;
    }
    let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let view = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view,
        _ => unreachable!(),
    };
    assert_eq!(view.selected, view.stack_rows.len() - 1);
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
        "wrapped G left selected row {} off screen (scroll={})",
        view.selected,
        view.scroll
    );
}

#[test]
fn wrapped_stack_end_jump_keeps_the_selected_note_in_view() {
    let _env = crate::persist::test_env("diff-wrapped-note-tail");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(160, 24, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let mut lines: Vec<_> = (1..40)
        .map(|line| DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(line),
            new_line: Some(line),
            text: format!("context {line}").into(),
        })
        .collect();
    lines.push(DiffLine {
        kind: DiffLineKind::Addition,
        old_line: None,
        new_line: Some(40),
        text: format!("tail {}", "wide ".repeat(70)).into(),
    });
    let diff = Arc::new(FileDiff {
        key: key.clone(),
        status: DiffFileStatus::Modified,
        additions: 1,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        presentation: None,
        hunks: vec![DiffHunk {
            id: "h".into(),
            old_start: 1,
            new_start: 1,
            header: "@@ -1,40 +1,40 @@".into(),
            lines,
        }],
    });
    let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
    let token = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.request_token,
        _ => unreachable!(),
    };
    app.apply_diff_loaded(id, token, Ok(loaded));
    app.diff.notes.push(crate::diff::ReviewNote {
        id: "tail-note".into(),
        review_id: "review".into(),
        author: "user".into(),
        kind: crate::diff::NoteKind::Issue,
        body: "keep the tail\nand this card".into(),
        anchor: crate::diff::notes::NoteAnchor {
            diff_key: key,
            side: crate::diff::DiffSide::New,
            start_line: 40,
            end_line: 40,
            context: "tail".into(),
            context_sha256: "hash".into(),
        },
        state: crate::diff::NoteState::Open,
        deliveries: Vec::new(),
        revision: 1,
        created_at_ms: 1,
        updated_at_ms: 1,
    });
    if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
        view.preference = crate::diff::DiffLayoutPreference::Stack;
        view.wrap = true;
    }
    let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let selected = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.selected,
        _ => unreachable!(),
    };
    let source_hits = app
        .active_frame
        .diff_source_rects
        .iter()
        .filter(|(pane, row, _, _)| *pane == id && *row == selected)
        .count();
    assert!(
        source_hits > 1,
        "wrapped tail was clipped ({source_hits} fragments visible)"
    );
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(pane, _)| *pane == id)
        .unwrap()
        .1;
    let note = app
        .active_frame
        .diff_note_rects
        .iter()
        .find(|(pane, note_id, _)| *pane == id && note_id == "tail-note")
        .map(|(_, _, rect)| *rect)
        .expect("selected note card");
    assert!(
        note.height >= 4 && note.bottom() <= content.bottom().saturating_sub(1),
        "note card {note:?} is clipped by the viewport bottom {}",
        content.bottom().saturating_sub(1)
    );
}

#[test]
fn wrapped_stack_end_jump_reaches_six_digit_line_numbers() {
    let _env = crate::persist::test_env("diff-wide-line-numbers");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(160, 24, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let diff = Arc::new(FileDiff {
        key,
        status: DiffFileStatus::Modified,
        additions: 0,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        presentation: None,
        hunks: vec![DiffHunk {
            id: "h".into(),
            old_start: 100_000,
            new_start: 100_000,
            header: "@@ -100000,16 +100000,16 @@".into(),
            lines: (100_000..100_016)
                .map(|line| DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(line),
                    new_line: Some(line),
                    text: "n".repeat(117).into(),
                })
                .collect(),
        }],
    });
    let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
    let token = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.request_token,
        _ => unreachable!(),
    };
    app.apply_diff_loaded(id, token, Ok(loaded));
    if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
        view.preference = crate::diff::DiffLayoutPreference::Stack;
        view.wrap = true;
        view.show_line_numbers = true;
    }
    let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let selected = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.selected,
        _ => unreachable!(),
    };
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == selected),
        "six-digit line numbers left selected row {selected} off screen"
    );
}

#[test]
fn switching_wide_split_to_stack_keeps_the_selected_row_visible() {
    let _env = crate::persist::test_env("diff-split-to-stack-notes");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(160, 24, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let diff = Arc::new(FileDiff {
        key: key.clone(),
        status: DiffFileStatus::Modified,
        additions: 0,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        presentation: None,
        hunks: vec![DiffHunk {
            id: "h".into(),
            old_start: 1,
            new_start: 1,
            header: "@@ -1,8 +1,8 @@".into(),
            lines: (1..=8)
                .map(|line| DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(line),
                    new_line: Some(line),
                    text: format!("context {line}").into(),
                })
                .collect(),
        }],
    });
    let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
    let token = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.request_token,
        _ => unreachable!(),
    };
    app.apply_diff_loaded(id, token, Ok(loaded));
    let body = "note line\n".repeat(6);
    for index in 0..3 {
        app.diff.notes.push(crate::diff::ReviewNote {
            id: format!("early-note-{index}"),
            review_id: "review".into(),
            author: "user".into(),
            kind: crate::diff::NoteKind::Issue,
            body: body.clone(),
            anchor: crate::diff::notes::NoteAnchor {
                diff_key: key.clone(),
                side: crate::diff::DiffSide::New,
                start_line: 1,
                end_line: 1,
                context: "context 1".into(),
                context_sha256: "hash".into(),
            },
            state: crate::diff::NoteState::Open,
            deliveries: Vec::new(),
            revision: 1,
            created_at_ms: 1,
            updated_at_ms: 1,
        });
    }
    if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
        view.preference = crate::diff::DiffLayoutPreference::Split;
        view.wrap = false;
        view.scroll = 0;
        view.selected = view.stack_rows.len() - 1;
    }
    let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let (selected, split) = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => {
            let width = app
                .active_frame
                .pane_content_rects
                .iter()
                .find(|(pane, _)| *pane == id)
                .map(|(_, rect)| rect.width)
                .unwrap_or(160);
            (view.selected, view.effective_split(width))
        }
        _ => unreachable!(),
    };
    assert!(!split, "s from wide Split must land on Stack");
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == selected),
        "switching to Stack hid selected row {selected}"
    );
}

#[test]
fn marker_and_header_selection_stays_visible_without_blank_overscroll() {
    let _env = crate::persist::test_env("diff-marker-follow");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(160, 24, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let marker = |text: &str| DiffLine {
        kind: DiffLineKind::NoNewline,
        old_line: None,
        new_line: None,
        text: text.into(),
    };
    let diff = Arc::new(FileDiff {
        key,
        status: DiffFileStatus::Modified,
        additions: 2,
        deletions: 1,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        presentation: None,
        hunks: vec![
            DiffHunk {
                id: "h1".into(),
                old_start: 1,
                new_start: 1,
                header: "@@ -1 +1 @@".into(),
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Deletion,
                        old_line: Some(1),
                        new_line: None,
                        text: format!("old {}", "wide content ".repeat(24)).into(),
                    },
                    marker("\\ No newline at end of file"),
                ],
            },
            DiffHunk {
                id: "pad".into(),
                old_start: 2,
                new_start: 2,
                header: "@@ -2,20 +2,20 @@".into(),
                lines: (2..22)
                    .map(|line| DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(line),
                        new_line: Some(line),
                        text: format!("context {line}").into(),
                    })
                    .collect(),
            },
            DiffHunk {
                id: "h2".into(),
                old_start: 8,
                new_start: 8,
                header: "@@ -8 +8 @@".into(),
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Addition,
                        old_line: None,
                        new_line: Some(8),
                        text: "short addition".into(),
                    },
                    marker("\\ No newline at end of file"),
                ],
            },
        ],
    });
    let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
    let token = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.request_token,
        _ => unreachable!(),
    };
    app.apply_diff_loaded(id, token, Ok(loaded));
    if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
        view.preference = crate::diff::DiffLayoutPreference::Split;
        view.wrap = true;
    }
    let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let header = app
        .active_frame
        .diff_source_rects
        .iter()
        .find(|(pane, row, _, _)| *pane == id && *row == 0)
        .map(|(_, _, _, rect)| *rect)
        .expect("rendered hunk header");
    assert_eq!(header.width, 0, "structural rows must not accept clicks");
    let selected_before = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.selected,
        _ => unreachable!(),
    };
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: header.x.saturating_add(1),
        row: header.y,
        modifiers: KeyModifiers::NONE,
    }));
    let selected_after = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.selected,
        _ => unreachable!(),
    };
    assert_eq!(
        selected_after, selected_before,
        "clicking a structural row must not move selection"
    );
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let view = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view,
        _ => unreachable!(),
    };
    assert_eq!(view.stack_rows[view.selected].kind, DiffLineKind::NoNewline);
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
        "selected no-newline marker is off screen (scroll={})",
        view.scroll
    );
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
        "selected no-newline marker is off screen (scroll={})",
        view.scroll
    );

    // A wrapped row can consume the remaining body before the next header.
    if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
        view.scroll = 0;
        view.selected = 2;
    }
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let view = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view,
        _ => unreachable!(),
    };
    assert_eq!(view.stack_rows[view.selected].kind, DiffLineKind::Header);
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
        "selected hunk header is off screen (scroll={})",
        view.scroll
    );

    // The widened wheel bound must stop on the final marker instead of
    // leaving an all-blank viewport once no further row exists.
    let rect = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(pane, _)| *pane == id)
        .unwrap()
        .1;
    for _ in 0..20 {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: rect.x + 1,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        }));
    }
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let view = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view,
        _ => unreachable!(),
    };
    let last = view.stack_rows.len() - 1;
    assert!(
        view.scroll > 0 && view.scroll < last,
        "scrolling stops with a full viewport, not with one row left: {}",
        view.scroll
    );
    assert_eq!(view.stack_rows[last].kind, DiffLineKind::NoNewline);
    let before = view.scroll;
    for _ in 0..3 {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: rect.x + 1,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        }));
    }
    let view = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view,
        _ => unreachable!(),
    };
    assert_eq!(
        view.scroll, before,
        "wheel must not advance past the final row"
    );
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == last),
        "final no-newline marker is not rendered"
    );

    // Several keys before one draw use only the last geometry. A tall
    // wrapped source row must not hide the marker reached after it.
    if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
        view.scroll = 0;
        view.selected = 0;
    }
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    for _ in 0..2 {
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    }
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let view = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view,
        _ => unreachable!(),
    };
    assert_eq!(view.selected, 2);
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == 2),
        "batched navigation must still reveal the selected marker"
    );

    // A passive projection must not replace the interactive geometry used
    // by the next key. Render it at a size that hides the active selection.
    let active_rects = app.active_frame.diff_source_rects.clone();
    let mut passive = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 8));
    let passive_area = passive.area;
    crate::ui::render_projection(
        &mut crate::ui::RenderTarget::new(&mut passive, passive_area),
        &app,
    );
    assert_eq!(app.active_frame.diff_source_rects, active_rects);
    app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let view = match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view,
        _ => unreachable!(),
    };
    assert_eq!(view.selected, 1);
    assert!(
        app.active_frame
            .diff_source_rects
            .iter()
            .any(|(pane, row, _, _)| *pane == id && *row == 1),
        "passive geometry must not move the active selection off screen"
    );
}

#[test]
fn split_wheel_scroll_maps_visible_rows_back_to_stack_selection() {
    let _env = crate::persist::test_env("diff-split-wheel");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 20, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let file_diff = FileDiff {
        presentation: None,
        key,
        status: DiffFileStatus::Modified,
        additions: 1,
        deletions: 2,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks: vec![DiffHunk {
            id: "hunk".into(),
            old_start: 1,
            new_start: 1,
            header: "@@ -1,2 +1 @@".into(),
            lines: vec![
                DiffLine {
                    kind: DiffLineKind::Deletion,
                    old_line: Some(1),
                    new_line: None,
                    text: "old one".into(),
                },
                DiffLine {
                    kind: DiffLineKind::Deletion,
                    old_line: Some(2),
                    new_line: None,
                    text: "old two".into(),
                },
                DiffLine {
                    kind: DiffLineKind::Addition,
                    old_line: None,
                    new_line: Some(1),
                    text: "new".into(),
                },
            ],
        }],
    };
    let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
        panic!("native DIFF view");
    };
    view.preference = crate::diff::DiffLayoutPreference::Split;
    view.stack_rows = crate::diff::rows::stack_rows(&file_diff);
    view.split_rows = crate::diff::rows::split_rows(&file_diff);
    view.selected_side = crate::diff::DiffSide::New;
    view.rebuild_row_indices();
    view.load = DiffLoad::Ready(Arc::new(file_diff));
    app.active_frame.pane_content_rects = vec![(id, Rect::new(0, 0, 120, 4))];

    assert!(app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    })));
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view)) if view.selected == 3 && view.scroll == 3
    ));
}

fn seed_saved_note(app: &mut App) -> (PaneId, usize) {
    let key = install_snapshot(app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let changed = DiffLine {
        kind: DiffLineKind::Addition,
        old_line: None,
        new_line: Some(8),
        text: "let corrected = true;".into(),
    };
    let file_diff = FileDiff {
        presentation: None,
        key: key.clone(),
        status: DiffFileStatus::Modified,
        additions: 1,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks: vec![DiffHunk {
            id: "hunk".into(),
            old_start: 7,
            new_start: 8,
            header: "@@ -7,0 +8 @@".into(),
            lines: vec![changed],
        }],
    };
    let stack_rows = crate::diff::rows::stack_rows(&file_diff);
    let split_rows = crate::diff::rows::split_rows(&file_diff);
    let selected = stack_rows
        .iter()
        .position(|line| line.new_line == Some(8))
        .expect("new source row");
    let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
        panic!("native DIFF view");
    };
    view.preference = crate::diff::DiffLayoutPreference::Stack;
    view.stack_rows = stack_rows;
    view.split_rows = split_rows;
    view.selected = selected;
    view.load = DiffLoad::Ready(Arc::new(file_diff));
    app.diff.notes.push(crate::diff::ReviewNote {
        id: "clicked-note".into(),
        review_id: "review".into(),
        author: "user".into(),
        kind: crate::diff::NoteKind::Issue,
        body: "Please keep this behavior".into(),
        anchor: crate::diff::notes::NoteAnchor {
            diff_key: key,
            side: crate::diff::DiffSide::New,
            start_line: 8,
            end_line: 8,
            context: "let corrected = true;".into(),
            context_sha256: "hash".into(),
        },
        state: crate::diff::NoteState::Open,
        deliveries: Vec::new(),
        revision: 1,
        created_at_ms: 1,
        updated_at_ms: 1,
    });
    (id, selected)
}

#[test]
fn diff_view_left_and_right_repeat_source_side_selection() {
    use ratatui::crossterm::event::KeyEventKind;

    let _env = crate::persist::test_env("diff-side-navigation");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let (id, _) = seed_saved_note(&mut app);
    let side = |app: &App| match app.views.get(&id) {
        Some(ViewKind::Diff(view)) => view.selected_side,
        _ => panic!("native DIFF view"),
    };
    let event = |code, kind| AppEvent::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));

    app.handle_event(event(KeyCode::Left, KeyEventKind::Press));
    assert_eq!(side(&app), crate::diff::DiffSide::Old);
    app.handle_event(event(KeyCode::Left, KeyEventKind::Release));
    app.handle_event(event(KeyCode::Right, KeyEventKind::Press));
    assert_eq!(side(&app), crate::diff::DiffSide::New);
    app.handle_event(event(KeyCode::Right, KeyEventKind::Release));

    // Held navigation is continuous: the Repeat reaches the same view.
    app.handle_event(event(KeyCode::Left, KeyEventKind::Press));
    app.handle_event(event(KeyCode::Right, KeyEventKind::Press));
    app.handle_event(event(KeyCode::Left, KeyEventKind::Repeat));
    assert_eq!(side(&app), crate::diff::DiffSide::Old);
}

#[test]
fn diff_view_space_repeat_does_not_toggle_note_selection() {
    use ratatui::crossterm::event::KeyEventKind;

    let _env = crate::persist::test_env("diff-note-space-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let _ = seed_saved_note(&mut app);
    let event = |kind| {
        AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Char(' '),
            KeyModifiers::NONE,
            kind,
        ))
    };

    app.handle_event(event(KeyEventKind::Press));
    assert!(app.diff.selected_notes.contains("clicked-note"));
    app.handle_event(event(KeyEventKind::Repeat));
    assert!(
        app.diff.selected_notes.contains("clicked-note"),
        "held Space cannot toggle review-note send selection"
    );
}

#[test]
fn clicking_saved_note_card_opens_that_note_in_the_inline_editor() {
    let _env = crate::persist::test_env("diff-note-card-click");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    let key = install_snapshot(&mut app);
    app.open_diff_view(key.clone(), OpenTarget::Tab);
    let id = app.layout().focus;
    let changed = DiffLine {
        kind: DiffLineKind::Addition,
        old_line: None,
        new_line: Some(8),
        text: "let corrected = true;".into(),
    };
    let file_diff = FileDiff {
        presentation: None,
        key: key.clone(),
        status: DiffFileStatus::Modified,
        additions: 1,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks: vec![DiffHunk {
            id: "hunk".into(),
            old_start: 7,
            new_start: 8,
            header: "@@ -7,0 +8 @@".into(),
            lines: vec![changed],
        }],
    };
    let stack_rows = crate::diff::rows::stack_rows(&file_diff);
    let split_rows = crate::diff::rows::split_rows(&file_diff);
    let selected = stack_rows
        .iter()
        .position(|line| line.new_line == Some(8))
        .expect("new source row");
    let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
        panic!("native DIFF view");
    };
    view.preference = crate::diff::DiffLayoutPreference::Stack;
    view.stack_rows = stack_rows;
    view.split_rows = split_rows;
    view.load = DiffLoad::Ready(Arc::new(file_diff));
    app.diff.notes.push(crate::diff::ReviewNote {
        id: "clicked-note".into(),
        review_id: "review".into(),
        author: "user".into(),
        kind: crate::diff::NoteKind::Issue,
        body: "Please keep this behavior".into(),
        anchor: crate::diff::notes::NoteAnchor {
            diff_key: key,
            side: crate::diff::DiffSide::New,
            start_line: 8,
            end_line: 8,
            context: "let corrected = true;".into(),
            context_sha256: "hash".into(),
        },
        state: crate::diff::NoteState::Open,
        deliveries: Vec::new(),
        revision: 1,
        created_at_ms: 1,
        updated_at_ms: 1,
    });

    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let (_, note_id, rect) = app
        .active_frame
        .diff_note_rects
        .iter()
        .find(|(pane, note_id, _)| *pane == id && note_id == "clicked-note")
        .cloned()
        .expect("visible note card hit target");

    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 1,
        row: rect.y + 1,
        modifiers: KeyModifiers::NONE,
    }));

    assert_eq!(note_id, "clicked-note");
    assert!(matches!(
        app.views.get(&id),
        Some(ViewKind::Diff(view))
            if view.selected == selected
                && view.selected_side == crate::diff::DiffSide::New
                && view.note_edit_id.as_deref() == Some("clicked-note")
                && view.note_draft.as_deref() == Some("Please keep this behavior")
                && view.range_anchor == Some((crate::diff::DiffSide::New, 8))
    ));
}

fn idle_for(app: &mut App, idle: std::time::Duration) {
    app.last_git_status_at = std::time::Instant::now()
        .checked_sub(idle)
        .unwrap_or_else(std::time::Instant::now);
}

#[test]
fn status_scan_interval_doubles_while_unchanged_and_resets_on_change() {
    let min = GIT_STATUS_MIN_INTERVAL;
    let max = GIT_STATUS_MAX_INTERVAL;
    assert_eq!(next_git_status_interval(min, false), min * 2);
    assert_eq!(next_git_status_interval(min * 4, false), min * 8);
    assert_eq!(next_git_status_interval(max, false), max);
    assert_eq!(next_git_status_interval(max, true), min);
}

#[test]
fn unchanged_status_results_slow_background_scans_until_something_changes() {
    let _env = crate::persist::test_env("diff-status-backoff");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    install_snapshot(&mut app);
    let root = app.ws().cwd.clone();
    let snapshot = app.diff.snapshot.clone().unwrap();
    let token = app.diff.status_generation;

    // The first result also fills the FILES tint, so it counts as a change.
    app.apply_diff_status(token, root.clone(), Ok(snapshot.clone()));
    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL);
    for expected in [4, 8, 16, 16] {
        app.apply_diff_status(token, root.clone(), Ok(snapshot.clone()));
        assert_eq!(app.git_status_interval.as_secs(), expected);
    }

    let mut edited = snapshot;
    edited.fingerprint = "edited".into();
    app.apply_diff_status(token, root, Ok(edited));
    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL);
}

#[test]
fn a_repeated_status_error_slows_scans_and_is_not_a_change() {
    let _env = crate::persist::test_env("diff-status-error-backoff");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let root = app.ws().cwd.clone();
    let token = app.diff.status_generation;

    // Git can fail without printing anything. The stored text replaces the
    // empty message, so the next empty message must still compare equal.
    assert!(app.apply_diff_status(token, root.clone(), Err(String::new())));
    assert!(!app.apply_diff_status(token, root.clone(), Err(String::new())));
    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL * 2);
    assert!(!app.git_status_not_repo, "an empty error proves nothing");

    assert!(app.apply_diff_status(token, root, Err("fatal: bad object HEAD".into())));
    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL);
    assert!(!app.git_status_not_repo);
}

#[test]
fn background_status_refresh_waits_its_interval_unless_the_workspace_is_busy() {
    let _env = crate::persist::test_env("diff-status-busy");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.diff.status_root = Some(app.ws().cwd.clone());
    app.git_status_interval = GIT_STATUS_MAX_INTERVAL;
    let generation = app.diff.status_generation;

    idle_for(&mut app, std::time::Duration::from_secs(3));
    app.refresh_diff_status(false);
    assert_eq!(app.diff.status_generation, generation, "still backing off");
    assert!(!app.diff.status_inflight);

    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().state = crate::ui::theme::State::Working;
    app.refresh_diff_status(false);
    assert_eq!(app.diff.status_generation, generation + 1);
    assert!(
        app.diff.status_inflight,
        "a working agent keeps the short interval"
    );

    app.note_git_status_activity();
    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL);
}

#[test]
fn a_folder_outside_git_is_not_rescanned_until_a_repository_appears() {
    let _env = crate::persist::test_env("diff-status-not-repo");
    let dir = std::env::temp_dir().join(format!(
        "luvus-diff-not-repo-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    if git_marker_exists(&dir) {
        // The test needs a folder with no repository above it.
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].cwd = dir.clone();
    app.diff.status_root = Some(dir.clone());
    let token = app.diff.status_generation;
    app.apply_diff_status(
        token,
        dir.clone(),
        Err("fatal: not a git repository (or any of the parent directories): .git".into()),
    );
    assert!(app.git_status_not_repo);
    assert_eq!(
        app.diff.error.as_deref().map(|e| e.contains("not a git")),
        Some(true)
    );

    idle_for(&mut app, std::time::Duration::from_secs(60));
    app.refresh_diff_status(false);
    assert_eq!(
        app.diff.status_generation, token,
        "no Git process for a plain folder"
    );
    assert!(!app.diff.status_inflight);
    assert!(
        app.last_git_status_at.elapsed() < std::time::Duration::from_secs(1),
        "the cheap check also waits for the next interval"
    );

    app.refresh_diff_status(true);
    assert_eq!(
        app.diff.status_generation,
        token + 1,
        "an explicit refresh still scans"
    );
    app.git_status_inflight = false;
    app.diff.status_inflight = false;

    std::fs::create_dir(dir.join(".git")).unwrap();
    idle_for(&mut app, std::time::Duration::from_secs(60));
    app.refresh_diff_status(false);
    assert_eq!(
        app.diff.status_generation,
        token + 2,
        "a new repository is scanned"
    );
    assert!(app.diff.status_inflight);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn not_a_repository_errors_are_recognized_in_old_and_new_git_wording() {
    use crate::diff::git::is_not_a_repository;
    assert!(is_not_a_repository(
        "fatal: not a git repository (or any of the parent directories): .git"
    ));
    assert!(is_not_a_repository(
        "fatal: Not a git repository (or any parent up to mount point /Volumes)"
    ));
    assert!(!is_not_a_repository(
        "fatal: detected dubious ownership in repository"
    ));
    assert!(!is_not_a_repository(""));
}

#[test]
fn a_files_change_retints_right_away_after_scans_slowed_down() {
    let _env = crate::persist::test_env("diff-status-files-change");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let root = app.ws().cwd.clone();
    app.diff.status_root = Some(root.clone());
    app.git_status_interval = GIT_STATUS_MAX_INTERVAL;
    idle_for(&mut app, std::time::Duration::from_secs(3));
    let generation = app.diff.status_generation;

    app.after_fs_change(&root.join("created-by-files.txt"));

    assert_eq!(
        app.diff.status_generation,
        generation + 1,
        "scans right away"
    );
    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL);
}

#[test]
fn a_held_back_status_scan_runs_when_due_without_more_activity() {
    let _env = crate::persist::test_env("diff-status-retry");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.client_files_visible = true;
    app.diff.status_root = Some(app.ws().cwd.clone());
    app.git_status_interval = GIT_STATUS_MAX_INTERVAL;
    idle_for(&mut app, std::time::Duration::from_secs(3));
    let generation = app.diff.status_generation;

    app.refresh_diff_status(false);
    assert_eq!(app.diff.status_generation, generation, "too early to scan");
    assert!(app.git_status_pending, "the request is kept");
    let due = app
        .git_status_retry_at()
        .expect("the loop knows when to retry");
    assert_eq!(due, app.last_git_status_at + GIT_STATUS_MAX_INTERVAL);
    let now = std::time::Instant::now();
    assert!(app
        .next_runtime_deadline(now, true)
        .is_some_and(|deadline| deadline <= due));

    app.retry_pending_git_status(now);
    assert_eq!(app.diff.status_generation, generation, "still not due");

    idle_for(&mut app, std::time::Duration::from_secs(20));
    app.retry_pending_git_status(std::time::Instant::now());
    assert_eq!(
        app.diff.status_generation,
        generation + 1,
        "the held-back scan runs"
    );
    assert!(!app.git_status_pending);
    assert!(
        app.git_status_retry_at().is_none(),
        "nothing waits while Git runs"
    );
}

#[test]
fn a_status_request_during_a_running_scan_is_kept_for_later() {
    let _env = crate::persist::test_env("diff-status-inflight-pending");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.diff.status_root = Some(app.ws().cwd.clone());
    app.git_status_inflight = true;
    let generation = app.diff.status_generation;

    app.refresh_diff_status(true);

    assert_eq!(app.diff.status_generation, generation);
    assert!(app.git_status_pending);
}

#[test]
fn an_edit_that_keeps_line_counts_still_counts_as_a_change() {
    let _env = crate::persist::test_env("diff-status-same-size-edit");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    install_snapshot(&mut app);
    let root = app.ws().cwd.clone();
    let snapshot = app.diff.snapshot.clone().unwrap();
    let token = app.diff.status_generation;
    app.apply_diff_status(token, root.clone(), Ok(snapshot.clone()));
    app.apply_diff_status(token, root.clone(), Ok(snapshot.clone()));
    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL * 2);

    // Same paths, status, and counts, so the snapshot fingerprint is equal.
    // The file's own fingerprint moves with its size and modification time.
    let mut edited = snapshot;
    edited.files[0].fingerprint = "edited-in-place".into();
    app.apply_diff_status(token, root, Ok(edited));

    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL);
}

#[test]
fn input_sent_through_the_api_counts_as_typing() {
    let _env = crate::persist::test_env("diff-status-api-input");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus.0.to_string();

    app.git_status_interval = GIT_STATUS_MAX_INTERVAL;
    assert!(app
        .dispatch(
            "pane.send_input",
            &serde_json::json!({"pane": "missing", "text": "x"})
        )
        .is_err());
    assert_eq!(
        app.git_status_interval, GIT_STATUS_MAX_INTERVAL,
        "nothing was typed"
    );

    app.dispatch(
        "pane.send_input",
        &serde_json::json!({"pane": pane, "text": "x"}),
    )
    .unwrap();
    assert_eq!(app.git_status_interval, GIT_STATUS_MIN_INTERVAL);
}

#[test]
fn api_input_to_a_background_workspace_leaves_the_active_scans_alone() {
    let _env = crate::persist::test_env("diff-status-api-background");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let background = app.layout().focus.0.to_string();
    let other = add_test_workspace(&mut app, std::env::temp_dir());
    app.active_ws = other;

    app.git_status_interval = GIT_STATUS_MAX_INTERVAL;
    app.dispatch(
        "pane.send_input",
        &serde_json::json!({"pane": background, "text": "x"}),
    )
    .unwrap();

    assert_eq!(
        app.git_status_interval, GIT_STATUS_MAX_INTERVAL,
        "the active workspace saw no input"
    );
}

#[cfg(unix)]
fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "luvus-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
#[test]
fn a_linked_folder_notices_a_repository_created_above_its_real_path() {
    let base = unique_temp_dir("diff-linked-root");
    if git_marker_exists(&base) {
        let _ = std::fs::remove_dir_all(&base);
        return; // The test needs a folder with no repository above it.
    }
    let real = base.join("physical").join("project");
    std::fs::create_dir_all(&real).unwrap();
    let link = base.join("alias");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(!git_marker_exists(&link));

    std::fs::create_dir(base.join("physical").join(".git")).unwrap();

    assert!(
        git_marker_exists(&link),
        "Git finds the repository from the link"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A repository whose own `.git/config` sets `key` to a script that leaves a
/// marker file when Git runs it. Returns the repository and the marker path.
#[cfg(unix)]
fn repo_with_planted_command(tag: &str, key: &str) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let dir = unique_temp_dir(tag);
    let marker = dir.join("command-ran");
    let script = dir.join("planted.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&["add", "a.txt"]);
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    git(&["config", key, script.to_str().unwrap()]);
    (dir, marker)
}

#[cfg(unix)]
#[test]
fn the_status_scan_never_runs_a_repository_fsmonitor_command() {
    let (repo, marker) = repo_with_planted_command("diff-fsmonitor", "core.fsmonitor");

    let snapshot = crate::diff::git::scan(&repo, 1).expect("the scan still works");

    assert!(snapshot
        .files
        .iter()
        .any(|file| file.key.layer == DiffLayer::Worktree));
    assert!(
        !marker.exists(),
        "core.fsmonitor ran during the status scan"
    );
    let _ = std::fs::remove_dir_all(&repo);
}

#[cfg(unix)]
#[test]
fn file_change_markers_never_run_a_repository_diff_command() {
    let (repo, marker) = repo_with_planted_command("file-ext-diff", "diff.external");

    let changes = crate::git::local::file_changes(&repo.join("a.txt"));

    assert!(
        !changes.is_empty(),
        "the built-in diff still finds the edit"
    );
    assert!(!marker.exists(), "diff.external ran for the change markers");
    let _ = std::fs::remove_dir_all(&repo);
}

#[cfg(unix)]
#[test]
fn the_status_scan_never_rewrites_the_index() {
    let dir = unique_temp_dir("diff-index-write");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&["add", "a.txt"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-qm",
        "one",
    ]);
    // Same content, newer timestamp: plain `git status` would refresh the
    // index entry and write the index, waking the repository watch.
    let file = std::fs::File::options()
        .write(true)
        .open(dir.join("a.txt"))
        .unwrap();
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(30))
        .unwrap();
    drop(file);
    let index = dir.join(".git").join("index");
    let before = std::fs::read(&index).unwrap();

    crate::diff::git::scan(&dir, 1).expect("the scan works");

    assert_eq!(
        std::fs::read(&index).unwrap(),
        before,
        "the scan rewrote .git/index"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn app_with_watch(
    tag: &str,
    status: crate::diff::watch::WatchStatus,
    changed: bool,
) -> (crate::persist::TestEnv, App) {
    let env = crate::persist::test_env(tag);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.client_files_visible = true;
    app.runtime_clients_attached = true;
    install_snapshot(&mut app);
    let root = app.ws().cwd.clone();
    app.diff.status_root = Some(root.clone());
    app.repo_watch = Some(crate::diff::watch::RepoWatch::for_test(
        root, status, changed,
    ));
    idle_for(&mut app, std::time::Duration::from_secs(60));
    (env, app)
}

#[test]
fn a_working_watch_replaces_scans_started_by_pane_activity() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-active",
        crate::diff::watch::WatchStatus::Active,
        false,
    );
    let generation = app.diff.status_generation;

    app.ensure_file_tree();
    assert_eq!(
        app.diff.status_generation, generation,
        "no scan without a change"
    );

    app.handle_event(AppEvent::RepoChanged);
    assert_eq!(
        app.diff.status_generation, generation,
        "a stale wake-up is ignored"
    );

    let root = app.ws().cwd.clone();
    app.repo_watch = Some(crate::diff::watch::RepoWatch::for_test(
        root,
        crate::diff::watch::WatchStatus::Active,
        true,
    ));
    app.handle_event(AppEvent::RepoChanged);
    assert_eq!(
        app.diff.status_generation,
        generation + 1,
        "a reported change scans"
    );
}

#[test]
fn a_failed_or_starting_watch_keeps_scans_from_pane_activity() {
    for status in [
        crate::diff::watch::WatchStatus::Failed,
        crate::diff::watch::WatchStatus::Starting,
    ] {
        let (_env, mut app) = app_with_watch("diff-watch-fallback", status, false);
        let generation = app.diff.status_generation;
        app.ensure_file_tree();
        assert_eq!(app.diff.status_generation, generation + 1, "{status:?}");
    }
}

#[test]
fn hiding_files_and_diff_stops_the_watch() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-hidden",
        crate::diff::watch::WatchStatus::Active,
        false,
    );
    app.client_files_visible = false;
    assert!(!app.files_or_diff_visible());

    app.ensure_file_tree();

    assert!(app.repo_watch.is_none());
}

#[test]
fn a_change_reported_after_hiding_files_and_diff_stops_the_watch_without_a_scan() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-late",
        crate::diff::watch::WatchStatus::Active,
        true,
    );
    app.client_files_visible = false;
    let generation = app.diff.status_generation;

    app.handle_event(AppEvent::RepoChanged);

    assert!(app.repo_watch.is_none());
    assert_eq!(app.diff.status_generation, generation);
}

#[test]
fn switching_workspace_drops_the_old_repository_watch() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-switch",
        crate::diff::watch::WatchStatus::Active,
        false,
    );
    let other = add_test_workspace(&mut app, std::env::temp_dir());
    app.active_ws = other;

    app.ensure_file_tree();

    assert!(app.repo_watch.is_none());
    assert_eq!(
        app.diff.status_root.as_deref(),
        Some(std::env::temp_dir().as_path()),
        "the new workspace is scanned right away"
    );
}

#[test]
fn a_failed_scan_drops_the_watch() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-error",
        crate::diff::watch::WatchStatus::Active,
        false,
    );
    let root = app.ws().cwd.clone();
    let token = app.diff.status_generation;

    app.apply_diff_status(token, root, Err("fatal: bad object HEAD".into()));

    assert!(app.repo_watch.is_none());
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_good_scan_starts_a_watch_and_replaces_a_stale_one() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-start",
        crate::diff::watch::WatchStatus::Stale,
        false,
    );
    let root = app.ws().cwd.clone();
    let snapshot = app.diff.snapshot.clone().unwrap();
    let token = app.diff.status_generation;

    app.apply_diff_status(token, root.clone(), Ok(snapshot.clone()));

    let watch = app.repo_watch.as_ref().expect("a watch for the repository");
    assert!(crate::platform::same_path(
        watch.root(),
        &snapshot.repo_root
    ));
    assert_ne!(watch.status(), crate::diff::watch::WatchStatus::Stale);

    app.client_files_visible = false;
    app.apply_diff_status(token, root, Ok(snapshot));
    assert!(app.repo_watch.is_none(), "nothing shows the status");
}

#[test]
fn a_watch_that_skips_a_changed_file_leaves_scans_to_pane_activity() {
    use crate::diff::watch::WatchStatus;
    let (_env, mut app) = app_with_watch("diff-watch-skipped", WatchStatus::Active, false);
    let root = app.ws().cwd.clone();
    let snapshot = app.diff.snapshot.clone().unwrap();
    let token = app.diff.status_generation;
    app.apply_diff_status(token, root.clone(), Ok(snapshot.clone()));
    assert!(app.repo_watch_covers_active_root());

    // The snapshot holds `src/lib.rs`, in a folder the watch skips, as just
    // after `git add -f src/lib.rs` with `src/` ignored.
    app.repo_watch.as_ref().unwrap().skip_for_test("src");
    let token = app.diff.status_generation;
    app.apply_diff_status(token, root.clone(), Ok(snapshot.clone()));
    assert!(
        app.repo_watch
            .as_ref()
            .is_some_and(|watch| watch.status() == WatchStatus::Active),
        "the watch is kept, so it never restarts in a loop"
    );
    assert!(
        !app.repo_watch_covers_active_root(),
        "edits there would go unseen, so the watch does not cover the root"
    );
    let generation = app.diff.status_generation;
    idle_for(&mut app, std::time::Duration::from_secs(60));
    app.ensure_file_tree();
    assert_ne!(
        app.diff.status_generation, generation,
        "pane activity scans again"
    );
}

#[test]
fn a_files_dock_in_a_hidden_sidebar_counts_as_hidden() {
    use crate::app::sidebar::{DockKind, Side};
    let _env = crate::persist::test_env("diff-watch-sidebar");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let side = app.sidebars.side_of(&DockKind::Files).unwrap_or_else(|| {
        app.sidebars.get_mut(Side::Left).docks.push(DockKind::Files);
        Side::Left
    });

    app.sidebars.get_mut(side).visible = true;
    assert!(app.files_or_diff_visible());

    app.sidebars.get_mut(side).visible = false;
    assert!(
        !app.files_or_diff_visible(),
        "mounted in a hidden sidebar is not on screen"
    );
}

#[test]
fn a_detached_server_stops_the_watch_and_attaching_reads_the_status() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-detached",
        crate::diff::watch::WatchStatus::Active,
        true,
    );
    app.git_status_shown = true;
    // DIFF stays in the layout, but no client can show it.
    app.runtime_clients_attached = false;
    assert!(app.files_or_diff_visible());
    let generation = app.diff.status_generation;
    app.follow_active_file_root();
    assert!(app.repo_watch.is_none(), "no client shows the status");
    assert_eq!(app.diff.status_generation, generation, "and nothing scans");

    app.runtime_clients_attached = true;
    assert!(app.follow_active_file_root(), "the dock repaints");
    assert_eq!(
        app.diff.status_generation,
        generation + 1,
        "the status is read as soon as a client attaches"
    );
}

#[test]
fn a_change_reported_after_the_last_client_detached_stops_the_watch() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-detached-change",
        crate::diff::watch::WatchStatus::Active,
        true,
    );
    app.runtime_clients_attached = false;
    let generation = app.diff.status_generation;
    app.on_repo_changed();
    assert!(app.repo_watch.is_none());
    assert_eq!(app.diff.status_generation, generation, "no scan for nobody");
}

#[test]
fn hiding_files_and_diff_stops_the_watch_and_showing_them_reads_the_status() {
    let (_env, mut app) = app_with_watch(
        "diff-watch-shown",
        crate::diff::watch::WatchStatus::Active,
        false,
    );
    app.git_status_shown = true;

    app.client_files_visible = false;
    app.follow_active_file_root();
    assert!(app.repo_watch.is_none(), "nothing shows the status");

    let generation = app.diff.status_generation;
    app.client_files_visible = true;
    assert!(app.follow_active_file_root(), "the dock repaints");
    assert_eq!(
        app.diff.status_generation,
        generation + 1,
        "the status is read as soon as FILES is back"
    );
}
