use super::*;

#[test]
fn repo_adds_an_open_with_worktree_row_that_shifts_the_indices() {
    let mut p = FolderPicker {
        path: PathBuf::from("/x"),
        entries: vec![Entry {
            name: "a".into(),
            is_dir: true,
        }],
        cursor: 0,
        creating: None,
        going_to: None,
        go_to_cycle: None,
        go_to_generation: 0,
        go_to_scanning: None,
        error: None,
        is_repo: false,
        show_hidden: false,
    };
    // Plain folder: [Open] [Home] [..] [a]
    assert_eq!(p.row_count(), 4);
    assert!(matches!(p.row(0), Row::OpenFolder));
    assert!(matches!(p.row(1), Row::Home));
    assert!(matches!(p.row(2), Row::Up));
    assert!(matches!(p.row(3), Row::Entry(0)));

    // Git repo: the worktree row appears at 1 and pushes the rest down.
    p.is_repo = true;
    assert_eq!(p.row_count(), 5);
    assert!(matches!(p.row(0), Row::OpenFolder));
    assert!(matches!(p.row(1), Row::OpenWorktree));
    assert!(matches!(p.row(2), Row::Home));
    assert!(matches!(p.row(3), Row::Up));
    assert!(matches!(p.row(4), Row::Entry(0)));
}

#[test]
fn picker_home_navigates_once_per_press() {
    use ratatui::crossterm::event::KeyEventKind;

    let _env = crate::persist::test_env("picker-home-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let home = crate::platform::home_dir().expect("test home");
    let elsewhere = complete_fixture("home-repeat");
    app.open_folder_picker_at(elsewhere.clone());
    let event = |kind| {
        crate::event::AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Home,
            KeyModifiers::NONE,
            kind,
        ))
    };

    app.handle_event(event(KeyEventKind::Press));
    assert_eq!(app.picker.as_ref().unwrap().path, home);
    // Browse elsewhere while Home stays held: its Repeat must not re-read.
    app.picker.as_mut().unwrap().path = elsewhere.clone();
    app.handle_event(event(KeyEventKind::Repeat));
    assert_eq!(app.picker.as_ref().unwrap().path, elsewhere);
    let _ = std::fs::remove_dir_all(&elsewhere);
}

#[test]
fn picker_word_delete_repeats_in_both_text_modes() {
    use ratatui::crossterm::event::KeyEventKind;

    let _env = crate::persist::test_env("picker-word-delete-repeat");
    let tmp = complete_fixture("word-delete-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let event = |code, modifiers, kind| {
        crate::event::AppEvent::Key(KeyEvent::new_with_kind(code, modifiers, kind))
    };

    app.open_folder_picker_at(tmp.clone());
    app.picker.as_mut().unwrap().creating = Some("one/two/three".into());
    app.handle_event(event(
        KeyCode::Char('w'),
        KeyModifiers::CONTROL,
        KeyEventKind::Press,
    ));
    app.handle_event(event(
        KeyCode::Char('w'),
        KeyModifiers::CONTROL,
        KeyEventKind::Repeat,
    ));
    assert_eq!(
        app.picker.as_ref().unwrap().creating.as_deref(),
        Some("one/")
    );
    app.handle_event(event(
        KeyCode::Char('w'),
        KeyModifiers::CONTROL,
        KeyEventKind::Release,
    ));

    app.picker.as_mut().unwrap().creating = None;
    app.picker.as_mut().unwrap().going_to = Some("one/two/three".into());
    app.handle_event(event(
        KeyCode::Backspace,
        KeyModifiers::ALT,
        KeyEventKind::Press,
    ));
    app.handle_event(event(
        KeyCode::Backspace,
        KeyModifiers::ALT,
        KeyEventKind::Repeat,
    ));
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("one/")
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn remote_picker_tab_requests_owner_local_machine_form() {
    let _env = crate::persist::test_env("picker-remote-machine");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.client_machine_capable = true;
    app.open_folder_picker();

    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));

    assert!(app.picker.is_some());
    assert!(app.pending_machine_create);
    app.pending_machine_create = false;
    app.handle_picker_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert!(app.picker.is_some());
    assert!(app.pending_machine_create);
}

#[test]
fn selecting_the_worktree_row_opens_the_branch_prompt() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.picker = Some(FolderPicker {
        path: PathBuf::from("/tmp/some-repo"),
        entries: Vec::new(),
        cursor: 1, // the "Open with new worktree" row
        creating: None,
        going_to: None,
        go_to_cycle: None,
        go_to_generation: 0,
        go_to_scanning: None,
        error: None,
        is_repo: true,
        show_hidden: false,
    });
    app.picker_activate(); // ⏎ / click on that row
    assert!(app.picker.is_none(), "picker closes");
    assert!(app.worktree_prompt.is_some(), "branch prompt opens");
    assert_eq!(app.worktree_repo, Some(PathBuf::from("/tmp/some-repo")));
}

#[test]
fn picker_browses_and_opens_a_folder() {
    let tmp = std::env::temp_dir().join(format!("luvus-picker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("sub")).unwrap();
    std::fs::write(tmp.join("readme.txt"), "hi").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspaces_before = app.workspaces.len();

    app.open_folder_picker();
    // Point the picker at our temp dir and refresh.
    app.picker.as_mut().unwrap().path = tmp.clone();
    app.picker_refresh();
    let entries = &app.picker.as_ref().unwrap().entries;
    // Folders and files both show; the folder sorts before the file.
    assert!(entries.iter().any(|e| e.name == "sub" && e.is_dir));
    assert!(entries.iter().any(|e| e.name == "readme.txt" && !e.is_dir));
    assert!(entries[0].is_dir, "directories are listed before files");

    // Dotfiles are hidden by default; `.` toggles them on and back off.
    std::fs::write(tmp.join(".secret"), "x").unwrap();
    app.picker_refresh();
    assert!(!app.picker.as_ref().unwrap().show_hidden);
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
    let entries = &app.picker.as_ref().unwrap().entries;
    assert!(app.picker.as_ref().unwrap().show_hidden);
    assert!(entries.iter().any(|e| e.name == ".secret"));
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
    let entries = &app.picker.as_ref().unwrap().entries;
    assert!(!app.picker.as_ref().unwrap().show_hidden);
    assert!(!entries.iter().any(|e| e.name == ".secret"));

    // Selection survives `.` filter changes by identity, not index:
    // dotfiles sort before "readme.txt", so toggling shifts indices — the
    // highlight must stay on the same entry.
    let leading = app.picker.as_ref().unwrap().leading();
    let readme_idx = entries.iter().position(|e| e.name == "readme.txt").unwrap();
    app.picker.as_mut().unwrap().cursor = leading + readme_idx;
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
    {
        let p = app.picker.as_ref().unwrap();
        match p.row(p.cursor) {
            Row::Entry(i) => assert_eq!(p.entries[i].name, "readme.txt"),
            other => panic!("expected readme.txt selected, got {:?}", other),
        }
    }
    // Cursor on a dotfile that gets filtered out → falls back to an
    // action row instead of silently landing on an unrelated directory.
    let secret_idx = app
        .picker
        .as_ref()
        .unwrap()
        .entries
        .iter()
        .position(|e| e.name == ".secret")
        .unwrap();
    app.picker.as_mut().unwrap().cursor = leading + secret_idx;
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
    let p = app.picker.as_ref().unwrap();
    assert!(!matches!(p.row(p.cursor), Row::Entry(_)));

    // Cursor 0 = "use this folder" → opens the browsed folder as a workspace.
    app.picker.as_mut().unwrap().cursor = 0;
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.picker.is_none(), "picker closed after opening");
    assert_eq!(
        app.workspaces.len(),
        workspaces_before + 1,
        "a workspace was created"
    );
    assert_eq!(app.workspaces.last().unwrap().cwd, tmp);

    // Reopen and make a new folder: it opens as a workspace immediately (one step).
    app.open_folder_picker();
    app.picker.as_mut().unwrap().path = tmp.clone();
    app.picker_refresh();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    for c in "fresh".chars() {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(tmp.join("fresh").is_dir(), "new folder created");
    assert!(
        app.picker.is_none(),
        "new folder opens as a workspace (no second Enter)"
    );
    assert_eq!(app.workspaces.len(), workspaces_before + 2);
    assert_eq!(app.workspaces.last().unwrap().cwd, tmp.join("fresh"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn go_to_browses_a_path_without_opening_it() {
    let _env = crate::persist::test_env("picker-go-to");
    let tmp = std::env::temp_dir().join(format!("luvus-picker-go-{}", std::process::id()));
    let target = tmp.join("nested");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&target).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspaces_before = app.workspaces.len();
    app.open_folder_picker_at(tmp.clone());

    app.handle_picker_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    assert_eq!(app.picker.as_ref().unwrap().going_to.as_deref(), Some(""));
    for c in target.display().to_string().chars() {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let picker = app.picker.as_ref().expect("navigation keeps picker open");
    assert_eq!(picker.path, target);
    assert!(
        picker.going_to.is_none(),
        "successful navigation exits input"
    );
    assert_eq!(
        app.workspaces.len(),
        workspaces_before,
        "Go to must not open a workspace"
    );

    // Explicit confirmation is still required.
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.picker.is_none());
    assert_eq!(app.workspaces.len(), workspaces_before + 1);
    assert_eq!(app.workspaces.last().unwrap().cwd, target);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn go_to_keeps_invalid_paths_editable() {
    let _env = crate::persist::test_env("picker-go-to-invalid");
    let tmp = std::env::temp_dir().join(format!("luvus-picker-go-invalid-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    for c in "missing".chars() {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let picker = app.picker.as_ref().unwrap();
    assert_eq!(picker.path, tmp, "failed navigation keeps current folder");
    assert_eq!(picker.going_to.as_deref(), Some("missing"));
    assert!(picker.error.is_some());

    app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(app.picker.as_ref().unwrap().error.is_none());
    app.handle_picker_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let picker = app.picker.as_ref().expect("Escape only closes Go to input");
    assert!(picker.going_to.is_none());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn home_row_and_go_to_footer_are_interactive() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let _env = crate::persist::test_env("picker-home-and-footer");
    let tmp = std::env::temp_dir().join(format!("luvus-picker-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspaces_before = app.workspaces.len();
    app.open_folder_picker_at(tmp.clone());

    let home_row = (0..app.picker.as_ref().unwrap().row_count())
        .find(|&i| matches!(app.picker.as_ref().unwrap().row(i), Row::Home))
        .unwrap();
    app.picker.as_mut().unwrap().cursor = home_row;
    app.picker_activate();
    assert_eq!(
        app.picker.as_ref().unwrap().path,
        crate::platform::home_dir().unwrap()
    );
    assert_eq!(app.workspaces.len(), workspaces_before);

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("Home"));
    assert!(screen.contains("go to"));

    let modal = app
        .picker_rects
        .iter()
        .find_map(|(hit, rect)| (*hit == PickerHit::Modal).then_some(*rect))
        .expect("modal hit target");
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: modal.x,
        row: modal.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.picker.is_some(), "clicking modal chrome keeps it open");

    let go_to = app
        .picker_rects
        .iter()
        .find_map(|(hit, rect)| (*hit == PickerHit::Hint(KeyCode::Char('g'))).then_some(*rect))
        .expect("Go to footer hit target");
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: go_to.x,
        row: go_to.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.picker.as_ref().unwrap().going_to.is_some());

    let _ = std::fs::remove_dir_all(&tmp);
}

/// A pasted path navigates the picker instead of leaking into the pane
/// behind it — the only way to reach a deep folder without walking there.
#[test]
fn pasting_a_path_jumps_the_picker_there() {
    let tmp = std::env::temp_dir().join(format!("luvus-pickpaste-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let deep = tmp.join("a").join("b");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("f.txt"), "hi").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker();

    // Quoted, with trailing whitespace — what a file manager actually pastes.
    app.handle_event(crate::event::AppEvent::Paste(format!(
        "\"{}\"  ",
        deep.display()
    )));
    assert_eq!(
        app.picker.as_ref().unwrap().path,
        deep,
        "jumped to the path"
    );

    // A pasted *file* means its folder.
    app.handle_event(crate::event::AppEvent::Paste(
        deep.join("f.txt").display().to_string(),
    ));
    assert_eq!(app.picker.as_ref().unwrap().path, deep);

    // Nonsense reports itself and leaves the browsed folder alone.
    app.handle_event(crate::event::AppEvent::Paste("nope-not-a-path".into()));
    assert_eq!(app.picker.as_ref().unwrap().path, deep);
    assert!(app.picker.as_ref().unwrap().error.is_some());

    // A relative path resolves against the browsed folder — including a bare
    // filename, whose parent is the empty path and would otherwise strand
    // the picker on a folder that does not exist.
    app.handle_event(crate::event::AppEvent::Paste("f.txt".into()));
    assert_eq!(app.picker.as_ref().unwrap().path, deep);
    assert!(app.picker.as_ref().unwrap().error.is_none());
    app.picker.as_mut().unwrap().path = tmp.clone();
    app.picker_refresh();
    app.handle_event(crate::event::AppEvent::Paste("a/b".into()));
    assert_eq!(
        app.picker.as_ref().unwrap().path,
        deep,
        "walked down from here"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn paste_respects_picker_text_modes() {
    let _env = crate::persist::test_env("picker-paste-modes");
    let tmp = std::env::temp_dir().join(format!("luvus-pickmodes-{}", std::process::id()));
    let deep = tmp.join("nested");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&deep).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());

    app.picker_start_go_to();
    app.handle_event(AppEvent::Paste(format!("\"{}\"\n", deep.display())));
    let picker = app.picker.as_ref().unwrap();
    assert_eq!(picker.path, tmp, "paste only fills the Go To field");
    assert_eq!(
        picker.going_to.as_deref(),
        Some(format!("\"{}\"", deep.display()).as_str())
    );

    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.picker.as_ref().unwrap().path, deep);

    app.handle_picker_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    app.handle_event(AppEvent::Paste("new\nfolder".into()));
    assert_eq!(
        app.picker.as_ref().unwrap().creating.as_deref(),
        Some("newfolder")
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

fn complete_fixture(label: &str) -> PathBuf {
    let tmp = std::env::temp_dir().join(format!("luvus-pickcomp-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    tmp
}

/// Take the next queued completion off the channel without applying it, so a
/// test can change state first and prove the result is discarded.
fn take_completion(rx: &std::sync::mpsc::Receiver<AppEvent>) -> io_jobs::Completion {
    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(AppEvent::IoCompleted(completion)) => return completion,
            Ok(_) => continue,
            Err(error) => panic!("completion never arrived: {error}"),
        }
    }
}

/// Drive one Tab the way the event loop does: the keypress queues a scan on
/// the filesystem worker, and its completion applies on a later turn.
fn press_tab(app: &mut App, rx: &std::sync::mpsc::Receiver<AppEvent>, key: KeyEvent) {
    let pending_before = app
        .picker
        .as_ref()
        .is_some_and(|p| p.go_to_scanning.is_some());
    app.handle_picker_key(key);
    let queued = app
        .picker
        .as_ref()
        .is_some_and(|p| p.go_to_scanning.is_some());
    if queued && !pending_before {
        take_completion(rx).apply(app);
    }
}

#[test]
fn complete_go_to_unique_match_appends_separator_and_skips_files() {
    let tmp = complete_fixture("unique");
    std::fs::create_dir_all(tmp.join("Documents").join("src")).unwrap();
    std::fs::write(tmp.join("file.txt"), "x").unwrap();
    std::fs::write(tmp.join("Do-not"), "file").unwrap();

    let (text, cycle) = complete_go_to("Do", &tmp, None, false, None, false).unwrap();
    assert_eq!(text, "Documents/");
    assert!(cycle.is_none(), "unique match does not start a cycle");

    let (text, cycle) = complete_go_to("Documents/", &tmp, None, false, None, false).unwrap();
    assert_eq!(text, "Documents/src/");
    assert!(cycle.is_none());

    assert!(
        complete_go_to("file", &tmp, None, false, None, false).is_none(),
        "files are not completed"
    );
    assert_eq!(
        complete_go_to("\"Do\"", &tmp, None, false, None, false)
            .unwrap()
            .0,
        "Documents/"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn complete_go_to_extends_shared_prefix_then_cycles() {
    let tmp = complete_fixture("cycle");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();
    std::fs::create_dir_all(tmp.join("Downloads")).unwrap();

    let (text, cycle) = complete_go_to("D", &tmp, None, false, None, false).unwrap();
    assert_eq!(text, "Do");
    let cycle = cycle.expect("ambiguous names keep cycle state");

    let (text, cycle) = complete_go_to(&text, &tmp, None, false, Some(&cycle), false).unwrap();
    assert_eq!(text, "Documents");
    let cycle = cycle.unwrap();

    let (text, cycle) = complete_go_to(&text, &tmp, None, false, Some(&cycle), false).unwrap();
    assert_eq!(text, "Downloads");
    let cycle = cycle.unwrap();

    let (text, cycle) = complete_go_to(&text, &tmp, None, false, Some(&cycle), false).unwrap();
    assert_eq!(text, "Documents", "Tab wraps forward");
    let cycle = cycle.unwrap();

    let (text, _) = complete_go_to(&text, &tmp, None, false, Some(&cycle), true).unwrap();
    assert_eq!(text, "Downloads", "BackTab cycles backwards");

    let (text, _) = complete_go_to("Do", &tmp, None, false, None, true).unwrap();
    assert_eq!(text, "Downloads", "first BackTab starts at the last match");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn complete_go_to_keeps_tilde_stem_and_separator() {
    let home = complete_fixture("home");
    let current = complete_fixture("cwd");
    std::fs::create_dir_all(home.join("Documents")).unwrap();
    std::fs::create_dir_all(current.join("sub").join("docs")).unwrap();
    std::fs::create_dir_all(current.join("other")).unwrap();

    assert_eq!(
        complete_go_to("~", &current, Some(&home), false, None, false)
            .unwrap()
            .0,
        "~/"
    );
    assert_eq!(
        complete_go_to("~/Do", &current, Some(&home), false, None, false)
            .unwrap()
            .0,
        "~/Documents/"
    );
    assert_eq!(
        complete_go_to("sub/do", &current, None, false, None, false)
            .unwrap()
            .0,
        "sub/docs/"
    );

    let (text, cycle) = complete_go_to("", &current, None, false, None, false).unwrap();
    assert_eq!(text, "other");
    let cycle = cycle.expect("empty input cycles the current folder's children");
    let (text, _) = complete_go_to(&text, &current, None, false, Some(&cycle), false).unwrap();
    assert_eq!(text, "sub");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&current);
}

#[test]
fn complete_go_to_hidden_dirs_follow_prefix_and_show_hidden() {
    let tmp = complete_fixture("hidden");
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::create_dir_all(tmp.join(".git")).unwrap();

    assert_eq!(
        complete_go_to("", &tmp, None, false, None, false)
            .unwrap()
            .0,
        "src/"
    );
    assert_eq!(
        complete_go_to(".", &tmp, None, false, None, false)
            .unwrap()
            .0,
        ".git/"
    );
    let (text, cycle) = complete_go_to("", &tmp, None, true, None, false).unwrap();
    assert_eq!(text, ".git");
    let cycle = cycle.unwrap();
    let (text, _) = complete_go_to(&text, &tmp, None, true, Some(&cycle), false).unwrap();
    assert_eq!(text, "src");

    assert!(complete_go_to("missing", &tmp, None, false, None, false).is_none());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn complete_go_to_is_case_insensitive() {
    let tmp = complete_fixture("case");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();
    assert_eq!(
        complete_go_to("doc", &tmp, None, false, None, false)
            .unwrap()
            .0,
        "Documents/"
    );
    assert_eq!(
        complete_go_to("DOC", &tmp, None, false, None, false)
            .unwrap()
            .0,
        "Documents/"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn delete_last_path_word_drops_one_component() {
    let mut buf = String::from("~/Documents/src/");
    delete_last_path_word(&mut buf);
    assert_eq!(buf, "~/Documents/");
    delete_last_path_word(&mut buf);
    assert_eq!(buf, "~/");
    delete_last_path_word(&mut buf);
    assert_eq!(buf, "");
    delete_last_path_word(&mut buf);
    assert_eq!(buf, "");

    buf = String::from("foo/bar");
    delete_last_path_word(&mut buf);
    assert_eq!(buf, "foo/");

    // `\` is a separator only where the OS agrees. On Unix it is part of the
    // name, so the whole thing is one component.
    buf = String::from(r"foo\bar\");
    delete_last_path_word(&mut buf);
    if cfg!(windows) {
        assert_eq!(buf, "foo\\");
    } else {
        assert_eq!(buf, "");
    }

    buf = String::from(r"keep/lit\folder");
    delete_last_path_word(&mut buf);
    if cfg!(windows) {
        assert_eq!(buf, "keep/lit\\", "`\\` is a boundary on Windows");
    } else {
        assert_eq!(buf, "keep/", "only `/` bounds a component on Unix");
    }

    // A `~\` stem is a boundary on either platform, because Enter accepts
    // that spelling everywhere. Deleting a name must not strand the user
    // without the home prefix they typed.
    buf = String::from(r"~\Documents");
    delete_last_path_word(&mut buf);
    assert_eq!(buf, "~\\");
    // The stem itself is still deletable once nothing follows it, exactly
    // like `~/`.
    delete_last_path_word(&mut buf);
    assert_eq!(buf, "");
}

#[test]
fn go_to_alt_backspace_deletes_a_path_word() {
    let _env = crate::persist::test_env("picker-go-to-word-delete");
    let tmp = complete_fixture("word-delete");

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    for c in "~/Documents/src/".chars() {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("~/Documents/")
    );
    assert!(app.picker.as_ref().unwrap().go_to_cycle.is_none());

    app.handle_picker_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(app.picker.as_ref().unwrap().going_to.as_deref(), Some("~/"));

    app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL));
    assert_eq!(app.picker.as_ref().unwrap().going_to.as_deref(), Some(""));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn go_to_tab_completes_folders_without_opening() {
    let _env = crate::persist::test_env("picker-go-to-tab");
    let tmp = complete_fixture("app-tab");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();
    std::fs::create_dir_all(tmp.join("Downloads")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspaces_before = app.workspaces.len();
    app.open_folder_picker_at(tmp.clone());

    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(
        app.picker.as_ref().unwrap().going_to.is_none(),
        "Tab is inert while browsing"
    );
    assert!(
        app.picker.as_ref().unwrap().go_to_scanning.is_none(),
        "browsing queues no scan"
    );

    app.picker_start_go_to();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
    press_tab(
        &mut app,
        &rx,
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
    );
    assert_eq!(app.picker.as_ref().unwrap().going_to.as_deref(), Some("Do"));
    assert!(app.picker.as_ref().unwrap().go_to_cycle.is_some());

    // Stepping an armed cycle is in-memory only: no scan is queued, so these
    // presses need no completion pumped.
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(
        app.picker.as_ref().unwrap().go_to_scanning.is_none(),
        "cycling stays off the worker"
    );
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("Documents")
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("Downloads")
    );

    app.handle_picker_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(
        app.picker.as_ref().unwrap().go_to_cycle.is_none(),
        "typing clears cycle state"
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    app.handle_event(AppEvent::Paste("s".into()));
    assert!(app.picker.as_ref().unwrap().go_to_cycle.is_none());

    let before = app.picker.as_ref().unwrap().going_to.clone();
    press_tab(
        &mut app,
        &rx,
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
    );
    assert_eq!(
        app.picker.as_ref().unwrap().going_to,
        before,
        "failed completion is a no-op"
    );

    if let Some(buf) = app.picker.as_mut().unwrap().going_to.as_mut() {
        buf.clear();
        buf.push_str("Documents");
    }
    press_tab(
        &mut app,
        &rx,
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
    );
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("Documents/")
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.picker.as_ref().unwrap().path, tmp.join("Documents"));
    assert_eq!(app.workspaces.len(), workspaces_before);

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn go_to_footer_complete_hint_is_clickable() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let _env = crate::persist::test_env("picker-go-to-tab-footer");
    let tmp = complete_fixture("footer");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("complete"));
    assert!(screen.contains("go to"));

    let tab = app
        .picker_rects
        .iter()
        .find_map(|(hit, rect)| (*hit == PickerHit::Hint(KeyCode::Tab)).then_some(*rect))
        .expect("Tab complete footer hit target");
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: tab.x,
        row: tab.y,
        modifiers: KeyModifiers::NONE,
    }));
    // A clicked hint replays the key, so it queues the same scan Tab does.
    take_completion(&rx).apply(&mut app);
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("Documents/")
    );

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn navigating_drops_stale_go_to_completions() {
    let _env = crate::persist::test_env("picker-go-to-stale-cycle");
    let tmp = complete_fixture("stale-cycle");
    std::fs::create_dir_all(tmp.join("alpha")).unwrap();
    std::fs::create_dir_all(tmp.join("alphabet")).unwrap();
    std::fs::create_dir_all(tmp.join("zulu")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    // Arm a cycle, then navigate by click while Go to is still open. The
    // candidates were listed from the previous directory, so they must go.
    let arm = |app: &mut App, rx: &std::sync::mpsc::Receiver<AppEvent>| {
        app.picker_start_go_to();
        for c in "al".chars() {
            app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        press_tab(app, rx, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            app.picker.as_ref().unwrap().going_to.as_deref(),
            Some("alpha")
        );
        assert!(app.picker.as_ref().unwrap().go_to_cycle.is_some());
    };

    app.open_folder_picker_at(tmp.clone());
    arm(&mut app, &rx);
    let zulu_row = {
        let p = app.picker.as_ref().unwrap();
        let idx = p.entries.iter().position(|e| e.name == "zulu").unwrap();
        p.leading() + idx
    };
    app.picker_click(zulu_row);
    let p = app.picker.as_ref().unwrap();
    assert_eq!(p.path, tmp.join("zulu"));
    assert!(
        p.go_to_cycle.is_none(),
        "a row click must not leave the old folder's candidates armed"
    );

    // The `..` row is the same story (row 2 outside a repo: open, home, up).
    app.open_folder_picker_at(tmp.clone());
    assert!(
        !app.picker.as_ref().unwrap().is_repo,
        "fixture is not a repo"
    );
    arm(&mut app, &rx);
    app.picker_click(2);
    let p = app.picker.as_ref().unwrap();
    assert_eq!(p.path, tmp.parent().unwrap());
    assert!(p.go_to_cycle.is_none(), "`..` invalidates the candidates");

    // So is re-listing the same folder under a different filter.
    app.open_folder_picker_at(tmp.clone());
    arm(&mut app, &rx);
    app.picker_toggle_hidden();
    assert!(
        app.picker.as_ref().unwrap().go_to_cycle.is_none(),
        "re-listing invalidates the candidates"
    );

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn go_to_treats_backslash_as_the_os_does() {
    let tmp = complete_fixture("backslash");
    let home = complete_fixture("backslash-home");
    std::fs::create_dir_all(home.join("Documents")).unwrap();

    // A `~/` stem is never a completion candidate itself, and `~\` — which
    // Enter already accepts — resolves through $HOME the same way.
    assert_eq!(
        complete_go_to("~/Do", &tmp, Some(&home), false, None, false)
            .unwrap()
            .0,
        "~/Documents/"
    );
    assert_eq!(
        complete_go_to("~\\Do", &tmp, Some(&home), false, None, false)
            .unwrap()
            .0,
        "~\\Documents/"
    );

    // On Unix `\` is a legal filename character, so a directory holding one
    // is a single component that completes and deletes as a whole.
    #[cfg(not(windows))]
    {
        std::fs::create_dir_all(tmp.join(r"lit\folder").join("inner")).unwrap();

        assert_eq!(
            complete_go_to("lit", &tmp, None, false, None, false)
                .unwrap()
                .0,
            "lit\\folder/"
        );
        assert_eq!(
            complete_go_to(r"lit\folder/in", &tmp, None, false, None, false)
                .unwrap()
                .0,
            "lit\\folder/inner/",
            "completion continues inside a backslash-named directory"
        );

        let mut buf = String::from(r"lit\folder");
        delete_last_path_word(&mut buf);
        assert_eq!(buf, "", "the backslash is part of the name, not a boundary");
    }

    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn complete_go_to_steps_past_an_exact_match() {
    let tmp = complete_fixture("exact");
    std::fs::create_dir_all(tmp.join("foo")).unwrap();
    std::fs::create_dir_all(tmp.join("foobar")).unwrap();
    std::fs::create_dir_all(tmp.join("foobaz")).unwrap();

    // `foo` is both the shared prefix and a real match, so the first Tab has
    // to move instead of redrawing the same text.
    let (text, cycle) = complete_go_to("foo", &tmp, None, false, None, false).unwrap();
    assert_eq!(text, "foobar");
    let cycle = cycle.unwrap();
    let (text, _) = complete_go_to(&text, &tmp, None, false, Some(&cycle), false).unwrap();
    assert_eq!(text, "foobaz");

    let (text, _) = complete_go_to("foo", &tmp, None, false, None, true).unwrap();
    assert_eq!(text, "foobaz", "BackTab steps the other way");

    // A shared prefix longer than the buffer still extends first — but since
    // `foo` is a real directory, the cycle is armed there so the Tab after
    // that steps on instead of redrawing `foo`.
    let (text, cycle) = complete_go_to("f", &tmp, None, false, None, false).unwrap();
    assert_eq!(text, "foo");
    let cycle = cycle.unwrap();
    let (text, _) = complete_go_to(&text, &tmp, None, false, Some(&cycle), false).unwrap();
    assert_eq!(text, "foobar");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn go_to_completion_runs_off_the_app_loop() {
    let _env = crate::persist::test_env("picker-go-to-offloop");
    let tmp = complete_fixture("offloop");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();
    std::fs::create_dir_all(tmp.join("Downloads")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));

    // Tab returns before any directory is read: the keypress only queues the
    // scan, so the field is still exactly what the user typed.
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let p = app.picker.as_ref().unwrap();
    assert_eq!(p.going_to.as_deref(), Some("D"));
    assert!(
        p.go_to_scanning.is_some(),
        "the scan is queued, not run inline"
    );
    assert!(p.go_to_cycle.is_none());

    // A second Tab while one scan is outstanding must not queue another.
    let generation = app.picker.as_ref().unwrap().go_to_generation;
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(
        app.picker.as_ref().unwrap().go_to_generation,
        generation,
        "one scan at a time"
    );

    take_completion(&rx).apply(&mut app);
    let p = app.picker.as_ref().unwrap();
    assert_eq!(p.going_to.as_deref(), Some("Do"));
    assert!(
        p.go_to_scanning.is_none(),
        "the slot is released on completion"
    );
    assert!(p.go_to_cycle.is_some());

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn stale_go_to_scans_are_discarded() {
    let _env = crate::persist::test_env("picker-go-to-stale-scan");
    let tmp = complete_fixture("stale-scan");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();
    let other = tmp.join("other");
    std::fs::create_dir_all(other.join("Different")).unwrap();

    // Every one of these happens between the keypress and the completion, and
    // each must make the in-flight result inapplicable.
    for scenario in ["typed", "deleted", "navigated", "cancelled", "closed"] {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_folder_picker_at(tmp.clone());
        app.picker_start_go_to();
        app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
        app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(app.picker.as_ref().unwrap().go_to_scanning.is_some());
        let completion = take_completion(&rx);

        match scenario {
            "typed" => app.handle_picker_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            "deleted" => {
                app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
            }
            // Row 3 outside a repo is the first entry: `other`.
            "navigated" => {
                let row = {
                    let p = app.picker.as_ref().unwrap();
                    let idx = p.entries.iter().position(|e| e.name == "other").unwrap();
                    p.leading() + idx
                };
                app.picker_click(row);
            }
            "cancelled" => app.handle_picker_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            "closed" => app.close_folder_picker(),
            _ => unreachable!(),
        }
        let before = app.picker.as_ref().and_then(|p| p.going_to.clone());

        assert!(
            !completion.apply(&mut app),
            "{scenario}: a superseded scan must not redraw the field"
        );
        match app.picker.as_ref() {
            Some(p) => {
                assert_eq!(
                    p.going_to, before,
                    "{scenario}: field left as the user left it"
                );
                assert!(p.go_to_cycle.is_none(), "{scenario}: no candidates armed");
                assert!(
                    p.go_to_scanning.is_none(),
                    "{scenario}: the slot is released anyway"
                );
            }
            None => assert_eq!(scenario, "closed"),
        }

        // The released slot means the next Tab still works.
        if app.picker.is_some() {
            app.picker_start_go_to();
            app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
            press_tab(
                &mut app,
                &rx,
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            );
            let expected = match scenario {
                "navigated" => "Different/",
                _ => "Documents/",
            };
            assert_eq!(
                app.picker.as_ref().unwrap().going_to.as_deref(),
                Some(expected),
                "{scenario}: completion recovers against the live folder"
            );
        }
        app.drain_io_jobs();
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn reopening_defers_tab_until_the_abandoned_scan_lands() {
    let _env = crate::persist::test_env("picker-go-to-reopen");
    let tmp = complete_fixture("reopen");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let abandoned = take_completion(&rx);

    app.close_folder_picker();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.picker.as_ref().unwrap().going_to.as_deref(), Some("D"));
    assert!(
        app.picker.as_ref().unwrap().go_to_scanning.is_none(),
        "Tab must not admit a second job while the closed picker's listing still occupies IoJobs"
    );

    assert!(
        !abandoned.apply(&mut app),
        "the abandoned listing must not write into the reopened field"
    );
    assert!(
        app.picker.as_ref().unwrap().go_to_scanning.is_some(),
        "the remembered Tab starts one scan after the old listing lands"
    );
    take_completion(&rx).apply(&mut app);
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("Documents/")
    );

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn go_to_candidates_stay_bounded_without_overclaiming() {
    let tmp = complete_fixture("bounded");
    // More matches than the cap, all sharing `dir-`, so the shared prefix the
    // field may claim is decided by the whole set and not just the retained
    // slice. Two names below keep it from growing past `dir-`.
    for i in 0..(MAX_GO_TO_MATCHES + 64) {
        std::fs::create_dir_all(tmp.join(format!("dir-{i:04}"))).unwrap();
    }
    let listed = list_go_to_dirs(&tmp, "dir-", false);
    assert_eq!(
        listed.names.len(),
        MAX_GO_TO_MATCHES,
        "the list handed back to the loop is capped"
    );
    assert_eq!(
        listed.common, "dir-0",
        "names dropped past the cap still constrain the shared prefix"
    );

    // Completing must not invent text beyond what every match agrees on.
    let (text, cycle) = scan_go_to("dir-", &tmp, None, false, false).unwrap();
    assert_eq!(text, "dir-0");
    assert_eq!(cycle.unwrap().matches.len(), MAX_GO_TO_MATCHES);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn a_late_scan_does_not_release_a_newer_scans_slot() {
    let _env = crate::persist::test_env("picker-go-to-late-scan");
    let tmp = complete_fixture("late-scan");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));

    // Queue one scan and hold its completion, then edit so it can never
    // apply. Editing retires its UI slot; the worker occupancy stays until
    // apply, so the next Tab must not admit a second job.
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let first = take_completion(&rx);
    app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(app.picker.as_ref().unwrap().go_to_scanning.is_none());

    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(
        app.picker.as_ref().unwrap().go_to_scanning.is_none(),
        "Tab remembers a rescan instead of admitting a second job"
    );

    // The abandoned listing starts that rescan and must not write the field.
    assert!(!first.apply(&mut app));
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("D"),
        "a late scan must not write the field"
    );
    let second_slot = app.picker.as_ref().unwrap().go_to_scanning;
    assert!(
        second_slot.is_some(),
        "the remembered Tab starts one new scan"
    );

    take_completion(&rx).apply(&mut app);
    let p = app.picker.as_ref().unwrap();
    assert_eq!(p.going_to.as_deref(), Some("Documents/"));
    assert!(p.go_to_scanning.is_none());

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn an_obsolete_scan_does_not_gate_the_next_tab() {
    let _env = crate::persist::test_env("picker-go-to-supersede");
    let tmp = complete_fixture("supersede");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();
    std::fs::create_dir_all(tmp.join("Music")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));

    // Hold the first scan's completion: on a stalled mount this is the
    // listing that has not come back yet.
    let stalled = take_completion(&rx);
    let stalled_slot = app.picker.as_ref().unwrap().go_to_scanning;
    assert!(stalled_slot.is_some());

    // The user gives up on it and types something else. Tab must accept the
    // new text without admitting another job behind the stalled read.
    app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(
        app.picker.as_ref().unwrap().go_to_scanning.is_none(),
        "editing retires the doomed scan's UI slot"
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE));
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(
        app.picker.as_ref().unwrap().go_to_scanning.is_none(),
        "Tab does not queue a second job while one is draining"
    );
    assert_eq!(app.picker.as_ref().unwrap().going_to.as_deref(), Some("M"));

    // The abandoned listing finally lands, starts the remembered scan, and
    // must not write the old completion into the new text.
    assert!(!stalled.apply(&mut app));
    assert_eq!(app.picker.as_ref().unwrap().going_to.as_deref(), Some("M"));
    take_completion(&rx).apply(&mut app);
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("Music/"),
        "the remembered Tab completes against the live field"
    );

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn a_deferred_backtab_keeps_reverse_direction() {
    let _env = crate::persist::test_env("picker-go-to-deferred-backtab");
    let tmp = complete_fixture("deferred-backtab");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();
    std::fs::create_dir_all(tmp.join("Downloads")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    for c in "Do".chars() {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let stalled = take_completion(&rx);

    app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
    app.handle_picker_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert!(!stalled.apply(&mut app));
    take_completion(&rx).apply(&mut app);
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("Downloads"),
        "deferred BackTab must start at the last match"
    );

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn obsolete_go_to_scans_do_not_fill_the_io_queue() {
    let _env = crate::persist::test_env("picker-go-to-queue");
    let tmp = complete_fixture("queue");
    std::fs::create_dir_all(tmp.join("Documents")).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
    app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let stalled = take_completion(&rx);

    // Seven edit-plus-Tab gestures used to admit seven more jobs into the
    // shared eight-job budget. They must collapse into one remembered rescan.
    for _ in 0..7 {
        app.handle_picker_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.handle_picker_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE));
        app.handle_picker_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    }
    assert!(app.picker.as_ref().unwrap().go_to_scanning.is_none());

    let mut dummy = 0;
    while app
        .io_jobs
        .submit(app.app_tx.clone(), || Box::new(|_| false))
        .is_ok()
    {
        dummy += 1;
        assert!(
            dummy < 16,
            "admission must remain bounded even if this helper loops"
        );
    }
    assert!(
        dummy >= 7,
        "one held Go to listing must leave room in the shared budget, got {dummy} free slots"
    );

    stalled.apply(&mut app);
    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn go_to_completes_symlinked_directories_like_enter_does() {
    let _env = crate::persist::test_env("picker-go-to-symlink");
    let tmp = complete_fixture("symlink");
    let target = tmp.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, tmp.join("linked")).unwrap();
    std::os::unix::fs::symlink(tmp.join("nowhere"), tmp.join("dangling")).unwrap();
    std::fs::write(tmp.join("plain-file"), b"x").unwrap();
    std::os::unix::fs::symlink(tmp.join("plain-file"), tmp.join("linked-file")).unwrap();

    // A link to a directory completes: Enter resolves it with `is_dir`, so
    // refusing to complete it would make Tab disagree with Enter.
    assert_eq!(
        scan_go_to("link", &tmp, None, false, false).unwrap().0,
        "linked/"
    );
    // A link to a file, and one that resolves to nothing, are not folders.
    assert!(scan_go_to("linked-f", &tmp, None, false, false).is_none());
    assert!(scan_go_to("dang", &tmp, None, false, false).is_none());

    // And Enter agrees, which is the contract being matched.
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_folder_picker_at(tmp.clone());
    app.picker_start_go_to();
    for c in "link".chars() {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    press_tab(
        &mut app,
        &rx,
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
    );
    assert_eq!(
        app.picker.as_ref().unwrap().going_to.as_deref(),
        Some("linked/")
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.picker.as_ref().unwrap().path, tmp.join("linked"));

    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&tmp);
}
