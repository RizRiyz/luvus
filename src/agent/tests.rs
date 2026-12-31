use super::*;
use std::fs;
use std::path::PathBuf;

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("luvus-agent-{}-{}", tag, std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// Claude collapses every non-alphanumeric character of the cwd, not just
/// the separators. Encoding only `/ \ . :` kept the space in `Codigo fuente`
/// and no Windows project with a space in its path was ever found.
#[test]
fn claude_project_dir_encodes_every_non_alphanumeric() {
    let base = Path::new("claude-store");
    let enc = |cwd: &str| {
        claude_project_dir(base, Path::new(cwd))
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(
        enc(r"C:\Users\developer\project"),
        "C--Users-developer-project",
        "drive colon"
    );
    assert_eq!(
        enc(r"D:\Work\source code\project"),
        "D--Work-source-code-project",
        "the space too"
    );
    assert_eq!(
        enc("/home/developer/data_pipeline"),
        "-home-developer-data-pipeline",
        "underscore"
    );
    assert_eq!(
        enc("/workspace/café"),
        "-workspace-caf-",
        "non-ASCII letter"
    );
    assert_eq!(
        claude_project_dir(base, Path::new(r"C:\Users\developer\project")),
        base.join("projects").join("C--Users-developer-project"),
        "a Windows drive path stays inside Claude's configured store"
    );
}
#[test]
fn resume_commands() {
    assert!(resume_command("claude", "abc")
        .unwrap()
        .contains("claude --resume"));
    assert!(resume_command("copilot", "x9")
        .unwrap()
        .contains("copilot --resume="));
    assert!(resume_command("opencode", "ses_1")
        .unwrap()
        .contains("opencode --session"));
    assert_eq!(
        resume_command("opencode2", "ses_2").as_deref(),
        Some("opencode --session 'ses_2'\r")
    );
    // Aliases + resume-only agents resolve through the registry.
    assert!(resume_command("codex", "c1")
        .unwrap()
        .contains("codex resume"));
    assert_eq!(
        resume_command("muse", "7de3d84e-31f9-4437-b2f8-0b56db788042").as_deref(),
        Some("muse resume '7de3d84e-31f9-4437-b2f8-0b56db788042'\r")
    );
    assert!(is_resumable("muse"));
    assert!(resume_command("kimi", "k1")
        .unwrap()
        .contains("kimi --resume"));
    assert!(is_resumable("kimi"));
    assert!(resume_command("grok", "20250921_143022")
        .unwrap()
        .contains("grok --resume"));
    assert!(is_resumable("grok"));
    assert!(resume_command("pi", "0198abcd-1234-7890-abcd-ef0123456789")
        .unwrap()
        .contains("pi --session"));
    assert!(is_resumable("pi"));
    assert!(resume_command("cursor-agent", "z")
        .unwrap()
        .contains("cursor-agent --resume"));
    assert_eq!(
        resume_command("kilocode", "ses_123").as_deref(),
        Some("kilo --session 'ses_123'\r")
    );
    assert!(
        is_resumable("opencode")
            && is_resumable("opencode2")
            && is_resumable("cursor-agent")
            && is_resumable("kilo")
    );
    assert_eq!(
        resume_command("gemini", "g1").as_deref(),
        Some("gemini --resume 'g1'\r")
    );
    assert_eq!(
        resume_command("agy", "ec33ebf9-0cba-4100-8142-c61503f6c587").as_deref(),
        Some("agy --conversation 'ec33ebf9-0cba-4100-8142-c61503f6c587'\r")
    );
    assert!(is_resumable("antigravity-cli"));
    assert_eq!(
        resume_command("qwen", "q1").as_deref(),
        Some("qwen --resume 'q1'\r")
    );
    assert_eq!(
        resume_command("fx", "f1").as_deref(),
        Some("fx session resume 'f1'\r")
    );
    assert_eq!(
        resume_command("hermes-agent", "20260830_120000_a1b2c3").as_deref(),
        Some("hermes --resume '20260830_120000_a1b2c3'\r")
    );
    assert!(is_resumable("hermes"));
    assert_eq!(
        resume_command("devin", "quiet-meadow").as_deref(),
        Some("devin --resume 'quiet-meadow'\r")
    );
    assert!(is_resumable("devin"));
    assert_eq!(
        resume_command("letta-code", "conversation-123").as_deref(),
        Some("letta --conversation 'conversation-123'\r")
    );
    assert!(is_resumable("letta"));
    assert!(resume_command("unknown", "x").is_none());
    assert!(resume_command("claude", "").is_none()); // empty id
    assert!(resume_command("claude", "a b").is_none()); // unsafe char
}

#[test]
fn gemini_style_sessions_are_scoped_by_project_root() {
    let base = tmp("gemini-session");
    let project = base.join("tmp/hash-one");
    fs::create_dir_all(project.join("chats")).unwrap();
    fs::write(project.join(".project_root"), "/work/app\n").unwrap();
    fs::write(
        project.join("chats/session-2026-08-25-gem12345.jsonl"),
        "{\"sessionId\":\"gem12345-full\"}\n",
    )
    .unwrap();

    assert_eq!(
        gemini_latest(&base, Path::new("/work/app")).as_deref(),
        Some("gem12345-full")
    );
    assert!(gemini_latest(&base, Path::new("/work/other")).is_none());
    let recent = qwen_recent(&base, 5);
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].agent, "qwen");
    assert_eq!(recent[0].cwd, Path::new("/work/app"));
}

#[test]
fn fx_sessions_use_native_workspace_metadata() {
    let base = tmp("fx-session");
    let session = base.join("sessions/fx-1");
    fs::create_dir_all(&session).unwrap();
    fs::write(
        session.join("session.json"),
        r#"{"id":"fx-1","workspace_root":"/work/app","created_at_ms":1000,"updated_at_ms":2000}"#,
    )
    .unwrap();

    assert_eq!(
        fx_latest(&base, Path::new("/work/app")).as_deref(),
        Some("fx-1")
    );
    let recent = fx_recent(&base, 5);
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].session_id, "fx-1");
    assert_eq!(recent[0].cwd, Path::new("/work/app"));
}

#[test]
fn opencode_discovers_session_by_directory() {
    // Sessions carry a `directory` field; discovery matches by cwd, dedups per
    // project, and skips a malformed sibling file (docs/23 NI-3).
    let base = tmp("opencode");
    let proj = base.join("session").join("p1");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("a.json"),
        r#"{"id":"ses_a","directory":"/work/app","time":{"created":1}}"#,
    )
    .unwrap();
    fs::write(
        proj.join("b.json"),
        r#"{"id":"ses_b","directory":"/work/api"}"#,
    )
    .unwrap();
    fs::write(proj.join("broken.json"), "{ not json").unwrap();

    assert_eq!(
        opencode_latest(&base, Path::new("/work/app")).as_deref(),
        Some("ses_a")
    );
    assert_eq!(
        opencode_latest(&base, Path::new("/work/api")).as_deref(),
        Some("ses_b")
    );
    assert!(opencode_latest(&base, Path::new("/no/such")).is_none());
    let recent = opencode_recent(&base, 10);
    assert_eq!(
        recent.len(),
        2,
        "two project dirs; the broken file is skipped"
    );
    assert!(recent.iter().all(|s| s.agent == "opencode"));
}

#[test]
fn codex_discovers_rollout_session_by_cwd() {
    // Rollouts nest under sessions/YYYY/MM/DD/. The meta line carries session_id
    // + cwd, either top-level or under `payload`; match by cwd (docs/23 NI-6).
    let base = tmp("codex");
    let day = base.join("sessions").join("2025").join("01").join("22");
    fs::create_dir_all(&day).unwrap();
    let older = day.join("rollout-2025-01-22T10-00-00-aaa.jsonl");
    fs::write(
        &older,
        "{\"session_id\":\"aaa\",\"cwd\":\"/work/app\"}\n{\"type\":\"message\"}\n",
    )
    .unwrap();
    let day2 = base.join("sessions").join("2025").join("01").join("23");
    fs::create_dir_all(&day2).unwrap();
    fs::write(
        day2.join("rollout-2025-01-23T09-00-00-bbb.jsonl"),
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"bbb\",\"cwd\":\"/work/api\"}}\n",
    )
    .unwrap();
    fs::write(day.join("notes.txt"), "ignored").unwrap(); // non-rollout skipped

    // A second rollout in the same folder represents a fork. Discovery
    // keeps both so persistence can assign one to each pane.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(
        day2.join("rollout-2025-01-23T10-00-00-ccc.jsonl"),
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"ccc\",\"cwd\":\"/work/app\"}}\n",
    )
    .unwrap();

    assert_eq!(
        codex_latest(&base, Path::new("/work/app")).as_deref(),
        Some("ccc")
    );

    // Rollout mtimes track activity, not session creation. The older pane
    // can keep working after the newer pane starts, but restart pairing
    // must still keep the newer session attached to the newer pane.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(
        &older,
        "{\"session_id\":\"aaa\",\"cwd\":\"/work/app\"}\n{\"type\":\"message\",\"updated\":true}\n",
    )
    .unwrap();
    assert_eq!(
        codex_latest(&base, Path::new("/work/app")).as_deref(),
        Some("aaa"),
        "latest remains activity-based for the resumable-session list"
    );
    assert_eq!(
        codex_latest(&base, Path::new("/work/api")).as_deref(),
        Some("bbb")
    );
    assert!(codex_latest(&base, Path::new("/no/such")).is_none());
    let recent = codex_recent(&base, 10);
    assert_eq!(recent.len(), 2);
    assert!(recent.iter().all(|s| s.agent == "codex"));
    assert_eq!(
        codex_list(&base, Path::new("/work/app")),
        vec!["ccc", "aaa"],
        "restart pairing follows stable creation order, not changing mtimes"
    );
}

#[test]
fn kimi_discovers_session_by_workdir_from_index() {
    // The index is append-ordered (one JSON line per session); discovery
    // reverses it so the newest per project wins, matches by `workDir`, and
    // skips a malformed line.
    let base = tmp("kimi");
    let sdir = |id: &str| {
        let d = base.join("sessions").join("wd_app_abc").join(id);
        fs::create_dir_all(&d).unwrap();
        d
    };
    sdir("s_old");
    sdir("s_new");
    sdir("s_api");
    fs::write(
        base.join("session_index.jsonl"),
        "{\"sessionId\":\"s_old\",\"workDir\":\"/work/app\",\"sessionDir\":\"sessions/wd_app_abc/s_old\"}\n\
             { not json\n\
             {\"sessionId\":\"s_api\",\"workDir\":\"/work/api\",\"sessionDir\":\"sessions/wd_api_def/s_api\"}\n\
             {\"sessionId\":\"s_new\",\"workDir\":\"/work/app\",\"sessionDir\":\"sessions/wd_app_abc/s_new\"}\n",
    )
    .unwrap();

    // Newest entry for /work/app is s_new (appended last).
    assert_eq!(
        kimi_latest(&base, Path::new("/work/app")).as_deref(),
        Some("s_new")
    );
    assert_eq!(
        kimi_latest(&base, Path::new("/work/api")).as_deref(),
        Some("s_api")
    );
    assert!(kimi_latest(&base, Path::new("/no/such")).is_none());

    let recent = kimi_recent(&base, 10);
    assert_eq!(recent.len(), 2, "one per project, malformed line skipped");
    assert!(recent.iter().all(|s| s.agent == "kimi"));
    // The /work/app entry resolves to the newest session id.
    assert_eq!(
        recent
            .iter()
            .find(|s| s.cwd == Path::new("/work/app"))
            .unwrap()
            .session_id,
        "s_new"
    );
}

#[test]
fn grok_discovers_session_by_cwd_dir() {
    // sessions/<encoded-cwd>/<session-id>/ — the session-id is the dir name.
    // Short cwds are URL-encoded in the dir name; long ones use a `.cwd` file.
    // Subagent sessions nest under <session>/subagents/ and are skipped.
    let base = tmp("grok");
    let sessions = base.join("sessions");

    // A short-path project: dir name is the percent-encoded cwd.
    let short = sessions.join("%2Fwork%2Fapp");
    fs::create_dir_all(short.join("20250101_090000")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let newest = short.join("20250101_120000");
    fs::create_dir_all(&newest).unwrap();
    // A subagent nested under the newest session must not be resumable.
    fs::create_dir_all(newest.join("subagents").join("child_1")).unwrap();

    // A long-path project: hashed dir name + a `.cwd` metadata file.
    let hashed = sessions.join("app-deadbeefcafe0000");
    fs::create_dir_all(hashed.join("20250102_080000")).unwrap();
    fs::write(hashed.join(".cwd"), "/very/long/path/to/api\n").unwrap();

    // latest() resolves each dir's real cwd and returns the newest session id.
    assert_eq!(
        grok_latest(&base, Path::new("/work/app")).as_deref(),
        Some("20250101_120000"),
        "newest session dir wins; subagents/ is skipped"
    );
    assert_eq!(
        grok_latest(&base, Path::new("/very/long/path/to/api")).as_deref(),
        Some("20250102_080000"),
        "hashed dir resolves its cwd from the .cwd file"
    );
    assert!(grok_latest(&base, Path::new("/no/such")).is_none());

    // recent() lists one entry per project.
    let recent = grok_recent(&base, 10);
    assert_eq!(recent.len(), 2, "one per cwd-dir");
    assert!(recent.iter().all(|s| s.agent == "grok"));
    assert!(recent
        .iter()
        .any(|s| s.cwd == Path::new("/work/app") && s.session_id == "20250101_120000"));
    assert!(recent
        .iter()
        .any(|s| s.cwd == Path::new("/very/long/path/to/api")));
}

#[test]
fn launch_flag_filter_drops_session_selection() {
    let f = |a: &str, v: &[&str]| {
        filter_launch_flags(a, &v.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    };
    // A stale `--resume <id>` (captured from a pane luvus itself resumed) is
    // dropped with its value; the real flags survive.
    assert_eq!(
        f("claude", &["--resume", "old-id", "--model", "opus"]),
        vec!["--model", "opus"]
    );
    // Glued form.
    assert_eq!(
        f("copilot", &["--resume=old", "--banner"]),
        vec!["--banner"]
    );
    // Devin: the flags before `--` are kept; the separator and the task
    // briefing after it are not, and a stale selector before it still goes.
    assert_eq!(
        f(
            "devin",
            &[
                "--permission-mode",
                "auto",
                "--",
                "fix",
                "the",
                "login",
                "bug"
            ]
        ),
        vec!["--permission-mode", "auto"]
    );
    assert!(f("devin", &["--", "fix", "the", "login", "bug"]).is_empty());
    assert!(f("devin", &["--resume", "old", "--", "fix"]).is_empty());
    // Standalone selectors, a fork flag, and one-shot print mode all go.
    assert_eq!(
        f(
            "claude",
            &["--continue", "--fork-session", "-p", "--verbose"]
        ),
        vec!["--verbose"]
    );
    // Grok uses the same `--fork-session` resume pair; restore must not re-fork.
    assert_eq!(
        f("grok", &["--resume", "old-id", "--fork-session", "--yolo"]),
        vec!["--yolo"]
    );
    assert_eq!(
        f("opencode2", &["--session", "old-id", "--standalone"]),
        vec!["--standalone"]
    );
    // Codex selects a session with positional resume/fork subcommands.
    assert_eq!(
        f("codex", &["resume", "sess_9", "--model", "o3"]),
        vec!["--model", "o3"]
    );
    assert_eq!(
        f("codex", &["fork", "sess_9", "--model", "o3"]),
        vec!["--model", "o3"]
    );
    assert_eq!(
        f("muse", &["resume", "muse-id", "--reasoning-effort", "high"]),
        vec!["--reasoning-effort", "high"]
    );
    assert_eq!(
        f("hermes", &["--continue", "old title", "--tui"]),
        vec!["--tui"],
        "Hermes drops its optional continue title"
    );
    assert_eq!(
        f(
            "antigravity",
            &["--conversation", "old-id", "--model", "gemini-3.1-pro"]
        ),
        vec!["--model", "gemini-3.1-pro"]
    );
    assert_eq!(
        f("antigravity", &["--conversation=old-id", "-c", "--sandbox"]),
        vec!["--sandbox"]
    );
    assert_eq!(
        f(
            "letta-code",
            &[
                "--conversation",
                "old-conversation",
                "--agent=old-agent",
                "--name",
                "Memo",
                "--resume",
                "--model",
                "sonnet"
            ]
        ),
        vec!["--model", "sonnet"]
    );
    assert_eq!(
        f(
            "letta",
            &["--conv=old", "-C", "other", "--new", "--default", "--yolo",],
        ),
        vec!["--yolo"]
    );
    // A kept flag keeps its value.
    assert_eq!(
        f("claude", &["--permission-mode", "bypassPermissions"]),
        vec!["--permission-mode", "bypassPermissions"]
    );
    // Nothing worth keeping.
    assert!(f("claude", &["--resume", "id"]).is_empty());
    assert!(f("claude", &[]).is_empty());
}

#[test]
fn resume_command_with_flags_appends_kept_flags() {
    let launch = ["--resume", "abc", "--model", "opus"]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    let cmd = resume_command_with_flags("claude", "abc", &launch, "sh").unwrap();
    // The id still comes from resume_command; kept flags follow, \r preserved.
    assert!(cmd.starts_with("claude --resume 'abc'"));
    assert!(cmd.contains("'--model' 'opus'"));
    assert!(cmd.ends_with('\r'));
    // The stale captured --resume was filtered: exactly one resume id remains.
    assert_eq!(cmd.matches("--resume").count(), 1);

    let opencode2_launch = ["--session", "old", "--standalone"]
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        resume_command_with_flags("opencode2", "ses_2", &opencode2_launch, "sh").as_deref(),
        Some("opencode --session 'ses_2' '--standalone'\r")
    );

    // Devin keeps its option but never the `-- <briefing>` it was launched with.
    let devin_launch = [
        "--permission-mode",
        "auto",
        "--",
        "fix",
        "the",
        "login",
        "bug",
    ]
    .iter()
    .map(|value| value.to_string())
    .collect::<Vec<_>>();
    assert_eq!(
        resume_command_with_flags("devin", "quiet-meadow", &devin_launch, "sh").as_deref(),
        Some("devin --resume 'quiet-meadow' '--permission-mode' 'auto'\r")
    );

    // All-filtered input and empty input both fall back to the plain command.
    let base = resume_command("claude", "abc").unwrap();
    let only_sel = ["--resume", "abc"]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        resume_command_with_flags("claude", "abc", &only_sel, "sh").unwrap(),
        base
    );
    assert_eq!(
        resume_command_with_flags("claude", "abc", &[], "sh").unwrap(),
        base
    );

    // Unknown agent is None, exactly like resume_command.
    assert!(resume_command_with_flags("nope", "x", &["--model".into()], "sh").is_none());
}

/// All four combinations of "the snapshot has flags" x "the user wants them"
/// (docs/62). Only one of them replays anything.
#[test]
fn resume_for_honours_the_setting_and_missing_flags() {
    let flags: Vec<String> = ["--model", "opus"].iter().map(|s| s.to_string()).collect();
    let plain = resume_command("claude", "abc").unwrap();

    // Flags present and wanted: replayed.
    let with = resume_for("claude", "abc", Some(&flags), true, "sh").unwrap();
    assert!(with.contains("'--model' 'opus'"), "{with}");

    // Flags present but turned off in Settings: the plain command, exactly as
    // before the feature existed.
    assert_eq!(
        resume_for("claude", "abc", Some(&flags), false, "sh").unwrap(),
        plain
    );

    // An older snapshot has no flags at all, either way.
    assert_eq!(
        resume_for("claude", "abc", None, true, "sh").unwrap(),
        plain
    );
    assert_eq!(
        resume_for("claude", "abc", None, false, "sh").unwrap(),
        plain
    );

    // Unknown agent stays None however it is called.
    assert!(resume_for("nope", "abc", Some(&flags), true, "sh").is_none());
}

#[test]
fn codex_fork_requires_the_selected_session_identity() {
    let cwd = Path::new("/work/project");
    assert_eq!(
        fork_session_id("codex", Some("selected-rollout"), cwd).as_deref(),
        Some("selected-rollout")
    );
    assert_eq!(
        fork_session_id("codex", None, cwd),
        None,
        "Codex must not guess another active rollout from the shared cwd"
    );
}

#[test]
fn resume_flags_are_quoted_for_the_shell_that_reads_them() {
    let resume = |arg: &str, shell: &str| {
        let flags = ["--model".to_string(), arg.to_string()];
        resume_command_with_flags("claude", "abc", &flags, shell).unwrap()
    };
    let plain = resume_command("claude", "abc").unwrap();
    // POSIX quoting would let the first apostrophe end a PowerShell string.
    assert!(resume("';calc;'", "pwsh.exe").ends_with(" '--model' ''';calc;'''\r"));
    // PowerShell would split or drop these, so the flags are left out.
    for flag in [r#"a" --other "b"#, ""] {
        assert!(!resume(flag, "pwsh.exe").contains("--model"), "{flag:?}");
    }
    assert!(resume("\u{2019};calc", "powershell").ends_with(" '\u{2019}\u{2019};calc'\r"));
    assert!(resume(r"\'", "fish").ends_with(" ''\\\\''\\'''\r"));
    assert!(resume("opus", "cmd.exe").ends_with(" --model opus\r"));
    assert!(resume("a=b c", "cmd.exe").ends_with(" --model \"a=b c\"\r"));
    assert_eq!(resume("a&calc", "cmd.exe"), plain);
    assert_eq!(resume("\u{3}calc", "zsh"), plain);
}

#[test]
fn fork_commands() {
    // Native-fork agents produce a diverging-session command; the id is
    // shell-quoted like resume, and unsafe ids are refused.
    let claude = fork_command("claude", "abc").unwrap();
    assert!(claude.contains("claude --resume") && claude.contains("--fork-session"));
    assert_eq!(
        fork_command("codex", "c1").as_deref(),
        Some("codex fork 'c1'\r")
    );
    assert!(fork_command("pi", "0198abcd-uuid")
        .unwrap()
        .contains("pi --fork"));
    let grok = fork_command("grok", "g1").unwrap();
    assert!(grok.contains("grok --resume") && grok.contains("--fork-session"));
    assert_eq!(
        fork_command("kilocode", "ses_123").as_deref(),
        Some("kilo --session 'ses_123' --fork\r")
    );
    assert!(
        can_fork("claude")
            && can_fork("codex")
            && can_fork("kilo")
            && can_fork("pi")
            && can_fork("grok")
    );
    assert!(
        !can_fork("muse"),
        "Muse has no external native fork entrypoint"
    );
    // Resume-capable, but no native fork (the copy-then-resume tier is future).
    assert!(!can_fork("copilot"));
    assert!(!can_fork("cursor"));
    assert!(!can_fork("devin"));
    assert!(!can_fork("letta"));
    // Unknown agent / unsafe / empty id all refuse.
    assert!(fork_command("unknown", "x").is_none());
    assert!(fork_command("claude", "a b").is_none());
    assert!(fork_command("claude", "").is_none());
}

#[test]
fn pi_discovers_session_by_cwd_from_header() {
    // Sessions nest under <base>/<encoded-cwd>/<uuid>.jsonl; the first line is
    // the self-describing header carrying `id` + `cwd`. Match by cwd, newest
    // wins, one per project, and skip a malformed file.
    let base = tmp("pi");
    let app = base.join("-work-app");
    let api = base.join("-work-api");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(&api).unwrap();
    fs::write(
        app.join("aaaa.jsonl"),
        "{\"type\":\"session\",\"version\":3,\"id\":\"aaaa\",\"cwd\":\"/work/app\"}\n\
             {\"type\":\"message\",\"id\":\"01\",\"parentId\":null}\n",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    // A newer session in the same project must win.
    fs::write(
        app.join("cccc.jsonl"),
        "{\"type\":\"session\",\"id\":\"cccc\",\"cwd\":\"/work/app\"}\n",
    )
    .unwrap();
    fs::write(
        api.join("bbbb.jsonl"),
        "{\"type\":\"session\",\"id\":\"bbbb\",\"cwd\":\"/work/api\"}\n",
    )
    .unwrap();
    fs::write(api.join("broken.jsonl"), "{ not json").unwrap();

    assert_eq!(
        pi_latest(&base, Path::new("/work/app")).as_deref(),
        Some("cccc"),
        "newest session for the project wins"
    );
    assert_eq!(
        pi_latest(&base, Path::new("/work/api")).as_deref(),
        Some("bbbb")
    );
    assert!(pi_latest(&base, Path::new("/no/such")).is_none());

    let recent = pi_recent(&base, 10);
    assert_eq!(recent.len(), 2, "one per project, malformed file skipped");
    assert!(recent.iter().all(|s| s.agent == "pi"));
    assert_eq!(
        recent
            .iter()
            .find(|s| s.cwd == Path::new("/work/app"))
            .unwrap()
            .session_id,
        "cccc"
    );
}

#[test]
fn omp_discovers_pi_layout_sessions_and_resumes_with_omp_flag() {
    // omp ships pi's session layout: <base>/<encoded-cwd>/<uuid>.jsonl with
    // a self-describing header. Discovery matches by cwd; the resume command
    // uses `omp --resume` (not pi's `--session`), and omp forks a saved
    // session with `--fork <session>` (id prefix or path), like pi.
    let base = tmp("omp");
    let app = base.join("-work-app");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("dddd.jsonl"),
        "{\"type\":\"session\",\"id\":\"dddd\",\"cwd\":\"/work/app\"}\n",
    )
    .unwrap();

    assert_eq!(
        omp::latest(&base, Path::new("/work/app")).as_deref(),
        Some("dddd")
    );
    let recent = omp::recent(&base, 10);
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].agent, "omp");
    assert_eq!(recent[0].session_id, "dddd");

    let cmd = resume_command("omp", "dddd").unwrap();
    assert!(cmd.contains("omp --resume"), "uses omp's flag: {cmd}");
    assert!(!cmd.contains("--session"), "pi's flag must not leak");
    assert!(is_resumable("omp"));
    assert!(can_fork("omp"), "omp forks saved sessions with --fork");
    let fork = fork_command("omp", "dddd").unwrap();
    assert!(fork.contains("omp --fork"), "uses omp's flag: {fork}");
}

#[test]
fn omp_reads_sessions_with_a_title_slot_before_the_header() {
    // Current omp builds prepend a fixed-width 256-byte `type:"title"`
    // slot line before the session header. The parser must skip it (no
    // id/cwd keys) and still find the header within the 5-line scan.
    let base = tmp("omp-title-slot");
    let app = base.join("-work-app");
    fs::create_dir_all(&app).unwrap();
    let title_slot = format!(
        "{:<255}\n",
        "{\"type\":\"title\",\"v\":1,\"title\":\"x\",\"pad\":\"\"}"
    );
    assert_eq!(title_slot.len(), 256, "the physical slot is 256 bytes");
    fs::write(
        app.join("eeee.jsonl"),
        format!("{title_slot}{{\"type\":\"session\",\"id\":\"eeee\",\"cwd\":\"/work/app\"}}\n"),
    )
    .unwrap();

    assert_eq!(
        omp::latest(&base, Path::new("/work/app")).as_deref(),
        Some("eeee")
    );
}

#[test]
fn percent_decode_handles_paths_and_bad_escapes() {
    assert_eq!(
        percent_decode("%2Fwork%2Fapp").as_deref(),
        Some("/work/app")
    );
    assert_eq!(
        percent_decode("%2FUsers%2Fx%2Fa%20b").as_deref(),
        Some("/Users/x/a b"),
        "%20 is a space"
    );
    assert_eq!(percent_decode("plain").as_deref(), Some("plain"));
    assert_eq!(percent_decode("%zz").as_deref(), None, "bad hex → None");
}

#[test]
fn claude_encodes_cwd_and_picks_newest() {
    let base = tmp("claude");
    let cwd = Path::new("/Users/x/proj.ai");
    // Encoded dir: slashes AND dots become dashes.
    let dir = base.join("projects").join("-Users-x-proj-ai");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("old-session.jsonl"), "{}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(dir.join("new-session.jsonl"), "{}").unwrap();

    assert_eq!(
        claude_latest(&base, cwd).as_deref(),
        Some("new-session"),
        "newest .jsonl stem is the session id"
    );
    assert!(claude_latest(&base, Path::new("/no/such/dir")).is_none());
}

#[test]
fn copilot_matches_cwd_from_workspace_yaml() {
    let base = tmp("copilot");
    let mk = |id: &str, cwd: &str| {
        let d = base.join("session-state").join(id);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("workspace.yaml"),
            format!("id: {id}\ncwd: {cwd}\nuser_named: false\n"),
        )
        .unwrap();
    };
    mk("aaa", "/Users/x/other");
    mk("bbb", "/Users/x/proj");
    std::thread::sleep(std::time::Duration::from_millis(20));
    mk("ccc", "/Users/x/proj"); // newest match

    assert_eq!(
        copilot_latest(&base, Path::new("/Users/x/proj")).as_deref(),
        Some("ccc")
    );
    assert!(copilot_latest(&base, Path::new("/Users/x/none")).is_none());
}

#[test]
fn claude_recent_reads_cwd_from_transcript() {
    let base = tmp("claude-recent");
    let dir = base.join("projects").join("-Users-x-app");
    fs::create_dir_all(&dir).unwrap();
    // A transcript whose real cwd is read from a `"cwd"` field, not the dir.
    fs::write(
        dir.join("sess-1.jsonl"),
        "{\"type\":\"x\"}\n{\"cwd\":\"/Users/x/app\",\"role\":\"user\"}\n",
    )
    .unwrap();

    let got = claude_recent(&base, 5);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].agent, "claude");
    assert_eq!(got[0].session_id, "sess-1");
    assert_eq!(got[0].cwd, PathBuf::from("/Users/x/app"));
}

#[test]
fn copilot_recent_dedups_by_project() {
    let base = tmp("copilot-recent");
    let mk = |id: &str, cwd: &str| {
        let d = base.join("session-state").join(id);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("workspace.yaml"), format!("id: {id}\ncwd: {cwd}\n")).unwrap();
    };
    mk("old", "/Users/x/proj");
    std::thread::sleep(std::time::Duration::from_millis(20));
    mk("new", "/Users/x/proj"); // same project, newer → wins
    mk("other", "/Users/x/lib");

    let got = copilot_recent(&base, 10);
    // One entry per project; the proj entry is the newest ("new").
    assert_eq!(got.iter().filter(|s| s.cwd.ends_with("proj")).count(), 1);
    assert!(got.iter().any(|s| s.session_id == "new"));
    assert!(got.iter().any(|s| s.cwd.ends_with("lib")));
}
