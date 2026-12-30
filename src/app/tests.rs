use super::*;
use std::sync::mpsc;

use crate::persist::TEST_ENV_LOCK as ENV_GUARD;

mod agent_status;
mod copy_mode;
mod mission_control;
mod mouse;
mod orchestration;
mod panes;
mod persistence;
mod program_status;
mod sessions;
mod settings;
mod sidebar;
mod theme;
mod workspaces;
mod worktrees;

fn host_report(bg: [u8; 3]) -> crate::terminal::theme_probe::TerminalColors {
    crate::terminal::theme_probe::TerminalColors {
        fg: [0xee, 0xee, 0xee],
        bg,
        palette: [[0; 3]; 16],
        palette_mask: 1,
    }
}

#[cfg(unix)]
fn api_call_with_workers(
    app: &mut App,
    events: &mpsc::Receiver<AppEvent>,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let (reply, response) = mpsc::channel();
    app.handle_event(AppEvent::Api(ApiRequest {
        id: "test".into(),
        method: method.into(),
        params,
        reply,
    }));
    loop {
        if let Ok(response) = response.try_recv() {
            return serde_json::from_str(&response).unwrap();
        }
        let event = events
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("API worker completion");
        app.handle_event(event);
    }
}

/// Exercise guards for a restore/spawn failure that leaves no layout. Normal
/// user close paths immediately create a neutral home terminal instead.
fn force_empty_session(app: &mut App) {
    let panes: Vec<PaneId> = app
        .workspaces
        .iter()
        .flat_map(|workspace| workspace.tabs.iter())
        .flat_map(|tab| tab.layout.leaves())
        .collect();
    for pane in panes {
        app.drop_leaf_runtime(pane);
    }
    app.workspaces.clear();
    app.active_ws = 0;
}

fn api_call(app: &mut App, method: &str, params: serde_json::Value) -> serde_json::Value {
    let (reply, _rx) = mpsc::channel();
    serde_json::from_str(&app.handle_api(&ApiRequest {
        id: "test".into(),
        method: method.into(),
        params,
        reply,
    }))
    .unwrap()
}

/// The new-pane cwd resolver hands back the chain of directories that still
/// exist, in preference order, and never a directory it has already found
/// missing. Regression for `spawn_cwd`'s old `unwrap_or(root)`, which
/// returned the workspace root even after it failed the existence check.
#[test]
fn spawn_cwds_skips_missing_dirs_and_anchors_on_home() {
    let _env = crate::persist::test_env("spawn-cwds");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    let home = crate::platform::home_dir().expect("the test host has a home directory");
    let missing = std::env::temp_dir().join(format!("luvus-missing-{}", std::process::id()));

    // Both the workspace root and the focused pane's live cwd point at a
    // directory that no longer exists.
    app.workspaces[app.active_ws].cwd = missing.clone();
    let focus = app.layout().focus;
    app.panes
        .get_mut(&focus)
        .expect("the first pane exists")
        .cwd = missing.clone();

    let chain = app.spawn_cwds();
    assert!(
        !chain.contains(&missing),
        "a deleted directory is never handed back: {chain:?}"
    );
    assert!(
        chain.iter().all(|dir| dir.is_dir()),
        "every candidate in the chain still exists: {chain:?}"
    );
    assert_eq!(
        chain.last(),
        Some(&home),
        "the chain anchors on $HOME when nothing nearer survives: {chain:?}"
    );

    // With the opt-out set, an existing workspace root leads the chain and
    // the focused pane's cwd is not consulted.
    let root = std::env::temp_dir();
    app.config.layout.new_pane_to_workspace_root = true;
    app.workspaces[app.active_ws].cwd = root.clone();
    let chain = app.spawn_cwds();
    assert_eq!(
        chain.first(),
        Some(&root),
        "root-first when the opt-out is on: {chain:?}"
    );
}

fn key(c: char, m: KeyModifiers) -> AppEvent {
    AppEvent::Key(KeyEvent::new(KeyCode::Char(c), m))
}

#[test]
fn prefix_chord_variants() {
    let _env = crate::persist::test_env("prefix-chord-variants");
    // Ctrl+Space arrives in different forms across terminals/OSes; each must
    // enter prefix mode and the next key (here `v`) must then split.
    let chords = [
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL), // modern Unix
        KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL), // Ctrl+@ == NUL
        KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),         // bare NUL byte
    ];
    for chord in chords {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.handle_event(AppEvent::Key(chord));
        assert_eq!(
            app.mode,
            Mode::Prefix,
            "chord {:?} should arm the prefix",
            chord.code
        );
        app.handle_event(key('v', KeyModifiers::NONE));
        assert_eq!(
            app.layout().len(),
            2,
            "prefix+v should split after {:?}",
            chord.code
        );
    }
}

#[test]
fn plain_keystroke_does_not_mark_the_ui_dirty() {
    // Typing into a pane must NOT trigger a luvus redraw — the character goes to
    // the shell, whose echo arrives as a separate PtyData event that repaints.
    // Rendering on the keystroke too would double the frame rate while typing.
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    assert!(
        !app.handle_event(key('x', KeyModifiers::NONE)),
        "a plain keystroke forwarded to the pane must not be dirty"
    );
    // The pane's echo of that character is what actually changes the screen.
    let id = app.layout().focus;
    assert!(
        app.handle_event(AppEvent::PtyData(id)),
        "pane output must mark the frame dirty"
    );
    // The prefix chord DOES change the UI (status bar shows PREFIX).
    assert!(
        app.handle_event(key(' ', KeyModifiers::CONTROL)),
        "entering prefix mode must repaint"
    );
}

#[test]
fn pane_osc52_store_queues_pending_clipboard() {
    let _env = crate::persist::test_env("pane-osc52-clipboard");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    if let Ok(mut engine) = app.panes.get(&id).unwrap().engine.lock() {
        engine.advance(b"\x1b]52;c;aGVsbG8tb3NjNTI=\x07");
    }
    assert!(app.handle_event(AppEvent::PtyData(id)));
    assert_eq!(app.pending_clipboard.as_deref(), Some("hello-osc52"));
}

#[test]
fn paste_fills_an_open_text_input_modal_not_the_pane() {
    // Regression: pasting (e.g. an nsec) into a Settings string field leaked
    // to the focused pane instead of the field. A paste while a text-input
    // modal is open must fill that modal.
    let _env = crate::persist::test_env("paste-modal");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.module_setting_edit = Some(crate::app::ModuleSettingEdit {
        module_id: "example.buzz".into(),
        key: "nsec".into(),
        title: "Private key".into(),
        buffer: String::new(),
        secret: true,
    });
    // A paste carrying a newline (multi-line clipboard) — the field is
    // single-line, so control chars are dropped.
    app.handle_event(AppEvent::Paste("nsec1abcdef\n".into()));
    assert_eq!(
        app.module_setting_edit.as_ref().map(|e| e.buffer.as_str()),
        Some("nsec1abcdef"),
        "the paste filled the setting field, newline stripped"
    );
}

#[test]
fn splits_both_directions() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let area = Rect::new(0, 0, 80, 24);

    // `v` → side-by-side (vertical divider): same y, different x.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE));
    let r = app.layout().panes(area);
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].rect.y, r[1].rect.y);
    assert_ne!(r[0].rect.x, r[1].rect.x);

    // `s` → stacked (horizontal divider): a pair sharing x but different y.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('s', KeyModifiers::NONE));
    let r = app.layout().panes(area);
    assert_eq!(r.len(), 3);
    let stacked = r.iter().any(|a| {
        r.iter()
            .any(|b| a.rect.x == b.rect.x && a.rect.y != b.rect.y)
    });
    assert!(stacked, "horizontal-divider split not produced by `s`");
}

#[test]
fn border_only_when_split() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    // Isolate `$LUVUS_HOME` so this renders the *default* layout. Without it
    // the test read the developer's real `~/.luvus` config, so a user who had
    // (say) a right sidebar mounted saw its chrome counted as pane borders —
    // failing alone but passing in a full run, purely because some earlier
    // test's `test_env` had already redirected the global env var.
    let _env = crate::persist::test_env("border-split");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // Borders use ratatui's native box-drawing glyphs, so count cells
    // carrying one of them in the pane area (right of the sidebar).
    let border_cells = |app: &mut App| -> usize {
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| crate::ui::render(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        let px = app.active_frame.pane_area.x;
        buf.content()
            .iter()
            .enumerate()
            .filter(|(i, c)| {
                let x = (*i as u16) % 100;
                x >= px && matches!(c.symbol(), "│" | "─" | "┌" | "┐" | "└" | "┘")
            })
            .count()
    };
    // A lone pane: no border.
    assert_eq!(
        border_cells(&mut app),
        0,
        "single pane should have no border"
    );
    // After a split: the panes are framed.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE));
    assert!(border_cells(&mut app) > 0, "split panes should be bordered");
}

#[test]
fn close_tab_removes_it_and_its_panes() {
    let _env = crate::persist::test_env("close-tab");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE)); // new tab (+ its pane)
    assert_eq!(app.ws().tabs.len(), 2);
    let before = app.panes.len();

    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('X', KeyModifiers::NONE)); // close the tab's only pane → tab drops
    assert_eq!(app.ws().tabs.len(), 1);
    assert!(app.panes.len() < before);
}

/// Build a repo with one commit and a **sibling-path** worktree — the layout
/// the old "Open Worktree" folder picker (which only browsed
/// `~/.luvus/worktrees/`) never showed. Returns `(base, repo, worktree)`.
pub(super) fn repo_with_sibling_worktree(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("luvus-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    let wt = base.join("wt-feature");
    git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "feature",
        wt.to_str().unwrap(),
    ]);
    (base, repo, wt)
}

/// Open the worktree list and apply its scan inline — the bounded worker's
/// job, done synchronously so a test can assert on the rows at once without
/// scheduling duplicate filesystem work.
fn open_worktree_list_now(app: &mut App, repo: &std::path::Path) {
    let generation = app.begin_worktree_list();
    let cwds: Vec<PathBuf> = app.workspaces.iter().map(|w| w.cwd.clone()).collect();
    app.apply_worktree_list(generation, openable_worktrees(repo, &cwds));
}

#[test]
fn toast_shows_then_expires() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.toast.is_none());
    app.show_toast("Copied");
    assert!(app.toast.is_some());
    // Not expired yet → no change.
    assert!(!app.tick_toast(Instant::now()));
    assert!(app.toast.is_some());
    // Past the expiry → cleared, returns true so the loop redraws once.
    assert!(app.tick_toast(Instant::now() + Duration::from_secs(5)));
    assert!(app.toast.is_none());
}

/// With no node open, the UHP must answer with an error rather than
/// indexing an empty `workspaces` and taking the server down. `handle_api`
/// already guards this centrally; the session can now *stay* empty rather
/// than being a brief pre-quit window, so this pins that guard in place.
#[test]
fn node_scoped_api_reports_no_session_instead_of_panicking() {
    let _env = crate::persist::test_env("api-no-node");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;
    force_empty_session(&mut app);
    assert!(app.workspaces.is_empty());

    let call = |app: &mut App, method: &str, params: serde_json::Value| {
        let (reply, _r) = std::sync::mpsc::channel();
        let resp = app.handle_api(&crate::ipc::api::ApiRequest {
            id: "1".into(),
            method: method.into(),
            params,
            reply,
        });
        serde_json::from_str::<serde_json::Value>(&resp).unwrap()
    };

    for method in [
        "workspace.rename",
        "workspace.pin",
        "tab.list",
        "tab.move",
        "tab.swap",
        "tab.close",
        "tab.rename",
        "pane.move",
    ] {
        let res = call(&mut app, method, serde_json::json!({}));
        assert_eq!(
            res.pointer("/error/code").and_then(|v| v.as_str()),
            Some("no_session"),
            "{method} must report the empty session, not panic: {res}"
        );
    }

    // ...but the methods that *open* a node have to get through, or an empty
    // server is a brick only `server stop` can clear. This is the recovery
    // path a client takes when it attaches after a session ended, and the
    // blanket guard used to swallow it.
    let res = call(&mut app, "workspace.list", serde_json::json!({}));
    assert!(
        res.get("error").is_none(),
        "listing nodes with none open is not an error: {res}"
    );

    let res = call(&mut app, "tab.new", serde_json::json!({}));
    assert!(
        res.get("error").is_none(),
        "a tab command from an empty session creates a neutral workspace: {res}"
    );
    assert_eq!(app.workspaces.len(), 1);
    assert_eq!(app.ws().tabs.len(), 1);
    force_empty_session(&mut app);

    let res = call(&mut app, "pane.split", serde_json::json!({}));
    assert!(
        res.get("error").is_none(),
        "a split command from an empty session creates its anchor first: {res}"
    );
    assert_eq!(app.layout().len(), 2);
    force_empty_session(&mut app);

    let dir = std::env::temp_dir().join("luvus-recover-4b1c9f");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let res = call(
        &mut app,
        "workspace.open",
        serde_json::json!({ "path": dir.display().to_string() }),
    );
    assert!(
        res.get("error").is_none(),
        "an empty server must still be able to open a folder: {res}"
    );
    assert_eq!(app.workspaces.len(), 1, "the session is back");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A restore or replacement-shell failure may leave no workspace. Rendering
/// stays safe and does not substitute a landing screen for the terminal.
#[test]
fn an_empty_session_still_renders() {
    let _env = crate::persist::test_env("render-no-node");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;
    force_empty_session(&mut app);
    assert!(app.workspaces.is_empty());
    app.active_frame
        .pane_rects
        .push((PaneId(999), Rect::new(1, 1, 2, 2)));

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        !text.contains("No workspace open") && !text.contains("Open Workspace"),
        "an empty session does not replace Luvus with a landing card"
    );
    assert!(
        app.active_frame.pane_rects.is_empty(),
        "stale terminal hits are cleared"
    );
    assert!(
        app.active_frame.new_ws_rect.is_none(),
        "no synthetic action is rendered"
    );
}

#[test]
fn agents_list_is_global() {
    let _env = crate::persist::test_env("agents-global");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE)); // 2nd tab + its pane
    let ids: Vec<PaneId> = app.panes.keys().copied().collect();
    app.status.get_mut(&ids[0]).unwrap().agent = "claude".into();
    app.status.get_mut(&ids[1]).unwrap().agent = "codex".into();

    let mut term = Terminal::new(TestBackend::new(110, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    // Both agents show even though only one tab is active.
    assert!(text.contains("claude"), "claude agent missing");
    assert!(
        text.contains("codex"),
        "second-tab agent missing from global list"
    );
}

#[test]
fn tabbar_scrolls_when_full() {
    let _env = crate::persist::test_env("tabbar-full");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // This test covers the desktop tab strip. Automatic mobile presentation
    // intentionally replaces it at this width.
    app.config.layout.mobile_width = 0;
    // Add enough tabs to overflow a narrow tab bar.
    for _ in 0..4 {
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('c', KeyModifiers::NONE));
    }
    let mut term = Terminal::new(TestBackend::new(50, 16)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    // Overflowing tabs render scroll arrows, and the active tab stays visible.
    assert!(
        text.contains('‹') || text.contains('›'),
        "scroll arrows missing when tabs overflow"
    );
    assert!(
        text.contains('5'),
        "active tab (5) not visible after scroll"
    );
}

/// An app whose workspaces hold one tab per entry of `tabs`, each with one
/// pane, plus those panes grouped by workspace.
fn app_with_workspaces(tabs: &[usize]) -> (App, Vec<Vec<PaneId>>) {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut panes = Vec::new();
    for (index, count) in tabs.iter().enumerate() {
        if index > 0 {
            let root = crate::persist::config_dir().join(format!("project-{index}"));
            std::fs::create_dir_all(&root).unwrap();
            assert!(app.create_workspace_at(root));
        }
        let mut own = vec![app.layout().focus];
        for _ in 1..*count {
            app.run_cmd(crate::app::keys::Cmd::NewTab);
            own.push(app.layout().focus);
        }
        panes.push(own);
    }
    (app, panes)
}

// docs/54 MC-1: Mission Control opens as a dashboard tab, lists the node's
// live agents, renders them, and Enter jumps back to the agent's pane.
#[test]
/// Every dashboard must survive a hostile terminal. Mission Control lays its
/// rows out in fixed-width columns, which is exactly the shape that panics on
/// a subtract-overflow when the pane is narrower than the columns assume — so
/// render each dashboard, and a file view, from tiny up to wide.
fn dashboards_render_at_extreme_sizes() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("dash-sizes");
    for (w, h) in [
        (20u16, 6u16),
        (24, 8),
        (40, 10),
        (60, 5),
        (80, 24),
        (200, 60),
    ] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(w.max(20), h.max(5), tx).unwrap();
        let focus = app.layout().focus;
        if let Some(st) = app.status.get_mut(&focus) {
            st.agent = "claude".into();
        }

        app.open_mission_control(0);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        app.open_orch_board();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        // …and with a sidebar hidden, which changes every width downstream.
        app.sidebars.left.visible = false;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        app.sidebars.right.visible = false;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    }
}
