use super::types::{AgentDescriptor, IdentityDescriptor};

pub(super) const DESCRIPTOR: AgentDescriptor = AgentDescriptor {
    id: "command-code",
    aliases: &["commandcode"],
    launch_command: "command-code",
    task_prompt_args: &[],
    automation: None,
    identity: IdentityDescriptor {
        distinct: &["command-code", "commandcode"],
        ambiguous: &[],
        binary_matcher: None,
        interpreter_packages: &["command-code"],
        interpreter_scripts: &["cmd", "cmdc"],
        overlap_priority: 0,
    },
    sessions: None,
    integration: None,
};

/// Whether a lowercased screen line says a turn is running: one space, a frame
/// of the status glyph, and a label Command Code puts there, then whatever the
/// pane is wide enough to show after two spaces. Answer and quoted lines are
/// indented differently. A lost connection replaces the line with a banner.
pub(crate) fn is_busy_line(line: &str) -> bool {
    if line.starts_with("connection issue. retrying (attempt ") {
        return true;
    }
    let mut chars = line.chars();
    if chars.next() != Some(' ') || !chars.next().is_some_and(|c| "·○◇☆✧⌘".contains(c)) {
        return false;
    }
    let Some(label) = chars.as_str().strip_prefix(' ') else {
        return false;
    };
    is_status_label(label.split("  ").next().unwrap_or_default())
}

/// The labels of the 1.93.0 English UI. Text a server or a sign-in error puts
/// there cannot be listed; a wide pane still shows the interrupt hint.
fn is_status_label(label: &str) -> bool {
    const STARTS: &[&str] = &[
        "executing: ",
        "updating ",
        "model set to ",
        "provider set to ",
        "theme set to: ",
        "language set to: ",
        "compact mode set to: ",
        "could not save language: ",
        "failed to ",
        "connection issue. retrying...",
        "connection dropped mid-response.",
    ];
    const ENDS: &[&str] = &[
        "…",
        "...",
        " allowed",
        " denied",
        " authentication successful",
    ];
    const WHOLE: &[&str] = &[
        "answers submitted",
        "permission granted",
        "question cancelled",
        "connecting to the cloud",
        "starting the cloud session",
        "restore failed",
        "insufficient credits",
        "model not available",
        "premium credits exhausted",
        "spend limit reached",
        "usage limit reached",
        "error",
    ];
    STARTS.iter().any(|start| label.starts_with(start))
        || ENDS.iter().any(|end| label.ends_with(end))
        || WHOLE.contains(&label)
}

#[cfg(test)]
mod tests {
    use crate::detect::{
        classify, screen_rows, screen_text_for_detection, screen_uses_non_empty_rows, Detection,
        Manifests,
    };
    use crate::terminal::vt::{alacritty::AlacrittyEngine, VtEngine};
    use crate::ui::theme::State;

    const IDLE_STARTED: &str = include_str!("fixtures/idle_started.txt");
    const WORKING: &str = include_str!("fixtures/working.txt");
    const PERMISSION: &str = include_str!("fixtures/permission.txt");
    const IDLE_AFTER_TURN: &str = include_str!("fixtures/idle_after_turn.txt");
    const PLAN_WARNING: &str = include_str!("fixtures/plan_warning.txt");
    const INSUFFICIENT_CREDITS: &str = include_str!("fixtures/insufficient_credits.txt");

    const WORKING_LINE: &str = " · Investigating…  esc to interrupt • 0s • ↓ 0";
    const WORKED_LINE: &str = "✻ Worked for 1s";
    const SPINNER_ANSWER: &str = "⠶ ok";

    fn running() -> Vec<String> {
        vec!["node /usr/bin/cmd --permission-mode default".to_string()]
    }

    fn detect(screen: &str) -> Detection {
        classify(
            None,
            screen,
            true,
            false,
            "cmd",
            "",
            &running(),
            &Manifests::builtin(),
        )
    }

    fn agent_of(running: &[&str]) -> String {
        let running: Vec<String> = running.iter().map(|line| line.to_string()).collect();
        classify(
            None,
            "",
            false,
            false,
            "x",
            "",
            &running,
            &Manifests::builtin(),
        )
        .agent
    }

    fn without(screen: &str, needle: &str) -> String {
        assert!(screen.contains(needle), "fixture lacks {needle:?}");
        screen
            .lines()
            .filter(|line| !line.contains(needle))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn identity_from_process_names_and_package() {
        for argv in [
            "command-code --yolo",
            "/usr/local/bin/commandcode -t",
            "node /home/u/.nvm/bin/cmd --permission-mode default",
            "bun /opt/bin/cmd",
            "nodejs /usr/bin/cmd",
            "node /usr/bin/cmdc",
            "bun /opt/bin/cmdc",
            "node /usr/lib/node_modules/command-code/dist/index.mjs",
            r"node C:\Users\u\AppData\Roaming\npm\node_modules\command-code\dist\index.mjs",
            "/usr/bin/env node /usr/bin/cmd",
        ] {
            assert_eq!(agent_of(&[argv]), "command-code", "{argv}");
        }
    }

    #[test]
    fn cmd_alone_is_not_command_code() {
        for argv in [
            "cmd",
            "/usr/bin/cmd",
            r"C:\Windows\System32\cmd.exe /c dir",
            "cmd.exe",
            "bash ./cmd",
            "python3 /opt/cmd",
            "node ./cmd.js",
            "node /w/tools/cmd.mjs",
            "node /w/tools/cmd-runner",
            "node /usr/bin/cmdcx",
            "node /usr/bin/cmdc.js",
            "cmdc",
            "/usr/bin/cmdc",
            "node cmd",
            "nodejs cmdc",
            "bun cmd",
            "deno run /usr/bin/cmd",
            "deno /usr/bin/cmd",
            "node /w/node_modules/command-code-extras/index.js",
            "cargo run --example command-code",
        ] {
            assert_eq!(agent_of(&[argv]), "x", "{argv}");
        }
    }

    #[test]
    fn steady_state_process_title_is_identified() {
        for argv in ["command-code", "command-code --permission-mode default"] {
            assert_eq!(agent_of(&[argv]), "command-code", "{argv}");
        }
        assert_eq!(agent_of(&["node /usr/bin/cmd"]), "command-code");
    }

    #[test]
    fn manifest_identity_reaches_the_script_rule() {
        let dir =
            std::env::temp_dir().join(format!("luvus-command-code-mf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let managed = dir.join("managed");
        std::fs::create_dir_all(&managed).unwrap();
        let named = |m: &Manifests, argv: &str| {
            classify(None, "", false, false, "x", "", &[argv.to_string()], m).agent
        };

        std::fs::write(
            managed.join("command-code.toml"),
            "agent = \"command-code\"
[identity]
distinct = [\"command-code-extra\"]
",
        )
        .unwrap();
        std::fs::write(
            dir.join("nimbus.toml"),
            "agent = \"nimbus\"
[identity]
distinct = [\"nimbus-cli\"]
",
        )
        .unwrap();
        let added = Manifests::load(&dir);
        assert_eq!(named(&added, "node /usr/bin/cmd"), "command-code");
        assert_eq!(named(&added, "command-code-extra"), "command-code");
        assert_eq!(named(&added, "nimbus-cli"), "nimbus");
        assert_eq!(named(&added, "node /usr/bin/nimbus"), "x");

        let user = dir.join("command-code.toml");
        std::fs::write(
            &user,
            "agent = \"command-code\"
[identity]
distinct = [\"command-code\"]
replace = true
",
        )
        .unwrap();
        let replaced = Manifests::load(&dir);
        assert_eq!(named(&replaced, "node /usr/bin/cmd"), "x");
        assert_eq!(named(&replaced, "node /usr/bin/cmdc"), "x");
        assert_eq!(named(&replaced, "command-code-extra"), "x");
        assert_eq!(named(&replaced, "command-code"), "command-code");

        std::fs::remove_file(&user).unwrap();
        let reloaded = Manifests::load(&dir);
        assert_eq!(named(&reloaded, "node /usr/bin/cmd"), "command-code");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_args_follow_the_runtime() {
        let manifests = Manifests::builtin();
        for runtime in ["node", "nodejs", "bun"] {
            let running = vec![format!("{runtime} /usr/bin/cmd --yolo -t")];
            assert_eq!(
                manifests.launch_args_for(&running, "command-code"),
                Some(vec!["--yolo".to_string(), "-t".to_string()]),
                "{runtime}"
            );
        }
        let other = vec!["bash /usr/bin/cmd --yolo".to_string()];
        assert_eq!(manifests.launch_args_for(&other, "command-code"), None);
    }

    #[test]
    fn cmd_after_an_interpreter_flag_is_not_command_code() {
        let manifests = Manifests::builtin();
        for command in [
            "node --no-warnings /usr/bin/cmd",
            "node - cmd",
            "node -p 1 cmd",
            "node --eval=1 cmd",
            "node --print=1 cmd",
            "node --import ./cmd ./server.mjs",
            "node --experimental-loader ./cmd ./server.mjs",
        ] {
            let running = vec![command.to_string()];
            assert_eq!(manifests.agent_in_processes(&running), None, "{command}");
            assert_eq!(
                manifests.launch_args_for(&running, "command-code"),
                None,
                "{command}"
            );
        }
    }

    #[test]
    fn screens_above_a_blank_footer_are_still_read() {
        let manifests = Manifests::builtin();
        for (screen, state, priority) in [
            (WORKING, State::Working, 116),
            (PERMISSION, State::Blocked, 310),
            (IDLE_AFTER_TURN, State::Idle, 115),
        ] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut engine = AlacrittyEngine::new(100, 50, tx, 1024 * 1024);
            engine.advance(format!("\x1b[2J\x1b[H{}", screen.replace('\n', "\r\n")).as_bytes());
            assert!(engine.detection_text(14).trim().is_empty());
            let text = screen_text_for_detection(
                &engine,
                screen_rows("command-code", &running(), &manifests),
                screen_uses_non_empty_rows("command-code", &running(), &manifests),
                false,
            );
            let found = detect(&text);
            assert_eq!(found.state, state);
            assert_eq!(found.rule_priority, Some(priority));
        }
    }

    #[test]
    fn cmd_in_title_launch_or_screen_text_is_not_command_code() {
        let manifests = Manifests::builtin();
        for (title, screen, base) in [
            (Some("cmd"), "", "zsh"),
            (None, "", "cmd"),
            (None, "C:\\Users\\u> cmd\n", "cmd.exe"),
            (None, "run cmd to start\n", "zsh"),
        ] {
            let found = classify(title, screen, false, false, base, "", &[], &manifests);
            assert_ne!(found.agent, "command-code", "{title:?} {screen:?} {base:?}");
        }
    }

    #[test]
    fn package_scope_and_name_stay_exact() {
        assert_eq!(
            agent_of(&["node /x/node_modules/command-code/dist/index.mjs"]),
            "command-code"
        );
        assert_eq!(
            agent_of(&["node /x/node_modules/command-codes/dist/index.mjs"]),
            "x"
        );
    }

    #[test]
    fn idle_screens_are_idle_not_flapping() {
        for (name, screen) in [
            ("idle_started", IDLE_STARTED),
            ("insufficient_credits", INSUFFICIENT_CREDITS),
        ] {
            let found = detect(screen);
            assert_eq!(found.agent, "command-code", "{name}");
            assert_eq!(found.state, State::Idle, "{name}");
            assert_eq!(found.state_source, "no_positive_state_evidence", "{name}");
        }
    }

    #[test]
    fn working_screen_is_working() {
        let found = detect(WORKING);
        assert_eq!(found.state, State::Working);
        assert_eq!(found.state_source, "manifest_rule");
        assert_eq!(found.rule_priority, Some(116));
    }

    #[test]
    fn finished_turn_is_idle_not_working() {
        for screen in [IDLE_AFTER_TURN, PLAN_WARNING] {
            let found = detect(screen);
            assert_eq!(found.state, State::Idle);
            assert_eq!(found.rule_priority, Some(115));
            assert_eq!(found.rule_region, Some("screen"));
        }
    }

    #[test]
    fn finished_turn_stays_idle_without_the_worked_line_or_an_empty_input() {
        let typed = IDLE_AFTER_TURN.replace("Ask your question...", "now add a test");
        let short_or_resumed = without(IDLE_AFTER_TURN, WORKED_LINE);
        let both = without(&typed, WORKED_LINE);
        let tool_ending = without(IDLE_AFTER_TURN, SPINNER_ANSWER);
        for screen in [typed, short_or_resumed, both, tool_ending] {
            let found = detect(&screen);
            assert_eq!(found.state, State::Idle, "{screen}");
            assert_eq!(found.rule_priority, Some(115), "{screen}");
        }
    }

    // Built from the status component in the 1.93.0 package, not captured.
    fn narrow_screen(cols: usize, answer: &str, status: &str) -> String {
        let rule = "─".repeat(cols);
        format!("❯ add a test\n\n{answer}\n\n{status}\n{rule}\n❯ Ask your question...\n{rule}\n  ? for shortcuts")
    }

    fn read_at(cols: u16, screen: &str) -> Detection {
        let manifests = Manifests::builtin();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = AlacrittyEngine::new(cols, 40, tx, 1024 * 1024);
        engine.advance(format!("\x1b[2J\x1b[H{}", screen.replace('\n', "\r\n")).as_bytes());
        let text = screen_text_for_detection(
            &engine,
            screen_rows("command-code", &running(), &manifests),
            screen_uses_non_empty_rows("command-code", &running(), &manifests),
            false,
        );
        detect(&text)
    }

    #[test]
    fn narrow_status_line_is_working() {
        let medium = [
            " · Investigating…  12",
            " ○ Pondering…  1.2k",
            " ◇ Compacting conversation...  0",
            " ☆ Executing: sleep 30  0",
        ];
        let narrow = [
            " ✧ Investigating…",
            " ⌘ Connecting to the cloud…",
            " ☆ Executing: sleep 30",
        ];
        let layouts = [
            (71, &medium[..]),
            (42, &medium[..]),
            (41, &narrow[..]),
            (30, &narrow[..]),
        ];
        for (cols, statuses) in layouts {
            for status in statuses {
                for answer in ["", SPINNER_ANSWER] {
                    let found = read_at(cols, &narrow_screen(cols.into(), answer, status));
                    assert_eq!(found.state, State::Working, "{cols} {status:?} {answer:?}");
                    assert_eq!(found.rule_priority, Some(116), "{cols} {status:?}");
                }
            }
        }
    }

    #[test]
    fn every_status_label_is_working_in_a_narrow_pane() {
        for label in [
            "Shell command allowed",
            "File operation allowed",
            "Process termination allowed",
            "Tool call allowed",
            "Shell command denied",
            "Permission denied",
            "Permission granted",
            "Answers submitted",
            "Question cancelled",
            "Connection issue. Retrying... (attempt 2)",
            "Connection dropped mid-response. Retrying... (1/3)",
            "Updating 1.93.0 → 1.94.0",
            "Model set to Claude Sonnet",
            "Provider set to Anthropic",
            "Anthropic authentication successful",
            "Theme set to: Dark",
            "Language set to: English",
            "Compact mode set to: Auto",
            "Could not save language: EACCES",
            "Failed to set model",
            "Connecting to the cloud",
            "Starting the cloud session",
            "Restore failed",
            "Insufficient credits",
            "Model not available",
            "Premium credits exhausted",
            "Spend limit reached",
            "Usage limit reached",
            "Error",
        ] {
            for (cols, tokens) in [(60, "  12"), (41, "")] {
                let status = format!(" ☆ {label}{tokens}");
                let found = read_at(cols, &narrow_screen(cols.into(), SPINNER_ANSWER, &status));
                assert_eq!(found.state, State::Working, "{cols} {label:?}");
                assert_eq!(found.rule_priority, Some(116), "{cols} {label:?}");
            }
        }
    }

    #[test]
    fn unlisted_label_with_the_interrupt_hint_is_working() {
        let status = " ☆ Cloning repository  esc to interrupt • 3s • ↓ 12";
        let found = read_at(100, &narrow_screen(100, SPINNER_ANSWER, status));
        assert_eq!(found.state, State::Working);
        assert_ne!(found.rule_priority, Some(115));
    }

    #[test]
    fn lost_connection_banner_is_working() {
        let banner = "Connection Issue. Retrying (attempt 2)...";
        let found = read_at(60, &narrow_screen(60, SPINNER_ANSWER, banner));
        assert_eq!(found.state, State::Working);
        assert_eq!(found.rule_priority, Some(116));
    }

    #[test]
    fn lines_that_only_resemble_the_status_line_are_idle() {
        for line in [
            "⠶ ☆ Investigating…",
            "  ☆ Investigating…",
            "> ☆ Investigating…",
            "❯ ☆ Investigating…",
            "☆ Investigating…",
            " ☆ Investigating",
            " ☆ Investigating… is what it prints",
            " ✻ Worked for 1s…",
            "  Connection Issue. Retrying (attempt 2)...",
        ] {
            let found = read_at(60, &narrow_screen(60, SPINNER_ANSWER, line));
            assert_eq!(found.state, State::Idle, "{line:?}");
        }
    }

    #[test]
    fn next_turn_is_working_while_the_old_worked_line_is_visible() {
        let screen = IDLE_AFTER_TURN.replace(
            "────────────────────────────────────────────────────────────────────────────────\n❯ Ask",
            &format!("{WORKING_LINE}\n────────────────────────────────────────────────────────────────────────────────\n❯ Ask"),
        );
        assert!(screen.contains(WORKED_LINE) && screen.contains("esc to interrupt"));
        let found = detect(&screen);
        assert_eq!(found.state, State::Working);
        assert_eq!(found.rule_priority, Some(116));
    }

    #[test]
    fn permission_prompt_is_blocked_by_its_own_rule() {
        let found = detect(PERMISSION);
        assert_eq!(found.state, State::Blocked);
        assert_eq!(found.rule_priority, Some(310));
        assert_eq!(found.rule_region, Some("screen"));
    }

    #[test]
    fn permission_rule_needs_both_footer_parts() {
        for needle in ["to bypass all permissions", "enter select"] {
            let screen = PERMISSION.replace(needle, "x");
            let found = detect(&screen);
            assert_ne!(found.rule_priority, Some(310), "{needle}");
        }
    }

    #[test]
    fn permission_rule_holds_when_the_selection_moves() {
        let screen = PERMISSION
            .replace("❯ 1. Yes", "  1. Yes")
            .replace("  2. Yes, allow", "❯ 2. Yes, allow");
        let found = detect(&screen);
        assert_eq!(found.state, State::Blocked);
        assert_eq!(found.rule_priority, Some(310));
    }

    #[test]
    fn quoted_permission_footer_above_an_idle_input_is_not_blocked() {
        let footer =
            "↑/↓ navigate · enter select · Run cmd --yolo to bypass all permissions (Docs ↗)";
        let screen = IDLE_STARTED.replace(
            "# /var/tmp/cmdcap/work/w1",
            &format!("# /var/tmp/cmdcap/work/w1\n{footer}"),
        );
        let found = detect(&screen);
        assert_ne!(found.rule_priority, Some(310));
        assert_eq!(found.state, State::Idle);
    }

    #[test]
    fn permission_hint_in_the_transcript_alone_is_not_blocked() {
        let screen = IDLE_STARTED.replace(
            "# /var/tmp/cmdcap/work/w1",
            "# /var/tmp/cmdcap/work/w1\nRun cmd --yolo to bypass all permissions",
        );
        let found = detect(&screen);
        assert_eq!(found.state, State::Idle);
    }

    #[test]
    fn rules_do_not_apply_to_other_agents() {
        let manifests = Manifests::builtin();
        let other = classify(
            None,
            IDLE_AFTER_TURN,
            false,
            false,
            "claude",
            "",
            &["claude".to_string()],
            &manifests,
        );
        assert_ne!(other.rule_priority, Some(115));
    }

    #[test]
    fn registry_entry_is_unique_and_resolves() {
        let found = crate::agent::registry::find("commandcode").expect("alias");
        assert_eq!(found.id, "command-code");
        assert!(crate::agent::registry::find("cmd").is_none());
    }
}
