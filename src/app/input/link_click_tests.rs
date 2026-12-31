use super::*;
use crate::app::App;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;

const URL: &str = "https://luvus.dev/docs";

/// An app with one pane whose grid holds [`URL`], plus the screen cells that
/// sit on it and on the prose beside it.
struct Fixture {
    app: App,
    term: Terminal<TestBackend>,
    pane: crate::ids::PaneId,
    on_link: (u16, u16),
    off_link: (u16, u16),
}

fn fixture() -> Fixture {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(format!("\x1b[H\x1b[2Jsee {URL} ok\r\n").as_bytes());
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(p, _)| *p == pane)
        .map(|(_, r)| *r)
        .expect("pane content rect");
    Fixture {
        app,
        term,
        pane,
        // "see " is 4 cells, so the URL starts at grid column 4.
        on_link: (content.x + 6, content.y),
        off_link: (content.x + 1, content.y),
    }
}

fn mouse(kind: MouseEventKind, at: (u16, u16), mods: KeyModifiers) -> crate::event::AppEvent {
    crate::event::AppEvent::Mouse(MouseEvent {
        kind,
        column: at.0,
        row: at.1,
        modifiers: mods,
    })
}

fn split_hover_fixture() -> (App, crate::ids::PaneId, crate::ids::PaneId, (u16, u16)) {
    let Fixture {
        mut app,
        mut term,
        pane,
        ..
    } = fixture();
    let other = app
        .split_pane(pane, crate::layout::Axis::Col, false)
        .expect("second pane");
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let rect = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == other)
        .unwrap()
        .1;
    (app, pane, other, (rect.x, rect.y))
}

#[test]
fn hover_focus_is_opt_in_and_requests_a_frame_only_on_transition() {
    let _env = crate::persist::test_env("hover-focus-opt-in");
    let (mut app, first, second, at) = split_hover_fixture();
    assert!(!app.config.layout.focus_follows_mouse);
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);

    app.config.layout.focus_follows_mouse = true;
    assert!(app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE)));
    assert_eq!(app.layout().focus, second);
    assert!(!app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE)));
    assert_eq!(app.focus_history_back.last(), Some(&first));
}

#[test]
fn hover_focus_preserves_commander_input() {
    let _env = crate::persist::test_env("hover-focus-commander");
    let (mut app, first, second, at) = split_hover_fixture();
    app.config.layout.focus_follows_mouse = true;
    app.open_commander();
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);
    app.commander.as_mut().unwrap().focused = false;
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, second);
}

#[test]
fn hover_focus_preserves_native_search_input() {
    let _env = crate::persist::test_env("hover-focus-native-search");
    let (mut app, first, second, at) = split_hover_fixture();
    app.config.layout.focus_follows_mouse = true;
    let path = std::path::PathBuf::from("sample.txt");
    let diff_path = crate::diff::RepoPath::from_path(&path).unwrap();
    let mut views = vec![
        ViewKind::File(crate::files::FileView::new(path.clone())),
        ViewKind::Preview(crate::files::preview::DocumentView::new(
            path,
            crate::files::preview::PreviewKind::Markdown,
        )),
        ViewKind::Diff(Box::new(crate::diff::DiffView::new(
            std::path::PathBuf::from("/repo"),
            crate::diff::DiffKey {
                repo_id: "repo".into(),
                worktree_id: "tree".into(),
                layer: crate::diff::DiffLayer::Worktree,
                old_path: Some(diff_path.clone()),
                new_path: Some(diff_path),
            },
            crate::diff::DiffLayoutPreference::Stack,
            3,
            false,
            false,
        ))),
    ];
    app.panes.remove(&first);
    for mut view in views.drain(..) {
        let search = match &mut view {
            ViewKind::File(view) => &mut view.search,
            ViewKind::Preview(view) => &mut view.search,
            ViewKind::Diff(view) => &mut view.search,
        };
        *search = Some(crate::search::local::LocalSearch::editing());
        app.views.insert(first, view);
        app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
        assert_eq!(app.layout().focus, first);
        app.handle_event(crate::event::AppEvent::Paste("needle".into()));
        let search = match app.views.get(&first).unwrap() {
            ViewKind::File(view) => &view.search,
            ViewKind::Preview(view) => &view.search,
            ViewKind::Diff(view) => &view.search,
        };
        assert_eq!(search.as_ref().unwrap().query, "needle");
    }
    app.views.remove(&first);
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, second);
}

#[test]
fn hover_focus_preserves_the_diff_agent_picker() {
    let _env = crate::persist::test_env("hover-focus-diff-picker");
    let (mut app, first, second, at) = split_hover_fixture();
    app.config.layout.focus_follows_mouse = true;
    let path = crate::diff::RepoPath::from_path(std::path::Path::new("sample.txt")).unwrap();
    let view = crate::diff::DiffView::new(
        std::path::PathBuf::from("/repo"),
        crate::diff::DiffKey {
            repo_id: "repo".into(),
            worktree_id: "tree".into(),
            layer: crate::diff::DiffLayer::Worktree,
            old_path: Some(path.clone()),
            new_path: Some(path),
        },
        crate::diff::DiffLayoutPreference::Stack,
        3,
        false,
        false,
    );
    app.panes.remove(&first);
    app.views.insert(first, ViewKind::Diff(Box::new(view)));
    app.diff_agent_picker = Some(crate::diff::DiffAgentPicker {
        view: first,
        choices: Vec::new(),
        cursor: 0,
        scope: crate::diff::DiffSendScope::CurrentFile,
    });

    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);

    app.diff_agent_picker = None;
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, second);
}

fn sample_diff_view() -> crate::diff::DiffView {
    let path = crate::diff::RepoPath::from_path(std::path::Path::new("sample.txt")).unwrap();
    crate::diff::DiffView::new(
        std::path::PathBuf::from("/repo"),
        crate::diff::DiffKey {
            repo_id: "repo".into(),
            worktree_id: "tree".into(),
            layer: crate::diff::DiffLayer::Worktree,
            old_path: Some(path.clone()),
            new_path: Some(path),
        },
        crate::diff::DiffLayoutPreference::Stack,
        3,
        false,
        false,
    )
}

fn attach_diff_view(app: &mut App, id: crate::ids::PaneId) {
    app.panes.remove(&id);
    app.views
        .insert(id, ViewKind::Diff(Box::new(sample_diff_view())));
}

fn agent_picker(view: crate::ids::PaneId) -> crate::diff::DiffAgentPicker {
    crate::diff::DiffAgentPicker {
        view,
        choices: Vec::new(),
        cursor: 0,
        scope: crate::diff::DiffSendScope::CurrentFile,
    }
}

#[test]
fn closing_a_diff_view_clears_its_agent_picker() {
    let _env = crate::persist::test_env("hover-focus-picker-close");
    let Fixture {
        mut app,
        mut term,
        pane,
        ..
    } = fixture();
    app.config.layout.focus_follows_mouse = true;
    let second = app
        .split_pane(pane, crate::layout::Axis::Col, false)
        .expect("second pane");
    let third = app
        .split_pane(second, crate::layout::Axis::Col, false)
        .expect("third pane");
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    attach_diff_view(&mut app, pane);
    app.diff_agent_picker = Some(agent_picker(pane));

    app.close_pane(pane);
    assert!(
        app.diff_agent_picker.is_none(),
        "the picker does not outlive its view"
    );

    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let focus = app.layout().focus;
    let target = [second, third]
        .into_iter()
        .find(|id| *id != focus)
        .expect("a pane that is not focused");
    let at = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == target)
        .map(|(_, rect)| *rect)
        .expect("the remaining pane is on screen");
    app.handle_event(mouse(
        MouseEventKind::Moved,
        (at.x, at.y),
        KeyModifiers::NONE,
    ));
    assert_eq!(app.layout().focus, target, "hover focus works again");
}

#[test]
fn diff_agent_picker_ignores_keys_from_another_view() {
    let _env = crate::persist::test_env("hover-focus-picker-owner");
    let Fixture {
        mut app,
        mut term,
        pane,
        ..
    } = fixture();
    app.config.layout.focus_follows_mouse = true;
    let other = app
        .split_pane(pane, crate::layout::Axis::Col, false)
        .expect("second view");
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    attach_diff_view(&mut app, pane);
    attach_diff_view(&mut app, other);
    let (workspace, tab) = app
        .pane_location(other)
        .expect("the second view is in a tab");
    app.focus_location(workspace, tab, other);
    assert_eq!(app.layout().focus, other, "the non-owner view holds focus");
    let mut picker = agent_picker(pane);
    picker.choices = vec![
        crate::diff::DiffAgentChoice {
            pane,
            label: "first".into(),
        },
        crate::diff::DiffAgentChoice {
            pane: other,
            label: "second".into(),
        },
    ];
    app.diff_agent_picker = Some(picker);

    // A key the picker consumes itself: without owner scoping this moves its
    // cursor, so a surviving cursor proves the key went to the view instead.
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char('j'),
        KeyModifiers::NONE,
    )));
    let picker = app
        .diff_agent_picker
        .as_ref()
        .expect("another view's keys must not take the picker");
    assert_eq!(picker.cursor, 0, "another view's keys must not move it");
    assert_eq!(
        app.layout().focus,
        other,
        "the key stays with the focused view"
    );

    let at = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("the owning view is on screen");
    app.handle_event(mouse(
        MouseEventKind::Moved,
        (at.x, at.y),
        KeyModifiers::NONE,
    ));
    assert_eq!(
        app.layout().focus,
        pane,
        "hover leaves a view that does not own the picker"
    );
}

#[test]
fn hover_focus_preserves_a_diff_note_draft() {
    let _env = crate::persist::test_env("hover-focus-diff-note");
    let (mut app, first, second, at) = split_hover_fixture();
    app.config.layout.focus_follows_mouse = true;
    let path = crate::diff::RepoPath::from_path(std::path::Path::new("sample.txt")).unwrap();
    let mut view = crate::diff::DiffView::new(
        std::path::PathBuf::from("/repo"),
        crate::diff::DiffKey {
            repo_id: "repo".into(),
            worktree_id: "tree".into(),
            layer: crate::diff::DiffLayer::Worktree,
            old_path: Some(path.clone()),
            new_path: Some(path),
        },
        crate::diff::DiffLayoutPreference::Stack,
        3,
        false,
        false,
    );
    view.note_draft = Some(String::new());
    app.panes.remove(&first);
    app.views.insert(first, ViewKind::Diff(Box::new(view)));

    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    let ViewKind::Diff(view) = app.views.get(&first).unwrap() else {
        panic!("the DIFF view stays attached");
    };
    assert_eq!(view.note_draft.as_deref(), Some("x"));

    app.views.remove(&first);
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, second);
}

#[test]
fn hover_focus_respects_modal_selection_and_drag_ownership() {
    let _env = crate::persist::test_env("hover-focus-ownership");
    let (mut app, first, second, at) = split_hover_fixture();
    app.config.layout.focus_follows_mouse = true;
    app.help_open = true;
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);
    app.help_open = false;
    app.mode = Mode::PaneNavigate;
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);
    app.mode = Mode::Normal;

    let first_rect = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == first)
        .unwrap()
        .1;
    let start = (first_rect.x, first_rect.y);
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        start,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);
    app.clear_selection();
    app.sidebar_resize = Some(crate::app::Side::Left);
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);
    app.sidebar_resize = None;
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, second);
}

#[test]
fn hover_focus_waits_for_a_forwarded_mouse_grab() {
    let _env = crate::persist::test_env("hover-focus-grab");
    let (mut app, first, second, at) = split_hover_fixture();
    app.config.layout.focus_follows_mouse = true;
    enable_mouse_tracking(&app, first);
    let rect = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == first)
        .unwrap()
        .1;
    let start = (rect.x, rect.y);
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Middle),
        start,
        KeyModifiers::NONE,
    ));
    assert!(app.mouse_grab.is_some());
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, first);
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Middle),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE));
    assert_eq!(app.layout().focus, second);
}

#[test]
fn hover_reports_1003_before_focusing_without_marking_input() {
    let _env = crate::persist::test_env("hover-focus-1003");
    let (mut app, first, second, at) = split_hover_fixture();
    app.config.layout.focus_follows_mouse = true;
    let (tx, rx) = std::sync::mpsc::channel();
    let pane = app.panes.get_mut(&second).unwrap();
    pane.replace_input_sender_for_test(tx);
    pane.engine
        .lock()
        .unwrap()
        .advance(b"\x1b[?1003h\x1b[?1006h");
    let before = app.status.get(&second).unwrap().last_input;
    assert!(app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE)));
    assert_eq!(app.layout().focus, second);
    assert_eq!(app.focus_history_back.last(), Some(&first));
    assert_eq!(app.status.get(&second).unwrap().last_input, before);
    match rx.try_recv().expect("1003 hover report") {
        crate::terminal::pty::InputAction::Bytes(bytes) => assert_eq!(bytes, b"\x1b[<35;1;1M"),
        _ => panic!("expected mouse bytes"),
    }
}

/// The feature: `Ctrl`+click a URL in a pane and it goes to the client to be
/// opened. Nothing is spawned here, only queued, which is what lets a remote
/// attach open the browser in front of *you*.
#[test]
fn ctrl_click_on_a_link_queues_it_for_the_client() {
    let _env = crate::persist::test_env("link-click");
    let Fixture {
        mut app, on_link, ..
    } = fixture();
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        on_link,
        KeyModifiers::CONTROL,
    ));
    assert!(app.pending_open_url.is_none(), "not opened on press");
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        on_link,
        KeyModifiers::CONTROL,
    ));
    assert_eq!(app.pending_open_url.as_deref(), Some(URL));
}

/// The gesture it shares a modifier with must survive: `Ctrl`+*drag* is the
/// RESIZE-5 divider grab, so moving off the press cell cancels the link.
#[test]
fn ctrl_drag_from_a_link_resizes_instead_of_opening() {
    let _env = crate::persist::test_env("link-drag");
    let Fixture {
        mut app, on_link, ..
    } = fixture();
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        on_link,
        KeyModifiers::CONTROL,
    ));
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        (on_link.0 + 6, on_link.1 + 3),
        KeyModifiers::CONTROL,
    ));
    // Asserted here, not after the release: the release takes `link_press`
    // either way, so checking it afterwards would pass even if the drag had
    // never handed the gesture over.
    assert!(
        app.link_press.is_none(),
        "moving off the press cell gives the gesture to the resize"
    );
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        (on_link.0 + 6, on_link.1 + 3),
        KeyModifiers::CONTROL,
    ));
    assert!(
        app.pending_open_url.is_none(),
        "a drag is a resize, never a link open"
    );
}

/// A plain click must stay a plain click: agent output is full of URLs, and
/// reaching for a text selection cannot open a browser.
#[test]
fn a_click_without_ctrl_never_opens_anything() {
    let _env = crate::persist::test_env("link-plain");
    let Fixture {
        mut app, on_link, ..
    } = fixture();
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        on_link,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        on_link,
        KeyModifiers::NONE,
    ));
    assert!(app.pending_open_url.is_none());
}

/// `Ctrl`+click on ordinary text is still the divider grab, not a no-op that
/// swallowed the gesture.
#[test]
fn ctrl_click_beside_a_link_opens_nothing() {
    let _env = crate::persist::test_env("link-miss");
    let Fixture {
        mut app, off_link, ..
    } = fixture();
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        off_link,
        KeyModifiers::CONTROL,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        off_link,
        KeyModifiers::CONTROL,
    ));
    assert!(app.pending_open_url.is_none());
    assert!(app.link_press.is_none());
}

/// Holding `Ctrl` lights the link up; letting go puts it out. Motion without
/// the modifier must not scan at all, which is what keeps this off the hot
/// path.
#[test]
fn ctrl_hover_underlines_the_link_and_plain_hover_clears_it() {
    let _env = crate::persist::test_env("link-hover");
    let Fixture {
        mut app,
        mut term,
        on_link,
        off_link,
        ..
    } = fixture();

    for i in 0..10_000 {
        let at = if i % 2 == 0 {
            off_link
        } else {
            (off_link.0 + 1, off_link.1 + 1)
        };
        assert!(
            !app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::NONE)),
            "ordinary pane motion {i} stays clean"
        );
    }
    assert!(app.hover_link.is_none(), "plain hover scans nothing");

    assert!(
        app.handle_event(mouse(MouseEventKind::Moved, on_link, KeyModifiers::CONTROL)),
        "entering a link changes its underline"
    );
    let hl = app.hover_link.as_ref().expect("ctrl hover found the link");
    assert_eq!(hl.target, LinkTarget::Url(URL.to_string()));
    assert!(
        !app.handle_event(mouse(MouseEventKind::Moved, on_link, KeyModifiers::CONTROL)),
        "resting inside the same link does not repaint"
    );

    // It is actually drawn underlined, not merely recorded.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let cell = term.backend().buffer().cell(on_link).unwrap().clone();
    assert!(
        cell.modifier.contains(ratatui::style::Modifier::UNDERLINED),
        "the hovered link renders underlined"
    );

    // Moving off the link, still holding Ctrl, drops it.
    assert!(
        app.handle_event(mouse(
            MouseEventKind::Moved,
            off_link,
            KeyModifiers::CONTROL,
        )),
        "leaving a link removes its underline"
    );
    assert!(app.hover_link.is_none());
}

/// Plain file labels do not carry OSC 8 metadata from the child. Once a
/// deliberate hover resolves one against the pane CWD, the rendered frame
/// must expose that file target to the host terminal instead of letting it
/// guess that a `server/...`-shaped label is an HTTP address.
#[test]
fn ctrl_hover_projects_a_plain_file_path_to_the_host_terminal() {
    let _env = crate::persist::test_env("link-hover-file-projection");
    let (mut app, mut term, at) = fixture_showing("edit Cargo.toml now", 7);
    let pane = app.layout().focus;
    let path = std::env::current_dir().unwrap().join("Cargo.toml");
    let uri = crate::links::file_path_uri(&path).expect("repo path has a file URI");

    assert!(
        !app.active_frame
            .rendered_hyperlinks
            .iter()
            .any(|link| link.uri == uri),
        "plain text has no child-supplied OSC 8 target"
    );
    assert!(app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::CONTROL,)));
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    assert!(
        app.active_frame.rendered_hyperlinks.iter().any(|link| {
            link.pane == pane
                && link.y == at.1
                && link.start <= at.0
                && link.end > at.0
                && link.uri == uri
        }),
        "the host projection must carry the validated local file target"
    );
    assert!(
        app.active_frame
            .rendered_hyperlinks
            .iter()
            .all(|link| !link.uri.starts_with("http://server/")),
        "the host must never receive iTerm2's guessed server URL"
    );
}

#[test]
fn pty_output_invalidates_a_hovered_file_target() {
    let _env = crate::persist::test_env("link-hover-pty-output");
    let (mut app, _term, at) = fixture_showing("edit Cargo.toml now", 7);
    let pane = app.layout().focus;

    assert!(app.handle_event(mouse(MouseEventKind::Moved, at, KeyModifiers::CONTROL,)));
    assert!(app.hover_link.is_some());
    assert_eq!(app.link_scan_at, Some(at));

    assert!(app.handle_event(AppEvent::PtyData(pane)));
    assert!(app.hover_link.is_none());
    assert!(app.link_scan_at.is_none());
    assert!(
        app.force_redraw,
        "clearing a hover must repair decorations outside the damaged PTY rows"
    );
}

#[test]
fn any_motion_forwarding_does_not_mark_luvus_dirty() {
    let _env = crate::persist::test_env("mouse-any-motion-dirty");
    let Fixture {
        mut app,
        pane,
        off_link,
        ..
    } = fixture();

    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[?1003h\x1b[?1006h");
    let mode = app.panes.get(&pane).unwrap().mouse_mode();
    assert!(mode.motion && mode.sgr, "the pane requested 1003 + 1006");

    assert!(
        !app.handle_event(mouse(MouseEventKind::Moved, off_link, KeyModifiers::NONE,)),
        "forwarding hover waits for the child's PtyData instead of rendering early"
    );
}

#[test]
fn context_menu_hover_dirties_only_when_the_highlight_changes() {
    let _env = crate::persist::test_env("menu-hover-dirty");
    let Fixture {
        mut app,
        mut term,
        off_link,
        ..
    } = fixture();

    assert!(app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        off_link,
        KeyModifiers::NONE,
    )));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let rows: Vec<Rect> = app
        .active_frame
        .pane_menu_items
        .iter()
        .map(|(_, rect)| *rect)
        .take(2)
        .collect();
    assert_eq!(rows.len(), 2, "the menu has multiple hoverable rows");
    let first = (rows[0].x + 1, rows[0].y);
    let second = (rows[1].x + 1, rows[1].y);

    assert!(
        app.handle_event(mouse(MouseEventKind::Moved, first, KeyModifiers::NONE)),
        "entering a menu row paints its highlight"
    );
    assert!(
        !app.handle_event(mouse(MouseEventKind::Moved, first, KeyModifiers::NONE)),
        "motion inside the same row leaves the frame unchanged"
    );
    assert!(
        app.handle_event(mouse(MouseEventKind::Moved, second, KeyModifiers::NONE)),
        "crossing rows moves the highlight"
    );
}

#[test]
fn right_clicking_a_tab_opens_its_menu_instead_of_rename() {
    let _env = crate::persist::test_env("tab-right-click-menu");
    let Fixture { mut app, .. } = fixture();
    let tab = Rect::new(4, 0, 10, 1);
    app.active_frame.tab_rects = vec![(0, tab)];

    assert!(app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        (tab.x + 1, tab.y),
        KeyModifiers::NONE,
    )));
    assert!(app.tab_menu.is_some());
    assert!(app.tab_rename.is_none());
}

#[test]
fn wide_orchestration_double_click_jumps_to_the_worker() {
    let _env = crate::persist::test_env("orch-mouse-actions");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(180, 32, tx).unwrap();
    app.orch
        .add_task("mouse task".into(), vec![], vec![], None)
        .unwrap();
    let worker = *app.panes.keys().next().unwrap();
    app.orch.claim("t1", worker.0).unwrap();
    app.open_orch_board();
    let mut term = Terminal::new(TestBackend::new(180, 32)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let rendered: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(rendered.contains("SELECTED TASK · t1"));
    let row = app
        .active_frame
        .orch_hits
        .iter()
        .find_map(|(hit, rect)| matches!(hit, OrchHit::Task(id) if id == "t1").then_some(*rect))
        .expect("task row is clickable");
    let at = (row.x + 1, row.y);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        at,
        KeyModifiers::NONE,
    ));
    assert_eq!(
        app.orch_menu.as_ref().map(|menu| menu.task.as_str()),
        Some("t1")
    );
    assert!(app
        .orch_menu_items("t1")
        .contains(&crate::app::OrchMenuItem::Details));
    app.orch_menu = None;

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert!(!app.active_is_orch());
    assert_eq!(app.layout().focus, worker);
}

fn add_active_agent_automation(app: &mut App) -> (crate::ids::PaneId, String) {
    let pane = app.layout().focus;
    let terminal_id = app
        .panes
        .get(&pane)
        .and_then(|pane| pane.terminal_runtime())
        .expect("test pane has a live terminal")
        .terminal_id;
    app.status.get_mut(&pane).unwrap().agent = "codex".into();
    let workspace_id = app.workspace_of_pane(pane).unwrap().id.clone();
    let definition = app
        .automation
        .create(
            crate::automation::CreateAutomation {
                name: "continue review".into(),
                enabled: true,
                trigger: crate::automation::Trigger::Once {
                    at_utc: 4_000_000_000,
                },
                target: crate::automation::AutomationTarget::ActiveAgent {
                    pane_id: pane.0,
                    terminal_id,
                    if_busy: crate::automation::ActiveAgentBusyPolicy::Wait,
                    durable: None,
                },
                task: crate::automation::TaskTemplate {
                    title: "continue review".into(),
                    prompt: "Review the current changes.".into(),
                    agent_id: "codex".into(),
                    workspace_id,
                    mode: crate::orch::TaskWorkerMode::Workspace,
                    access: crate::automation::AutomationAccess::Workspace,
                    paths: Vec::new(),
                    gate: None,
                },
                policy: crate::automation::AutomationPolicy::default(),
            },
            None,
            10,
        )
        .unwrap();
    (pane, definition.id)
}

#[test]
fn automation_row_opens_details_and_uses_the_live_agent_context() {
    let _env = crate::persist::test_env("automation-row-actions");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let (pane, automation) = add_active_agent_automation(&mut app);
    app.open_orch_board();
    app.orch_view = crate::app::OrchView::Automations;
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let row = app
        .active_frame
        .orch_hits
        .iter()
        .find_map(|(hit, rect)| {
            matches!(hit, OrchHit::Automation(id) if id == &automation).then_some(*rect)
        })
        .expect("automation row is clickable");
    let at = (row.x + 1, row.y);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        at,
        KeyModifiers::NONE,
    ));
    assert!(matches!(
        app.agent_menu.as_ref().map(|menu| menu.target.clone()),
        Some(AgentTarget::Live(target)) if target == pane
    ));
    assert!(app.orch_detail.is_none());
    app.agent_menu = None;

    double_click(&mut app, at);
    assert_eq!(app.orch_detail.as_deref(), Some(automation.as_str()));
    app.handle_orch_detail_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.orch_detail.is_none());
    assert!(!app.active_is_orch());
    assert_eq!(app.layout().focus, pane);
}

#[test]
fn automation_detail_enter_follows_a_live_orch_worker() {
    let _env = crate::persist::test_env("automation-worker-detail");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let worker = app.layout().focus;
    let workspace_id = app.workspaces[0].id.clone();
    let definition = app
        .automation
        .create(
            crate::automation::CreateAutomation {
                name: "scheduled review".into(),
                enabled: true,
                trigger: crate::automation::Trigger::Once {
                    at_utc: 4_000_000_000,
                },
                target: crate::automation::AutomationTarget::NewWorker,
                task: crate::automation::TaskTemplate {
                    title: "scheduled review".into(),
                    prompt: "Review changes".into(),
                    agent_id: "codex".into(),
                    workspace_id,
                    mode: crate::orch::TaskWorkerMode::Workspace,
                    access: crate::automation::AutomationAccess::Workspace,
                    paths: Vec::new(),
                    gate: None,
                },
                policy: crate::automation::AutomationPolicy::default(),
            },
            None,
            10,
        )
        .unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    let task = app
        .orch
        .add_task("scheduled review".into(), Vec::new(), Vec::new(), None)
        .unwrap();
    app.orch.claim(&task.id, worker.0).unwrap();
    app.automation
        .bind_task(&run.id, task.id.clone(), 21)
        .unwrap();
    app.open_orch_board();
    app.open_automation_detail(&definition.id);

    app.handle_orch_detail_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert!(app.orch_detail.is_none());
    assert!(!app.active_is_orch());
    assert_eq!(app.layout().focus, worker);
}

#[test]
fn scheduled_sidebar_uses_detail_on_left_and_agent_menu_on_right() {
    let _env = crate::persist::test_env("automation-sidebar-actions");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let (pane, automation) = add_active_agent_automation(&mut app);
    let row = Rect::new(2, 4, 24, 2);
    app.active_frame.automation_rects = vec![(automation.clone(), row)];
    let at = (row.x + 1, row.y);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        at,
        KeyModifiers::NONE,
    ));
    assert!(matches!(
        app.agent_menu.as_ref().map(|menu| menu.target.clone()),
        Some(AgentTarget::Live(target)) if target == pane
    ));
    assert!(app.orch_detail.is_none());
    app.agent_menu = None;

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert_eq!(app.orch_detail.as_deref(), Some(automation.as_str()));
    assert!(app.agent_menu.is_none());
}

#[test]
fn scheduled_sidebar_opens_automation_menu_without_a_live_pane() {
    let _env = crate::persist::test_env("automation-sidebar-placeholder-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let workspace_id = app.workspaces[0].id.clone();
    let definition = app
        .automation
        .create(
            crate::automation::CreateAutomation {
                name: "scheduled review".into(),
                enabled: true,
                trigger: crate::automation::Trigger::Once {
                    at_utc: 4_000_000_000,
                },
                target: crate::automation::AutomationTarget::NewWorker,
                task: crate::automation::TaskTemplate {
                    title: "scheduled review".into(),
                    prompt: "Review changes".into(),
                    agent_id: "codex".into(),
                    workspace_id,
                    mode: crate::orch::TaskWorkerMode::Workspace,
                    access: crate::automation::AutomationAccess::Workspace,
                    paths: Vec::new(),
                    gate: None,
                },
                policy: crate::automation::AutomationPolicy::default(),
            },
            None,
            10,
        )
        .unwrap();
    let row = Rect::new(2, 4, 24, 2);
    app.active_frame.automation_rects = vec![(definition.id.clone(), row)];

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        (row.x + 1, row.y),
        KeyModifiers::NONE,
    ));

    let menu = app.agent_menu.as_ref().expect("automation menu opens");
    assert_eq!(menu.target, AgentTarget::Automation(definition.id.clone()));
    let items = app.agent_menu_items(menu.target.clone());
    assert!(items.contains(&crate::app::AgentMenuItem::AutomationDetails));
    assert!(items.contains(&crate::app::AgentMenuItem::AutomationRun));
    assert!(items.contains(&crate::app::AgentMenuItem::AutomationToggle));
    assert!(items.contains(&crate::app::AgentMenuItem::AutomationDelete));
    assert!(app.orch_detail.is_none());

    app.agent_menu_action(crate::app::AgentMenuItem::AutomationDetails);
    assert_eq!(app.orch_detail.as_deref(), Some(definition.id.as_str()));
    assert!(app.agent_menu.is_none());
}

#[test]
fn new_task_form_stays_open_inside_and_closes_on_its_backdrop() {
    let _env = crate::persist::test_env("orch-form-backdrop");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    app.open_orch_board();
    app.open_orch_form();
    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let modal = app
        .active_frame
        .orch_hits
        .iter()
        .find_map(|(hit, rect)| matches!(hit, OrchHit::FormModal).then_some(*rect))
        .expect("new-task modal surface is published");

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        (modal.x, modal.y),
        KeyModifiers::NONE,
    ));
    assert!(
        app.orch_form.is_some(),
        "a click inside keeps the form open"
    );

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        (modal.x.saturating_sub(1), modal.y),
        KeyModifiers::NONE,
    ));
    assert!(
        app.orch_form.is_none(),
        "a click on the dimmed backdrop closes the form"
    );
}

#[test]
fn narrow_orchestration_double_click_also_jumps_to_the_worker() {
    let _env = crate::persist::test_env("orch-narrow-details");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 28, tx).unwrap();
    app.orch
        .add_task("narrow task".into(), vec![], vec![], None)
        .unwrap();
    let worker = *app.panes.keys().next().unwrap();
    app.orch.claim("t1", worker.0).unwrap();
    app.open_orch_board();
    let mut term = Terminal::new(TestBackend::new(80, 28)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let row = app
        .active_frame
        .orch_hits
        .iter()
        .find_map(|(hit, rect)| matches!(hit, OrchHit::Task(id) if id == "t1").then_some(*rect))
        .expect("task row is clickable");
    let at = (row.x + 1, row.y);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));

    assert!(!app.active_is_orch());
    assert_eq!(app.layout().focus, worker);
}

#[test]
fn tab_menu_renders_swap_with_submenu_for_other_tabs() {
    let _env = crate::persist::test_env("tab-switch-submenu");
    let Fixture {
        mut app, mut term, ..
    } = fixture();
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let first_tab = app
        .active_frame
        .tab_rects
        .iter()
        .find(|(index, _)| *index == 0)
        .map(|(_, rect)| *rect)
        .expect("first tab is visible");

    assert!(app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        (first_tab.x + 1, first_tab.y),
        KeyModifiers::NONE,
    )));
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let switch_row = app
        .active_frame
        .tab_menu_items
        .iter()
        .find(|(item, _)| *item == TabMenuItem::SwapWith)
        .map(|(_, rect)| *rect)
        .expect("Swap With row");

    assert!(app.handle_event(mouse(
        MouseEventKind::Moved,
        (switch_row.x + 1, switch_row.y),
        KeyModifiers::NONE,
    )));
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert_eq!(
        app.active_frame.tab_menu_swap_rects.len(),
        1,
        "the other tab is available in the submenu"
    );
}

/// A fixture whose pane grid holds `text`, plus the screen cell sitting on
/// the token that starts at `at` characters in.
fn fixture_showing(text: &str, at: u16) -> (App, Terminal<TestBackend>, (u16, u16)) {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(format!("\x1b[H\x1b[2J{text}\r\n").as_bytes());
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(p, _)| *p == pane)
        .map(|(_, r)| *r)
        .expect("pane content rect");
    (app, term, (content.x + at, content.y))
}

/// A fixture whose visible label and OSC 8 target intentionally differ.
fn fixture_showing_osc8(
    label: &str,
    uri: &str,
    at: u16,
) -> (App, Terminal<TestBackend>, (u16, u16)) {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let pane = app.layout().focus;
    let sequence = format!("\x1b[H\x1b[2J\x1b]8;id=agent;{uri}\x1b\\{label}\x1b]8;;\x1b\\\r\n");
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(sequence.as_bytes());
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(p, _)| *p == pane)
        .map(|(_, r)| *r)
        .expect("pane content rect");
    (app, term, (content.x + at, content.y))
}

fn double_click(app: &mut App, at: (u16, u16)) {
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
}

/// `Ctrl`+click a path, then return the view it landed on. Tests run from
/// the repo root, so `Cargo.toml` is a real relative path from the pane's
/// working directory.
fn click_cargo_toml(mods: KeyModifiers) -> (App, crate::ids::PaneId, usize) {
    let (mut app, _t, at) = fixture_showing("edit Cargo.toml now", 7);
    let tabs = app.ws().tabs.len();
    app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), at, mods));
    app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), at, mods));
    assert!(
        app.pending_open_url.is_none(),
        "a file never goes to the browser"
    );
    let id = app.layout().focus;
    match app.views.get(&id) {
        Some(crate::app::ViewKind::File(v)) => {
            assert!(v.path.ends_with("Cargo.toml"), "showing {:?}", v.path)
        }
        _ => panic!("the focus is a file view"),
    }
    (app, id, tabs)
}

/// A path an agent printed opens **in luvus**, not at the OS — and where
/// `File click behavior` says, which by default is the preview pane beside
/// the pane that printed it, so the agent stays on screen.
#[test]
fn ctrl_click_on_a_file_path_previews_it_beside_the_pane() {
    let _env = crate::persist::test_env("link-file");
    let (app, id, tabs) = click_cargo_toml(KeyModifiers::CONTROL);
    assert_eq!(app.ws().tabs.len(), tabs, "no new tab");
    assert!(app.preview_views.contains(&id), "it is the preview pane");
}

#[test]
fn super_click_on_a_file_path_uses_the_same_native_preview() {
    let _env = crate::persist::test_env("link-file-super");
    let (app, id, tabs) = click_cargo_toml(KeyModifiers::SUPER);
    assert_eq!(app.ws().tabs.len(), tabs, "no new tab");
    assert!(app.preview_views.contains(&id), "it is the preview pane");
}

#[test]
fn osc8_file_target_overrides_a_domain_shaped_label() {
    let _env = crate::persist::test_env("link-osc8-file");
    let path = std::env::current_dir().unwrap().join("Cargo.toml");
    let uri = format!("file://{}", path.display());
    let (app, _term, at) = fixture_showing_osc8("luvus.dev", &uri, 2);

    match app.link_at_screen(at.0, at.1).map(|hover| hover.target) {
        Some(LinkTarget::File {
            path: target,
            line: None,
        }) => assert_eq!(target, path),
        other => panic!("OSC 8 file target must win over its label, got {other:?}"),
    }
    assert!(app.pending_open_url.is_none());
}

#[test]
fn osc8_file_target_overrides_server_prefixed_mjs_label() {
    let _env = crate::persist::test_env("link-osc8-mjs");
    let path = std::env::current_dir().unwrap().join("Cargo.toml");
    let uri = format!("file://{}", path.display());
    let (app, _term, at) = fixture_showing_osc8(
        "server/scripts/reconcile-communication-deliveries.mjs",
        &uri,
        8,
    );

    assert!(
        app.active_frame
            .rendered_hyperlinks
            .iter()
            .any(|link| link.uri == uri),
        "the thin-client projection retains the authoritative OSC 8 target"
    );
    assert!(matches!(
        app.link_at_screen(at.0, at.1).map(|hover| hover.target),
        Some(LinkTarget::File { path: target, line: None }) if target == path
    ));
}

#[test]
fn osc8_file_label_preserves_a_visible_line_number() {
    let _env = crate::persist::test_env("link-osc8-line");
    let path = std::env::current_dir().unwrap().join("Cargo.toml");
    let uri = format!("file://{}", path.display());
    let (app, _term, at) = fixture_showing_osc8("Cargo.toml:42", &uri, 3);

    assert!(matches!(
        app.link_at_screen(at.0, at.1).map(|hover| hover.target),
        Some(LinkTarget::File {
            path: target,
            line: Some(42)
        }) if target == path
    ));
}

#[test]
fn unsupported_osc8_target_is_inert_without_label_fallback() {
    let _env = crate::persist::test_env("link-osc8-inert");
    let (app, _term, at) = fixture_showing_osc8("luvus.dev", "vscode://file/repo/main.rs", 2);

    assert_eq!(app.link_at_screen(at.0, at.1), None);
}

#[test]
fn http_osc8_target_opens_even_when_its_label_looks_like_a_file() {
    let _env = crate::persist::test_env("link-osc8-http");
    let (app, _term, at) = fixture_showing_osc8("Cargo.toml", "https://example.com/actual", 2);

    assert_eq!(
        app.link_at_screen(at.0, at.1).map(|hover| hover.target),
        Some(LinkTarget::Url("https://example.com/actual".into()))
    );
}

/// `Open in tab` is the other click behavior, and the only placement that
/// can reach a configured editor: the tab path is unchanged for it.
#[test]
fn ctrl_click_on_a_file_path_opens_a_tab_when_that_is_the_click_behavior() {
    let _env = crate::persist::test_env("link-file-tab");
    let (mut app, _t, at) = fixture_showing("edit Cargo.toml now", 7);
    app.config.layout.file_click = crate::config::FILE_CLICK_TAB.to_string();
    let tabs = app.ws().tabs.len();
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::CONTROL,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::CONTROL,
    ));
    assert_eq!(app.ws().tabs.len(), tabs + 1, "opened in a new tab");
    let id = app.layout().focus;
    assert!(
        matches!(app.views.get(&id), Some(crate::app::ViewKind::File(v)) if v.path.ends_with("Cargo.toml")),
        "the new tab holds the file"
    );
    assert!(!app.preview_views.contains(&id), "a tab is permanent");
}

/// `Ctrl`+`Shift`+click is the tree's `Shift`+click: a permanent pane
/// beside the focus, whatever the click behavior is set to.
#[test]
fn ctrl_shift_click_on_a_file_path_opens_a_permanent_pane_beside() {
    let _env = crate::persist::test_env("link-file-beside");
    let (app, id, tabs) = click_cargo_toml(KeyModifiers::CONTROL | KeyModifiers::SHIFT);
    assert_eq!(app.ws().tabs.len(), tabs, "no new tab");
    assert!(!app.preview_views.contains(&id), "not the recycled preview");
    assert!(
        app.layout().leaves().len() >= 2,
        "split beside the pane that printed the path"
    );
}

/// `src/main.rs:42` is one reference: the whole thing underlines, the path
/// resolves without the suffix, and the viewer lands on that line.
#[test]
fn a_line_suffix_scrolls_the_viewer_to_that_line() {
    let _env = crate::persist::test_env("link-line");
    let (mut app, _t, at) = fixture_showing("at src/main.rs:42:7 boom", 5);

    let h = app.link_at_screen(at.0, at.1).expect("resolved");
    assert!(
        matches!(&h.target, LinkTarget::File { line: Some(42), .. }),
        "got {:?}",
        h.target
    );
    // The underline covers the whole reference including `:42:7`, not just the
    // path. `covers` is in *grid* coordinates: the token runs cols 3..=18.
    assert!(h.link.covers(3, 0), "underline starts at the path");
    assert!(h.link.covers(18, 0), "underline reaches the end of :42:7");
    assert!(!h.link.covers(19, 0), "and stops there");

    app.activate_link(h.target);
    let id = app.layout().focus;
    match app.views.get(&id) {
        Some(crate::app::ViewKind::File(v)) => assert_eq!(v.scroll, 41),
        _ => panic!("a file view opened"),
    }
}

/// The existence check is what makes paths safe to click: text that merely
/// looks like a path must not light up, and a directory is not a file.
#[test]
fn only_paths_that_exist_as_files_resolve() {
    let _env = crate::persist::test_env("link-real");
    for (text, at) in [("see nope/missing.rs ok", 4), ("see src ok", 4)] {
        let (app, _t, cell) = fixture_showing(text, at);
        assert!(
            app.link_at_screen(cell.0, cell.1).is_none(),
            "{text:?} must not resolve"
        );
    }
}

/// A bare domain is as clickable as a written-out URL, and gets `https://`.
#[test]
fn ctrl_click_on_a_bare_domain_opens_it_over_https() {
    let _env = crate::persist::test_env("link-domain");
    let (mut app, _t, at) = fixture_showing("visit luvus.dev/docs now", 8);
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::CONTROL,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::CONTROL,
    ));
    assert_eq!(
        app.pending_open_url.as_deref(),
        Some("https://luvus.dev/docs")
    );
}

/// A dev server URL is the other half of what agents print, and it is `http`.
#[test]
fn a_localhost_port_opens_over_plain_http() {
    let _env = crate::persist::test_env("link-local");
    let (app, _t, at) = fixture_showing("Server running at localhost:3000", 20);
    assert_eq!(
        app.link_at_screen(at.0, at.1).map(|h| h.target),
        Some(LinkTarget::Url("http://localhost:3000".into()))
    );
}

/// The genuine ambiguity: `.rs` is Serbia and `.md` is Moldova, so a source
/// filename is also a valid domain. A file that exists wins; the identical
/// token resolves to a domain only when there is no such file.
#[test]
fn an_existing_file_beats_a_domain_of_the_same_name() {
    let _env = crate::persist::test_env("link-ambig");

    // `Cargo.toml` is really there (tests run from the repo root).
    let (app, _t, at) = fixture_showing("see Cargo.toml here", 6);
    match app.link_at_screen(at.0, at.1).map(|h| h.target) {
        Some(LinkTarget::File { path, .. }) => assert!(path.ends_with("Cargo.toml")),
        other => panic!("an existing file must win, got {other:?}"),
    }

    // Same shape, no such file, and `.dev` is a domain — so it is a link.
    let (app, _t, at) = fixture_showing("see luvus.dev here", 6);
    assert_eq!(
        app.link_at_screen(at.0, at.1).map(|h| h.target),
        Some(LinkTarget::Url("https://luvus.dev".into()))
    );

    // Same shape again, no such file and no known TLD — inert either way.
    let (app, _t, at) = fixture_showing("see absent.txt here", 6);
    assert_eq!(app.link_at_screen(at.0, at.1).map(|h| h.target), None);
}

/// The right-click row is the discoverable path, and it must carry the URL
/// that was under the *click*, not whatever the grid says later.
#[test]
fn the_context_menu_offers_open_link_only_over_a_link() {
    let _env = crate::persist::test_env("link-menu");
    let Fixture {
        mut app,
        pane: id,
        on_link,
        off_link,
        ..
    } = fixture();

    app.open_pane_menu(id, off_link.0, off_link.1);
    assert!(
        !app.pane_menu_items().contains(&PaneMenuItem::OpenLink),
        "no row when the click missed a link"
    );

    app.open_pane_menu(id, on_link.0, on_link.1);
    assert_eq!(
        app.pane_menu.as_ref().unwrap().link,
        Some(LinkTarget::Url(URL.to_string())),
        "the URL is snapshotted at open"
    );
    assert!(app.pane_menu_items().contains(&PaneMenuItem::OpenLink));
    app.pane_menu_action(PaneMenuItem::OpenLink);
    assert_eq!(app.pending_open_url.as_deref(), Some(URL));
}

#[test]
fn keyboard_pane_menu_ignores_a_link_drawn_at_the_pane_center() {
    let _env = crate::persist::test_env("pane-menu-center-link");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let pane = app.layout().focus;
    let pane_rect = app
        .active_frame
        .pane_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .expect("pane geometry")
        .1;
    let center = (
        pane_rect.x.saturating_add(pane_rect.width / 2),
        pane_rect.y.saturating_add(pane_rect.height / 2),
    );
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .expect("pane content")
        .1;
    assert!(
        center.0 >= content.x
            && center.0 < content.right()
            && center.1 >= content.y
            && center.1 < content.bottom(),
        "the pane center must land in its terminal grid"
    );
    let grid_col = center.0 - content.x;
    let grid_row = center.1 - content.y;
    let start = grid_col.saturating_sub(8);
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(format!("\x1b[{};{}H{URL}", grid_row + 1, start + 1).as_bytes());
    assert!(
        app.link_at_screen(center.0, center.1).is_some(),
        "the center cell is a real link"
    );

    app.open_focused_pane_menu();
    assert!(app.pane_menu.as_ref().unwrap().link.is_none());
    assert!(!app.pane_menu_items().contains(&PaneMenuItem::OpenLink));
    assert!(!app.pane_menu_items().contains(&PaneMenuItem::OpenFile));

    app.open_pane_menu(pane, center.0, center.1);
    assert_eq!(
        app.pane_menu.as_ref().unwrap().link,
        Some(LinkTarget::Url(URL.to_string())),
        "a right-click on the same cell still offers the link"
    );
    assert!(app.pane_menu_items().contains(&PaneMenuItem::OpenLink));
}

/// The double-click fallback: the whitespace-delimited word under a cell,
/// with the single span it covers. Used when a cell isn't a path or URL.
#[test]
fn word_at_grid_takes_the_whitespace_word_under_the_cell() {
    let rows = crate::terminal::vt::AlignedRows::from_rows(vec!["  foo(bar) baz  ".to_string()]);
    // Anywhere inside the token grabs the whole whitespace-delimited run,
    // punctuation included, and reports its exact span.
    for col in 2..=9 {
        assert_eq!(
            word_at_grid(&rows, col, 0),
            Some(("foo(bar)".to_string(), vec![(0, 2, 10)])),
            "col {col}"
        );
    }
    // A neighbouring word is its own token.
    assert_eq!(
        word_at_grid(&rows, 11, 0),
        Some(("baz".to_string(), vec![(0, 11, 14)]))
    );
    // Whitespace and out-of-range cells copy nothing.
    assert_eq!(word_at_grid(&rows, 1, 0), None, "leading blank");
    assert_eq!(word_at_grid(&rows, 10, 0), None, "gap between words");
    assert_eq!(word_at_grid(&rows, 99, 0), None, "past the line");
    assert_eq!(word_at_grid(&rows, 0, 5), None, "past the last row");
}

#[test]
fn word_at_grid_keeps_wide_glyph_cells_in_one_word() {
    let spacer = crate::terminal::vt::ALIGNED_WIDE_CELL;
    let rows = crate::terminal::vt::AlignedRows::from_rows(vec![format!(
        "你{spacer}好{spacer} code 编{spacer}码{spacer}42"
    )]);

    for col in 0..4 {
        assert_eq!(
            word_at_grid(&rows, col, 0),
            Some(("你好".to_string(), vec![(0, 0, 4)])),
            "either cell of each CJK glyph selects the complete word at col {col}"
        );
    }
    for col in 10..16 {
        assert_eq!(
            word_at_grid(&rows, col, 0),
            Some(("编码42".to_string(), vec![(0, 10, 16)])),
            "mixed wide and narrow characters remain one word at col {col}"
        );
    }
}

#[test]
fn copy_link_at_grid_keeps_unicode_paths_complete() {
    let spacer = crate::terminal::vt::ALIGNED_WIDE_CELL;
    let rows = crate::terminal::vt::AlignedRows::from_rows(vec![format!(
        "dir/日{spacer}本{spacer}語{spacer}.rs next"
    )]);

    for col in 0..13 {
        assert_eq!(
            copy_link_at_grid(&rows, col, 0),
            Some(("dir/日本語.rs".to_string(), vec![(0, 0, 13)])),
            "the complete Unicode path is copied from physical column {col}"
        );
    }
}

#[test]
fn mouse_drag_copy_preserves_selected_terminal_cells() {
    let _env = crate::persist::test_env("mouse-copy-pane-margin");
    let source = " Morning arrives without ceremony,\r\n a thin gold line on the edge of the glass.\r\n The kettle speaks in its private language,";
    let (mut app, mut term, _) = fixture_showing(source, 0);
    // Hide the sidebars so the test deliberately starts at the pane's
    // leftmost content cell, matching the screenshot case.
    app.sidebars.left.visible = false;
    app.sidebars.right.visible = false;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    let start = (content.x, content.y);
    let end = (
        start.0
            + " The kettle speaks in its private language,"
                .chars()
                .count() as u16
            - 1,
        start.1 + 2,
    );

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        start,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        end,
        KeyModifiers::NONE,
    ));
    assert!(app.selection.is_some(), "the drag created a selection");
    assert_eq!(
        app.selection_text().as_deref(),
        Some(
            " Morning arrives without ceremony,\n a thin gold line on the edge of the glass.\n The kettle speaks in its private language,"
        )
    );
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        end,
        KeyModifiers::NONE,
    ));

    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some(
            " Morning arrives without ceremony,\n a thin gold line on the edge of the glass.\n The kettle speaks in its private language,"
        )
    );
    assert!(
        app.selection.is_some(),
        "the copied drag keeps its highlight briefly"
    );
    assert!(
        !app.tick_copy_highlight(Instant::now()),
        "the highlight stays until the toast cadence elapses"
    );
    assert!(app.selection.is_some());
    assert!(
        app.tick_copy_highlight(Instant::now() + COPY_HIGHLIGHT_DURATION),
        "the highlight clears once the timer expires"
    );
    assert!(app.selection.is_none());
}

#[test]
fn mouse_auto_copy_preserves_reverse_wide_character_selection() {
    let _env = crate::persist::test_env("mouse-copy-wide-unicode");
    let (mut app, _term, _) = fixture_showing("你好，hello.", 0);
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    let (visible_top, row_count) = app
        .panes
        .get(&pane)
        .and_then(|pane| pane.retained_viewport())
        .expect("retained viewport");
    let row = (visible_top..row_count)
        .find(|row| {
            app.panes
                .get(&pane)
                .and_then(|pane| pane.retained_row_text(*row))
                .as_deref()
                == Some("你好，hello.")
        })
        .expect("fixture row");
    let screen_row = content.y + (row - visible_top) as u16;
    let left = (content.x, screen_row);
    let right = (content.x + 3, screen_row);
    app.selection = Some(crate::app::Selection {
        pane,
        content,
        anchor: right,
        cursor: left,
        retained: Some(crate::app::RetainedSelection {
            anchor: (row, 3),
            cursor: (row, 0),
        }),
        scrolled: false,
        dragging: true,
    });

    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        left,
        KeyModifiers::NONE,
    ));

    assert_eq!(app.pending_clipboard.as_deref(), Some("你好"));
}

#[test]
fn visible_selection_fallback_preserves_wide_characters() {
    let _env = crate::persist::test_env("mouse-copy-wide-visible-fallback");
    let text = format!("{}你好，hello.", "history\r\n".repeat(80));
    let (mut app, _term, _) = fixture_showing(&text, 0);
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    let visible_row = {
        let pane = app.panes.get(&pane).expect("pane");
        let mut engine = pane.engine.lock().expect("engine");
        engine.scroll(1);
        assert_eq!(engine.scroll_offset(), 1);
        engine
            .visible_rows()
            .iter()
            .position(|row| row.trim_end() == "你好，hello.")
            .expect("visible fixture row")
    };
    app.selection = Some(crate::app::Selection {
        pane,
        content,
        anchor: (content.x, content.y + visible_row as u16),
        cursor: (content.x + 3, content.y + visible_row as u16),
        retained: None,
        scrolled: false,
        dragging: false,
    });

    assert_eq!(app.selection_text().as_deref(), Some("你好"));
}

/// A title-strip click must never arm the double-click detector. Otherwise a
/// following body click one row down is read as a double-click, copies the
/// token under it, and `return`s before the focus cascade — the exact shape
/// that failed Linux CI in `stacked_bottom_pane_title_zoom_and_body_are_all_clickable`.
/// Here it is pinned deterministically by putting a token under the body cell,
/// so a regressed detector copies on every platform instead of only where the
/// body cell happens to be non-empty.
#[test]
fn a_title_click_then_a_body_click_focuses_the_pane_not_a_double_click() {
    let _env = crate::persist::test_env("title-then-body-focus");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let top = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::SplitDown);
    let bottom = app.layout().focus;
    assert_ne!(top, bottom);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    // A token under the bottom pane's body: a false double-click would copy it.
    app.panes
        .get(&bottom)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[H\x1b[2Jhello");
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let (_, title) = *app
        .active_frame
        .pane_title_rects
        .iter()
        .max_by_key(|(_, r)| r.y)
        .expect("bottom pane has a title strip");
    let body = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == bottom)
        .map(|(_, r)| *r)
        .expect("bottom pane has a content rect");
    // Same column, and the body sits one row under the title, so a detector
    // that armed on the title would read the body click as a double-click.
    let col = body.x + 1;
    assert!(
        body.y.abs_diff(title.y) <= 1,
        "body is adjacent to the title"
    );

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        (col, title.y),
        KeyModifiers::NONE,
    ));
    assert!(
        app.cmd_inspect.is_none(),
        "the title click did not open the command overlay"
    );
    assert_eq!(
        app.layout().focus,
        bottom,
        "the title click focused the pane"
    );
    // Reset focus *after* the title click, so only the body click can move it.
    app.layout_mut().focus = top;
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        (col, body.y),
        KeyModifiers::NONE,
    ));

    assert_eq!(
        app.layout().focus,
        bottom,
        "the body click focused the pane instead of being a double-click"
    );
    assert!(
        app.pending_clipboard.is_none(),
        "the body click did not copy — it was not a double-click"
    );
}

/// A real timed double-click (press, release, press) copies the word under the
/// cursor; a lone press first copies nothing.
#[test]
fn a_double_click_copies_the_word_under_the_cursor() {
    let _env = crate::persist::test_env("double-click-copy");
    // Click the second word, well clear of the sidebar-resize divider at the
    // pane's left edge (a press there grabs the divider, not the grid).
    let (mut app, _t, at) = fixture_showing("hello world", 6);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert!(
        app.pending_clipboard.is_none(),
        "one press and release copies nothing"
    );

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some("world"),
        "the second press copies the whitespace word"
    );
    assert!(app.selection.is_some(), "and highlights it");
    let clear_at = app
        .selection_clear_at
        .expect("the second press schedules highlight expiry");

    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert!(!app.dbl_click_release, "release closes the gesture");
    assert_eq!(
        app.selection_clear_at,
        Some(clear_at),
        "release does not restart the press-time expiry"
    );
    assert!(app.tick_copy_highlight(clear_at));
    assert!(app.selection.is_none(), "the press-time deadline clears it");
}

#[test]
fn a_new_left_press_clears_a_copied_highlight_before_overlay_handling() {
    let _env = crate::persist::test_env("copy-highlight-overlay-click");
    let (mut app, _t, at) = fixture_showing("hello world", 6);
    let end = (at.0 + 4, at.1);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        end,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        end,
        KeyModifiers::NONE,
    ));
    assert!(app.selection.is_some(), "the copied drag is highlighted");
    assert!(
        app.selection_clear_at.is_some(),
        "the copied drag has a pending expiry"
    );

    // The help overlay returns near the start of `apply_mouse`. Its click
    // must still replace the delayed terminal highlight immediately.
    app.help_open = true;
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        (0, 0),
        KeyModifiers::NONE,
    ));
    assert!(!app.help_open, "the overlay handled the click");
    assert!(app.selection.is_none(), "the old highlight cleared first");
    assert!(
        app.selection_clear_at.is_none(),
        "its obsolete timer cleared with it"
    );
}

#[test]
fn a_double_click_copies_a_word_from_a_native_file_view() {
    let _env = crate::persist::test_env("double-click-file-view");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    let mut view = crate::files::FileView::new(PathBuf::from("sample.txt"));
    view.wrap = false;
    view.apply(crate::files::FileLoad::Text(vec![
        "你好 file-view world".into()
    ]));
    app.panes.remove(&pane);
    app.views.insert(pane, crate::app::ViewKind::File(view));

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("file content rect");
    let text_x = content.x + crate::files::gutter_width(1) + 1;

    // Two wide glyphs occupy four cells before the separating space.
    double_click(&mut app, (text_x + 6, content.y));

    assert_eq!(app.pending_clipboard.as_deref(), Some("file-view"));
    assert!(
        app.selection.is_some(),
        "the copied file word is highlighted"
    );
}

#[test]
fn a_double_click_copies_a_word_from_a_document_preview() {
    use crate::files::preview::{
        layout, Block, DocumentView, LayoutKey, PreviewDocument, PreviewKind, PreviewLoad,
    };

    let _env = crate::persist::test_env("double-click-document-preview");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    let source = Arc::<str>::from("hello rendered-preview world");
    let document = Arc::new(PreviewDocument::new(
        Arc::clone(&source),
        vec![Block::Code {
            language: None,
            text: source.to_string(),
            range: 0..source.len(),
        }],
    ));
    let mut view = DocumentView::new(PathBuf::from("README.md"), PreviewKind::Markdown);
    view.apply(PreviewLoad::Ready(Arc::clone(&document)));
    app.panes.remove(&pane);
    app.views.insert(pane, crate::app::ViewKind::Preview(view));

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("preview content rect");
    let key = LayoutKey {
        width: content.width,
        ascii: false,
    };
    if let Some(crate::app::ViewKind::Preview(view)) = app.views.get_mut(&pane) {
        view.apply_layout(key, Arc::new(layout::build(document, key)));
    }
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    // Code preview rows have a two-cell presentation indent.
    double_click(&mut app, (content.x + 2 + 7, content.y));

    assert_eq!(app.pending_clipboard.as_deref(), Some("rendered-preview"));
    assert!(
        app.selection.is_some(),
        "the copied preview word is highlighted"
    );
}

/// The wide-character case for copying: a CJK glyph before a token shifts every
/// following terminal column by its spacer cell, so both the copied text and
/// the highlight must be addressed by cell column, not string index.
#[test]
fn a_double_click_copies_a_token_after_wide_characters() {
    let _env = crate::persist::test_env("double-click-copy-wide");
    // 你(cols 0-1) 好(cols 2-3) space(col 4), then src/main.rs at cols 5..16.
    let (mut app, _t, at) = fixture_showing("你好 src/main.rs", 5);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));

    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some("src/main.rs"),
        "the whole path copies, not a wide-char-shifted fragment"
    );
    let sel = app.selection.expect("the copied path is highlighted");
    assert_eq!(
        (sel.anchor, sel.cursor),
        ((at.0, at.1), (at.0 + 10, at.1)),
        "the highlight covers the path's true cells (cols 5..16)"
    );
}

/// Double-clicking either terminal cell of a wide glyph copies its complete
/// whitespace-delimited word, without leaking the internal cell marker.
#[test]
fn a_double_click_copies_a_wide_character_word() {
    let _env = crate::persist::test_env("double-click-copy-wide-word");
    // Click the continuation cell of `你`; `你好` occupies cols 0..4.
    let (mut app, _t, at) = fixture_showing("你好 next", 1);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));

    assert_eq!(app.pending_clipboard.as_deref(), Some("你好"));
    let sel = app.selection.expect("the full wide word is highlighted");
    assert_eq!(
        (sel.anchor, sel.cursor),
        ((at.0 - 1, at.1), (at.0 + 2, at.1))
    );
}

/// Zero-width grapheme components live on the base terminal cell. Copying
/// must retain them without letting them shift cell-coordinate lookup.
#[test]
fn a_double_click_preserves_complete_graphemes() {
    let _env = crate::persist::test_env("double-click-copy-graphemes");
    for (shown, expected) in [
        ("go 👩‍💻 next", "👩‍💻"),
        ("go 🖥️ next", "🖥️"),
        ("go e\u{301}lan next", "e\u{301}lan"),
    ] {
        // Keep the click clear of the pane-resize target at the left edge.
        let (mut app, _t, at) = fixture_showing(shown, 3);
        app.handle_event(mouse(
            MouseEventKind::Down(MouseButton::Left),
            at,
            KeyModifiers::NONE,
        ));
        app.handle_event(mouse(
            MouseEventKind::Up(MouseButton::Left),
            at,
            KeyModifiers::NONE,
        ));
        app.handle_event(mouse(
            MouseEventKind::Down(MouseButton::Left),
            at,
            KeyModifiers::NONE,
        ));

        assert_eq!(
            app.pending_clipboard.as_deref(),
            Some(expected),
            "{shown:?}"
        );
    }
}

/// The wide-character case for Ctrl-hover/Ctrl-click link resolution, which
/// shares the same `visible_rows` indexing: a CJK glyph before a path must not
/// shift where the underline lands or which cells open.
#[test]
fn ctrl_hover_after_wide_characters_underlines_the_real_cells() {
    let _env = crate::persist::test_env("ctrl-hover-wide");
    // 你好 then a real on-disk path: Cargo.toml occupies grid cols 5..15.
    let (app, _t, at) = fixture_showing("你好 Cargo.toml", 5);

    let h = app
        .link_at_screen(at.0, at.1)
        .expect("the path after the CJK glyphs resolves");
    assert!(
        matches!(&h.target, LinkTarget::File { .. }),
        "got {:?}",
        h.target
    );
    assert!(
        h.link.covers(5, 0),
        "underline starts at the path's true column"
    );
    assert!(h.link.covers(14, 0), "and reaches its end");
    assert!(!h.link.covers(4, 0), "not the space before it");
}

#[test]
fn mouse_selection_anchor_survives_scrollback_while_dragging() {
    let _env = crate::persist::test_env("mouse-selection-scroll-anchor");
    let source = (0..100)
        .map(|line| format!("line-{line:03}\r\n"))
        .collect::<String>();
    let (mut app, _term, _) = fixture_showing(&source, 0);
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    let start = (
        content.x + "line-000".len() as u16 - 1,
        content.bottom().saturating_sub(4),
    );

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        start,
        KeyModifiers::NONE,
    ));
    let anchor = app
        .selection
        .and_then(|selection| selection.retained)
        .expect("terminal selection uses retained rows")
        .anchor;
    let anchor_text = app
        .panes
        .get(&pane)
        .and_then(|pane| pane.retained_row_text(anchor.0))
        .expect("anchored row")
        .trim_end()
        .to_string();
    assert!(!anchor_text.is_empty(), "fixture anchor contains text");

    // Extend beyond the original viewport. Each wheel event scrolls three
    // retained rows while the pointer remains part of the active gesture.
    for _ in 0..8 {
        app.handle_event(mouse(MouseEventKind::ScrollUp, start, KeyModifiers::NONE));
    }
    let end = (content.x, content.y + 1);
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        end,
        KeyModifiers::NONE,
    ));

    let retained = app
        .selection
        .and_then(|selection| selection.retained)
        .expect("retained selection after scrolling");
    assert_eq!(
        retained.anchor, anchor,
        "scrolling must never re-anchor the original press"
    );
    assert!(
        retained.cursor.0 < retained.anchor.0,
        "dragging after wheel scroll extends into older history"
    );
    let selected = app.selection_text().expect("selected history text");
    assert_eq!(
        selected.lines().last(),
        Some(anchor_text.as_str()),
        "the copied range still ends on the row where the drag began"
    );

    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        end,
        KeyModifiers::NONE,
    ));
    assert_eq!(app.pending_clipboard.as_deref(), Some(selected.as_str()));
}

#[test]
fn stationary_click_stays_empty_when_output_advances_history() {
    let _env = crate::persist::test_env("mouse-selection-output-drift");
    let source = (0..100)
        .map(|line| format!("line-{line:03}\r\n"))
        .collect::<String>();
    let (mut app, _term, _) = fixture_showing(&source, 0);
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    let at = (content.x + 2, content.bottom().saturating_sub(2));

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert!(app.selection.is_some(), "the press begins a selection");
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("terminal engine")
        .advance(b"incoming-output\r\n");
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));

    assert!(app.pending_clipboard.is_none());
    assert!(app.toast.is_none());
    assert!(app.selection.is_none(), "a plain click leaves no highlight");
}

#[test]
fn wheel_alone_can_extend_an_active_selection() {
    let _env = crate::persist::test_env("mouse-selection-wheel-only");
    let source = (0..100)
        .map(|line| format!("line-{line:03}\r\n"))
        .collect::<String>();
    let (mut app, _term, _) = fixture_showing(&source, 0);
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    let at = (content.x + 2, content.bottom().saturating_sub(4));

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert!(app.selection.is_some(), "the press begins a selection");
    app.handle_event(mouse(MouseEventKind::ScrollUp, at, KeyModifiers::NONE));
    let selection = app.selection.expect("active selection");
    let retained = selection.retained.expect("retained endpoints");
    assert!(selection.scrolled);
    assert_ne!(retained.anchor, retained.cursor);
    let selected = app.selection_text().expect("wheel-extended text");

    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert_eq!(app.pending_clipboard.as_deref(), Some(selected.as_str()));
}

#[test]
fn wheel_returning_to_the_anchor_does_not_copy_one_cell() {
    let _env = crate::persist::test_env("mouse-selection-wheel-return");
    let source = (0..100)
        .map(|line| format!("line-{line:03}\r\n"))
        .collect::<String>();
    let (mut app, _term, _) = fixture_showing(&source, 0);
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    let at = (content.x + 2, content.bottom().saturating_sub(4));

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert!(app.selection.is_some(), "the press begins a selection");
    app.handle_event(mouse(MouseEventKind::ScrollUp, at, KeyModifiers::NONE));
    app.handle_event(mouse(MouseEventKind::ScrollDown, at, KeyModifiers::NONE));
    let retained = app
        .selection
        .and_then(|selection| selection.retained)
        .expect("retained endpoints");
    assert_eq!(retained.anchor, retained.cursor);
    assert!(app.selection_text().is_none());

    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        at,
        KeyModifiers::NONE,
    ));
    assert!(app.pending_clipboard.is_none());
    assert!(app.selection.is_none());
}

#[test]
fn mouse_copy_is_independent_of_detected_agent() {
    let _env = crate::persist::test_env("mouse-copy-agent-independent");
    let (mut app, _term, _) = fixture_showing("  hello", 0);
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    app.selection = Some(crate::app::Selection {
        pane,
        content,
        anchor: (content.x + 1, content.y),
        cursor: (content.x + 6, content.y),
        retained: None,
        scrolled: false,
        dragging: false,
    });

    let shell = app.selection_text();
    app.status.get_mut(&pane).expect("pane status").agent = "codex".into();
    assert_eq!(app.selection_text(), shell);
    assert_eq!(shell.as_deref(), Some(" hello"));
}

/// Turn on button-event mouse tracking (1002) with SGR encoding (1006) in
/// a pane, as a mouse-aware TUI would.
fn enable_mouse_tracking(app: &App, pane: crate::ids::PaneId) {
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[?1002h\x1b[?1006h");
}

/// Help opened by a shortcut mid-gesture must not swallow the grab's
/// release. Before pointer capture ran first, the stale grab then dropped
/// every left click into the pane until another middle release arrived.
#[test]
fn help_cannot_swallow_a_forwarded_release() {
    let _env = crate::persist::test_env("grab-release-under-help");
    let Fixture {
        mut app,
        pane,
        off_link,
        ..
    } = fixture();
    enable_mouse_tracking(&app, pane);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    assert_eq!(app.mouse_grab.map(|g| g.button), Some(MouseButton::Middle));

    app.help_open = true; // a keyboard shortcut opened it mid-gesture
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    assert!(app.mouse_grab.is_none(), "the release ended the grab");
    assert!(
        app.help_open,
        "a release is not a click that dismisses help"
    );

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        off_link,
        KeyModifiers::NONE,
    ));
    assert!(!app.help_open, "the next click dismisses help");
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        off_link,
        KeyModifiers::NONE,
    ));

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        off_link,
        KeyModifiers::NONE,
    ));
    assert_eq!(
        app.mouse_grab.map(|g| g.button),
        Some(MouseButton::Left),
        "a later left click reaches the pane instead of being dropped"
    );
}

/// Pane search can open from the keyboard while a child owns the pointer.
/// The matching release must finish that child gesture before a later,
/// unowned mouse action cancels the keyboard-owned search.
#[test]
fn pane_search_cannot_swallow_a_forwarded_release() {
    let _env = crate::persist::test_env("grab-release-under-pane-search");
    let Fixture {
        mut app,
        pane,
        off_link,
        ..
    } = fixture();
    enable_mouse_tracking(&app, pane);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    assert_eq!(app.mouse_grab.map(|g| g.button), Some(MouseButton::Middle));

    app.scroll_pane = Some(pane);
    app.begin_pane_search(pane, crate::app::search::PaneSearchOwner::Scroll);
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    assert!(app.mouse_grab.is_none(), "the release ended the grab");
    assert!(
        app.pane_search.is_some(),
        "the owning release is not a new search-cancelling click"
    );

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        off_link,
        KeyModifiers::NONE,
    ));
    assert!(app.pane_search.is_none(), "a fresh click cancels search");
    assert!(
        app.mouse_grab.is_none(),
        "the search-cancelling click is swallowed"
    );
}

/// A terminal can drop a release. The next press of the same button then
/// closes the stale gesture for the child and starts a new one, instead of
/// being swallowed as part of the old gesture.
#[test]
fn a_press_after_a_dropped_release_starts_a_new_gesture() {
    let _env = crate::persist::test_env("grab-dropped-release");
    let Fixture {
        mut app,
        pane,
        off_link,
        ..
    } = fixture();
    enable_mouse_tracking(&app, pane);
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let sent = || {
        let mut all = Vec::new();
        while let Ok(crate::terminal::pty::InputAction::Bytes(bytes)) = input_rx.try_recv() {
            all.push(String::from_utf8_lossy(&bytes).into_owned());
        }
        all
    };

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    let first = sent();
    assert_eq!(first.len(), 1);
    assert!(first[0].ends_with('M'), "press: {first:?}");

    // The release never arrives; the same button is pressed again.
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    let second = sent();
    assert_eq!(
        second.len(),
        2,
        "stale release, then the new press: {second:?}"
    );
    assert!(second[0].ends_with('m') && second[1].ends_with('M'));
    assert_eq!(app.mouse_grab.map(|g| g.button), Some(MouseButton::Middle));

    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    assert!(app.mouse_grab.is_none());
    let last = sent();
    assert_eq!(last.len(), 1);
    assert!(
        last[0].ends_with('m'),
        "the new gesture's release: {last:?}"
    );
}

/// A secondary press swallowed by pointer capture must keep owning its
/// eventual release after the primary gesture ends. Otherwise that release
/// can resize and recopy a retained Luvus selection without a Luvus press.
#[test]
fn secondary_release_cannot_escape_a_finished_forwarded_gesture() {
    let _env = crate::persist::test_env("grab-secondary-release");
    let Fixture {
        mut app,
        pane,
        off_link,
        ..
    } = fixture();
    enable_mouse_tracking(&app, pane);
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    app.selection = Some(crate::app::Selection {
        pane,
        content,
        anchor: (content.x, content.y),
        cursor: (content.x + 2, content.y),
        retained: None,
        scrolled: false,
        dragging: false,
    });
    let before = app.selection.expect("retained selection");

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        (content.x + 8, content.y),
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        (content.x + 8, content.y),
        KeyModifiers::NONE,
    ));

    let after = app.selection.expect("selection remains highlighted");
    assert_eq!(after.pane, before.pane);
    assert_eq!(after.content, before.content);
    assert_eq!(after.anchor, before.anchor);
    assert_eq!(after.cursor, before.cursor);
    assert_eq!(
        after
            .retained
            .map(|selection| (selection.anchor, selection.cursor)),
        before
            .retained
            .map(|selection| (selection.anchor, selection.cursor))
    );
    assert_eq!(after.scrolled, before.scrolled);
    assert_eq!(after.dragging, before.dragging);
    assert!(app.pending_clipboard.is_none());
    assert!(app.mouse_grab.is_none());
    assert_eq!(app.suppressed_mouse_buttons, 0);
}

/// Closing a pane cannot let the remainder of its forwarded gesture mutate
/// another pane. Its orphaned drag and release are swallowed, then a fresh
/// click reaches the surviving pane normally.
#[test]
fn closing_the_grabbed_pane_does_not_capture_later_clicks() {
    let _env = crate::persist::test_env("grab-closed-pane");
    let Fixture {
        mut app,
        mut term,
        pane,
        off_link,
        ..
    } = fixture();
    let survivor = app
        .split_pane(pane, crate::layout::Axis::Col, false)
        .expect("surviving pane");
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    enable_mouse_tracking(&app, pane);
    enable_mouse_tracking(&app, survivor);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        off_link,
        KeyModifiers::NONE,
    ));
    assert_eq!(app.mouse_grab.map(|grab| grab.pane), Some(pane));

    app.close_pane(pane);
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let survivor_content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == survivor)
        .map(|(_, rect)| *rect)
        .expect("survivor content rect");
    let inside = (survivor_content.x + 1, survivor_content.y);
    app.selection = Some(crate::app::Selection {
        pane: survivor,
        content: survivor_content,
        anchor: inside,
        cursor: inside,
        retained: None,
        scrolled: false,
        dragging: false,
    });

    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        (inside.0 + 5, inside.1),
        KeyModifiers::NONE,
    ));
    assert_eq!(
        app.selection.map(|selection| selection.cursor),
        Some(inside),
        "the orphaned drag cannot move the surviving pane's selection"
    );
    assert!(app.pending_clipboard.is_none());

    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Left),
        inside,
        KeyModifiers::NONE,
    ));
    assert!(app.mouse_grab.is_none());
    assert_eq!(app.suppressed_mouse_buttons, 0);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        inside,
        KeyModifiers::NONE,
    ));
    assert_eq!(
        app.mouse_grab.map(|grab| (grab.pane, grab.button)),
        Some((survivor, MouseButton::Left))
    );
}

/// A press on the compact previous/next controls mid-gesture must not
/// switch panes: that takes the grabbed pane off screen before its release.
#[test]
fn compact_pane_controls_wait_for_a_forwarded_release() {
    let _env = crate::persist::test_env("grab-compact-nav");
    let Fixture {
        mut app, mut term, ..
    } = fixture();
    let first = app.layout().focus;
    app.split_pane(first, crate::layout::Axis::Col, false)
        .expect("second pane");
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().focus, first);
    enable_mouse_tracking(&app, first);
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == first)
        .map(|(_, rect)| *rect)
        .expect("first pane content");
    let inside = (content.x + 1, content.y);

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Middle),
        inside,
        KeyModifiers::NONE,
    ));
    assert_eq!(app.mouse_grab.map(|g| g.button), Some(MouseButton::Middle));

    let next = Rect::new(0, 39, 3, 1);
    app.active_frame.mobile_pane_next_rect = Some(next);
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        (next.x + 1, next.y),
        KeyModifiers::NONE,
    ));
    assert_eq!(app.layout().focus, first, "no pane switch mid-gesture");
    assert_eq!(app.mouse_grab.map(|g| g.button), Some(MouseButton::Middle));

    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Middle),
        inside,
        KeyModifiers::NONE,
    ));
    assert!(app.mouse_grab.is_none());
}

/// A release is still encoded when the grabbed pane is no longer on screen,
/// at the last cell the child saw. Presses and drags are not.
#[test]
fn a_release_reaches_a_pane_that_left_the_screen() {
    let grab = crate::app::MouseGrab {
        pane: crate::ids::PaneId(7),
        button: MouseButton::Right,
        btn: 2,
        drag: true,
        sgr: true,
        last: (7, 3),
    };
    assert_eq!(
        grab_event_seq(&grab, MouseSeq::Release, 90, 40, None),
        Some(((7, 3), b"\x1b[<2;7;3m".to_vec()))
    );
    assert_eq!(grab_event_seq(&grab, MouseSeq::Drag, 90, 40, None), None);
    assert_eq!(grab_event_seq(&grab, MouseSeq::Press, 90, 40, None), None);

    // On screen, coordinates are pane-local and clamped into the content.
    let content = Rect::new(10, 5, 20, 10);
    assert_eq!(
        grab_event_seq(&grab, MouseSeq::Release, 100, 1, Some(content)),
        Some(((20, 1), b"\x1b[<2;20;1m".to_vec()))
    );
}

/// Every forwarded event records where the child saw it, so a later
/// off-screen release lands on the same cell.
#[test]
fn a_forwarded_press_records_the_cell_the_child_saw() {
    let _env = crate::persist::test_env("grab-last-cell");
    let Fixture {
        mut app,
        pane,
        off_link,
        ..
    } = fixture();
    enable_mouse_tracking(&app, pane);
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .unwrap();

    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Middle),
        off_link,
        KeyModifiers::NONE,
    ));
    assert_eq!(
        app.mouse_grab.map(|g| g.last),
        Some((off_link.0 - content.x + 1, off_link.1 - content.y + 1))
    );
}

#[test]
fn unowned_right_drag_does_not_change_or_copy_a_left_selection() {
    let _env = crate::persist::test_env("right-drag-selection-owner");
    let (mut app, _term, _) = fixture_showing("alpha beta", 0);
    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    app.selection = Some(crate::app::Selection {
        pane,
        content,
        anchor: (content.x, content.y),
        cursor: (content.x + 4, content.y),
        retained: None,
        scrolled: false,
        dragging: false,
    });
    assert_eq!(app.selection_text().as_deref(), Some("alpha"));

    // The status row belongs to neither a pane nor a right-click menu.
    let outside = (0, 39);
    let inside = (content.x + 9, content.y);
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Right),
        outside,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Right),
        inside,
        KeyModifiers::NONE,
    ));
    app.handle_event(mouse(
        MouseEventKind::Up(MouseButton::Right),
        inside,
        KeyModifiers::NONE,
    ));

    assert_eq!(app.selection_text().as_deref(), Some("alpha"));
    assert!(app.pending_clipboard.is_none());
    assert!(app.mouse_grab.is_none());
}
