use super::*;

/// Two Codex panes share a directory, so the directory alone cannot say
/// which conversation is whose. A pane whose title names its thread still
/// resolves, even one resumed from the picker before any new prompt; the
/// pane beside it stays unbound rather than taking a guess.
#[test]
fn a_titled_codex_pane_resolves_beside_another_in_its_directory() {
    let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let codex = std::env::temp_dir().join(format!("luvus-titled-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&codex);
    let work = codex.join("work");
    let sessions = codex.join("sessions/2026/09/30");
    std::fs::create_dir_all(&sessions).unwrap();
    for id in ["01a0-named", "01a0-other"] {
        let meta = serde_json::json!({"type": "session_meta", "payload": {"id": id, "cwd": work}});
        std::fs::write(
            sessions.join(format!("rollout-2026-09-30T10-00-00-{id}.jsonl")),
            format!("{meta}\n"),
        )
        .unwrap();
    }
    std::fs::write(
        codex.join("session_index.jsonl"),
        r#"{"id":"01a0-named","thread_name":"core-luvus"}"#,
    )
    .unwrap();
    let previous = std::env::var_os("CODEX_HOME");
    std::env::set_var("CODEX_HOME", &codex);

    let resolve = |titles: &[(u32, &str)], claimed: &[&str]| {
        resolve_pane_sessions(SessionEvidence {
            out: HashMap::new(),
            claimed: claimed
                .iter()
                .map(|id| ("codex".to_string(), id.to_string()))
                .collect(),
            unbound: HashMap::from([(
                ("codex".to_string(), work.clone()),
                vec![PaneId(1), PaneId(2)],
            )]),
            titles: titles
                .iter()
                .map(|(id, title)| (PaneId(*id), title.to_string()))
                .collect(),
            workers: HashSet::new(),
        })
    };
    let named = Some(("codex".to_string(), "01a0-named".to_string()));

    let out = resolve(&[(1, "core-luvus | work"), (2, "work")], &[]);
    assert_eq!(out[&PaneId(1)], named);
    assert_eq!(
        out[&PaneId(2)],
        None,
        "the other pane does not inherit the directory's remaining session"
    );

    let out = resolve(&[(1, "core-luvus | work"), (2, "core-luvus | work")], &[]);
    assert_eq!(
        (&out[&PaneId(1)], &out[&PaneId(2)]),
        (&None, &None),
        "two panes name it"
    );

    let out = resolve(&[(1, "core-luvus | work")], &["01a0-named"]);
    assert_eq!(
        out[&PaneId(1)],
        None,
        "a hook already bound it to another pane"
    );

    match previous {
        Some(value) => std::env::set_var("CODEX_HOME", value),
        None => std::env::remove_var("CODEX_HOME"),
    }
    let _ = std::fs::remove_dir_all(&codex);
}

#[test]
fn a_scheduled_worker_title_never_resolves_its_own_run() {
    let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let codex = std::env::temp_dir().join(format!("luvus-titled-worker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&codex);
    let work = codex.join("work");
    let sessions = codex.join("sessions/2026/10/14");
    std::fs::create_dir_all(&sessions).unwrap();
    for id in ["01a0-named", "01a0-other"] {
        let meta = serde_json::json!({"type": "session_meta", "payload": {"id": id, "cwd": work}});
        std::fs::write(
            sessions.join(format!("rollout-2026-10-14T10-00-00-{id}.jsonl")),
            format!("{meta}\n"),
        )
        .unwrap();
    }
    std::fs::write(
        codex.join("session_index.jsonl"),
        r#"{"id":"01a0-named","thread_name":"nightly-review"}"#,
    )
    .unwrap();
    let previous = std::env::var_os("CODEX_HOME");
    std::env::set_var("CODEX_HOME", &codex);

    // Pane 1 is the scheduled worker in every case.
    let resolve = |panes: &[u32], titles: &[(u32, &str)]| {
        resolve_pane_sessions(SessionEvidence {
            out: HashMap::new(),
            claimed: HashSet::new(),
            unbound: HashMap::from([(
                ("codex".to_string(), work.clone()),
                panes.iter().map(|id| PaneId(*id)).collect(),
            )]),
            titles: titles
                .iter()
                .map(|(id, title)| (PaneId(*id), title.to_string()))
                .collect(),
            workers: HashSet::from([PaneId(1)]),
        })
    };

    let out = resolve(&[1], &[(1, "nightly-review | work")]);
    assert_eq!(out[&PaneId(1)], None, "its title names its own run");

    let out = resolve(
        &[1, 2],
        &[(1, "nightly-review | work"), (2, "nightly-review | work")],
    );
    assert_eq!(
        (&out[&PaneId(1)], &out[&PaneId(2)]),
        (&None, &None),
        "a name the worker shares stays ambiguous"
    );

    let out = resolve(&[1, 2], &[(1, "nightly-review | work"), (2, "work")]);
    assert_eq!(
        (&out[&PaneId(1)], &out[&PaneId(2)]),
        (&None, &None),
        "the pane beside it does not inherit a remaining session"
    );

    match previous {
        Some(value) => std::env::set_var("CODEX_HOME", value),
        None => std::env::remove_var("CODEX_HOME"),
    }
    let _ = std::fs::remove_dir_all(&codex);
}
