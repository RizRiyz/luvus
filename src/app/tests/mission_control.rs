use super::*;

#[test]
fn fork_from_mission_control_uses_the_agents_real_tab() {
    let _env = crate::persist::test_env("fork-pane-mission");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let source = app.layout().focus;
    {
        let status = app.status.get_mut(&source).unwrap();
        status.agent = "claude".into();
        status.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "sess-mission-fork".into(),
        });
    }

    app.open_mission_control(0);
    assert!(app.active_is_mission());
    assert!(app.fork_pane(source), "Mission Control can fork its row");
    assert!(
        !app.active_is_mission(),
        "focus follows the fork's real tab"
    );
    let leaves = app.layout().leaves();
    assert_eq!(leaves.len(), 2);
    assert!(leaves.contains(&source));
    assert_ne!(app.layout().focus, source, "the fork is focused");
}

#[test]
fn mission_control_lists_agents_and_jumps() {
    use crate::mission::MissionRow;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("mission");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let agent_pane = app.layout().focus;
    let agent_tab = app.ws().active_tab;
    app.status.get_mut(&agent_pane).unwrap().agent = "claude".into();

    // Open Mission Control for the node (the right-click menu action).
    app.open_mission_control(0);
    assert!(app.active_is_mission(), "the mission tab is focused");
    assert_ne!(
        app.ws().active_tab,
        agent_tab,
        "it opened as a new dashboard tab"
    );

    // It lists the live agent.
    let rows = app.build_mission_rows();
    assert_eq!(rows.len(), 1, "one agent row");
    assert_eq!(rows[0].agent, "claude");
    assert_eq!(rows[0].row, MissionRow::Live(agent_pane));

    // It renders with the title and the agent visible.
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let text: String = (0..buf.area.height)
        .flat_map(|r| {
            (0..buf.area.width).map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
        })
        .collect();
    assert!(
        text.contains("Mission Control"),
        "the dashboard title shows"
    );
    assert!(text.contains("BETA"), "the dashboard beta badge shows");
    assert!(text.contains("claude"), "the agent row shows");

    // ⏎ jumps back to the agent's pane (leaving the dashboard).
    app.handle_mission_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.active_is_mission(), "jumped off the dashboard");
    assert_eq!(app.ws().active_tab, agent_tab, "landed on the agent's tab");
    assert_eq!(app.layout().focus, agent_pane, "focused the agent's pane");
}

#[test]
fn mission_usage_refresh_is_demand_driven() {
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("mission-demand-refresh");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let normal_tab = app.ws().active_tab;
    app.open_mission_control(0);
    let mission_tab = app.ws().active_tab;
    assert!(
        app.mission_usage_requested.is_some(),
        "opening requests one refresh"
    );

    app.sync_mission_usage_visibility();
    app.mission_usage_requested = None; // simulate the worker consuming it
    app.sync_mission_usage_visibility();
    assert!(
        app.mission_usage_requested.is_none(),
        "remaining on Mission Control does not poll"
    );

    app.handle_mission_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(
        app.mission_usage_requested.is_some(),
        "r requests a refresh"
    );

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let refresh = app
        .active_frame
        .mission_refresh_rect
        .expect("wide dashboard exposes refresh button");
    app.mission_usage_requested = None;
    app.handle_event(crate::event::AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: refresh.x,
        row: refresh.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.mission_usage_requested.is_some(),
        "click requests a refresh"
    );

    app.mission_usage_requested = None;
    app.focus_tab(normal_tab).unwrap();
    app.sync_mission_usage_visibility();
    app.focus_tab(mission_tab).unwrap();
    app.sync_mission_usage_visibility();
    assert!(
        app.mission_usage_requested.is_some(),
        "returning to Mission Control requests one fresh snapshot"
    );
}

#[test]
fn scoped_mission_usage_refresh_preserves_other_workspace_cache_entries() {
    let _env = crate::persist::test_env("mission-scoped-cache");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let first = crate::mission::UsageKey::new("codex", "first");
    let second = crate::mission::UsageKey::new("claude", "second");
    let first_cwd = app.workspaces[0].cwd.clone();
    let second_cwd = crate::persist::config_dir().join("second-workspace");
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "second".into(),
        cwd: second_cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });
    app.resumable.extend([
        crate::agent::SessionInfo {
            agent: first.agent.clone(),
            session_id: first.session_id.clone(),
            cwd: first_cwd,
            updated: std::time::SystemTime::now(),
        },
        crate::agent::SessionInfo {
            agent: second.agent.clone(),
            session_id: second.session_id.clone(),
            cwd: second_cwd,
            updated: std::time::SystemTime::now(),
        },
    ]);
    let original = std::time::SystemTime::UNIX_EPOCH;
    let refreshed = original + std::time::Duration::from_secs(1);
    app.agent_usage.insert(
        first.clone(),
        crate::mission::AgentUsage {
            tokens_in: 1,
            ..Default::default()
        },
    );
    app.agent_usage.insert(
        second.clone(),
        crate::mission::AgentUsage {
            tokens_in: 2,
            ..Default::default()
        },
    );
    app.usage_mtimes.insert(first.clone(), original);
    app.usage_mtimes.insert(second.clone(), original);

    app.handle_event(crate::event::AppEvent::UsageScanned {
        request: crate::mission::MissionUsageRequest {
            id: 0,
            scope: crate::mission::MissionScope::Workspace,
            workspace: 0,
            workspace_id: None,
        },
        scanned: vec![first.clone()],
        usage: [(
            first.clone(),
            crate::mission::AgentUsage {
                tokens_in: 3,
                ..Default::default()
            },
        )]
        .into(),
        mtimes: [(first.clone(), refreshed)].into(),
        report_owned: Vec::new(),
    });
    assert_eq!(app.agent_usage[&first].tokens_in, 3);
    assert_eq!(app.agent_usage[&second].tokens_in, 2);
    assert_eq!(app.usage_mtimes[&second], original);
    let rows = app.build_mission_rows_for(crate::mission::MissionScope::All, 0);
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|row| row.usage.as_ref().is_some_and(|usage| usage.tokens_in == 2)));

    app.handle_event(crate::event::AppEvent::UsageScanned {
        request: crate::mission::MissionUsageRequest {
            id: 0,
            scope: crate::mission::MissionScope::All,
            workspace: 0,
            workspace_id: None,
        },
        scanned: vec![first.clone()],
        usage: [(first.clone(), app.agent_usage[&first].clone())].into(),
        mtimes: [(first.clone(), refreshed)].into(),
        report_owned: Vec::new(),
    });
    assert!(app.agent_usage.contains_key(&first));
    assert!(!app.agent_usage.contains_key(&second));
    assert!(!app.usage_mtimes.contains_key(&second));
}

#[test]
fn all_workspace_mission_scope_ignores_a_stale_anchor() {
    let _env = crate::persist::test_env("mission-all-stale-anchor");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "codex".into();

    assert_eq!(
        app.build_mission_rows_for(crate::mission::MissionScope::All, usize::MAX)
            .len(),
        1
    );
    app.request_mission_usage_refresh_for(crate::mission::MissionScope::All, usize::MAX);
    assert_eq!(
        app.mission_usage_requested,
        Some(crate::mission::MissionUsageRequest {
            id: 1,
            scope: crate::mission::MissionScope::All,
            workspace: usize::MAX,
            workspace_id: None,
        })
    );
}

#[test]
fn mission_usage_refreshes_when_switching_between_workspace_dashboards() {
    let _env = crate::persist::test_env("mission-workspace-refresh");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let second = PaneId::alloc();
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "beta".into(),
        cwd: PathBuf::from("/tmp/luvus-mission-beta"),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(second))],
        active_tab: 0,
        pinned: false,
    });

    app.open_mission_control(0);
    app.open_mission_control(1);
    app.sync_mission_usage_visibility();
    app.mission_usage_requested = None;

    app.active_ws = 0;
    app.sync_mission_usage_visibility();

    assert!(
        app.mission_usage_requested.is_some(),
        "switching directly to another workspace dashboard requests fresh usage"
    );
}

#[test]
fn mission_control_scope_tabs_include_every_workspace_without_row_clicks() {
    use crate::mission::{MissionRow, MissionScope};
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("mission-scope");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let first = app.layout().focus;
    app.workspaces[0].name = "alpha".into();
    app.status.get_mut(&first).unwrap().agent = "claude".into();

    let second = PaneId::alloc();
    let mut second_status = PaneStatus::new("codex".into());
    second_status.agent_session = Some(AgentSession {
        agent: "codex".into(),
        session_id: "beta-session".into(),
    });
    app.status.insert(second, second_status);
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "beta".into(),
        cwd: PathBuf::from("/tmp/luvus-mission-beta"),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(second))],
        active_tab: 0,
        pinned: false,
    });

    app.open_mission_control(0);
    assert_eq!(app.mission_scope, MissionScope::Workspace);
    assert_eq!(app.build_mission_rows().len(), 1, "current workspace only");

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let all = app
        .active_frame
        .mission_scope_rects
        .iter()
        .find(|(scope, _)| *scope == MissionScope::All)
        .expect("all-workspaces scope tab is rendered")
        .1;
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: all.x + 1,
        row: all.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.mission_scope, MissionScope::All);
    let rows = app.build_mission_rows();
    assert_eq!(rows.len(), 2, "both workspaces contribute agents");
    assert!(rows.iter().any(|row| {
        row.row == MissionRow::Live(second) && row.location.starts_with("beta · t1")
    }));

    app.handle_mission_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(
        app.mission_scope,
        MissionScope::Workspace,
        "Tab provides a keyboard equivalent"
    );
}

// docs/54 MC-2/MC-4: live rows carry cached usage (tokens/cost/context), and
// the node's resumable on-disk sessions appear as their own rows.
#[test]
fn mission_control_shows_usage_and_resumables() {
    use crate::mission::{AgentUsage, MissionRow};
    let _env = crate::persist::test_env("mission-usage");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    let node_cwd = app.ws().cwd.clone();
    {
        let s = app.status.get_mut(&pane).unwrap();
        s.agent = "claude".into();
        s.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "live-1".into(),
        });
    }
    // Seed the usage cache (what the async scan produces), keyed by agent and
    // session id.
    app.agent_usage.insert(
        crate::mission::UsageKey::new("claude", "live-1"),
        AgentUsage {
            model: "claude-opus-4-8".into(),
            tokens_in: 4000,
            tokens_out: 1200,
            cache: 300,
            context: Some(0.9),
            cost: Some(0.12),
        },
    );
    // A resumable session in the same node, with historical usage.
    app.resumable = vec![crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "resume-1".into(),
        cwd: node_cwd,
        updated: std::time::SystemTime::now(),
    }];
    app.agent_usage.insert(
        crate::mission::UsageKey::new("claude", "resume-1"),
        AgentUsage {
            model: "claude-sonnet-4".into(),
            tokens_in: 1000,
            tokens_out: 200,
            cache: 0,
            context: Some(0.3),
            cost: Some(0.02),
        },
    );
    app.open_mission_control(0);
    let rows = app.build_mission_rows();

    let live = rows
        .iter()
        .find(|r| matches!(r.row, MissionRow::Live(_)))
        .expect("a live row");
    assert_eq!(
        live.usage.as_ref().and_then(|u| u.cost),
        Some(0.12),
        "the live row carries its cached cost"
    );
    let res = rows
        .iter()
        .find(|r| matches!(r.row, MissionRow::Session(_)))
        .expect("a resumable row");
    assert!(res.resumable, "flagged resumable");
    assert_eq!(res.agent, "claude");
    assert_eq!(
        res.usage.as_ref().and_then(|u| u.cost),
        Some(0.02),
        "the resumable row carries its historical cost"
    );

    // Render the dashboard and confirm the full command deck draws: agent
    // sessions, selected agent, status summary, and model-spend telemetry.
    {
        use ratatui::{backend::TestBackend, Terminal};
        let mut term = Terminal::new(TestBackend::new(140, 30)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let text: String = (0..buf.area.height)
            .flat_map(|r| {
                (0..buf.area.width)
                    .map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
            })
            .collect();
        assert!(text.contains("AGENT SESSIONS"), "the agent panel draws");
        assert!(text.contains("LOCATION"), "the table location header draws");
        assert!(text.contains("TOKENS"), "the table usage header draws");
        assert!(
            text.contains("SELECTED AGENT"),
            "the selected-agent panel draws"
        );
        assert!(
            text.contains("COST BY MODEL"),
            "the model-spend panel draws"
        );
        assert!(text.contains("AGENT STATUS"), "the state panel draws");
        assert!(text.contains('█'), "a telemetry bar draws");
    }

    let wide_second_row = app
        .active_frame
        .mission_row_rects
        .iter()
        .find_map(|(index, rect)| (*index == 1).then_some(*rect))
        .expect("wide dashboard exposes the second session row");
    app.handle_event(crate::event::AppEvent::Mouse(
        ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ),
            column: wide_second_row.x.saturating_add(1),
            row: wide_second_row.y,
            modifiers: KeyModifiers::NONE,
        },
    ));
    assert_eq!(app.mission_cursor, 1, "wide row click selects the session");
    app.mission_cursor = 0;

    // A narrow terminal falls back to a full-width, single-column agent list.
    {
        use ratatui::{backend::TestBackend, Terminal};
        let mut term = Terminal::new(TestBackend::new(60, 18)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let text: String = (0..buf.area.height)
            .flat_map(|r| {
                (0..buf.area.width)
                    .map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
            })
            .collect();
        assert!(text.contains("AGENT SESSIONS"), "compact agent panel draws");
    }

    // A plain click selects the exact rendered row without activating it.
    // Enter remains the explicit open/resume action.
    let active_tab = app.ws().active_tab;
    app.mission_cursor = 0;
    let second_row = app
        .active_frame
        .mission_row_rects
        .iter()
        .find_map(|(index, rect)| (*index == 1).then_some(*rect))
        .expect("second visible session row has a hit target");
    app.handle_event(crate::event::AppEvent::Mouse(
        ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ),
            column: second_row.x.saturating_add(1),
            row: second_row.y,
            modifiers: KeyModifiers::NONE,
        },
    ));
    assert!(app.active_is_mission(), "click stays in Mission Control");
    assert_eq!(
        app.ws().active_tab,
        active_tab,
        "click does not open a pane"
    );
    assert_eq!(app.mission_cursor, 1, "click selects the rendered row");

    // The detail overlay opens on `o` and closes on esc. (`render` publishes
    // `mission_rows`, so it's set now.)
    app.handle_mission_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
    assert!(app.mission_detail.is_some(), "detail overlay opened");
    app.handle_mission_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.mission_detail.is_none(), "detail overlay closed");
}

// docs/54: a blocked agent shows what it's waiting on, and the inline answer
// input captures typing (including keys that are otherwise row shortcuts).
#[test]
fn mission_control_blocked_hint_and_answer_input() {
    use crate::ui::theme::State;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let _env = crate::persist::test_env("mission-answer");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    {
        let s = app.status.get_mut(&pane).unwrap();
        s.agent = "claude".into();
        s.state = State::Blocked;
        s.blocked_hint = Some("Do you want to proceed? (y/n)".into());
    }
    app.open_mission_control(0);
    app.mission_rows = app.build_mission_rows();
    assert_eq!(
        app.mission_rows[0].blocked_hint.as_deref(),
        Some("Do you want to proceed? (y/n)"),
        "the row carries the blocking prompt"
    );

    // Render the tab with both overlays open + a budget set (exercises the
    // blocked-hint row, the detail modal, the answer input, and the header).
    {
        use ratatui::{backend::TestBackend, Terminal};
        app.config.mission_budget = Some(1.0);
        app.mission_detail = Some(0);
        app.mission_answer = Some("hi".into());
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        app.mission_detail = None;
        app.mission_answer = None;
    }

    let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
    // `a` opens the inline answer input.
    app.mission_cursor = 0;
    app.handle_mission_key(key(KeyCode::Char('a')));
    assert_eq!(
        app.mission_answer.as_deref(),
        Some(""),
        "answer input opened"
    );
    // While answering, ordinary shortcut keys are typed, not acted on: `q`
    // types a q rather than closing the tab.
    app.handle_mission_key(key(KeyCode::Char('q')));
    app.handle_mission_key(key(KeyCode::Char('!')));
    assert_eq!(app.mission_answer.as_deref(), Some("q!"));
    assert!(app.active_is_mission(), "still on the mission tab");
    // Enter sends it and closes the input.
    app.handle_mission_key(key(KeyCode::Enter));
    assert!(app.mission_answer.is_none(), "answer sent, input closed");

    // `x` closes the selected live agent's pane.
    app.mission_rows = app.build_mission_rows();
    app.handle_mission_key(key(KeyCode::Char('x')));
    assert!(!app.panes.contains_key(&pane), "x closed the agent's pane");
}
