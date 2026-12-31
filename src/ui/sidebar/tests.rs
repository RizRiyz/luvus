/// Equal weights must lay out exactly as the former `remaining / docks_left`
/// did, to the cell: every sidebar that has never been resized keeps the
/// geometry it had before weights existed.
#[test]
fn equal_weights_reproduce_the_former_even_split() {
    let body = ratatui::layout::Rect::new(0, 0, 20, 30);
    let (slots, dividers) = super::dock_slots(body, &[1, 1, 1]);
    assert_eq!(
        slots.iter().map(|s| s.height).collect::<Vec<_>>(),
        vec![10, 9, 9]
    );
    assert_eq!(dividers, vec![10, 20]);
    // Every row is accounted for: slots plus one row per divider.
    let used: u16 = slots.iter().map(|s| s.height).sum::<u16>() + dividers.len() as u16;
    assert_eq!(used, body.height);
}

/// Rendered heights stored as weights after a drag must survive a second
/// layout pass. The previous formula proportioned against remaining rows
/// *including* dividers, so `[15, 8, 5]` on a 30-row body became `[16, 8, 4]`
/// and grew a dock that was not part of the drag.
#[test]
fn persisted_heights_round_trip_through_layout() {
    let body = ratatui::layout::Rect::new(0, 0, 20, 30);
    let weights = [15_u16, 8, 5];
    let (slots, dividers) = super::dock_slots(body, &weights);
    assert_eq!(
        slots.iter().map(|s| s.height).collect::<Vec<_>>(),
        weights,
        "heights used as weights must reproduce themselves"
    );
    assert_eq!(dividers, vec![15, 24]);
    let (again, dividers_again) = super::dock_slots(body, &weights);
    assert_eq!(
        again.iter().map(|s| s.height).collect::<Vec<_>>(),
        weights,
        "a second pass must not drift"
    );
    assert_eq!(dividers_again, dividers);
}

/// A weighted split hands out the sidebar in proportion, and still spends
/// every row.
#[test]
fn weights_split_the_sidebar_in_proportion() {
    let body = ratatui::layout::Rect::new(0, 0, 20, 31);
    let (slots, dividers) = super::dock_slots(body, &[2, 1]);
    assert_eq!(slots[0].height, 20, "twice the weight, twice the rows");
    assert_eq!(slots[1].height, 10);
    assert_eq!(dividers.len(), 1);
    let used: u16 = slots.iter().map(|s| s.height).sum::<u16>() + dividers.len() as u16;
    assert_eq!(used, body.height, "no row is lost to rounding");
}

/// Weights are relative but the body is not, so a lopsided pair — or an
/// ordinary one after the terminal shrinks — could round a share down to
/// nothing and hide a dock. Every dock keeps the floor the drag promises.
#[test]
fn a_lopsided_weight_still_keeps_every_dock_at_the_floor() {
    let floor = crate::app::MIN_DOCK_HEIGHT;
    let body = ratatui::layout::Rect::new(0, 0, 20, 20);
    let (slots, dividers) = super::dock_slots(body, &[1, 100]);
    assert_eq!(
        slots[0].height, floor,
        "the starved dock is held at the floor"
    );
    assert!(
        slots[1].height >= floor,
        "and the greedy one still fits: {slots:?}"
    );
    let used: u16 = slots.iter().map(|s| s.height).sum::<u16>() + dividers.len() as u16;
    assert_eq!(used, body.height, "no row is lost");

    // Three docks, with the middle one starved.
    let (slots, _) = super::dock_slots(body, &[100, 1, 100]);
    for slot in &slots {
        assert!(
            slot.height >= floor,
            "every dock keeps the floor: {slots:?}"
        );
    }
}

/// A body too small to give every dock its floor must still lay out and
/// spend every row rather than panic on an inverted clamp.
#[test]
fn a_body_below_every_floor_degrades_instead_of_panicking() {
    let body = ratatui::layout::Rect::new(0, 0, 20, 5);
    let (slots, dividers) = super::dock_slots(body, &[1, 1]);
    assert_eq!(slots.len(), 2);
    let used: u16 = slots.iter().map(|s| s.height).sum::<u16>() + dividers.len() as u16;
    assert_eq!(used, body.height);
}

use crate::app::App;
use crate::event::AppEvent;
use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{backend::TestBackend, buffer::Buffer, layout::Rect, Terminal};

#[test]
fn sidebar_scrollbar_is_thin_and_proportional() {
    let area = Rect::new(0, 0, 1, 6);
    let mut buffer = Buffer::empty(area);
    let theme = crate::ui::theme::by_name("quattro-rally");
    {
        let mut target = crate::ui::RenderTarget::new(&mut buffer, area);
        super::draw_scrollbar(&mut target, area, 6, 2, 0, &theme);
    }

    let symbols: Vec<&str> = (0..area.height)
        .map(|row| buffer.cell((0, row)).expect("scrollbar cell").symbol())
        .collect();
    assert_eq!(
        symbols,
        vec!["▕", "▕", "▕", "▕", "▕", "▕"],
        "the proportional thumb and track stay one-eighth of a cell wide"
    );
    assert_eq!(buffer.cell((0, 0)).expect("thumb cell").fg, theme.overlay1);
    assert_eq!(buffer.cell((0, 2)).expect("track cell").fg, theme.surface1);
    assert!(
        (0..area.height).all(|row| buffer
            .cell((0, row))
            .is_some_and(|cell| cell.style().bg == Some(ratatui::style::Color::Reset))),
        "the scrollbar must not paint a full-cell background strip"
    );
}

fn buffer_contains(term: &Terminal<TestBackend>, needle: &str) -> bool {
    let buf = term.backend().buffer();
    (0..buf.area.height).any(|r| {
        (0..buf.area.width)
            .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
            .collect::<String>()
            .contains(needle)
    })
}

#[test]
fn sidebar_chrome_keeps_one_blank_row_above_dock_titles() {
    let _env = crate::persist::test_env("sidebar-chrome-spacing");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.server_mode = true;
    app.sidebars.left.docks = vec![crate::app::DockKind::Workspaces];
    app.sidebars.right.docks = vec![crate::app::DockKind::Files];
    app.sidebars.right.visible = true;
    app.file_tree.apply_dir(
        app.file_tree.root().to_path_buf(),
        vec![crate::files::Entry {
            name: "spacing.rs".into(),
            is_dir: false,
        }],
    );
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    for width in [crate::app::SIDEBAR_WIDTH_MIN, 35] {
        app.sidebars.left.width = width;
        app.sidebars.right.width = width;
        for left_visible in [true, false] {
            app.sidebars.left.visible = left_visible;
            for client_owned in [false, true] {
                app.client_machine_capable = client_owned;
                app.client_shell_owns_workspaces = client_owned;
                term.draw(|frame| crate::ui::render(frame, &mut app))
                    .unwrap();
                let chrome_y = app.last_main_area.y;
                let buf = term.backend().buffer();
                let mut docks = vec![app.files_area];
                if left_visible {
                    if client_owned {
                        assert_eq!(app.client_shell_dock_rect, Some(app.workspaces_area));
                        docks.push(app.client_shell_dock_rect.unwrap());
                    } else {
                        assert_eq!(app.ws_rects[0].1.y, chrome_y + 3);
                        docks.push(Rect::new(
                            app.workspaces_area.x,
                            app.new_ws_rect.unwrap().y,
                            app.workspaces_area.width,
                            1,
                        ));
                    }
                }
                for dock in docks {
                    assert_eq!(
                        dock.y,
                        chrome_y + 2,
                        "the title follows the chrome and exactly one blank row"
                    );
                    assert!(
                        (dock.x + 1..dock.right().saturating_sub(1))
                            .all(|x| { buf.cell((x, chrome_y + 1)).unwrap().symbol() == " " }),
                        "the separator stays blank on either sidebar"
                    );
                }
                assert_eq!(app.files_mode_rects[0].1.y, chrome_y + 2);
                assert_eq!(app.file_tree_rects[0].1.y, chrome_y + 3);
                assert_eq!(app.settings_icon_rect.unwrap().y, chrome_y);
                assert_eq!(app.named_session_button_rect.unwrap().y, chrome_y);
            }
        }
    }
}

/// A host probe updates pane colors, but the Terminal UI stays on the
/// native Reset/ANSI slots. Baked RGB would ignore a later palette change.
#[test]
fn terminal_sidebar_probe_keeps_indexed_selection_layers() {
    use ratatui::style::{Color, Modifier};
    let _env = crate::persist::test_env("terminal-sidebar-indexed");
    for (fg, bg) in [([238; 3], [26, 26, 46]), ([51; 3], [245, 245, 240])] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.downsample = false;
        app.config.theme = "terminal".into();
        app.config.theme_follow.auto_switch = false;
        app.theme = crate::ui::theme::Theme::terminal_native();
        app.hover = None;
        app.workspaces[0].name = "fixture-workspace".into();
        app.workspaces[0].branch = None;
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "claude".into();
        app.resumable = vec![crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "fixture-session".into(),
            cwd: app.workspaces[0].cwd.clone(),
            updated: std::time::UNIX_EPOCH,
        }];
        let colors = crate::terminal::theme_probe::TerminalColors {
            fg,
            bg,
            palette: crate::terminal::theme_probe::default_ansi_palette(fg, bg),
            palette_mask: u16::MAX,
        };
        app.apply_terminal_colors(&colors);
        assert_eq!(app.theme, crate::ui::theme::Theme::terminal_native());
        assert!(
            !terminal_theme_has_rgb(&app.theme),
            "the installed Terminal theme must not contain baked RGB"
        );
        assert_eq!(app.host_terminal_colors.as_ref().unwrap().bg, bg);
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        for keyboard in [false, true] {
            app.sidebar_focus = keyboard.then_some(crate::app::SidebarListFocus::Workspaces);
            app.workspace_cursor = 0;
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let row = app.ws_rects[0].1;
            let buffer = term.backend().buffer();
            assert_eq!(
                buffer[(row.x, row.y)].bg,
                Color::Indexed(8),
                "workspace keyboard={keyboard}, bg={bg:?}"
            );
            let name = &buffer[(row.x + 4, row.y)];
            assert_eq!((name.fg, name.bg), (Color::Indexed(4), Color::Indexed(8)));
            assert!(name.modifier.contains(Modifier::BOLD));

            app.sidebar_focus = keyboard.then_some(crate::app::SidebarListFocus::Agents);
            app.agent_cursor = 0;
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let row = app
                .agent_rects
                .iter()
                .find(|(id, _)| *id == pane)
                .unwrap()
                .1;
            let buffer = term.backend().buffer();
            assert_eq!(
                buffer[(row.x, row.y)].bg,
                Color::Indexed(8),
                "agent keyboard={keyboard}, bg={bg:?}"
            );
            let name = (row.x..row.right())
                .find_map(|x| (buffer[(x, row.y)].symbol() == "c").then_some(&buffer[(x, row.y)]))
                .expect("live claude name");
            assert_eq!((name.fg, name.bg), (Color::Indexed(4), Color::Indexed(8)));
            assert!(name.modifier.contains(Modifier::BOLD));
            let unselected = app.session_rects[0].1;
            assert_eq!(buffer[(unselected.x, unselected.y)].bg, Color::Reset);
        }
    }
}

#[test]
fn terminal_sidebar_without_probe_keeps_native_fallback() {
    let _env = crate::persist::test_env("terminal-sidebar-no-probe");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.config.theme = "terminal".into();
    app.theme = crate::ui::theme::Theme::terminal_native();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "claude".into();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    for keyboard in [false, true] {
        app.sidebar_focus = keyboard.then_some(crate::app::SidebarListFocus::Workspaces);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let row = app.ws_rects[0].1;
        assert_eq!(
            term.backend().buffer()[(row.x, row.y)].bg,
            ratatui::style::Color::Indexed(8)
        );
        app.sidebar_focus = keyboard.then_some(crate::app::SidebarListFocus::Agents);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let row = app
            .agent_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .unwrap()
            .1;
        assert_eq!(
            term.backend().buffer()[(row.x, row.y)].bg,
            ratatui::style::Color::Indexed(8)
        );
        assert_eq!(
            fg_of_row(&term, "claude"),
            Some(ratatui::style::Color::Indexed(4))
        );
    }
    assert_eq!(
        app.theme,
        crate::ui::theme::Theme::terminal_native(),
        "no-probe fallback never had derived layers"
    );
}

#[test]
fn keyboard_focus_highlights_workspace_and_agent_rows() {
    let _env = crate::persist::test_env("sidebar-keyboard-highlight");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    app.focus_workspaces_dock();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let workspace = app.ws_rects[0].1;
    assert_eq!(
        term.backend()
            .buffer()
            .cell((workspace.x, workspace.y))
            .unwrap()
            .bg,
        app.theme.surface1
    );

    app.resumable.push(crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "sidebar-highlight".into(),
        cwd: std::env::current_dir().unwrap(),
        updated: std::time::SystemTime::now(),
    });
    app.focus_agents_dock();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let session = app.session_rects[0].1;
    assert_eq!(
        term.backend()
            .buffer()
            .cell((session.x, session.y))
            .unwrap()
            .bg,
        app.theme.surface1
    );
}

#[test]
fn hidden_sidebar_paths_compact_workspace_and_agent_rows() {
    let _env = crate::persist::test_env("sidebar-path-row-height");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.resumable.push(crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "sidebar-path-row".into(),
        cwd: std::env::current_dir().unwrap(),
        updated: std::time::SystemTime::now(),
    });

    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert_eq!(app.ws_rects[0].1.height, 2);
    assert_eq!(app.session_rects[0].1.height, 2);

    app.config.layout.workspace_paths = false;
    app.config.layout.agent_paths = false;
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert_eq!(app.ws_rects[0].1.height, 1);
    assert_eq!(app.session_rects[0].1.height, 1);
}

#[test]
fn workspace_sidebar_keeps_the_stored_root_when_the_pane_moves() {
    let _env = crate::persist::test_env("sidebar-static-workspace-root");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    let root = std::path::PathBuf::from("static-root");
    let live = std::path::PathBuf::from("live-cwd");
    app.workspaces[0].cwd = root.clone();
    app.panes.get_mut(&pane).unwrap().cwd = live.clone();

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    let workspace = app.ws_rects[0].1;
    let path_row: String = (workspace.x..workspace.right())
        .map(|column| {
            term.backend()
                .buffer()
                .cell((column, workspace.y + 1))
                .map(|cell| cell.symbol())
                .unwrap_or(" ")
        })
        .collect();
    assert!(path_row.contains(&root.display().to_string()), "{path_row}");
    assert!(
        !path_row.contains(&live.display().to_string()),
        "{path_row}"
    );
    assert_eq!(
        app.workspace_terminal_cwd(0),
        Some(live.as_path()),
        "the API projection still exposes the focused pane cwd"
    );
}

/// The column each agent row's state label starts at, for every row drawn.
fn label_columns(term: &Terminal<TestBackend>, label: &str) -> Vec<u16> {
    let buf = term.backend().buffer();
    (0..buf.area.height)
        .filter_map(|r| {
            let row: String = (0..buf.area.width)
                .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                .collect();
            row.find(label).map(|i| i as u16)
        })
        .collect()
}

// The state icon sits in a fixed one-column slot, so the text after it must
// start at the same column no matter which state is shown.
/// The fg colour of the first cell of the row containing `needle`.
fn terminal_theme_has_rgb(theme: &crate::ui::theme::Theme) -> bool {
    [
        theme.crust,
        theme.mantle,
        theme.base,
        theme.surface0,
        theme.surface1,
        theme.overlay0,
        theme.overlay1,
        theme.subtext0,
        theme.subtext1,
        theme.text,
        theme.accent,
        theme.sel_bg,
        theme.border,
        theme.border_focus,
        theme.green,
        theme.mint,
        theme.amber,
        theme.coral,
    ]
    .into_iter()
    .any(|color| matches!(color, ratatui::style::Color::Rgb(_, _, _)))
}

fn fg_of_row(term: &Terminal<TestBackend>, needle: &str) -> Option<ratatui::style::Color> {
    let buf = term.backend().buffer();
    for r in 0..buf.area.height {
        let row: String = (0..buf.area.width)
            .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
            .collect();
        if let Some(i) = row.find(needle) {
            return buf.cell((i as u16, r)).map(|c| c.style().fg.unwrap());
        }
    }
    None
}

// Regression: the agent row's second line showed a hardcoded `tab N` built
// from the tab index, so renaming a tab (docs/28) left the sidebar stale.
#[test]
fn agent_row_shows_the_pane_delegation_token() {
    let _env = crate::persist::test_env("agent-mention");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // This test exercises delegation metadata, not shell titles or a long checkout name.
    app.config.layout.agent_title = false;
    app.workspaces[0].name = "fixture".into();
    let id = app.layout().focus;
    app.workspaces[0].name = "proj".into();
    app.status.get_mut(&id).unwrap().agent = "claude".into();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Unnamed: the row's second line shows the pane token (how you mention it),
    // in place of the tab that used to sit here.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_contains(&term, &format!("· ={}", id.0)),
        "an unnamed agent row shows its pane id token"
    );

    // Naming the pane switches the token to `=name`.
    app.agent_names.insert("worker".into(), id);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_contains(&term, "· =worker"),
        "a named agent row shows =name"
    );
}

// A renamed agent is listed under its new name; an unnamed one keeps the
// detected agent kind as its label.
#[test]
fn renamed_agent_row_shows_its_name() {
    let _env = crate::persist::test_env("agent-rename-label");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let id = app.layout().focus;
    app.status.get_mut(&id).unwrap().agent = "claude".into();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    // The pane header also shows the name, so match the sidebar row's
    // status prefix to be sure the label is the AGENTS row's.
    let st = crate::ui::pane_state(&app, id);
    let prefix = format!("{} {}", st.dot(), st.label());

    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_contains(&term, &format!("{prefix}  claude")),
        "an unnamed agent row shows the agent kind"
    );

    app.set_agent_name(id, Some("reviewer"));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_contains(&term, &format!("{prefix}  reviewer")),
        "a renamed agent row shows its new name"
    );

    app.set_agent_name(id, None);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_contains(&term, &format!("{prefix}  claude")),
        "clearing the name restores the agent kind"
    );
}

// A node/branch name too long for the sidebar is ellipsized, never hard-cut
// mid-word (docs/29 — matters now that the sidebar can be dragged narrow).
#[test]
fn long_workspace_name_is_ellipsized_not_hard_cut() {
    let _env = crate::persist::test_env("sidebar-truncate");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let long = "a-really-long-workspace-name-that-cannot-possibly-fit";
    app.workspaces[0].name = long.into();
    app.workspaces[0].branch = Some("feature/some-very-long-branch-name".into());
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    // Read just the sidebar columns (the default left sidebar is 26 wide); the
    // full name can appear untruncated in the wider status/tab chrome.
    let buf = term.backend().buffer();
    let sidebar: String = (0..buf.area.height)
        .flat_map(|r| (0..26).map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" ")))
        .collect();
    assert!(sidebar.contains('…'), "an over-long name shows an ellipsis");
    assert!(
        !sidebar.contains(long),
        "the full over-long name is never rendered in the sidebar"
    );
}

#[test]
fn osc7501_program_reporter_has_display_row_without_agent_capabilities() {
    let _env = crate::persist::test_env("osc7501-sidebar-program");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    let mut store = crate::terminal::program_status::ProgramStatusStore::default();
    store.apply(
        crate::terminal::program_status::parse_report(b"state=working:app=cargo:progress=40")
            .unwrap(),
    );
    app.status.get_mut(&pane).unwrap().agent = "zsh".into();
    app.sync_program_status(pane, store);
    app.status.get_mut(&pane).unwrap().state = crate::ui::theme::State::Working;
    app.status.get_mut(&pane).unwrap().state_source = "program_status";
    assert!(!app.is_agent_pane(pane));
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(buffer_contains(&term, "cargo · 40%"));
    assert!(app.agent_rects.iter().any(|(id, _)| *id == pane));
}

#[test]
fn dock_headers_keep_native_controls_without_query_buttons() {
    let _env = crate::persist::test_env("dock-header-no-query-buttons");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let theme = app.theme.clone();
    for width in [8, 16, 26, 48] {
        let area = Rect::new(0, 0, width, 12);
        for dock in 0..4 {
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            let mut target = crate::ui::RenderTarget::new(&mut buffer, area);
            match dock {
                0 => {
                    super::draw_workspaces_dock(&mut target, area, &mut app, &theme);
                }
                1 => {
                    super::draw_agents_dock(&mut target, area, &mut app, &theme);
                }
                mode => {
                    app.files_mode = if mode == 2 {
                        crate::diff::FilesMode::Files
                    } else {
                        crate::diff::FilesMode::Diff
                    };
                    crate::ui::files::draw_files_dock(&mut target, area, &mut app, &theme);
                }
            }
            let header: String = (0..width).map(|x| buffer[(x, 0)].symbol()).collect();
            assert!(
                !header.contains('/') && !header.contains('\\'),
                "dock {dock} width {width}: {header}"
            );
            if dock == 0 && width >= 16 {
                assert!(header.contains('+'));
            }
            if dock == 1 && width >= 26 {
                assert!(header.contains("All") && header.contains("Active"));
            }
        }
    }
}

#[test]
fn dock_text_filter_renders_in_a_short_dock_and_clears_by_mouse() {
    let _env = crate::persist::test_env("dock-text-filter-geometry");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;
    app.sidebars.left.docks = vec![crate::app::DockKind::Workspaces];
    app.workspaces[0].name = "alpha".into();
    app.workspaces[0].cwd = std::path::PathBuf::from("/tmp/alpha");
    app.workspaces[0].branch = None;
    app.run_cmd(crate::app::Cmd::FocusWorkspaces);
    app.workspace_query.begin();
    app.workspace_query.append("zzzqqq");
    app.workspace_query.commit();
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_contains(&term, "no matches"),
        "rows {:?}",
        app.filtered_workspace_rows()
    );
    let clear = app.workspace_clear_rect.expect("clear control");
    app.handle_event(crate::event::AppEvent::Mouse(
        ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ),
            column: clear.x,
            row: clear.y,
            modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
        },
    ));
    assert!(!app.workspace_query.active());
    let mut tiny = App::new(16, 5, std::sync::mpsc::channel().0).unwrap();
    tiny.workspace_query.begin();
    tiny.workspace_query.append("alpha");
    let mut tiny_term = Terminal::new(TestBackend::new(16, 5)).unwrap();
    tiny_term
        .draw(|f| crate::ui::render(f, &mut tiny))
        .expect("a very short dock does not panic");
}

// The focused agent's "project · =pane" line sits on the selection
// background, so it must use the same readable colour the workspaces dock
// gives its path row. Pinned to `overlay0` it was almost invisible on green.
#[test]
fn focused_agent_meta_line_is_readable() {
    let _env = crate::persist::test_env("agent-meta-colour");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // Shell titles and checkout-name truncation are outside this color fixture.
    app.config.layout.agent_title = false;
    app.workspaces[0].name = "fixture".into();
    let id = app.layout().focus;
    app.workspaces[0].name = "proj".into();
    app.status.get_mut(&id).unwrap().agent = "claude".into();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let t = crate::ui::theme::by_name(&app.config.theme);
    let meta = fg_of_row(&term, &format!("· ={}", id.0)).expect("the agent meta row is drawn");
    assert_eq!(
        meta, t.subtext0,
        "the focused agent's meta line must match the workspace path colour"
    );
    assert_ne!(
        meta, t.overlay0,
        "overlay0 is unreadable on the selection bg"
    );
}

#[test]
fn agent_state_icons_keep_the_label_aligned() {
    use crate::ui::theme::State;
    let _env = crate::persist::test_env("agent-icon-align");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let id = app.layout().focus;
    app.status.get_mut(&id).unwrap().agent = "claude".into();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Where the label lands for each state.
    let mut columns = Vec::new();
    for st in [State::Idle, State::Blocked, State::Working, State::Done] {
        app.status.get_mut(&id).unwrap().state = st;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let cols = label_columns(&term, st.label());
        assert!(!cols.is_empty(), "the {st:?} row should be drawn");
        columns.extend(cols);
    }

    let distinct: std::collections::HashSet<u16> = columns.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        1,
        "every state icon must leave the label in the same column, got {distinct:?}"
    );
}

#[test]
fn agents_all_active_toggle_filters_history() {
    // Isolate config so a concurrent test's saved sidebar layout can't leak in
    // via the shared `LUVUS_HOME` env var (fresh temp → default docks).
    let _env = crate::persist::test_env("agents");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // One resumable session in the on-disk history (no live agents by default).
    app.resumable = vec![crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "abc".into(),
        cwd: std::path::PathBuf::from("/tmp/proj"),
        updated: std::time::SystemTime::UNIX_EPOCH,
    }];
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Default = All: retained sessions remain visible after a fresh start or
    // snapshot restore, so history never appears to have been lost.
    assert!(!app.agents_active_only);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.agents_filter_rects.len(), 2, "All/Active toggle drawn");
    assert!(buffer_contains(&term, "Active"), "toggle label present");
    assert!(
        buffer_contains(&term, "resume"),
        "All default shows session history"
    );

    // Clicking Active resets the filtered list and persists the choice.
    app.agents_scroll = 7;
    let active = app
        .agents_filter_rects
        .iter()
        .find(|(active, _)| *active)
        .map(|(_, rect)| *rect)
        .expect("Active filter target");
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: active.x,
        row: active.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.agents_active_only);
    assert_eq!(app.agents_scroll, 0);
    app.flush_config_for_test(&_rx);
    assert!(crate::config::load().agents_active_only);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        !buffer_contains(&term, "resume"),
        "Active hides session history"
    );

    // Clicking the selected choice is a true no-op, including its scroll.
    app.agents_scroll = 5;
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: active.x,
        row: active.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.agents_scroll, 5);

    // All follows the same path and restores resumable history.
    let all = app
        .agents_filter_rects
        .iter()
        .find(|(active, _)| !*active)
        .map(|(_, rect)| *rect)
        .expect("All filter target");
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: all.x,
        row: all.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!app.agents_active_only);
    assert_eq!(app.agents_scroll, 0);
    app.flush_config_for_test(&_rx);
    assert!(!crate::config::load().agents_active_only);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(buffer_contains(&term, "resume"));
}

#[test]
fn agents_workspace_scope_filters_both_row_kinds_and_keeps_attention_global() {
    let _env = crate::persist::test_env("agents-workspace-scope");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // One workspace starts unscoped; scope remains available through the
    // prefix command and every agent/session row menu.
    assert!(!app.agents_this_workspace);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let first_pane = app.layout().focus;
    app.status.get_mut(&first_pane).unwrap().agent = "claude".into();
    let first_root = crate::persist::config_dir().join("parent-project");
    std::fs::create_dir_all(&first_root).unwrap();
    app.workspaces[0].cwd = first_root.clone();
    let second_root = first_root.join("nested-project");
    std::fs::create_dir_all(&second_root).unwrap();
    assert!(app.create_workspace_at(second_root.clone()));
    let second_pane = app.layout().focus;
    app.status.get_mut(&second_pane).unwrap().agent = "codex".into();
    assert_eq!(app.active_ws, 1);

    let first_workspace = app.workspaces[0].id.clone();
    let second_workspace = app.workspaces[1].id.clone();
    for (name, agent_id, workspace_id) in [
        ("first schedule", "agent-first", first_workspace),
        ("second schedule", "agent-second", second_workspace),
    ] {
        app.automation
            .create(
                crate::automation::CreateAutomation {
                    name: name.into(),
                    enabled: true,
                    trigger: crate::automation::Trigger::Once { at_utc: 100 },
                    target: crate::automation::AutomationTarget::NewWorker,
                    task: crate::automation::TaskTemplate {
                        title: name.into(),
                        prompt: "run the scheduled task".into(),
                        agent_id: agent_id.into(),
                        workspace_id,
                        mode: crate::orch::TaskWorkerMode::Workspace,
                        access: crate::automation::AutomationAccess::Workspace,
                        paths: vec![],
                        gate: None,
                    },
                    policy: crate::automation::AutomationPolicy::default(),
                },
                None,
                1,
            )
            .unwrap();
    }

    app.resumable = vec![
        crate::agent::SessionInfo {
            agent: "kimi".into(),
            session_id: "second-history".into(),
            cwd: second_root.join("nested"),
            updated: std::time::SystemTime::UNIX_EPOCH,
        },
        crate::agent::SessionInfo {
            agent: "hermes".into(),
            session_id: "first-history".into(),
            cwd: first_root.join("nested"),
            updated: std::time::SystemTime::UNIX_EPOCH,
        },
    ];

    // All workspaces is the default. Workspace scope is not a third member
    // of the All/Active segmented control and consumes no extra row.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.agents_filter_rects.len(), 2);
    assert!(!buffer_contains(&term, "Here"));
    for visible in ["claude", "codex", "kimi", "hermes"] {
        assert!(
            buffer_contains(&term, visible),
            "{visible} is initially visible"
        );
    }
    assert_eq!(
        app.automation_rects.len(),
        2,
        "unscoped dock shows schedules from both workspaces"
    );

    app.agents_scroll = 4;
    app.open_agent_menu(crate::app::AgentTarget::Live(second_pane), 0, 0);
    app.agent_menu_action(crate::app::AgentMenuItem::ToggleWorkspaceScope);
    assert!(app.agents_this_workspace);
    assert!(!app.agents_active_only, "scope is independent of lifecycle");
    assert_eq!(app.agents_scroll, 0);
    app.flush_config_for_test(&_rx);
    assert!(crate::config::load().agents_this_workspace);

    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(buffer_contains(&term, "codex"));
    assert!(buffer_contains(&term, "kimi"));
    assert!(!buffer_contains(&term, "claude"));
    assert!(!buffer_contains(&term, "hermes"));
    assert_eq!(
        app.automation_rects
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        vec!["a2"],
        "workspace scope also filters scheduled automation rows"
    );
    assert!(app.agents_elsewhere_rect.is_none());

    // Lifecycle remains an independent second axis: Active hides the local
    // resumable row but leaves workspace scope selected.
    assert!(app.set_agents_filter(true));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(app.agents_this_workspace);
    assert!(buffer_contains(&term, "codex"));
    assert!(!buffer_contains(&term, "kimi"));
    assert!(app.set_agents_filter(false));

    // A hidden blocked row still participates in global attention. The one
    // overflow line names the count and targets a pane the scope actually hid.
    app.status.get_mut(&first_pane).unwrap().state = crate::ui::theme::State::Blocked;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(buffer_contains(&term, "1 blocked in other"));
    let (target, overflow) = app.agents_elsewhere_rect.expect("attention overflow");
    assert_eq!(target, first_pane);
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: overflow.x,
        row: overflow.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.layout().focus, first_pane);
    assert!(
        app.agents_this_workspace,
        "jump does not silently widen the list"
    );

    // With one workspace, persisted scope still applies to resumable
    // history under that workspace root.
    app.workspaces.truncate(1);
    app.active_ws = 0;
    assert!(app.agents_this_workspace);
    assert!(app.agents_scope_active());
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(buffer_contains(&term, "hermes"));
    assert!(
        buffer_contains(&term, "kimi"),
        "after the nested workspace closes, its cwd belongs to the parent"
    );
    assert_eq!(
        app.automation_rects
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        vec!["a1"],
        "closed-workspace schedules do not leak into the remaining scope"
    );
}

#[test]
fn agent_title_shows_module_title_not_alias() {
    let _env = crate::persist::test_env("agent-module-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.config.layout.agent_title = true;
    let id = app.layout().focus;
    {
        let status = app.status.get_mut(&id).unwrap();
        status.agent = "pi".into();
        status.agent_session = Some(crate::app::AgentSession {
            agent: "pi".into(),
            session_id: "sess-1".into(),
        });
    }
    app.agent_names.insert("chezmoi".into(), id);
    assert!(app.set_agent_row_title_for_session(
        "pi".into(),
        "sess-1".into(),
        Some("Ship desktop".into()),
    ));
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_contains(&term, "Ship desktop"),
        "idle live rows show the module-provided session title"
    );
    assert!(
        !buffer_contains(&term, "=chezmoi"),
        "a Luvus pane alias must not stand in for the session title"
    );
}

#[test]
fn agent_title_prefers_authoritative_osc7501_title_over_stale_shell_title() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::program_status::{parse_report, ProgramStatusStore};
    use crate::terminal::vt::{create_engine, VtEngineKind};

    let _env = crate::persist::test_env("agent-osc7501-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.config.layout.agent_title = true;
    let id = app.layout().focus;
    app.status.get_mut(&id).unwrap().agent = "antigravity".into();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    // Simulate a shell precmd OSC 2 title left over before agy launched.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]2;stale-shell-precmd-title\x07");
    app.panes.get_mut(&id).unwrap().engine = engine;

    let mut store = ProgramStatusStore::default();
    // "Fix agy title" -> Rml4IGFneSB0aXRsZQ==
    store.apply(parse_report(b"state=working:app=agy:title=Rml4IGFneSB0aXRsZQ==").unwrap());
    app.sync_program_status(id, store);
    app.status.get_mut(&id).unwrap().state_source = "program_status";

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_contains(&term, "antigravity"),
        "recognized agent row displays its canonical agent name"
    );
    assert!(
        buffer_contains(&term, "Fix agy title"),
        "authoritative OSC 7501 title overrides stale shell OSC 2 title in AGENTS"
    );
    assert!(
        !buffer_contains(&term, "stale-shell-precmd-title"),
        "stale shell OSC 2 title must not shadow the live OSC 7501 title"
    );
}

#[test]
fn resumable_rows_show_module_session_title() {
    let _env = crate::persist::test_env("resumable-module-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.config.layout.agent_title = true;
    app.agents_active_only = false;
    app.resumable = vec![crate::agent::SessionInfo {
        agent: "pi".into(),
        session_id: "sess-closed".into(),
        cwd: std::path::PathBuf::from("/tmp/proj"),
        updated: std::time::SystemTime::UNIX_EPOCH,
    }];
    assert!(app.set_agent_row_title_for_session(
        "pi".into(),
        "sess-closed".into(),
        Some("Closed session name".into()),
    ));
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(buffer_contains(&term, "resume"));
    assert!(
        buffer_contains(&term, "Closed session name"),
        "All history rows show the module-provided title"
    );
}
