use super::*;

#[test]
fn older_sessions_default_to_no_closed_workspace_paths() {
    let snapshot: SessionSnapshot = serde_json::from_value(serde_json::json!({
        "version": 1,
        "active_ws": 0,
        "workspaces": [],
    }))
    .unwrap();
    assert!(snapshot.closed_workspace_paths.is_empty());
}

#[test]
fn diff_snapshot_display_state_defaults_without_dropping_the_session() {
    let path = crate::diff::RepoPath::from_path(std::path::Path::new("src/lib.rs")).unwrap();
    let snap = DiffSnap {
        root: PathBuf::from("repo"),
        key: crate::diff::DiffKey {
            repo_id: "repo".into(),
            worktree_id: "tree".into(),
            layer: crate::diff::DiffLayer::Worktree,
            old_path: Some(path.clone()),
            new_path: Some(path),
        },
        status: crate::diff::DiffFileStatus::Modified,
        preference: crate::diff::DiffLayoutPreference::Split,
        scroll: 4,
        selected: 5,
        selected_side: crate::diff::DiffSide::Old,
        horizontal: 6,
        wrap: true,
        context_lines: 7,
        show_line_numbers: false,
    };
    let mut value = serde_json::to_value(snap).unwrap();
    let object = value.as_object_mut().unwrap();
    for key in [
        "preference",
        "scroll",
        "selected",
        "selected_side",
        "horizontal",
        "wrap",
        "context_lines",
        "show_line_numbers",
    ] {
        object.remove(key);
    }

    let restored: DiffSnap = serde_json::from_value(value).unwrap();
    assert_eq!(restored.preference, crate::diff::DiffLayoutPreference::Auto);
    assert_eq!(restored.scroll, 0);
    assert_eq!(restored.selected, 0);
    assert_eq!(restored.selected_side, crate::diff::DiffSide::New);
    assert_eq!(restored.horizontal, 0);
    assert!(!restored.wrap);
    assert_eq!(restored.context_lines, 3);
    assert!(restored.show_line_numbers);
}
