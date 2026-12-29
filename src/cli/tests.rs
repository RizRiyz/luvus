use super::*;
use std::fs;
use std::io::BufRead;

#[test]
fn socket_permission_errors_are_not_reported_as_an_offline_server() {
    let path = std::path::Path::new("/private/luvus.sock");
    let denied = server_connect_error(
        path,
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "operation not permitted",
        ),
    )
    .to_string();
    assert!(denied.contains("server access was denied"));
    assert!(denied.contains("sandbox"));
    assert!(denied.contains("/private/luvus.sock"));
    assert!(!denied.contains("no luvus server running"));

    let absent = server_connect_error(
        path,
        std::io::Error::new(std::io::ErrorKind::NotFound, "not found"),
    )
    .to_string();
    assert!(absent.contains("no luvus server running"));
}

#[test]
fn status_card_keeps_the_bug_and_rows_aligned() {
    let card = status_card(
        "Luvus server",
        &[("status", "running"), ("session", "default")],
    );
    assert_eq!(
        card,
        "\\   /   Luvus server\n \\_/    status   running\n(o_o)   session  default\n/|_|\\\n"
    );
}

#[test]
fn cli_error_localization_translates_catalogued_diagnostics_only() {
    let context = crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::Zh);
    let localized =
        localize_cli_error_with(anyhow!("unknown command. Try `luvus --help`."), context);
    assert_eq!(localized.to_string(), "未知命令。请运行 `luvus --help`。");

    let skill_error = skill_cmd(&["mystery".into()], context).unwrap_err();
    assert_eq!(
        skill_error.to_string(),
        "未知技能命令 `mystery`。应为 enable、status、disable 或 show"
    );

    let server_message = "remote policy rejected request: permission denied";
    let unchanged = localize_cli_error_with(anyhow!(server_message), context);
    assert_eq!(unchanged.to_string(), server_message);
}

#[test]
fn parses_module_update_and_rejects_extras() {
    let parse = |s: &str| parse_module_update(&argv(s));
    assert_eq!(parse("you.test").unwrap(), ("you.test".into(), None, false));
    assert_eq!(
        parse("--yes owner/repo/sub --ref v2").unwrap(),
        ("owner/repo/sub".into(), Some("v2".into()), true)
    );
    assert!(parse("you.test -y").unwrap().2);
    for invalid in [
        "",
        "--yes",
        "you.test extra",
        "you.test --all",
        "you.test --ref",
        "you.test --ref --yes",
        "you.test --ref v1 --ref v2",
        "you.test --yes -y",
    ] {
        assert!(parse(invalid).is_err(), "{invalid}");
    }
    assert!(parse_module_update(&["you.test".into(), "--ref".into(), "".into()]).is_err());
    assert!(DETAILED_USAGE.contains("module update <id>"));
    let help = rendered_topic_help("module", Some("update"));
    assert!(help.contains("module update <id>"));
    assert!(!help.contains("module install"));
}

fn argv(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

fn rendered_topic_help(topic: &str, command: Option<&str>) -> String {
    let mut output = Vec::new();
    assert!(
        write_topic_help(&mut output, topic, command, crate::i18n::cli::Language::En,).unwrap()
    );
    String::from_utf8(output).unwrap()
}

#[test]
fn complete_help_translates_every_human_line() {
    let untranslated = DETAILED_USAGE
        .lines()
        .filter(|english| {
            let trimmed = english.trim();
            let command_without_description = matches!(
                trimmed.split_whitespace().next(),
                Some(
                    "agent"
                        | "wait"
                        | "search"
                        | "bar"
                        | "ui"
                        | "module"
                        | "diff"
                        | "task"
                        | "automation"
                        | "integration"
                        | "machine"
                        | "uhp"
                        | "web"
                )
            ) && !trimmed.contains("  ");
            if trimmed.is_empty()
                || trimmed.starts_with("[--limit ")
                || trimmed.starts_with("[--placement ")
                || trimmed.starts_with("[--end-line ")
                || trimmed.starts_with("(--once ")
                || trimmed.starts_with("[--timezone ")
                || trimmed.starts_with("[--access ")
                || trimmed.starts_with("[--target ")
                || trimmed.starts_with("[--if-busy ")
                || trimmed.starts_with("[--disabled")
                || trimmed.starts_with("[--overlap ")
                || command_without_description
                || trimmed.starts_with("session attach <name>")
                || trimmed == "(applies live if the server is up; else on next start)"
            {
                false
            } else {
                crate::i18n::cli::help(english, crate::i18n::cli::Language::Zh) == *english
            }
        })
        .collect::<Vec<_>>();
    assert!(
        untranslated.is_empty(),
        "untranslated CLI help lines:\n{}",
        untranslated.join("\n")
    );
}

#[test]
fn family_help_lists_only_commands_owned_by_that_family() {
    for (topic, noun) in [
        ("workspace", "workspace"),
        ("tab", "tab"),
        ("pane", "pane"),
        ("agent", "agent"),
        ("skill", "skill"),
        ("wait", "wait"),
        ("attach", "attach"),
        ("search", "search"),
        ("theme", "theme"),
        ("bar", "bar"),
        ("ui", "ui"),
        ("module", "module"),
        ("git", "git"),
        ("mission", "mission"),
        ("files", "files"),
        ("diff", "diff"),
        ("worktree", "worktree"),
        ("task", "task"),
        ("lease", "lease"),
        ("events", "events"),
        ("uhp", "uhp"),
        ("remote", "--remote"),
        ("server", "server"),
        ("integration", "integration"),
    ] {
        let output = rendered_topic_help(topic, None);
        assert!(output.ends_with(HELP_BUG), "{topic} help lost the bug");
        let rows: Vec<_> = output
            .lines()
            .filter(|line| {
                line.starts_with("  ")
                    && line
                        .as_bytes()
                        .get(2)
                        .is_some_and(|character| *character != b' ')
            })
            .collect();
        assert!(!rows.is_empty(), "{topic} help has no command rows");
        assert!(
            rows.iter().all(|line| {
                line.trim_start()
                    .strip_prefix(noun)
                    .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
            }),
            "{topic} help contains another family: {rows:?}"
        );
    }
}

#[test]
fn every_command_family_localizes_in_every_supported_language() {
    let command_section = USAGE
        .split_once("Commands:\n")
        .expect("compact help has a Commands section")
        .1
        .split_once("\nExamples:\n")
        .expect("compact help has an Examples section")
        .0;
    let mut topics = command_section
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect::<Vec<_>>();
    // `node` is the retained compatibility alias for `pane`, so it is not
    // advertised as a separate family but must keep the same localized help.
    topics.push("node");
    let languages = [
        crate::i18n::cli::Language::Es,
        crate::i18n::cli::Language::Pt,
        crate::i18n::cli::Language::Fr,
        crate::i18n::cli::Language::De,
        crate::i18n::cli::Language::Id,
        crate::i18n::cli::Language::Zh,
        crate::i18n::cli::Language::Ja,
        crate::i18n::cli::Language::Ko,
    ];

    for topic in topics {
        assert!(
            normalize_help_topic(topic).is_some(),
            "published command family `{topic}` has no help route"
        );
        let english = rendered_topic_help(topic, None);
        for language in languages {
            let mut output = Vec::new();
            assert!(write_topic_help(&mut output, topic, None, language).unwrap());
            let localized = String::from_utf8(output).unwrap();
            assert_ne!(localized, english, "{topic} stayed English in {language:?}");
            assert!(localized.contains("luvus"), "{topic} lost canonical syntax");
            assert!(
                localized.contains("https://luvus.dev/agent-readme.md"),
                "{topic} changed the agent guide URL"
            );
        }
    }
}

#[test]
fn session_help_and_skill_states_use_the_cli_catalog() {
    for language in [
        crate::i18n::cli::Language::Es,
        crate::i18n::cli::Language::Pt,
        crate::i18n::cli::Language::Fr,
        crate::i18n::cli::Language::De,
        crate::i18n::cli::Language::Id,
        crate::i18n::cli::Language::Zh,
        crate::i18n::cli::Language::Ja,
        crate::i18n::cli::Language::Ko,
    ] {
        let mut session = Vec::new();
        assert!(write_topic_help(&mut session, "session", None, language).unwrap());
        let session = String::from_utf8(session).unwrap();
        for english in [
            "list default and named server sessions",
            "start or attach to the named session",
            "stop only the named session and its panes",
            "delete a stopped named session",
        ] {
            assert!(
                !session.contains(english),
                "session help kept `{english}` in {language:?}"
            );
        }

        let context = crate::i18n::cli::Context::for_language(language);
        for state in [
            crate::skill::DestinationState::Current,
            crate::skill::DestinationState::Outdated,
            crate::skill::DestinationState::Missing,
            crate::skill::DestinationState::Modified,
            crate::skill::DestinationState::ExternalCurrent,
            crate::skill::DestinationState::External,
            crate::skill::DestinationState::Available,
            crate::skill::DestinationState::NotDetected,
        ] {
            assert_ne!(context.text(state.as_str()), state.as_str());
        }
        for action in [
            crate::skill::ChangeAction::Installed,
            crate::skill::ChangeAction::Refreshed,
            crate::skill::ChangeAction::Repaired,
            crate::skill::ChangeAction::Current,
            crate::skill::ChangeAction::External,
            crate::skill::ChangeAction::PreservedModified,
            crate::skill::ChangeAction::Disabled,
            crate::skill::ChangeAction::AlreadyDisabled,
        ] {
            assert_ne!(context.text(action.as_str()), action.as_str());
        }
    }

    let mut chinese = Vec::new();
    assert!(write_topic_help(
        &mut chinese,
        "session",
        None,
        crate::i18n::cli::Language::Zh
    )
    .unwrap());
    let chinese = String::from_utf8(chinese).unwrap();
    assert!(chinese.contains("列出默认和命名服务器会话"));
    assert!(chinese.contains("启动或连接到命名会话"));
}

#[test]
fn leaf_help_still_selects_only_the_requested_command() {
    let output = rendered_topic_help("pane", Some("split"));
    assert!(output.contains("pane split [<id>]"));
    assert!(!output.contains("pane list"));
    assert!(!output.contains("agent start"));
}

#[test]
fn pass_through_commands_preserve_trailing_help_payloads() {
    for raw in [
        "luvus pane run 9 cargo --help",
        "luvus pane run 9 cargo -h",
        "luvus pane send 9 --help",
        "luvus pane send 9 -h",
        "luvus agent send reviewer --help",
        "luvus agent send reviewer -h",
        "luvus agent prompt reviewer --help",
        "luvus agent prompt reviewer -h",
        "luvus agent keys reviewer --help",
        "luvus agent keys reviewer -h",
        "luvus --remote devbox --help",
        "luvus --remote devbox -h",
    ] {
        let args = argv(raw);
        assert_eq!(command_help_request(&args), None, "{raw}");
    }
}

#[test]
fn pane_report_event_forwards_notification_type() {
    let (method, params) = parse(&argv(
        "luvus pane report-event 9 --agent claude --kind Notification --notification-type idle_prompt",
    ))
    .unwrap();
    assert_eq!(method, "pane.report_event");
    assert_eq!(params["pane"], "9");
    assert_eq!(params["agent"], "claude");
    assert_eq!(params["kind"], "Notification");
    assert_eq!(params["notification_type"], "idle_prompt");
}

#[test]
fn pane_send_requests_atomic_paste_semantics() {
    let (method, params) = parse(&argv("luvus pane send 9 first second")).unwrap();
    assert_eq!(method, "pane.send_input");
    assert_eq!(params.get("pane").and_then(Value::as_str), Some("9"));
    assert_eq!(
        params.get("text").and_then(Value::as_str),
        Some("first second")
    );
    assert_eq!(params.get("paste").and_then(Value::as_bool), Some(true));

    let args = ["luvus", "pane", "send", "9", "first\nsecond"]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    let (_, params) = parse(&args).unwrap();
    assert_eq!(
        params.get("text").and_then(Value::as_str),
        Some("first\nsecond")
    );
}

#[test]
fn uhp_is_the_single_public_protocol_cli_route() {
    assert!(is_cli(&argv("luvus uhp capabilities")));
    assert_eq!(
        parse(&argv("luvus uhp capabilities")).unwrap().0,
        "uhp.capabilities"
    );
    assert_eq!(
        parse(&argv("luvus uhp snapshot")).unwrap().0,
        "session.snapshot"
    );
    assert_eq!(
        parse(&argv("luvus uhp events")).unwrap().0,
        "events.subscribe"
    );
    assert!(parse(&argv("luvus uhp capabilities extra")).is_err());
    assert_eq!(
        parse(&argv("luvus socket capabilities"))
            .unwrap_err()
            .to_string(),
        "unknown command. Try `luvus --help`."
    );
}

#[test]
fn unreleased_api_aliases_are_rejected() {
    for command in ["luvus api schema", "luvus logs server"] {
        let args = argv(command);
        assert!(is_cli(&args));
        assert_eq!(
            parse(&args).unwrap_err().to_string(),
            "unknown command. Try `luvus --help`."
        );
    }
}

#[test]
fn agent_authority_and_process_commands_map_to_structured_api() {
    let (method, params) = parse(&argv(
        "luvus agent report 7 --source fx/plugin --kind fx --status working --message busy --sequence 4 --ttl 30",
    ))
    .unwrap();
    assert_eq!(method, "agent.report");
    assert_eq!(params["pane"], "7");
    assert_eq!(params["source"], "fx/plugin");
    assert_eq!(params["agent"], "fx");
    assert_eq!(params["status"], "working");
    assert_eq!(params["sequence"], 4);
    assert_eq!(params["ttl_s"], 30);
    assert_eq!(
        parse(&argv("luvus agent explain 7")).unwrap().0,
        "agent.explain"
    );
    assert_eq!(
        parse(&argv("luvus agent release 7 --source fx/plugin"))
            .unwrap()
            .0,
        "agent.release"
    );
    assert_eq!(
        parse(&argv("luvus pane processes 7")).unwrap().0,
        "pane.processes"
    );
}

#[test]
fn agent_list_requires_an_exact_subcommand_shape() {
    for raw in ["luvus agent", "luvus agent list"] {
        let (method, params) = parse(&argv(raw)).unwrap();
        assert_eq!(method, "agent.list", "{raw}");
        assert_eq!(params, json!({}), "{raw}");
    }

    assert_eq!(
        parse(&argv("luvus agent lsit")).unwrap_err().to_string(),
        "unknown agent command `lsit`. Try `luvus help agent`."
    );
    assert_eq!(
        parse(&argv("luvus agent list extra"))
            .unwrap_err()
            .to_string(),
        "unexpected agent list argument `extra`. Try `luvus help agent`."
    );
}

#[test]
fn normal_and_group_help_detection_remains_intact() {
    for (raw, expected) in [
        ("luvus pane --help", Some(("pane", None))),
        ("luvus --remote --help", Some(("--remote", None))),
        ("luvus pane split --help", Some(("pane", Some("split")))),
        ("luvus module install -h", Some(("module", Some("install")))),
        ("luvus update --help", Some(("update", None))),
        ("luvus uhp access --help", Some(("uhp", Some("access")))),
    ] {
        let args = argv(raw);
        assert_eq!(command_help_request(&args), expected, "{raw}");
    }
}

#[test]
fn update_is_a_top_level_local_cli_command() {
    assert!(is_cli(&argv("luvus update")));
    assert!(!help_topic_has_subcommands("update"));
}

#[test]
fn uhp_help_includes_transport_neutral_access() {
    let help = rendered_topic_help("uhp", None);
    assert!(help.contains("uhp access [--machines] [--control] [--ttl <seconds> | --no-expiry]"));
    assert!(help.contains("private provider endpoint"));
}

#[test]
fn theme_cli_is_recognized_and_validates_command_shapes() {
    assert!(is_cli(&argv("luvus theme list")));
    assert_eq!(
        command_help_request(&argv("luvus theme install --help")),
        Some(("theme", Some("install")))
    );
    for invalid in [
        vec!["list".into(), "extra".into()],
        vec!["path".into(), "extra".into()],
        vec![
            "init".into(),
            "new-theme".into(),
            "--bad".into(),
            "noir".into(),
        ],
        vec!["validate".into(), "x.toml".into(), "--bad".into()],
        vec!["install".into(), "x.toml".into(), "--bad".into()],
        vec!["use".into(), "noir".into(), "extra".into()],
        vec!["uninstall".into(), "x".into(), "extra".into()],
        vec!["reload".into(), "extra".into()],
    ] {
        assert!(
            theme_cmd(
                &invalid,
                crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En,),
            )
            .is_err(),
            "{invalid:?}"
        );
    }
}

#[test]
fn theme_use_reports_a_config_write_failure() {
    let _env = crate::persist::test_env("theme-write-failure");
    let home = crate::persist::config_dir();
    fs::write(&home, "not a directory").unwrap();

    let result = theme_cmd(
        &["use".into(), "quattro-rally".into()],
        crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En),
    );
    fs::remove_file(home).unwrap();

    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "could not save the theme selection");
}

#[test]
fn maps_commands() {
    std::env::remove_var("LUVUS_PANE_ID");
    let (m, _) = parse(&argv("luvus ping")).unwrap();
    assert_eq!(m, "ping");

    let (m, p) = parse(&argv("luvus pane list")).unwrap();
    assert_eq!(m, "pane.list");
    assert_eq!(p, json!({"all_tabs": true}));
    let (m, p) = parse(&argv("luvus pane list --all-tabs")).unwrap();
    assert_eq!(m, "pane.list");
    assert_eq!(p, json!({"all_tabs": true}));
    let (m, p) = parse(&argv("luvus pane list --current-tab")).unwrap();
    assert_eq!(m, "pane.list");
    assert_eq!(p, json!({"all_tabs": false}));
    assert!(parse(&argv("luvus pane list --all-tabs --all-tabs")).is_err());
    assert!(parse(&argv("luvus pane list --all-tabs --current-tab")).is_err());
    assert!(parse(&argv("luvus pane list --unknown")).is_err());

    let (m, p) = parse(&argv("luvus pane split --down")).unwrap();
    assert_eq!(m, "pane.split");
    assert_eq!(p.get("direction").and_then(|v| v.as_str()), Some("down"));

    let (m, p) = parse(&argv("luvus pane split")).unwrap();
    assert_eq!(m, "pane.split");
    assert!(p.get("direction").is_none());

    let (m, p) = parse(&argv("luvus pane split --auto")).unwrap();
    assert_eq!(m, "pane.split");
    assert_eq!(p.get("direction").and_then(|v| v.as_str()), Some("auto"));

    let (m, p) = parse(&argv("luvus pane split --right")).unwrap();
    assert_eq!(m, "pane.split");
    assert_eq!(p.get("direction").and_then(|v| v.as_str()), Some("right"));
    assert!(parse(&argv("luvus pane split --auto --down")).is_err());

    let (m, p) = parse(&argv("luvus pane run 3 echo hi")).unwrap();
    assert_eq!(m, "pane.run");
    assert_eq!(p.get("pane").and_then(|v| v.as_str()), Some("3"));
    assert_eq!(p.get("command").and_then(|v| v.as_str()), Some("echo hi"));

    let (m, _) = parse(&argv("luvus node list")).unwrap();
    assert_eq!(m, "workspace.list");
    let (m, p) = parse(&argv("luvus node focus 2")).unwrap();
    assert_eq!(m, "workspace.focus");
    assert_eq!(p.get("workspace").and_then(|v| v.as_str()), Some("2"));
    let (m, _) = parse(&argv("luvus tab new")).unwrap();
    assert_eq!(m, "tab.new");
    let (m, _) = parse(&argv("luvus agent list")).unwrap();
    assert_eq!(m, "agent.list");
}

#[test]
fn pane_split_cwd_resolves_paths_and_keeps_existing_options() {
    let absolute = std::env::current_dir().unwrap();
    let args = vec![
        "luvus".into(),
        "pane".into(),
        "split".into(),
        "3".into(),
        "--cwd".into(),
        absolute.to_string_lossy().into_owned(),
        "--right".into(),
        "--no-focus".into(),
    ];
    let (method, params) = parse(&args).unwrap();
    assert_eq!(method, "pane.split");
    assert_eq!(
        params,
        json!({
            "pane": "3", "cwd": absolute, "direction": "right", "focus": false,
        })
    );

    let (_, params) = parse(&argv("luvus pane split --cwd nested --auto")).unwrap();
    assert_eq!(params["cwd"], json!(absolute.join("nested")));
    assert_eq!(params["direction"], "auto");
    for command in ["luvus pane split --cwd", "luvus pane split --cwd --down"] {
        assert!(parse(&argv(command))
            .unwrap_err()
            .to_string()
            .contains("usage:"));
    }
    assert!(parse(&argv("luvus pane split --cwd one --cwd two")).is_err());
    let empty = vec![
        "luvus".into(),
        "pane".into(),
        "split".into(),
        "--cwd".into(),
        String::new(),
    ];
    assert!(parse(&empty).unwrap_err().to_string().contains("usage:"));
}

// This filesystem fixture needs non-UTF-8 filenames, which APFS rejects.
#[cfg(target_os = "linux")]
#[test]
fn pane_split_cwd_reports_non_utf8_working_directory() {
    use std::os::unix::ffi::OsStringExt;

    const CHILD: &str = "LUVUS_TEST_SPLIT_NON_UTF8_CWD";
    if std::env::var_os(CHILD).is_some() {
        let error = parse(&argv("luvus pane split --cwd nested")).unwrap_err();
        assert_eq!(error.to_string(), "--cwd must be valid UTF-8");
        return;
    }

    // A subprocess exercises current_dir without changing the test suite's cwd.
    let _env = crate::persist::test_env("split-non-utf8-cwd");
    let cwd = crate::persist::config_dir().join(std::ffi::OsString::from_vec(b"cwd-\xff".to_vec()));
    fs::create_dir_all(&cwd).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cli::tests::pane_split_cwd_reports_non_utf8_working_directory",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn search_keeps_exact_contract_and_fuzzy_is_explicit() {
    let (method, params) = parse(&argv("luvus search build failed --case")).unwrap();
    assert_eq!(method, "search");
    assert_eq!(
        params,
        json!({"query": "build failed", "case_sensitive": true})
    );

    let (method, params) = parse(&argv("luvus search --fuzzy -- --case --scope output")).unwrap();
    assert_eq!(method, "search.query");
    assert_eq!(
        params,
        json!({
            "query": "--case --scope output",
            "scope": "all",
            "all_sessions": false,
            "limit": 200,
            "case_sensitive": false,
        })
    );

    let (method, params) = parse(&argv("luvus search -- --fuzzy --case")).unwrap();
    assert_eq!(method, "search");
    assert_eq!(
        params,
        json!({"query": "--fuzzy --case", "case_sensitive": false})
    );

    let (method, params) = parse(&argv(
        "luvus search --fuzzy api auth --scope files --all-sessions --limit 25 --case --json",
    ))
    .unwrap();
    assert_eq!(method, "search.query");
    assert_eq!(
        params,
        json!({
            "query": "api auth",
            "scope": "files",
            "all_sessions": true,
            "limit": 25,
            "case_sensitive": true,
        })
    );

    for bad in [
        "luvus search --fuzzy",
        "luvus search --fuzzy api --scope unknown",
        "luvus search --fuzzy api --limit 0",
        "luvus search --fuzzy api --limit 201",
        "luvus search api --all-sessions",
        "luvus search api --unknown",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }

    let oversized = format!(
        "luvus search {}",
        "x".repeat(crate::search::local::LOCAL_QUERY_BYTES + 1)
    );
    let error = parse(&argv(&oversized)).expect_err("oversized exact search must fail");
    assert_eq!(
        error.to_string(),
        "exact search query must be at most 4096 bytes"
    );
    let localized = localize_cli_error_with(
        error,
        crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::Zh),
    );
    assert_eq!(localized.to_string(), "精确搜索查询不得超过 4096 字节");
}

#[test]
fn maps_workspace_organization_and_rejects_bad_syntax() {
    let (method, params) = parse(&argv("luvus workspace rename 2 Luvus website")).unwrap();
    assert_eq!(method, "workspace.rename");
    assert_eq!(params, json!({"workspace": "2", "name": "Luvus website"}));

    let (method, params) = parse(&argv("luvus workspace pin 0")).unwrap();
    assert_eq!(method, "workspace.pin");
    assert_eq!(params, json!({"workspace": "0", "pinned": true}));

    let (method, params) = parse(&argv("luvus node unpin 3")).unwrap();
    assert_eq!(method, "workspace.pin");
    assert_eq!(params, json!({"workspace": "3", "pinned": false}));

    for bad in [
        "luvus workspace rename",
        "luvus workspace rename 2",
        "luvus workspace rename two name",
        "luvus workspace pin",
        "luvus workspace pin -1",
        "luvus workspace pin 1 extra",
        "luvus workspace unpin two",
        "luvus workspace organize 1",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }

    let long = format!("luvus workspace rename 1 {}", "x".repeat(41));
    assert!(
        parse(&argv(&long)).is_err(),
        "41-character name is rejected"
    );
}

#[test]
fn transpose_parser_and_focused_help() {
    let (method, params) = parse(&argv("luvus pane transpose 7")).unwrap();
    assert_eq!(method, "pane.transpose");
    assert_eq!(params, json!({"pane":"7"}));
    assert_eq!(
        parse(&argv("luvus pane transpose")).unwrap().0,
        "pane.transpose"
    );
    for command in [
        "luvus pane transpose 7 8",
        "luvus pane transpose --right",
        "luvus pane transpose bad",
        "luvus pane transpose -1",
    ] {
        assert!(parse(&argv(command)).is_err(), "{command}");
    }
    let help = rendered_topic_help("pane", Some("transpose"));
    assert!(help.contains("pane transpose [<id>]"));
    assert!(!help.contains("pane split"));
}

#[test]
fn maps_pane_and_tab_moves_and_rejects_bad_syntax() {
    let (m, p) = parse(&argv("luvus pane move 7 --tab 3")).unwrap();
    assert_eq!(m, "pane.move");
    assert_eq!(p["pane"], "7");
    assert_eq!(p["tab"], "3");
    assert!(p.get("new_tab").is_none());

    let (m, p) = parse(&argv("luvus pane move 7 --new-tab")).unwrap();
    assert_eq!(m, "pane.move");
    assert_eq!(p["pane"], "7");
    assert_eq!(p["new_tab"], true);
    assert!(p.get("tab").is_none());

    let (m, p) = parse(&argv("luvus tab move 3 1")).unwrap();
    assert_eq!(m, "tab.move");
    assert_eq!(p, json!({"tab": "3", "to": "1"}));

    let (m, p) = parse(&argv("luvus tab move left")).unwrap();
    assert_eq!(m, "tab.move");
    assert_eq!(p, json!({"direction": "left"}));

    let (m, p) = parse(&argv("luvus tab move right --tab 3")).unwrap();
    assert_eq!(m, "tab.move");
    assert_eq!(p, json!({"direction": "right", "tab": "3"}));

    let (m, p) = parse(&argv("luvus tab focus 2")).unwrap();
    assert_eq!(m, "tab.focus");
    assert_eq!(p, json!({"tab": "2"}));

    let (m, p) = parse(&argv("luvus tab swap 1 3")).unwrap();
    assert_eq!(m, "tab.swap");
    assert_eq!(p, json!({"tab": "1", "with": "3"}));

    for bad in [
        "luvus pane move 7",
        "luvus pane move 7 --tab 0",
        "luvus pane move 7 --tab 2 --new-tab",
        "luvus pane move worker --tab 2",
        "luvus pane move 7 8 --tab 2",
        "luvus pane move 7 --new-tab extra",
        "luvus pane move 7 --where 2",
        "luvus pane move 7 --workspace",
        "luvus pane move 7 --workspace api",
        "luvus pane move 7 --workspace-id --new-tab",
        "luvus pane move 7 --workspace 1 --workspace-id w",
        "luvus pane move 7 --workspace 1 --beside 3",
        "luvus pane move 7 --workspace 1 --tab 2 --new-tab",
        "luvus tab move 1",
        "luvus tab move 0 1",
        "luvus tab move 1 two",
        "luvus tab move left --tab 0",
        "luvus tab move right --tab",
        "luvus tab move left right",
        "luvus tab move up",
        "luvus tab swap 1",
        "luvus tab swap 0 1",
        "luvus tab swap 1 two",
        "luvus tab swap 2 2",
        "luvus tab swap 1 2 extra",
        "luvus tab focus",
        "luvus tab focus 0",
        "luvus tab focus two",
        "luvus tab focus 1 extra",
        "luvus pane teleport 7",
        "luvus tab reorder 2 1",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn tab_rename_validates_optional_target_and_name_length() {
    let (method, params) = parse(&argv("luvus tab rename review notes --tab 2")).unwrap();
    assert_eq!(method, "tab.rename");
    assert_eq!(params, json!({"name": "review notes", "tab": "2"}));

    let (method, params) = parse(&argv("luvus tab rename")).unwrap();
    assert_eq!(method, "tab.rename");
    assert_eq!(params, json!({"name": ""}));

    for bad in [
        "luvus tab rename review --tab 0",
        "luvus tab rename review --tab nope",
        "luvus tab rename review --tab",
        "luvus tab rename review --tab 1 --tab 2",
        "luvus tab rename review --unknown value",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }

    let long = format!("luvus tab rename {}", "x".repeat(41));
    assert!(
        parse(&argv(&long)).is_err(),
        "41-character name is rejected"
    );
}

#[test]
fn maps_agent_fork_and_rejects_ambiguous_syntax() {
    let (method, params) = parse(&argv(
        "luvus agent fork reviewer --name experiment --no-focus",
    ))
    .unwrap();
    assert_eq!(method, "agent.fork");
    assert_eq!(
        params,
        json!({"target": "reviewer", "name": "experiment", "focus": false})
    );

    let (method, params) = parse(&argv("luvus agent fork 7")).unwrap();
    assert_eq!(method, "agent.fork");
    assert_eq!(params, json!({"target": "7"}));

    for bad in [
        "luvus agent fork",
        "luvus agent fork --no-focus",
        "luvus agent fork 7 extra",
        "luvus agent fork 7 --name",
        "luvus agent fork 7 --name one --name two",
        "luvus agent fork 7 --no-focus --no-focus",
        "luvus agent fork 7 --down --right",
        "luvus agent fork 7 --down --down",
        "luvus agent fork 7 --auto",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn maps_agent_fork_direction() {
    let (method, params) = parse(&argv("luvus agent fork 7 --down")).unwrap();
    assert_eq!(method, "agent.fork");
    assert_eq!(params, json!({"target": "7", "direction": "down"}));
    let (_, params) = parse(&argv(
        "luvus agent fork reviewer --right --name twin --no-focus",
    ))
    .unwrap();
    assert_eq!(
        params,
        json!({"target": "reviewer", "direction": "right", "name": "twin", "focus": false})
    );
}

#[test]
fn maps_pane_move_to_another_workspace() {
    for (command, expected) in [
        ("--workspace 2", json!({"pane": "7", "workspace": "2"})),
        (
            "--workspace 2 --new-tab",
            json!({"pane": "7", "workspace": "2", "new_tab": true}),
        ),
        (
            "--tab 3 --workspace 0",
            json!({"pane": "7", "workspace": "0", "tab": "3"}),
        ),
        (
            "--workspace-id workspace_a",
            json!({"pane": "7", "workspace_id": "workspace_a"}),
        ),
    ] {
        let (method, params) = parse(&argv(&format!("luvus pane move 7 {command}"))).unwrap();
        assert_eq!(method, "pane.move");
        assert_eq!(params, expected, "{command}");
    }
}

#[test]
fn maps_pane_move_beside_and_below_another_pane() {
    let (method, params) = parse(&argv("luvus pane move 4 --below 2")).unwrap();
    assert_eq!(method, "pane.move");
    assert_eq!(
        params,
        json!({"pane": "4", "target_pane": "2", "direction": "down"})
    );
    let (_, params) = parse(&argv("luvus pane move 4 --beside 2")).unwrap();
    assert_eq!(
        params,
        json!({"pane": "4", "target_pane": "2", "direction": "right"})
    );
    for bad in [
        "luvus pane move 4 --below",
        "luvus pane move 4 --below two",
        "luvus pane move 4 --below 2 --beside 3",
        "luvus pane move 4 --below 2 --tab 1",
        "luvus pane move 4 --beside 2 --new-tab",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn maps_diff_review_commands() {
    assert!(is_cli(&argv("luvus diff list")));
    let (method, params) = parse(&argv("luvus diff list --layer staged")).unwrap();
    assert_eq!(method, "diff.list");
    assert_eq!(params, json!({"layer":"staged"}));

    let (method, params) = parse(&argv(
        "luvus diff open src/lib.rs --layer worktree --view split --placement pane",
    ))
    .unwrap();
    assert_eq!(method, "diff.open");
    assert_eq!(params["path"], "src/lib.rs");
    assert_eq!(params["view"], "split");
    assert_eq!(params["placement"], "pane");

    let (method, params) = parse(&argv("luvus diff get src/lib.rs --include-patch")).unwrap();
    assert_eq!(method, "diff.get");
    assert_eq!(params, json!({"path":"src/lib.rs","include_patch":true}));

    let (method, params) = parse(&argv(
        "luvus diff note add --file src/lib.rs --new-line 12 --end-line 14 --body check",
    ))
    .unwrap();
    assert_eq!(method, "diff.note.add");
    assert_eq!(params["new_line"], 12);
    assert_eq!(params["end_line"], 14);

    let (method, params) = parse(&argv("luvus diff note edit --body updated n1")).unwrap();
    assert_eq!(method, "diff.note.edit");
    assert_eq!(params, json!({"id":"n1","body":"updated"}));

    let (method, params) = parse(&argv("luvus diff note remove --yes n1")).unwrap();
    assert_eq!(method, "diff.note.remove");
    assert_eq!(params, json!({"id":"n1"}));

    let (method, params) = parse(&argv("luvus diff note send --to reviewer n1 n2")).unwrap();
    assert_eq!(method, "diff.note.send");
    assert_eq!(params["to"], "reviewer");
    assert_eq!(params["ids"], json!(["n1", "n2"]));

    let (method, params) = parse(&argv("luvus diff note send same --to same")).unwrap();
    assert_eq!(method, "diff.note.send");
    assert_eq!(params["to"], "same");
    assert_eq!(params["ids"], json!(["same"]));

    let (method, params) = parse(&argv("luvus diff note send --to reviewer --all-open")).unwrap();
    assert_eq!(method, "diff.note.send");
    assert_eq!(params["all_open"], true);
    assert_eq!(params["ids"], json!([]));

    for bad in [
        "luvus diff open src/lib.rs --view columns",
        "luvus diff open src/lib.rs --placement replace",
        "luvus diff note add --file src/lib.rs --new-line zero --body check",
        "luvus diff note list --state unknown",
        "luvus diff note remove n1",
        "luvus diff note send n1",
        "luvus diff note send --to reviewer",
        "luvus diff note edit n1 --state open --body check",
        "luvus diff note edit n1 --body",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn maps_sidebar_dock_commands() {
    std::env::remove_var("LUVUS_PANE_ID");

    // A dock push with inline rows (docs/29) — the plugin API.
    let av: Vec<String> = vec![
        "luvus".into(),
        "ui".into(),
        "dock".into(),
        "push".into(),
        "--id".into(),
        "you.ci".into(),
        "--title".into(),
        "CI".into(),
        "--side".into(),
        "right".into(),
        "--rows".into(),
        r#"[{"text":"build ok","dot":"done","action":"open"}]"#.into(),
    ];
    let (m, p) = parse(&av).unwrap();
    assert_eq!(m, "ui.dock.push");
    assert_eq!(p.get("id").and_then(|v| v.as_str()), Some("you.ci"));
    assert_eq!(p.get("title").and_then(|v| v.as_str()), Some("CI"));
    assert_eq!(p.get("placement").and_then(|v| v.as_str()), Some("right"));
    let rows = p.get("rows").and_then(|v| v.as_array()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get("text").and_then(|v| v.as_str()),
        Some("build ok")
    );

    // Missing --id is a clear error.
    assert!(parse(&argv("luvus ui dock push")).is_err());

    let (m, p) = parse(&argv("luvus ui dock move --id you.ci --side left")).unwrap();
    assert_eq!(m, "ui.dock.move");
    assert_eq!(p.get("side").and_then(|v| v.as_str()), Some("left"));

    let (m, _) = parse(&argv("luvus ui dock list")).unwrap();
    assert_eq!(m, "ui.dock.list");

    let titles_argv: Vec<String> = vec![
        "luvus".into(),
        "ui".into(),
        "agent-title".into(),
        "push".into(),
        "--titles".into(),
        r#"[{"pane":"3","title":"Ship desktop"}]"#.into(),
    ];
    let (m, p) = parse(&titles_argv).unwrap();
    assert_eq!(m, "ui.agent_title.push");
    assert_eq!(p["titles"][0]["title"].as_str(), Some("Ship desktop"));
    let (m, p) = parse(&argv(
        "luvus ui agent-title clear --agent pi --session-id sess-1",
    ))
    .unwrap();
    assert_eq!(m, "ui.agent_title.clear");
    assert_eq!(p.get("agent").and_then(|v| v.as_str()), Some("pi"));
    assert!(parse(&argv("luvus ui agent-title")).is_err());

    // `ui sidebar` now takes an optional side.
    let (m, p) = parse(&argv("luvus ui sidebar --side right --width 30")).unwrap();
    assert_eq!(m, "ui.sidebar");
    assert_eq!(p.get("side").and_then(|v| v.as_str()), Some("right"));
}

#[test]
fn maps_luvus_bar_and_notification_commands() {
    let _env = crate::persist::test_env("cli-bar");
    std::env::set_var("LUVUS_MODULE_ID", "you.ci");
    std::env::set_var(crate::module::runtime::MODULE_TOKEN_ENV, "module-token");
    let args = vec![
        "luvus".into(),
        "bar".into(),
        "push".into(),
        "--id".into(),
        "status".into(),
        "--region".into(),
        "top-right".into(),
        "--content".into(),
        r#"[{"type":"text","text":"CI"},{"type":"state","state":"done"}]"#.into(),
    ];
    let (method, params) = parse(&args).unwrap();
    assert_eq!(method, "ui.bar.push");
    assert_eq!(params["owner"], "you.ci");
    assert_eq!(params["content"].as_array().unwrap().len(), 2);

    let (method, params) = parse(&argv(
        r#"luvus ui agent-title push --titles [{"agent":"pi","session_id":"s1","title":"Title"}]"#,
    ))
    .unwrap();
    assert_eq!(method, "ui.agent_title.push");
    assert_eq!(params["owner"], "you.ci");
    assert_eq!(params["module_token"], "module-token");
    let (method, params) = parse(&argv("luvus ui agent-title clear")).unwrap();
    assert_eq!(method, "ui.agent_title.clear");
    assert_eq!(params["owner"], "you.ci");
    assert_eq!(params["module_token"], "module-token");

    let (method, params) =
        parse(&argv("luvus bar move --id status --region bottom-right")).unwrap();
    assert_eq!(method, "ui.bar.move");
    assert_eq!(params["region"], "bottom-right");

    let (method, params) = parse(&argv(
        "luvus ui notification push --text failed --level error --ttl-ms 6000",
    ))
    .unwrap();
    assert_eq!(method, "ui.notification.push");
    assert_eq!(params["ttl_ms"], 6000);
    assert_eq!(params["owner"], "you.ci");
    std::env::remove_var("LUVUS_MODULE_ID");
    std::env::remove_var(crate::module::runtime::MODULE_TOKEN_ENV);

    for bad in [
        "luvus bar push --id status",
        "luvus bar move --id status --region middle",
        "luvus ui bar list",
        "luvus ui notification push --text bad --level urgent",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn maps_orchestration_commands() {
    std::env::remove_var("LUVUS_PANE_ID");

    let (m, p) = parse(&argv(
        "luvus task add title --paths src/auth src/api --dep t1 --gate cargo",
    ))
    .unwrap();
    assert_eq!(m, "task.add");
    assert_eq!(p.get("title").and_then(|v| v.as_str()), Some("title"));
    assert_eq!(
        p.get("paths").and_then(|v| v.as_array()).map(|a| a.len()),
        Some(2)
    );
    assert_eq!(
        p.get("deps").and_then(|v| v.as_array()).map(|a| a.len()),
        Some(1)
    );
    assert_eq!(p.get("gate").and_then(|v| v.as_str()), Some("cargo"));

    let (method, params) =
        parse(&argv("luvus task add scoped --workspace-id workspace-a")).unwrap();
    assert_eq!(method, "task.add");
    assert_eq!(params["workspace_id"], "workspace-a");

    let prompt_args = [
        "luvus",
        "task",
        "add",
        "Detailed review task that remains one title argument",
        "--prompt",
        "Inspect the API.\nCover rollback behavior.",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    let (method, params) = parse(&prompt_args).unwrap();
    assert_eq!(method, "task.add");
    assert_eq!(
        params["prompt"],
        "Inspect the API.\nCover rollback behavior."
    );

    let update_args = [
        "luvus",
        "task",
        "update",
        "t1",
        "--prompt",
        "Updated briefing",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    let (method, params) = parse(&update_args).unwrap();
    assert_eq!(method, "task.update");
    assert_eq!(params["prompt"], "Updated briefing");
    let (_, params) = parse(&[
        "luvus".into(),
        "task".into(),
        "update".into(),
        "t1".into(),
        "--prompt".into(),
        "inline\r\nprompt\rtext".into(),
    ])
    .unwrap();
    assert_eq!(params["prompt"], "inline\r\nprompt\rtext");
    assert!(parse(&argv(
        "luvus task add title --prompt inline --prompt-file task.md"
    ))
    .is_err());
    assert_eq!(
        parse(&argv("luvus task add --prompt briefing"))
            .unwrap_err()
            .to_string(),
        "task add requires a title"
    );
    assert_eq!(
        parse(&argv("luvus task update --prompt briefing"))
            .unwrap_err()
            .to_string(),
        "task update requires an id"
    );

    let (m, _) = parse(&argv("luvus task list")).unwrap();
    assert_eq!(m, "task.list");
    let (m, p) = parse(&argv("luvus task claim t3")).unwrap();
    assert_eq!(m, "task.claim");
    assert_eq!(p.get("id").and_then(|v| v.as_str()), Some("t3"));
    let (m, _) = parse(&argv("luvus task done t3")).unwrap();
    assert_eq!(m, "task.done");
    let (m, p) = parse(&argv("luvus task retry t3")).unwrap();
    assert_eq!(m, "task.retry");
    assert_eq!(p.get("id").and_then(|v| v.as_str()), Some("t3"));

    let (m, p) = parse(&argv("luvus lease acquire src/auth/** --task t1")).unwrap();
    assert_eq!(m, "lease.acquire");
    assert_eq!(
        p.get("paths").and_then(|v| v.as_array()).map(|a| a.len()),
        Some(1)
    );
    assert_eq!(p.get("task").and_then(|v| v.as_str()), Some("t1"));

    // ORCH-3/4/5/6 verbs.
    let (m, p) = parse(&argv("luvus task start t1 --branch feat --agent claude")).unwrap();
    assert_eq!(m, "task.start");
    assert_eq!(p.get("branch").and_then(|v| v.as_str()), Some("feat"));
    assert_eq!(p.get("agent").and_then(|v| v.as_str()), Some("claude"));

    let (m, p) = parse(&argv(
        "luvus task start t1 --mode workspace --workspace-id workspace-a --agent codex",
    ))
    .unwrap();
    assert_eq!(m, "task.start");
    assert_eq!(p.get("mode").and_then(|v| v.as_str()), Some("workspace"));
    assert_eq!(
        p.get("workspace_id").and_then(|v| v.as_str()),
        Some("workspace-a")
    );

    let (m, p) = parse(&argv("luvus task start t2 --no-focus")).unwrap();
    assert_eq!(m, "task.start");
    assert_eq!(p.get("focus").and_then(|v| v.as_bool()), Some(false));

    let (m, p) = parse(&argv("luvus task next --start --agent claude")).unwrap();
    assert_eq!(m, "task.next");
    assert_eq!(p.get("start").and_then(|v| v.as_bool()), Some(true));

    assert!(parse(&argv("luvus task start t1 --mode unsafe")).is_err());

    let (m, p) = parse(&argv("luvus task heartbeat t1 --context-used 0.7")).unwrap();
    assert_eq!(m, "task.heartbeat");
    assert_eq!(p.get("context").and_then(|v| v.as_f64()), Some(0.7));

    let (m, p) = parse(&argv("luvus task heartbeat t1 --context 0.4")).unwrap();
    assert_eq!(m, "task.heartbeat");
    assert_eq!(p.get("context").and_then(|v| v.as_f64()), Some(0.4));

    let (_, p) = parse(&argv(
        "luvus task heartbeat t1 --context 0.4 --context-used 0.7",
    ))
    .unwrap();
    assert_eq!(p.get("context").and_then(|v| v.as_f64()), Some(0.7));

    for invalid in [
        "luvus task heartbeat t1",
        "luvus task heartbeat t1 --context-used",
        "luvus task heartbeat t1 --context-used nope",
        "luvus task heartbeat t1 --context-used NaN",
        "luvus task heartbeat t1 --context-used inf",
        "luvus task heartbeat t1 --context-used -0.1",
        "luvus task heartbeat t1 --context-used 1.1",
        "luvus task heartbeat t1 --context nope",
        "luvus task heartbeat t1 --context -0.1",
        "luvus task heartbeat t1 --context 1.1",
        "luvus task heartbeat t1 --context 0.4 --context-used nope",
    ] {
        assert!(parse(&argv(invalid)).is_err(), "{invalid} must be rejected");
    }

    let (m, p) = parse(&argv("luvus task merge t1")).unwrap();
    assert_eq!(m, "task.merge");
    assert_eq!(p.get("id").and_then(|v| v.as_str()), Some("t1"));
}

#[test]
fn task_prompt_file_is_bounded_and_maps_to_the_prompt_field() {
    let _env = crate::persist::test_env("task-prompt-file");
    let root = crate::persist::config_dir();
    fs::create_dir_all(&root).unwrap();
    let prompt_path = root.join("task.md");
    fs::write(
        &prompt_path,
        "Review the API.\r\nCover rollback behavior.\rCheck recovery.\r\n",
    )
    .unwrap();
    let args = vec![
        "luvus".into(),
        "task".into(),
        "add".into(),
        "Review API".into(),
        "--prompt-file".into(),
        prompt_path.display().to_string(),
    ];
    let (method, params) = parse(&args).unwrap();
    assert_eq!(method, "task.add");
    assert_eq!(
        params["prompt"],
        "Review the API.\nCover rollback behavior.\nCheck recovery.\n"
    );

    fs::write(
        &prompt_path,
        "\r\n".repeat(crate::orch::MAX_TASK_PROMPT_BYTES),
    )
    .unwrap();
    let (_, params) = parse(&args).unwrap();
    let prompt = params["prompt"].as_str().unwrap();
    assert_eq!(prompt.len(), crate::orch::MAX_TASK_PROMPT_BYTES);
    assert!(prompt.bytes().all(|byte| byte == b'\n'));

    fs::write(
        &prompt_path,
        "\r\n".repeat(crate::orch::MAX_TASK_PROMPT_BYTES + 1),
    )
    .unwrap();
    assert!(parse(&args).unwrap_err().to_string().contains("byte limit"));

    fs::write(
        &prompt_path,
        "x".repeat(crate::orch::MAX_TASK_PROMPT_BYTES + 1),
    )
    .unwrap();
    assert!(parse(&args).unwrap_err().to_string().contains("byte limit"));
}

#[test]
fn maps_agent_automation_commands() {
    assert!(is_cli(&argv("luvus automation list")));
    let args = vec![
        "luvus",
        "automation",
        "create",
        "morning",
        "--title",
        "review",
        "--prompt",
        "check changes",
        "--agent",
        "codex",
        "--workspace-id",
        "workspace-a",
        "--daily",
        "08:30",
        "--timezone",
        "Asia/Makassar",
        "--mode",
        "workspace",
        "--access",
        "read-only",
        "--idempotency-key",
        "create-1",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    let (method, params) = parse(&args).unwrap();
    assert_eq!(method, "automation.create");
    assert_eq!(params["name"], "morning");
    assert_eq!(params["trigger"]["kind"], "daily");
    assert_eq!(params["trigger"]["second_of_day"], 30_600);
    assert_eq!(params["trigger"]["timezone"], "Asia/Makassar");
    assert_eq!(params["task"]["prompt"], "check changes");
    assert_eq!(params["task"]["access"], "read_only");
    assert_eq!(params["idempotency_key"], "create-1");

    let (_, params) = parse(&argv(
        "luvus automation create continue --title continue --prompt next --agent codex --workspace-id workspace-a --once 2000000000 --target active-agent --pane 7 --terminal-id 0123456789abcdef0123456789abcdef --if-busy skip",
    ))
    .unwrap();
    assert_eq!(params["target"]["kind"], "active_agent");
    assert_eq!(params["target"]["pane_id"], "7");
    assert_eq!(params["target"]["if_busy"], "skip");

    let (method, params) = parse(&argv(
        "luvus automation rebind a7 --pane 9 --terminal-id 0123456789abcdef0123456789abcdef",
    ))
    .unwrap();
    assert_eq!(method, "automation.rebind");
    assert_eq!(params["id"], "a7");
    assert_eq!(params["pane"], "9");
    assert_eq!(params["terminal_id"], "0123456789abcdef0123456789abcdef");

    let (method, params) = parse(&argv(
        "luvus automation preview --weekly mon,fri --at 09:00 --timezone UTC",
    ))
    .unwrap();
    assert_eq!(method, "automation.preview");
    assert_eq!(params["trigger"]["weekdays"], json!([1, 5]));

    for bad in [
        "luvus automation create morning --title review",
        "luvus automation preview --daily 09:00",
        "luvus automation preview --once 100 --every 60",
        "luvus automation preview --weekly moons --at 09:00 --timezone UTC",
        "luvus automation create morning --title review --prompt check --agent codex --workspace-id workspace-a --daily 09:00 --timezone UTC --access root",
        "luvus automation create morning --title review --prompt check --agent codex --workspace-id workspace-a --once 2000000000 --pane 7",
        "luvus automation rebind a7",
        "luvus automation rebind a7 --pane",
        "luvus automation rebind a7 --pane 9 --terminal-id",
        "luvus automation rebind a7 --pane 9 --pane 10",
        "luvus automation rebind a7 --pane 9 --terminal-id one --terminal-id two",
        "luvus automation rebind a7 --pane 9 --unknown value",
        "luvus automation rebind a7 --pane 9 trailing",
        "luvus automation create morning --title review --prompt check --agent codex --workspace-id workspace-a --once 2000000000 --target active-agent --pane 7",
    ] {
        assert!(parse(&argv(bad)).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn maps_module_commands() {
    let (m, _) = parse(&argv("luvus module list")).unwrap();
    assert_eq!(m, "module.list");

    let (m, p) = parse(&argv("luvus module link ./mod --disabled")).unwrap();
    assert_eq!(m, "module.link");
    assert_eq!(p.get("path").and_then(|v| v.as_str()), Some("./mod"));
    assert_eq!(p.get("disabled").and_then(|v| v.as_bool()), Some(true));

    let (m, p) = parse(&argv("luvus module run my-mod refresh")).unwrap();
    assert_eq!(m, "module.action.invoke");
    assert_eq!(p.get("module").and_then(|v| v.as_str()), Some("my-mod"));
    assert_eq!(p.get("id").and_then(|v| v.as_str()), Some("refresh"));

    let (m, p) = parse(&argv("luvus module run refresh")).unwrap();
    assert_eq!(m, "module.action.invoke");
    assert_eq!(p.get("id").and_then(|v| v.as_str()), Some("refresh"));
    assert!(p.get("module").is_none());

    let (m, p) = parse(&argv("luvus module enable my-mod")).unwrap();
    assert_eq!(m, "module.enable");
    assert_eq!(p.get("id").and_then(|v| v.as_str()), Some("my-mod"));

    let (m, _) = parse(&argv("luvus module")).unwrap();
    assert_eq!(m, "module.list");

    assert_eq!(
        parse(&argv("luvus module action my-mod refresh"))
            .unwrap_err()
            .to_string(),
        "unknown module command `action`. Try `luvus help module`."
    );
}

fn wait_test_server() -> crate::ipc::transport::Listener {
    let root = crate::persist::config_dir();
    fs::create_dir_all(&root).expect("create wait test home");
    // Keep the macOS Unix-domain socket below sockaddr_un::sun_path.
    let path = root.join("w");
    let _ = fs::remove_file(&path);
    std::env::set_var("LUVUS_SOCKET_PATH", &path);
    crate::ipc::transport::bind(&path).expect("bind wait test server")
}

fn accept_wait_request(
    listener: &crate::ipc::transport::Listener,
) -> (crate::ipc::transport::Conn, Value) {
    let connection = crate::ipc::transport::incoming(listener)
        .next()
        .expect("accept wait request");
    let mut line = String::new();
    BufReader::new(connection.clone())
        .read_line(&mut line)
        .expect("read wait request");
    let request = serde_json::from_str(&line).expect("parse wait request");
    (connection, request)
}

#[test]
fn observed_prompt_cli_preserves_invocations_and_exit_codes() {
    let _env = crate::persist::test_env("p-cli");
    let listener = wait_test_server();
    let cases = [
        ("luvus agent prompt 7 review", json!({"target":"7","text":"review","wait":false})),
        ("luvus agent send reviewer review this", json!({"target":"reviewer","text":"review this","wait":false})),
        ("luvus agent prompt codex review --wait", json!({"target":"codex","text":"review","wait":true})),
        ("luvus agent prompt claude --strict review", json!({"target":"claude","text":"review","wait":false,"strict":true})),
        ("luvus agent send reviewer --strict review this", json!({"target":"reviewer","text":"review this","wait":false,"strict":true})),
        ("luvus agent prompt 7 review --terminal-id 0123456789abcdef0123456789abcdef", json!({"target":"7","text":"review","wait":false,"terminal_id":"0123456789abcdef0123456789abcdef"})),
        ("luvus agent send 7 --terminal-id 0123456789abcdef0123456789abcdef review", json!({"target":"7","text":"review","wait":false,"terminal_id":"0123456789abcdef0123456789abcdef"})),
        ("luvus agent send 7 review --wait --until done --timeout 0.5", json!({"target":"7","text":"review","wait":true,"until":["done"],"timeout_s":0.5})),
        ("luvus agent prompt 7 --wait --until idle --until working --until blocked --until done review --timeout 3600", json!({"target":"7","text":"review","wait":true,"until":["idle","working","blocked","done"],"timeout_s":3600.0})),
        ("luvus agent send 7 --wait --until idle --until idle --timeout 0 review", json!({"target":"7","text":"review","wait":true,"until":["idle","idle"],"timeout_s":0.0})),
        ("luvus agent prompt 7 -- --wait literal", json!({"target":"7","text":"--wait literal","wait":false})),
    ];
    let expected: Vec<Value> = cases.iter().map(|(_, params)| params.clone()).collect();
    let server = std::thread::spawn(move || {
        for params in expected {
            let (mut connection, request) = accept_wait_request(&listener);
            assert_eq!(request["method"], "agent.prompt");
            assert_eq!(request["params"], params);
            writeln!(
                connection,
                "{}",
                json!({"id":"1","result":{"submitted":true,"matched":true}})
            )
            .unwrap();
        }
        for response in [
            json!({"result":{"submitted":true,"matched":false}}),
            json!({"error":{"code":"send_failed","message":"queue closed"}}),
            json!({"error":{"code":"agent_not_running","message":"exited"}}),
            json!({"error":{"code":"agent_not_running","message":"exited"}}),
        ] {
            let (mut connection, _) = accept_wait_request(&listener);
            writeln!(connection, "{response}").unwrap();
        }
    });
    for (invocation, _) in cases {
        assert_eq!(
            agent_send_cmd(&argv(invocation)).unwrap(),
            0,
            "{invocation}"
        );
    }
    for (wait, exit) in [(true, 2), (true, 1), (true, 2), (false, 1)] {
        let invocation = if wait {
            "luvus agent prompt 7 review --wait"
        } else {
            "luvus agent prompt 7 review"
        };
        assert_eq!(agent_send_cmd(&argv(invocation)).unwrap(), exit);
    }
    server.join().unwrap();
    for invocation in [
        "luvus agent prompt 7 review --terminal-id BAD",
        "luvus agent send 7 review --terminal-id",
    ] {
        assert!(agent_send_cmd(&argv(invocation)).is_err(), "{invocation}");
    }
}

#[test]
fn wait_status_stream_keeps_an_absolute_deadline_during_unrelated_events() {
    let _env = crate::persist::test_env("w-ad");
    let listener = wait_test_server();
    let server = std::thread::spawn(move || {
        let (mut events, subscribe) = accept_wait_request(&listener);
        assert_eq!(subscribe["method"], "events.subscribe");
        writeln!(events, r#"{{"id":"1","result":{{"type":"subscribed"}}}}"#).unwrap();

        let (mut status, request) = accept_wait_request(&listener);
        assert_eq!(request["method"], "pane.status");
        writeln!(status, r#"{{"id":"1","result":{{"status":"idle"}}}}"#).unwrap();

        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(350) {
            if writeln!(events, r#"{{"event":"pane.output","data":{{"pane":"7"}}}}"#).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    let timeout = Duration::from_millis(75);
    let started = Instant::now();
    let result = wait_status_stream("7", &["done".into()], Some(started + timeout));
    let elapsed = started.elapsed();
    server.join().unwrap();

    assert_eq!(result.unwrap(), 2);
    assert!(
        elapsed <= timeout + Duration::from_millis(125),
        "absolute timeout took {elapsed:?}"
    );
}

#[test]
fn wait_agent_status_set_uses_old_server_event_stream_for_transient_match() {
    let _env = crate::persist::test_env("w-set");
    let listener = wait_test_server();
    let server = std::thread::spawn(move || {
        let (mut agent_wait, request) = accept_wait_request(&listener);
        assert_eq!(request["method"], "agent.wait");
        assert_eq!(request["params"]["statuses"], json!(["working", "blocked"]));
        writeln!(
            agent_wait,
            r#"{{"id":"1","error":{{"code":"invalid_request","message":"agent.wait contains an unknown parameter"}}}}"#
        )
        .unwrap();

        let (mut next, request) = accept_wait_request(&listener);
        if request["method"] == "pane.status" {
            // The old polling fallback observes idle, while the matching state
            // exists only during the gap before its next 25 ms connection.
            writeln!(next, r#"{{"id":"1","result":{{"status":"idle"}}}}"#).unwrap();
            std::thread::sleep(Duration::from_millis(5));
            std::thread::sleep(Duration::from_millis(5));
            return;
        }

        assert_eq!(request["method"], "events.subscribe");
        writeln!(next, r#"{{"id":"1","result":{{"type":"subscribed"}}}}"#).unwrap();
        let mut events = next;
        let (mut status, request) = accept_wait_request(&listener);
        assert_eq!(request["method"], "pane.status");
        writeln!(status, r#"{{"id":"1","result":{{"status":"idle"}}}}"#).unwrap();

        std::thread::sleep(Duration::from_millis(5));
        writeln!(
            events,
            r#"{{"event":"pane.agent_status_changed","data":{{"pane":"7","status":"blocked"}}}}"#
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let _ = writeln!(
            events,
            r#"{{"event":"pane.agent_status_changed","data":{{"pane":"7","status":"idle"}}}}"#
        );
    });

    let result = wait_cmd(&argv(
        "luvus wait agent-status 7 --status working,blocked --timeout 0.15",
    ));
    server.join().unwrap();
    assert_eq!(result.unwrap(), 0);
}

#[test]
fn wait_agent_status_singular_keeps_old_server_event_stream_fallback() {
    let _env = crate::persist::test_env("w-one");
    let listener = wait_test_server();
    let server = std::thread::spawn(move || {
        let (mut agent_wait, request) = accept_wait_request(&listener);
        assert_eq!(request["method"], "agent.wait");
        assert_eq!(request["params"]["status"], "done");
        assert!(request["params"].get("timeout_s").is_none());
        writeln!(
            agent_wait,
            r#"{{"id":"1","error":{{"code":"invalid_request","message":"unknown method agent.wait"}}}}"#
        )
        .unwrap();

        let (mut events, subscribe) = accept_wait_request(&listener);
        assert_eq!(subscribe["method"], "events.subscribe");
        writeln!(events, r#"{{"id":"1","result":{{"type":"subscribed"}}}}"#).unwrap();
        let (mut status, request) = accept_wait_request(&listener);
        assert_eq!(request["method"], "pane.status");
        writeln!(status, r#"{{"id":"1","result":{{"status":"working"}}}}"#).unwrap();
        writeln!(
            events,
            r#"{{"event":"pane.agent_status_changed","data":{{"pane":"7","status":"done"}}}}"#
        )
        .unwrap();
    });

    let result = wait_cmd(&argv("luvus wait agent-status 7 --status done"));
    server.join().unwrap();
    assert_eq!(result.unwrap(), 0);
}

#[test]
fn wait_status_stream_returns_timeout_code_when_stream_closes_mid_wait() {
    let _env = crate::persist::test_env("w-eof");
    let listener = wait_test_server();
    let server = std::thread::spawn(move || {
        let (mut events, subscribe) = accept_wait_request(&listener);
        assert_eq!(subscribe["method"], "events.subscribe");
        writeln!(events, r#"{{"id":"1","result":{{"type":"subscribed"}}}}"#).unwrap();
        let (mut status, request) = accept_wait_request(&listener);
        assert_eq!(request["method"], "pane.status");
        writeln!(status, r#"{{"id":"1","result":{{"status":"idle"}}}}"#).unwrap();
        drop(events);
    });

    let result = wait_status_stream("7", &["done".into()], None);
    server.join().unwrap();
    assert_eq!(result.unwrap(), 2);
}

#[test]
fn parses_wait() {
    std::env::remove_var("LUVUS_PANE_ID");
    let s = parse_wait(&argv("luvus wait output 3 --match done --timeout 5")).unwrap();
    assert_eq!(s.pane, "3");
    assert_eq!(s.timeout, Some(5.0));
    assert_eq!(
        s.condition,
        WaitFor::Output {
            needle: "done".into()
        }
    );

    let s = parse_wait(&argv("luvus wait agent-status 7 --status blocked")).unwrap();
    assert_eq!(s.pane, "7");
    assert_eq!(s.timeout, None);
    assert_eq!(
        s.condition,
        WaitFor::AgentStatus {
            statuses: vec!["blocked".into()]
        }
    );

    let repeated = parse_wait(&argv(
        "luvus wait agent-status 7 --status working --status done,blocked",
    ))
    .unwrap();
    assert_eq!(
        repeated.condition,
        WaitFor::AgentStatus {
            statuses: vec!["working".into(), "done".into(), "blocked".into()]
        }
    );
    let comma = parse_wait(&argv("luvus wait agent-status 7 --status working,done")).unwrap();
    assert_eq!(
        comma.condition,
        WaitFor::AgentStatus {
            statuses: vec!["working".into(), "done".into()]
        }
    );
    let reordered = parse_wait(&argv(
        "luvus wait agent-status 7 --timeout 5 --status done,done",
    ))
    .unwrap();
    assert_eq!(reordered.timeout, Some(5.0));
    assert_eq!(
        reordered.condition,
        WaitFor::AgentStatus {
            statuses: vec!["done".into()]
        }
    );
    assert!(parse_wait(&argv("luvus wait agent-status 7 --status")).is_err());
    assert!(parse_wait(&argv("luvus wait agent-status 7 --status done --timeout")).is_err());
    assert!(parse_wait(&argv("luvus wait agent-status 7 --status done,")).is_err());
    assert!(parse_wait(&argv("luvus wait agent-status 7 --status unknown")).is_err());
    assert!(parse_wait(&argv(
        "luvus wait agent-status 7 --status done --typo value"
    ))
    .is_err());
    assert!(parse_wait(&argv("luvus wait agent-status 7 unexpected --status done")).is_err());
    assert!(parse_wait(&argv(
        "luvus wait agent-status 7 --status done --timeout 1 --timeout 2"
    ))
    .is_err());

    // missing --match is an error
    assert!(parse_wait(&argv("luvus wait output 3")).is_err());
    // pane id falls back to $LUVUS_PANE_ID
    std::env::set_var("LUVUS_PANE_ID", "9");
    let s = parse_wait(&argv("luvus wait output --match hi")).unwrap();
    assert_eq!(s.pane, "9");
    std::env::remove_var("LUVUS_PANE_ID");
}

#[test]
fn agent_wait_status_sets_fall_back_for_older_servers() {
    // A server with no `agent.wait` uses the subscribe-first stream for both
    // a single state and a complete status set.
    let unknown_method =
        json!({"error":{"code":"invalid_request","message":"unknown method agent.wait"}});
    assert_eq!(
        agent_wait_fallback(&unknown_method, false),
        AgentWaitFallback::Stream
    );
    assert_eq!(
        agent_wait_fallback(&unknown_method, true),
        AgentWaitFallback::Stream
    );

    let old_parameter = json!({"error":{
        "code":"invalid_request",
        "message":"agent.wait contains an unknown parameter"
    }});
    assert_eq!(
        agent_wait_fallback(&old_parameter, true),
        AgentWaitFallback::Stream
    );
    assert_eq!(
        agent_wait_fallback(&old_parameter, false),
        AgentWaitFallback::None
    );

    let message_only = json!({"error":{"message":"agent.wait contains an unknown parameter"}});
    assert_eq!(
        agent_wait_fallback(&message_only, true),
        AgentWaitFallback::None
    );

    let needs_status = json!({"error":{
        "code":"invalid_request",
        "message":"agent.wait needs a pane and status idle|working|blocked|done"
    }});
    assert_eq!(
        agent_wait_fallback(&needs_status, true),
        AgentWaitFallback::Stream
    );
    assert_eq!(
        agent_wait_fallback(&needs_status, false),
        AgentWaitFallback::None
    );

    let unrelated = json!({"error":{"code":"invalid_request","message":"pane must be a pane id"}});
    assert_eq!(
        agent_wait_fallback(&unrelated, true),
        AgentWaitFallback::None
    );

    // Fail closed: a resolved-but-missing pane is an answer, not an old
    // server, so neither compatibility path may run.
    let not_found = json!({"error":{"code":"not_found","message":"pane not found"}});
    assert_eq!(
        agent_wait_fallback(&not_found, false),
        AgentWaitFallback::None
    );
    assert_eq!(
        agent_wait_fallback(&not_found, true),
        AgentWaitFallback::None
    );

    // A successful reply never takes a fallback.
    assert_eq!(
        agent_wait_fallback(&json!({"result":{"matched":false}}), true),
        AgentWaitFallback::None
    );
}

#[test]
fn wait_status_poll_is_bounded_and_propagates_server_errors() {
    use std::cell::Cell;

    fn poll_once(
        response: Value,
        deadline: Option<Instant>,
    ) -> (Result<bool>, usize, usize, usize) {
        let requests = Cell::new(0);
        let in_flight = Cell::new(0);
        let sleeps = Cell::new(0);
        let result = wait_status_poll_with(
            "7",
            &["working".to_string(), "done".to_string()],
            deadline,
            |pane| {
                assert_eq!(pane, "7");
                requests.set(requests.get() + 1);
                in_flight.set(in_flight.get() + 1);
                let response = response.clone();
                in_flight.set(in_flight.get() - 1);
                Ok(response)
            },
            |_| sleeps.set(sleeps.get() + 1),
        );
        (result, requests.get(), in_flight.get(), sleeps.get())
    }

    let (matched, requests, in_flight, sleeps) =
        poll_once(json!({"result":{"status":"working"}}), None);
    assert!(matched.unwrap());
    assert_eq!((requests, in_flight, sleeps), (1, 0, 0));

    let (matched, requests, in_flight, sleeps) =
        poll_once(json!({"result":{"status":"idle"}}), Some(Instant::now()));
    assert!(!matched.unwrap());
    assert_eq!((requests, in_flight, sleeps), (1, 0, 0));

    let (error, requests, in_flight, sleeps) = poll_once(
        json!({"error":{"code":"not_found","message":"pane not found"}}),
        None,
    );
    let error = error.unwrap_err();
    assert!(error.to_string().contains("not_found"));
    assert!(error.to_string().contains("pane not found"));
    assert_eq!((requests, in_flight, sleeps), (1, 0, 0));
}

#[test]
fn parses_agent_start_target() {
    assert_eq!(
        parse_agent_start_target(
            &argv("luvus agent start worker --kind codex --pane 9"),
            Some("2".into())
        )
        .unwrap(),
        AgentStartTarget::Existing("9".into())
    );
    assert_eq!(
        parse_agent_start_target(
            &argv("luvus agent start worker --kind codex --anchor 4 --down"),
            None
        )
        .unwrap(),
        AgentStartTarget::Split {
            anchor: Some("4".into()),
            direction: Some("down"),
        }
    );
    assert_eq!(
        parse_agent_start_target(
            &argv("luvus agent start worker --kind codex"),
            Some("7".into())
        )
        .unwrap(),
        AgentStartTarget::Split {
            anchor: Some("7".into()),
            direction: None,
        }
    );
    assert_eq!(
        parse_agent_start_target(
            &argv("luvus agent start worker --kind codex --auto"),
            Some("7".into())
        )
        .unwrap(),
        AgentStartTarget::Split {
            anchor: Some("7".into()),
            direction: Some("auto"),
        }
    );
    assert_eq!(
        parse_agent_start_target(
            &argv("luvus agent start worker --kind codex --right"),
            Some("7".into())
        )
        .unwrap(),
        AgentStartTarget::Split {
            anchor: Some("7".into()),
            direction: Some("right"),
        }
    );
    assert!(parse_agent_start_target(
        &argv("luvus agent start worker --kind codex --pane 9 --anchor 4"),
        None
    )
    .is_err());
    assert!(parse_agent_start_target(
        &argv("luvus agent start worker --kind codex --auto --down"),
        None
    )
    .is_err());
}

#[test]
fn maps_git_commands() {
    let (m, _) = parse(&argv("luvus git status")).unwrap();
    assert_eq!(m, "git.status");
    let (m, _) = parse(&argv("luvus git")).unwrap();
    assert_eq!(m, "git.status");
    let (m, _) = parse(&argv("luvus git branches")).unwrap();
    assert_eq!(m, "git.branches");
    let (m, p) = parse(&argv("luvus git log --limit 5")).unwrap();
    assert_eq!(m, "git.log");
    assert_eq!(p.get("n").and_then(|v| v.as_u64()), Some(5));
    let (m, p) = parse(&argv("luvus git open 2")).unwrap();
    assert_eq!(m, "git.open");
    assert_eq!(p.get("workspace").and_then(|v| v.as_str()), Some("2"));
}

#[test]
fn maps_mission_control_command() {
    let (method, params) = parse(&argv("luvus mission open 2")).unwrap();
    assert_eq!(method, "mission.open");
    assert_eq!(
        params.get("workspace").and_then(|value| value.as_str()),
        Some("2")
    );
    assert!(parse(&argv("luvus mission nope")).is_err());
}

#[test]
fn maps_worktree_commands() {
    let (m, _) = parse(&argv("luvus worktree list")).unwrap();
    assert_eq!(m, "worktree.list");
    let (m, p) = parse(&argv("luvus worktree create feature/x")).unwrap();
    assert_eq!(m, "worktree.create");
    assert_eq!(p.get("branch").and_then(|v| v.as_str()), Some("feature/x"));
    let (m, p) = parse(&argv("luvus worktree open /tmp/wt")).unwrap();
    assert_eq!(m, "worktree.open");
    assert_eq!(p.get("path").and_then(|v| v.as_str()), Some("/tmp/wt"));
    let (m, p) = parse(&argv("luvus worktree remove /tmp/wt")).unwrap();
    assert_eq!(m, "worktree.remove");
    assert_eq!(p.get("path").and_then(|v| v.as_str()), Some("/tmp/wt"));
    assert_eq!(p.get("force"), None);
    let (m, p) = parse(&argv("luvus worktree remove --force /tmp/wt")).unwrap();
    assert_eq!(m, "worktree.remove");
    assert_eq!(p.get("path").and_then(|v| v.as_str()), Some("/tmp/wt"));
    assert_eq!(p.get("force").and_then(Value::as_bool), Some(true));
    assert!(parse(&argv("luvus worktree remove")).is_err());
    assert!(parse(&argv("luvus worktree remove /tmp/a /tmp/b")).is_err());
    assert!(parse(&argv("luvus worktree remove /tmp/wt --unknown")).is_err());
}

#[test]
fn unsupported_keys_explain_wsl_repairs_without_calling_luvus_broken() {
    let (detail, action) = unsupported_key_guidance(true, true);
    assert!(detail.contains("all other features still work"));
    assert!(action.contains("Windows Terminal to 1.25+"));
    assert!(action.contains("ESC CR"));

    let (detail, action) = unsupported_key_guidance(true, false);
    assert!(detail.starts_with("WSL detected"));
    assert!(action.contains("Windows Terminal 1.25+"));

    let (detail, action) = unsupported_key_guidance(false, false);
    assert!(detail.contains("only the modified-Enter shortcut is affected"));
    assert!(action.contains("Alt/Option+Enter"));
}

#[test]
fn doctor_prefers_ml_kem_and_recognizes_older_post_quantum_ssh() {
    // OpenSSH 9.9+ lists both hybrids; ML-KEM is the one to report.
    let modern = "curve25519-sha256\nsntrup761x25519-sha512\nsntrup761x25519-sha512@openssh.com\nmlkem768x25519-sha256\n";
    assert_eq!(ssh_post_quantum_kex(modern), Some("mlkem768x25519-sha256"));
    // OpenSSH 9.0-9.8 has only Streamlined NTRU Prime, under either name.
    assert_eq!(
        ssh_post_quantum_kex("curve25519-sha256\nsntrup761x25519-sha512@openssh.com\n"),
        Some("sntrup761x25519-sha512@openssh.com")
    );
    assert_eq!(
        ssh_post_quantum_kex("sntrup761x25519-sha512\r\n"),
        Some("sntrup761x25519-sha512")
    );
    // Classical-only lists, an older ssh without `-Q`, and lookalike names
    // must not be reported as post-quantum.
    assert_eq!(
        ssh_post_quantum_kex("curve25519-sha256\necdh-sha2-nistp256\n"),
        None
    );
    assert_eq!(ssh_post_quantum_kex(""), None);
    assert_eq!(ssh_post_quantum_kex("mlkem768x25519-sha256-draft"), None);
}

#[test]
fn doctor_post_quantum_lines_localize_in_every_language() {
    use crate::i18n::cli::{text, Language};
    for code in ["en", "es", "pt", "fr", "de", "id", "zh", "ja", "ko"] {
        let language = Language::from_code(code);
        let available = text(
            "post-quantum key exchange available: {algorithm} (actual use depends on both hosts' SSH settings)",
            language,
        );
        assert!(available.contains("{algorithm}"), "{code}: {available}");
        text(
            "no post-quantum key exchange in this ssh · optional",
            language,
        );
        assert!(text(
            "upgrade OpenSSH to 9.9+ here and on remote hosts for ML-KEM",
            language
        )
        .contains("ML-KEM"));
    }
}

// The docs site's CLI reference (website/…/reference/cli.mdx) carries the
// `luvus help all` text VERBATIM — this guard fails CI if a command changes
// without the docs page being regenerated, so the two can never drift.
// Regenerate with:  luvus help all  →  the page's ```txt block.
#[test]
fn unknown_method_detection_is_method_specific() {
    let response = json!({"error": {
        "code": "invalid_request",
        "message": "unknown method: theme.use"
    }});
    assert!(is_unknown_method(&response, "theme.use"));
    assert!(!is_unknown_method(&response, "theme.reload"));
    assert!(!is_unknown_method(
        &json!({"error": {"message": "theme.use failed"}}),
        "theme.use"
    ));
}

#[test]
fn api_proxy_exit_code_distinguishes_protocol_errors() {
    assert_eq!(api_response_exit_code(r#"{"id":"1","result":{}}"#), 0);
    assert_eq!(
        api_response_exit_code(r#"{"id":"1","error":{"code":"invalid_request","message":"bad"}}"#),
        1
    );
    assert_eq!(api_response_exit_code("not json"), 0);
}

#[test]
fn api_proxy_rejects_mismatched_response_ids() {
    assert!(validate_response_id(
        r#"{"id":"request-1","method":"ping","params":{}}"#,
        r#"{"id":"request-1","result":{}}"#,
    )
    .is_ok());
    assert!(validate_response_id(
        r#"{"id":"request-1","method":"ping","params":{}}"#,
        r#"{"id":"request-2","result":{}}"#,
    )
    .is_err());
}

#[test]
fn docs_cli_reference_matches_help() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("website/src/content/docs/docs/reference/cli.mdx");
    let Ok(page) = std::fs::read_to_string(&path) else {
        return; // published crate / partial checkout — nothing to check
    };
    let block = page
        .split("```txt\n")
        .nth(1)
        .and_then(|rest| rest.split("\n```").next())
        .expect("cli.mdx must contain a ```txt block");
    // DETAILED_USAGE ends with a newline the split consumes; compare trimmed.
    assert_eq!(
        block.trim_end(),
        format!("{DETAILED_USAGE}{HELP_BUG}").trim_end(),
        "website/…/reference/cli.mdx has drifted from `luvus help all` — \
             regenerate the page's txt block from DETAILED_USAGE plus HELP_BUG"
    );
}

#[test]
fn integration_help_tracks_the_native_adapter_registry() {
    let supported = crate::integration::agent_ids()
        .collect::<Vec<_>>()
        .join("|");
    assert!(
        DETAILED_USAGE.contains(&format!("integration install|uninstall <{supported}>")),
        "integration help must preserve registry order and support"
    );
}

#[test]
fn agent_docs_are_published_and_linked_from_help() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let readme = std::fs::read_to_string(root.join("website/public/agent-readme.md"));
    let llms = std::fs::read_to_string(root.join("website/public/llms.txt"));
    let (Ok(readme), Ok(llms)) = (readme, llms) else {
        return; // published crate / partial checkout
    };
    assert!(HELP_BUG.contains("https://luvus.dev/agent-readme.md"));
    assert!(!HELP_BUG.contains("https://luvus.dev/llms.txt"));
    assert!(readme.starts_with("# Luvus README for AI agents\n"));
    assert!(readme.contains("luvus uhp capabilities"));
    assert!(readme.contains("luvus skill enable"));
    assert!(readme.contains("User preferences live in `config.json`, not TOML"));
    assert!(readme.contains("https://luvus.dev/llms.txt as the task router"));
    assert!(llms.starts_with("# Luvus knowledge map for language models\n"));
    assert!(llms.contains("https://luvus.dev/docs/uhp/methods/"));
}

#[test]
fn skill_management_exposes_one_bundled_skill() {
    let _env = crate::persist::test_env("cli-skill-opt-in");
    let context = crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En);
    assert_eq!(skill_cmd(&[], context).unwrap(), 0);
    assert_eq!(skill_cmd(&["status".into()], context).unwrap(), 0);
    assert_eq!(skill_cmd(&["show".into()], context).unwrap(), 0);

    for args in [
        vec!["enable".into(), "codex".into()],
        vec!["disable".into(), "--all".into()],
        vec!["status".into(), "claude".into()],
        vec!["show".into(), "opencode".into()],
        vec!["update".into()],
        vec!["update".into(), "codex".into()],
        vec!["on".into()],
        vec!["install".into()],
    ] {
        assert!(skill_cmd(&args, context).is_err(), "{args:?}");
    }
}

#[test]
fn integration_help_and_docs_name_omp_not_pi() {
    // The OMP extension installs via `install omp`. Plain Pi is a
    // different agent with no hook integration, so neither the help text
    // nor the published CLI reference may advertise `pi` here — and both
    // must list `omp`.
    let lists = |text: &str, agent: &str| {
        text.contains(&format!("|{agent}|")) || text.contains(&format!("|{agent}>"))
    };
    assert!(lists(DETAILED_USAGE, "omp"));
    assert!(!lists(DETAILED_USAGE, "pi"));
    let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("website/src/content/docs/docs/reference/cli.mdx");
    if let Ok(text) = fs::read_to_string(page) {
        assert!(lists(&text, "omp"));
        assert!(!lists(&text, "pi"));
    }
}
