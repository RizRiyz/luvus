#[cfg(unix)]
use super::launch::prepare_foreground;
use super::launch::{foreground_resume_in, hex_bytes, private_nonce_path};
use super::posix::posix_launcher;
#[cfg(unix)]
use super::posix::shell_quote;
use super::powershell::powershell_command;
use super::protocol::{encode_base64, mac_matches};
use super::*;
use sha2::{Digest, Sha256};

const TOKEN: &str = "dummy-token-replace-me";
const TIME: u64 = 1_795_543_200;
const NVIM: &str = "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b";
#[cfg(unix)]
const LAZYGIT: &str = "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1";
const WRAPPED: &str = "pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65";
const CLEAR: &str = "pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";

fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn observed_dir() -> PathBuf {
    std::env::temp_dir()
}

fn feed(body: &str, now: u64) -> ProgramResume {
    let cwd = observed_dir();
    let mut state = ProgramResume::restore(None);
    state.token = ResumeToken::from_known(TOKEN);
    state.feed_with_depth(
        &frame(body),
        at(now),
        move |_| {
            Some(ProcessIdentity {
                start: "start".into(),
                user: "unix:1000".into(),
                cwd: Some(cwd.clone()),
                direct: false,
            })
        },
        |_, _| Some(1),
    );
    state
}

fn frame(body: &str) -> Vec<u8> {
    [OPEN, body.as_bytes(), b"\x1b\\"].concat()
}

#[test]
fn published_reports_select_the_program() {
    let nvim = feed(NVIM, TIME);
    assert_eq!(nvim.command().unwrap().program_name(), "nvim");
    assert_eq!(nvim.command().unwrap().argv()[1], "-S");
    assert!(nvim.command().unwrap().reported_cwd().is_none());
    assert_eq!(
        nvim.command().unwrap().owner_cwd(),
        Some(observed_dir().as_path())
    );

    #[cfg(unix)]
    {
        let lazygit = feed(LAZYGIT, TIME);
        assert_eq!(lazygit.command().unwrap().program_name(), "lazygit");
        assert_eq!(
            lazygit.command().unwrap().reported_cwd(),
            Some(Path::new("/home/user/src/project"))
        );
    }

    let wrapped = feed(WRAPPED, TIME);
    assert_eq!(
        wrapped.command().unwrap().argv(),
        &[
            "resume-wrap".to_string(),
            "ssh".to_string(),
            "devbox".to_string()
        ]
    );
    let mut cleared = feed(NVIM, TIME);
    cleared.feed_with_depth(&frame(CLEAR), at(TIME), |_| identity(1), |_, _| Some(1));
    assert!(cleared.command().is_none());
    let mut refused = feed(NVIM, TIME);
    refused.feed_with_depth(&frame(CLEAR), at(TIME), |_| None, |_, _| Some(1));
    assert_eq!(refused.command().unwrap().program_name(), "nvim");
}

#[test]
fn skew_bad_mac_and_malformed_input_do_not_replace_a_record() {
    let mut state = feed(NVIM, TIME);
    let kept = state.command().unwrap().clone();
    let mut forged = NVIM.to_string();
    forged.replace_range(forged.len() - 1.., "0");
    for (body, now) in [
        (forged.as_str(), TIME),
        (CLEAR, TIME + 61),
        (CLEAR, TIME - 61),
        (NVIM, TIME - 1),
    ] {
        state.feed_with_depth(&frame(body), at(now), |_| None, |_, _| Some(1));
        assert_eq!(state.command(), Some(&kept));
    }
    let mut within_skew = feed(NVIM, TIME);
    within_skew.feed_with_depth(
        &frame(CLEAR),
        at(TIME + 60),
        |_| identity(1),
        |_, _| Some(1),
    );
    assert!(within_skew.command().is_none());
    let mut early = ProgramResume::restore(None);
    early.token = ResumeToken::from_known(TOKEN);
    early.feed_with_depth(&frame(NVIM), at(TIME - 60), |_| identity(1), |_, _| Some(1));
    assert_eq!(early.command().unwrap().program_name(), "nvim");
}

#[test]
fn malformed_report_keeps_the_time_gate() {
    let mut state = feed(NVIM, TIME);
    let duplicate = format!("pid=74877:time={}:argv=bnZpbQ==:argv=bnZpbQ==", TIME + 1);
    let body = format!("{duplicate}:mac={}", mac_for_test(&duplicate));
    state.feed_with_depth(&frame(&body), at(TIME + 1), |_| identity(1), |_, _| Some(1));
    assert!(state.command().is_none());
    state.feed_with_depth(&frame(NVIM), at(TIME + 1), |_| identity(1), |_, _| Some(1));
    assert!(
        state.command().is_none(),
        "an older report must not pass the tombstone"
    );
}

fn mac_for_test(body: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(TOKEN.as_bytes());
    hex_bytes(&hasher.finalize())
}

#[test]
fn secrets_do_not_appear_in_debug_output() {
    let state = feed(NVIM, TIME);
    let rendered = format!("{state:?}");
    assert!(!rendered.contains(TOKEN));
    assert!(!rendered.contains("8f2c1d.vim"));
    assert!(rendered.contains("nvim"));
    let private = state.command().unwrap().to_private();
    let private_debug = format!("{private:?}");
    assert!(!private_debug.contains("8f2c1d.vim"));
    let uppercase = vec![b'A'; 64];
    assert!(!mac_matches(b"pid=1:time=2", TOKEN, &uppercase));
}

#[test]
fn ancestor_beats_a_deeper_report() {
    let mut state = ProgramResume::restore(None);
    state.token = ResumeToken::from_known(TOKEN);
    state.feed_with_depth(&frame(WRAPPED), at(TIME), |_| identity(3), |_, _| Some(4));
    state.feed_with_depth(&frame(NVIM), at(TIME), |_| identity(1), |_, _| Some(1));
    assert_eq!(state.command().unwrap().program_name(), "nvim");
}

fn identity(depth: u16) -> Option<ProcessIdentity> {
    let _ = depth;
    Some(ProcessIdentity {
        start: "start".into(),
        user: "unix:1000".into(),
        cwd: None,
        direct: false,
    })
}

#[test]
fn tokens_are_unique_url_safe_and_bounded() {
    let first = ResumeToken::generate();
    let second = ResumeToken::generate();
    assert_ne!(first.as_str(), second.as_str());
    assert!(is_token(first.as_str()));
}

#[test]
fn malformed_report_without_identity_does_not_move_the_record() {
    let mut state = feed(NVIM, TIME);
    let duplicate = format!("pid=74877:time={}:argv=bnZpbQ==:argv=bnZpbQ==", TIME + 1);
    let body = format!("{duplicate}:mac={}", mac_for_test(&duplicate));
    state.feed_with_depth(&frame(&body), at(TIME + 1), |_| None, |_, _| Some(1));
    assert_eq!(state.command().unwrap().program_name(), "nvim");
}

#[test]
fn tombstones_cover_a_future_stamp_for_two_skew_intervals() {
    let mut state = ProgramResume::restore(None);
    state.token = ResumeToken::from_known(TOKEN);
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let stamp = now_unix + CLOCK_SKEW;
    let body = format!("pid=9:time={stamp}:clear=1");
    let body = format!("{body}:mac={}", mac_for_test(&body));
    state.feed_with_depth(&frame(&body), at(now_unix), |_| identity(1), |_, _| Some(1));
    assert!(state.command().is_none());
    let hold = Duration::from_secs(CLOCK_SKEW * 2);
    assert!(
        !state.tick(std::time::Instant::now() + hold - Duration::from_secs(2)),
        "a +60s stamp is still inside the acceptance window"
    );
    assert!(state.tick(std::time::Instant::now() + hold + Duration::from_secs(2)));
}

#[test]
fn restore_pending_keeps_a_newer_same_second_clear() {
    let mut state = ProgramResume::restore(None);
    state.token = ResumeToken::from_known(TOKEN);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let clear = format!("pid=9:time={now}:clear=1");
    let clear = format!("{clear}:mac={}", mac_for_test(&clear));
    state.ingest_at(&frame(&clear), now);
    let older = Report {
        pid: 9,
        time: now,
        action: Some(ReportAction::Command {
            argv: vec!["nvim".into()],
            cwd: None,
        }),
    };
    state.restore_pending(vec![older]);
    let pending = state.take_pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].action, Some(ReportAction::Clear));
}

#[test]
fn pending_reports_keep_the_newest_action_inside_the_bound() {
    let mut state = ProgramResume::restore(None);
    state.token = ResumeToken::from_known(TOKEN);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let older = format!("pid=9:time={}:argv=bnZpbQ==", now - 1);
    let older = format!("{older}:mac={}", mac_for_test(&older));
    state.ingest_at(&frame(&older), now);
    let clear = format!("pid=9:time={now}:clear=1");
    let clear = format!("{clear}:mac={}", mac_for_test(&clear));
    state.ingest_at(&frame(&clear), now);
    let coalesced = state.take_pending();
    assert_eq!(coalesced.len(), 1);
    assert_eq!(coalesced[0].action, Some(ReportAction::Clear));
    state.restore_pending(coalesced);
    for index in 1..=80 {
        let body = format!("pid={}:time={now}:argv=bnZpbQ==", 100 + index);
        let body = format!("{body}:mac={}", mac_for_test(&body));
        state.ingest_at(&frame(&body), now);
    }
    let pending = state.take_pending();
    assert!(pending.len() <= MAX_PENDING_REPORTS);
    assert!(pending.iter().map(report_bytes).sum::<usize>() <= MAX_PENDING_BYTES);
    if let Some(report) = pending.iter().find(|report| report.pid == 9) {
        assert_eq!(report.action, Some(ReportAction::Clear));
    }
    assert!(
        pending.iter().any(|report| report.pid == 180),
        "the newest report survives the bound"
    );
}

#[test]
fn explicit_cwd_must_exist_and_shell_resume_keeps_literal_argv() {
    let present = std::env::temp_dir().join(format!(
        "luvus-resume-cwd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir(&present).unwrap();
    let missing = present.join("missing");
    let record = |cwd: PathBuf, user: &str, direct: bool| PrivateResume {
        argv: vec!["nvim".into(), "secret arg".into()],
        reported_cwd: Some(cwd),
        owner_cwd: None,
        owner: 7,
        start: "start".into(),
        user: user.to_string(),
        reported_at: TIME,
        direct,
        depth: 1,
    };
    assert!(launch_plan(&record(missing.clone(), "unix:1", false), &present).is_none());
    assert!(
        launch_plan(&record(present.clone(), "unix:0", false), &present).is_none(),
        "an elevated or foreign marker fails closed"
    );
    if let Some(user) = current_user_marker() {
        match launch_plan(&record(present.clone(), &user, false), &present)
            .unwrap()
            .mode
        {
            ResumeLaunchMode::Shell(argv) => {
                assert_eq!(argv, vec!["nvim".to_string(), "secret arg".to_string()])
            }
            ResumeLaunchMode::Direct(_) => panic!("a nested program is a foreground job"),
        }
        match launch_plan(&record(present.clone(), &user, true), &present)
            .unwrap()
            .mode
        {
            ResumeLaunchMode::Direct(argv) => assert_eq!(argv[0], "nvim"),
            ResumeLaunchMode::Shell(_) => panic!("a root program launches directly"),
        }
        let other = present.join("other");
        std::fs::create_dir(&other).unwrap();
        for direct in [false, true] {
            let mut explicit = record(other.clone(), &user, direct);
            explicit.owner_cwd = Some(present.clone());
            let plan = launch_plan(&explicit, &present).unwrap();
            assert_eq!(
                plan.cwd, other,
                "explicit cwd wins for direct={direct} even when owner and pane exist"
            );
        }
        let mut omitted = record(present.clone(), &user, false);
        omitted.reported_cwd = None;
        omitted.owner_cwd = Some(present.clone());
        let plan = launch_plan(&omitted, &missing).unwrap();
        assert_eq!(plan.cwd, present);
        omitted.owner_cwd = Some(missing.clone());
        let plan = launch_plan(&omitted, &present).unwrap();
        assert_eq!(
            plan.cwd, present,
            "pane cwd is used when the owner dir is gone"
        );
        omitted.owner_cwd = None;
        assert!(
            launch_plan(&omitted, &missing).is_none(),
            "an omitted cwd still needs some existing directory"
        );
    } else {
        assert!(
            launch_plan(&record(present.clone(), "unix:1", true), &present).is_none(),
            "root cannot launch a stored hint"
        );
    }
    let _ = std::fs::remove_dir_all(&present);
}

#[test]
fn foreground_launcher_quotes_its_path_and_omits_argv() {
    let argv_file = PathBuf::from("/tmp/resume dir/argv");
    let script_file = PathBuf::from("/tmp/resume dir/job.sh");
    let live_file = PathBuf::from("/tmp/resume dir/job.live");
    let cwd = PathBuf::from("/tmp/resume dir/work");
    let script = posix_launcher(&argv_file, &script_file, &live_file, &cwd, 3, None);
    assert!(script.contains("'/tmp/resume dir/argv'"));
    assert!(script.contains("'/tmp/resume dir/job.sh'"));
    assert!(script.contains("'/tmp/resume dir/job.live'"));
    assert!(script.contains("'/tmp/resume dir/work'"));
    assert!(script.contains("trap 'rm -f '\\''/tmp/resume dir/job.live'\\''' EXIT"));
    let open = script.find("exec 9<").expect("argv fd");
    let cd = script.find("cd -P '/tmp/resume dir/work'").expect("cwd");
    let unlink = script[open..]
        .find("rm -f '/tmp/resume dir/argv'")
        .expect("unlink")
        + open;
    let close = script.find("exec 9<&-").expect("argv fd is closed");
    let count = script.find("[ \"$#\" -eq 3 ]").expect("argument count");
    let launch = script.find("/bin/sh -c ").expect("helper");
    assert!(cd < open && open < unlink && unlink < close);
    assert!(close < count && count < launch);
    assert!(script.contains("trap : INT QUIT"));
    assert!(!script.contains("secret arg"));
    let powershell = powershell_command(&argv_file, &live_file, &cwd, None);
    let located = powershell.find("Set-Location -LiteralPath").unwrap();
    assert!(powershell.contains("'/tmp/resume dir/work'"));
    let read = powershell.find("ReadAllBytes").unwrap();
    let remove = powershell
        .find("[System.IO.File]::Delete($argvFile)")
        .unwrap();
    let start = powershell.find("Process]::Start").unwrap();
    assert!(read < remove && remove < located && located < start);
    assert!(powershell.contains("ArgumentList"));
    assert!(powershell.contains("Quote-Win32Arg"));
    assert!(powershell.contains("Test-SafeBatchArg"));
    assert!(powershell.contains("Quote-BatchArg"));
    assert!(powershell.contains("/d /s /c "));
    assert!(!powershell.contains("-File"));
    assert!(!powershell.contains("secret arg"));
    assert!(powershell.contains("'/tmp/resume dir/argv'"));
    assert!(powershell.contains("'/tmp/resume dir/job.live'"));
}

#[cfg(unix)]
#[test]
fn foreground_launcher_cd_p_resolves_symlink_parent() {
    let base = std::env::temp_dir().join(format!(
        "luvus-resume-cd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let a = base.join("A");
    let b = base.join("B");
    let child = b.join("child");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    std::os::unix::fs::symlink(&child, a.join("link")).unwrap();
    let logical = a.join("link").join("..");
    let quoted = shell_quote(&logical.display().to_string());
    let script = posix_launcher(
        &base.join("argv"),
        &base.join("job.sh"),
        &base.join("job.live"),
        &logical,
        1,
        None,
    );
    assert!(
        script.contains(&format!("cd -P {quoted}")),
        "launcher must use physical cd: {script}"
    );
    let physical = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("cd -P {quoted} && pwd -P"))
        .output()
        .expect("cd -P");
    let logical_pwd = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("cd {quoted} && pwd -L"))
        .output()
        .expect("logical cd");
    assert!(physical.status.success(), "cd -P failed");
    assert!(logical_pwd.status.success(), "logical cd failed");
    let physical = String::from_utf8_lossy(&physical.stdout);
    let logical_pwd = String::from_utf8_lossy(&logical_pwd.stdout);
    let physical = PathBuf::from(physical.trim());
    let logical_pwd = PathBuf::from(logical_pwd.trim());
    assert_eq!(physical, b.canonicalize().unwrap());
    assert_ne!(
        physical, logical_pwd,
        "logical cd must stay on the symlink parent"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn powershell_launch_argv_is_noexit_command_without_the_secret() {
    let dir = std::env::temp_dir().join(format!(
        "luvus-resume-ps-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let prepared = foreground_resume_in(
        &dir,
        "powershell",
        &["nvim".into(), "secret arg".into(), String::new()],
        &dir,
    )
    .expect("powershell can stage an argv file");
    assert_eq!(
        &prepared.argv[..3],
        [
            "powershell".to_string(),
            "-NoExit".to_string(),
            "-Command".to_string()
        ]
    );
    assert!(!prepared.argv.iter().any(|arg| arg == "-File"));
    let command = &prepared.argv[3];
    assert!(!command.contains("secret arg"));
    assert!(!command.contains("-File"));
    assert!(command.contains("ArgumentList.Add"));
    assert!(command.contains("WildcardPattern]::Escape($command)"));
    assert!(command.contains("IsPathRooted($resolved.Path)"));
    let remove = command.find("[System.IO.File]::Delete($argvFile)").unwrap();
    let start = command.find("Process]::Start").unwrap();
    assert!(
        remove < start,
        "the argv file is deleted before the child starts"
    );
    assert_eq!(quote_win32_argument(""), "\"\"");
    assert_eq!(quote_win32_argument("plain"), "plain");
    assert_eq!(quote_win32_argument("has space"), "\"has space\"");
    assert_eq!(quote_win32_argument("say \"hi\""), "\"say \\\"hi\\\"\"");
    assert_eq!(quote_win32_argument("end\\"), "end\\");
    assert_eq!(quote_win32_argument("a\\b c"), "\"a\\b c\"");
    remove_resume_paths(&prepared.cleanup);
    let _ = std::fs::remove_dir(&dir);
}

fn quote_win32_argument(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let chars: Vec<char> = arg.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        let mut slashes = 0;
        while index < chars.len() && chars[index] == '\\' {
            slashes += 1;
            index += 1;
        }
        if index >= chars.len() {
            out.push_str(&"\\".repeat(slashes * 2));
            break;
        } else if chars[index] == '"' {
            out.push_str(&"\\".repeat(slashes * 2 + 1));
            out.push('"');
            index += 1;
        } else {
            out.push_str(&"\\".repeat(slashes));
            out.push(chars[index]);
            index += 1;
        }
    }
    out.push('"');
    out
}

#[test]
fn platform_absolute_cwd_round_trips() {
    let cwd = observed_dir();
    let encoded = encode_base64(cwd.display().to_string().as_bytes());
    let body = format!("pid=11:time={TIME}:argv=bGF6eWdpdA==:cwd={encoded}");
    let body = format!("{body}:mac={}", mac_for_test(&body));
    let state = feed(&body, TIME);
    assert_eq!(state.command().unwrap().program_name(), "lazygit");
    assert_eq!(state.command().unwrap().reported_cwd(), Some(cwd.as_path()));
}

#[test]
fn a_delayed_report_cannot_pass_the_acceptance_window() {
    let mut state = ProgramResume::restore(None);
    let report = Report {
        pid: 9,
        time: TIME,
        action: Some(ReportAction::Command {
            argv: vec!["nvim".into()],
            cwd: None,
        }),
    };
    let process = Some(ProcessIdentity {
        start: "start".into(),
        user: "user".into(),
        cwd: None,
        direct: true,
    });
    assert!(!state.apply_observed_at(report, process, Some(0), TIME + CLOCK_SKEW + 1,));
    assert!(state.command().is_none());
}

#[test]
fn restored_direct_owner_follows_the_new_root_and_fallback_clears_it() {
    let record = PrivateResume {
        argv: vec!["nvim".into(), "secret".into()],
        reported_cwd: Some(observed_dir()),
        owner_cwd: Some(observed_dir()),
        owner: 4,
        start: "old".into(),
        user: "user".into(),
        reported_at: TIME,
        direct: true,
        depth: 0,
    };
    let mut state = ProgramResume::restore(Some(record.clone()));
    state.adopt_spawned_root(50, "new-start", false);
    let saved = state.command().unwrap().to_private();
    assert_eq!(saved.owner, 50);
    assert_eq!(saved.start, "new-start");
    assert!(saved.direct);
    assert!(state.live_owners().iter().any(|(pid, _)| *pid == 50));
    assert!(state.foreground_watch().is_none());
    let now = std::time::Instant::now();
    assert!(!state.note_owner(4, "old", false, now));
    // A scan of an earlier process that reused pid 50 must not expire it.
    assert!(!state.note_owner(50, "earlier-start", false, now));
    assert!(state.command().unwrap().to_private().owner == 50);
    assert!(state.note_owner(50, "new-start", false, now));
    assert!(!state.tick(now + Duration::from_secs(1)));
    assert!(state.command().is_some());
    assert!(state.tick(now + EXIT_GRACE + Duration::from_secs(1)));
    assert!(state.command().is_none());

    let mut cleared = ProgramResume::restore(Some(record));
    cleared.adopt_spawned_root(50, "new-start", true);
    assert!(cleared.command().is_none());
}

#[test]
fn restored_foreground_grace_starts_only_after_the_job_is_gone() {
    let record = PrivateResume {
        argv: vec!["nvim".into()],
        reported_cwd: None,
        owner_cwd: Some(observed_dir()),
        owner: 4,
        start: "old".into(),
        user: "user".into(),
        reported_at: TIME,
        direct: false,
        depth: 1,
    };
    let mut state = ProgramResume::restore(Some(record));
    let marker = observed_dir().join("resume-foreground-marker.live");
    state.track_foreground_marker(marker.clone());
    state.adopt_spawned_root(50, "shell-start", false);
    assert!(state.live_owners().is_empty());
    assert_eq!(
        state.foreground_watch(),
        Some((50, "shell-start".to_string(), marker))
    );
    assert_eq!(state.command().unwrap().program_name(), "nvim");
    let now = std::time::Instant::now();
    assert!(!state.note_foreground(true, now));
    assert!(
        !state.note_foreground(false, now),
        "one missed observation does not start the exit grace"
    );
    assert!(!state.tick(now + EXIT_GRACE + Duration::from_secs(1)));
    assert!(
        state.command().is_some(),
        "a single miss cannot drop the hint even after the grace window"
    );
    assert!(state.note_foreground(false, now + EXIT_GRACE));
    assert!(!state.tick(now + EXIT_GRACE + Duration::from_secs(1)));
    assert!(state.command().is_some(), "the grace keeps the hint");
    assert!(state.note_foreground(true, now + EXIT_GRACE + Duration::from_secs(1)));
    assert!(!state.tick(now + EXIT_GRACE + EXIT_GRACE + Duration::from_secs(2)));
    assert!(
        state.command().is_some(),
        "a later alive observation cancels the grace and the miss count"
    );
    assert!(!state.note_foreground(false, now + EXIT_GRACE + EXIT_GRACE));
    assert!(state.note_foreground(false, now + EXIT_GRACE + EXIT_GRACE));
    assert!(state.tick(now + EXIT_GRACE + EXIT_GRACE + EXIT_GRACE + Duration::from_secs(2)));
    assert!(state.command().is_none());
    assert!(state.foreground_watch().is_none());
}

#[test]
fn startup_removes_orphaned_resume_staging_files() {
    let dir = std::env::temp_dir().join(format!(
        "luvus-resume-orphan-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let orphan = private_nonce_path(&dir, "argv").unwrap();
    let keep = dir.join("resume-abcd.argv");
    let half_written = dir.join(format!("session-{}.tmp", "0a".repeat(16)));
    let unrelated = dir.join("session-notes.tmp");
    std::fs::write(&half_written, b"secret").unwrap();
    std::fs::write(&unrelated, b"keep").unwrap();
    std::fs::write(&orphan, b"secret").unwrap();
    std::fs::write(&keep, b"{}").unwrap();
    remove_staged_resume_files(&dir);
    assert!(!orphan.exists());
    assert!(!half_written.exists());
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
    assert_eq!(std::fs::read(&keep).unwrap(), b"{}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fallback_keeps_pending_reports_and_an_applied_successor() {
    let record = PrivateResume {
        argv: vec!["nvim".into(), "secret".into()],
        reported_cwd: Some(observed_dir()),
        owner_cwd: Some(observed_dir()),
        owner: 4,
        start: "old".into(),
        user: "user".into(),
        reported_at: TIME,
        direct: true,
        depth: 0,
    };
    let mut frozen = ProgramResume::restore(Some(record.clone()));
    frozen.token = ResumeToken::from_known(TOKEN);
    let body = format!("pid=9:time={TIME}:argv=bnZpbQ==");
    let body = format!("{body}:mac={}", mac_for_test(&body));
    frozen.ingest_at(&frame(&body), TIME);
    let epoch = frozen.epoch();
    assert!(frozen.discard_failed_restore().is_empty());
    assert!(
        frozen.command().is_none(),
        "the failed restore hint is gone"
    );
    assert_eq!(frozen.epoch(), epoch, "in-flight observations stay valid");
    assert_eq!(frozen.take_pending().len(), 1);

    let mut replaced = ProgramResume::restore(Some(record));
    replaced.token = ResumeToken::from_known(TOKEN);
    let report = Report {
        pid: 12,
        time: TIME,
        action: Some(ReportAction::Command {
            argv: vec!["lazygit".into()],
            cwd: None,
        }),
    };
    assert!(replaced.apply_observed_at(
        report,
        Some(ProcessIdentity {
            start: "new".into(),
            user: "user".into(),
            cwd: Some(observed_dir()),
            direct: false,
        }),
        Some(1),
        TIME,
    ));
    replaced.ingest_at(&frame(&body), TIME);
    let epoch = replaced.epoch();
    assert!(replaced.discard_failed_restore().is_empty());
    assert_eq!(replaced.command().unwrap().program_name(), "lazygit");
    assert_eq!(replaced.epoch(), epoch);
    assert_eq!(replaced.take_pending().len(), 1);
}

#[test]
fn clear_reports_drops_a_partial_osc_frame() {
    let mut state = ProgramResume::new();
    state.token = ResumeToken::from_known(TOKEN);
    let body = format!("pid=9:time={TIME}:argv=bnZpbQ==");
    let body = format!("{body}:mac={}", mac_for_test(&body));
    let bytes = frame(&body);
    state.ingest_at(&bytes[..bytes.len() - 2], TIME);
    assert!(state.take_pending().is_empty());
    let _ = state.clear_reports();
    state.ingest_at(b"\x1b\\", TIME);
    assert!(
        state.take_pending().is_empty(),
        "a BEL after disable must not finish the old body"
    );
    state.ingest_at(&bytes, TIME);
    assert_eq!(state.take_pending().len(), 1);
}

#[test]
fn hiding_restored_arguments_outlives_the_saved_hint() {
    let private = feed(NVIM, TIME).command().unwrap().to_private();
    let mut state = ProgramResume::restore(Some(private));
    assert!(state.hide_process_arguments());
    state.clear_reports();
    assert!(state.hide_process_arguments());
    state.discard_failed_restore();
    assert!(!state.hide_process_arguments());
}

#[test]
fn foreground_marker_reads_are_bounded_and_do_not_follow_links() {
    let dir = std::env::temp_dir().join(format!(
        "luvus-resume-marker-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let marker = dir.join("job.live");
    crate::platform::create_private_file(&marker).unwrap();
    assert!(matches!(
        read_foreground_marker(&marker),
        ForegroundMarker::Startup
    ));
    std::fs::write(&marker, b"42\n").unwrap();
    assert!(matches!(
        read_foreground_marker(&marker),
        ForegroundMarker::Pid(42)
    ));
    std::fs::write(&marker, vec![b'1'; 80]).unwrap();
    assert!(matches!(
        read_foreground_marker(&marker),
        ForegroundMarker::Unknown
    ));
    assert!(matches!(
        read_foreground_marker(&dir.join("missing.live")),
        ForegroundMarker::Missing
    ));
    let nested = dir.join("nested");
    std::fs::create_dir(&nested).unwrap();
    assert!(matches!(
        read_foreground_marker(&nested),
        ForegroundMarker::Unknown
    ));
    #[cfg(unix)]
    {
        let link = dir.join("link.live");
        std::os::unix::fs::symlink(&marker, &link).unwrap();
        assert!(matches!(
            read_foreground_marker(&link),
            ForegroundMarker::Unknown
        ));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn foreground_exec_failure_alone_runs_the_native_fallback() {
    let _env = crate::persist::test_env("resume-exec-fallback");
    let dir = crate::persist::ensure_session_dir();
    let fallback = "printf fallback > result";
    let pane_dir = dir.join("pane dir");
    std::fs::create_dir(&pane_dir).unwrap();
    for (argv, marker, expected) in [
        (
            vec!["luvus-no-such-foreground-job".into()],
            // The agent starts in the pane's directory, not the report's.
            pane_dir.join("result"),
            "fallback",
        ),
        (
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf started > result; exit 127".into(),
            ],
            dir.join("result"),
            "started",
        ),
    ] {
        let prepared =
            prepare_foreground(&dir, "/bin/sh", &argv, &dir, Some((fallback, &pane_dir))).unwrap();
        assert!(!prepared.argv.join(" ").contains(fallback));
        assert!(pty_launch(
            &prepared.argv,
            &prepared.extra_env,
            b"",
            &marker,
            &prepared.cleanup
        ));
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), expected);
        std::fs::remove_file(&marker).unwrap();
    }
}

#[test]
fn unrelated_clear_preserves_the_parent_and_promotion_selects_the_child() {
    let mut state = ProgramResume::new();
    let command = |pid| Report {
        pid,
        time: TIME,
        action: Some(ReportAction::Command {
            argv: vec![format!("program-{pid}")],
            cwd: None,
        }),
    };
    let clear = |pid| Report {
        pid,
        time: TIME,
        action: Some(ReportAction::Clear),
    };
    for pid in [1, 2] {
        assert!(state.apply_observed_at(
            command(pid),
            identity(pid as u16),
            Some(pid as u16),
            TIME
        ));
    }
    state.may_be_saved = true;
    assert!(!state.retires_command(&clear(3), identity(3).as_ref(), TIME));
    assert!(state.apply_observed_at(clear(3), identity(3), Some(3), TIME));
    assert_eq!(state.command().unwrap().owner, 1);
    assert!(state.retires_command(&clear(1), identity(1).as_ref(), TIME));
    assert!(state.apply_observed_at(clear(1), identity(1), Some(1), TIME));
    assert_eq!(state.command().unwrap().owner, 2);
}

#[cfg(unix)]
#[test]
fn interactive_profile_read_does_not_consume_the_resume_job() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!(
        "luvus-resume-files-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".bashrc"), "read -r eaten || true\n").unwrap();
    std::fs::write(home.join(".zshrc"), "read -r eaten || true\n").unwrap();
    let profile = dir.join("profile");
    std::fs::write(&profile, "read -r eaten || true\n").unwrap();
    let marker = dir.join("job-ran");
    let argv = [
        "/bin/sh".to_string(),
        "-c".to_string(),
        "printf started > \"$1\"".to_string(),
        "sh".to_string(),
        marker.display().to_string(),
        "secret arg".to_string(),
    ];
    let shells = ["/bin/sh", "/bin/bash", "/bin/zsh"];
    for shell in shells {
        if !Path::new(shell).is_file() {
            continue;
        }
        let _ = std::fs::remove_file(&marker);
        let prepared = foreground_resume_in(&dir, shell, &argv, &dir)
            .unwrap_or_else(|| panic!("{shell} can stage a foreground job"));
        let command_line = prepared.argv.join(" ");
        assert!(
            !command_line.contains("secret arg"),
            "{shell} put the secret on the command line: {command_line}"
        );
        assert!(
            prepared
                .extra_env
                .iter()
                .all(|(_, value)| !value.contains("secret arg")),
            "{shell} put the secret in the environment"
        );
        for path in &prepared.cleanup {
            if path.is_file() {
                let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{shell} private file mode {mode:o} {path:?}");
            }
        }
        let mut env = prepared.extra_env.clone();
        env.push(("HOME".to_string(), home.display().to_string()));
        if shell.ends_with("/sh") {
            env.push(("LUVUS_ORIG_ENV".to_string(), profile.display().to_string()));
        }
        if shell.ends_with("/zsh") {
            if let Some(origin) = env.iter_mut().find(|(key, _)| key == "LUVUS_ORIG_ZDOTDIR") {
                origin.1.clear();
            }
        }
        assert!(
            pty_launch(
                &prepared.argv,
                &env,
                b"stolen-by-profile\n",
                &marker,
                &prepared.cleanup,
            ),
            "{shell} profile read consumed the resume job"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn pty_launch(
    argv: &[String],
    env: &[(String, String)],
    input: &[u8],
    marker: &Path,
    cleanup: &[PathBuf],
) -> bool {
    use std::io::Write;
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let system = portable_pty::native_pty_system();
    let pair = system
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("pty");
    let mut command = portable_pty::CommandBuilder::new(program);
    for arg in args {
        command.arg(arg);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = pair.slave.spawn_command(command).expect("spawn shell");
    drop(pair.slave);
    if let Ok(mut writer) = pair.master.take_writer() {
        let _ = writer.write_all(input);
        let _ = writer.flush();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    let mut ran = false;
    let mut reaped = false;
    while std::time::Instant::now() < deadline {
        let job_done =
            marker.is_file() && std::fs::metadata(marker).is_ok_and(|meta| meta.len() > 0);
        let cleaned = cleanup.iter().all(|path| !path.exists());
        if job_done && cleaned {
            ran = true;
            break;
        }
        if child.try_wait().ok().flatten().is_some() {
            reaped = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !reaped && child.try_wait().ok().flatten().is_none() {
        if let Some(pid) = child.process_id() {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
        let _ = child.kill();
        let kill_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < kill_deadline {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
    ran
}

/// An interactive shell on a PTY that keeps running between inputs. `pty_launch`
/// above ends the shell as soon as the job has run.
#[cfg(unix)]
struct ShellSession {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn std::io::Write + Send>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

#[cfg(unix)]
impl ShellSession {
    fn start(prepared: &super::launch::ForegroundResume, home: &Path) -> Self {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("pty");
        let mut command = portable_pty::CommandBuilder::new(&prepared.argv[0]);
        command.args(&prepared.argv[1..]);
        for (key, value) in &prepared.extra_env {
            command.env(key, value);
        }
        command.env("HOME", home);
        command.env("LUVUS_ORIG_ZDOTDIR", "");
        let child = pair.slave.spawn_command(command).expect("spawn shell");
        let mut reader = pair.master.try_clone_reader().expect("reader");
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut reader, &mut std::io::sink());
        });
        Self {
            child,
            writer: pair.master.take_writer().expect("writer"),
            _master: pair.master,
        }
    }

    fn send(&mut self, input: &str) {
        self.writer.write_all(input.as_bytes()).expect("input");
        self.writer.flush().expect("flush");
    }
}

#[cfg(unix)]
impl Drop for ShellSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn wait_for(path: &Path) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[cfg(unix)]
fn interactive_shells() -> impl Iterator<Item = &'static str> {
    ["/bin/sh", "/bin/bash", "/bin/zsh", "/bin/dash", "/bin/ksh"]
        .into_iter()
        .filter(|shell| Path::new(shell).is_file())
}

#[cfg(unix)]
#[test]
fn ctrl_c_keeps_the_shell_waiting_for_a_program_that_handles_it() {
    let _env = crate::persist::test_env("resume-ctrl-c");
    let root = crate::persist::ensure_session_dir();
    for shell in interactive_shells() {
        let dir = root.join(Path::new(shell).file_name().unwrap());
        std::fs::create_dir(&dir).unwrap();
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "trap 'echo x > int' INT; echo x > ready; \
             until read -r line && [ -n \"$line\" ]; do :; done; \
             printf '%s' \"$line\" > line"
                .to_string(),
        ];
        let prepared = foreground_resume_in(&dir, shell, &argv, &dir).expect("stage");
        let mut session = ShellSession::start(&prepared, &dir);
        assert!(
            wait_for(&dir.join("ready")),
            "{shell} did not start the job"
        );
        session.send("\x03");
        assert!(wait_for(&dir.join("int")), "{shell} job missed Ctrl-C");
        // Long enough for a launcher that stopped early to return the prompt.
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            prepared.live_path.exists(),
            "{shell} reported a running job as finished"
        );
        session.send("echo x > shell-ran\n");
        assert!(wait_for(&dir.join("line")), "{shell} job lost the terminal");
        assert_eq!(
            std::fs::read_to_string(dir.join("line")).unwrap(),
            "echo x > shell-ran"
        );
        session.send("echo x > after\n");
        assert!(wait_for(&dir.join("after")), "{shell} did not come back");
        assert!(
            !dir.join("shell-ran").exists(),
            "{shell} ran text typed into the program"
        );
        assert!(prepared.cleanup.iter().all(|path| !path.exists()));
    }
}

#[cfg(unix)]
#[test]
fn ctrl_c_and_quit_end_a_program_and_never_start_the_native_fallback() {
    let _env = crate::persist::test_env("resume-ctrl-c-default");
    let root = crate::persist::ensure_session_dir();
    for shell in interactive_shells() {
        for (key, name) in [("\x03", "interrupt"), ("\x1c", "quit")] {
            let base = Path::new(shell).file_name().unwrap().to_str().unwrap();
            let dir = root.join(format!("{base}-{name}"));
            std::fs::create_dir(&dir).unwrap();
            let argv = [
                "/bin/sh".to_string(),
                "-c".to_string(),
                "echo x > ready; exec sleep 60".to_string(),
            ];
            let native = "echo x > native";
            let prepared =
                prepare_foreground(&dir, shell, &argv, &dir, Some((native, &dir))).expect("stage");
            let mut session = ShellSession::start(&prepared, &dir);
            assert!(wait_for(&dir.join("ready")), "{shell} did not start");
            session.send(key);
            std::thread::sleep(Duration::from_millis(300));
            session.send("echo x > after\n");
            assert!(wait_for(&dir.join("after")), "{shell} {name}: no prompt");
            assert!(!dir.join("native").exists(), "{shell} {name}: fallback ran");
        }
    }
}

#[cfg(unix)]
#[test]
fn ctrl_z_suspends_the_program_and_fg_brings_it_back() {
    let _env = crate::persist::test_env("resume-ctrl-z");
    let root = crate::persist::ensure_session_dir();
    // ksh cannot run a suspendable job from its startup file.
    for shell in interactive_shells().filter(|shell| !shell.ends_with("/ksh")) {
        let dir = root.join(Path::new(shell).file_name().unwrap());
        std::fs::create_dir(&dir).unwrap();
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo x > ready; until read -r line && [ -n \"$line\" ]; do :; done; \
             printf '%s' \"$line\" > line"
                .to_string(),
        ];
        let prepared = foreground_resume_in(&dir, shell, &argv, &dir).expect("stage");
        let mut session = ShellSession::start(&prepared, &dir);
        assert!(wait_for(&dir.join("ready")), "{shell} did not start");
        session.send("\x1a");
        std::thread::sleep(Duration::from_millis(300));
        session.send("echo x > prompt\n");
        assert!(wait_for(&dir.join("prompt")), "{shell} gave no prompt");
        assert!(prepared.live_path.exists(), "{shell} dropped a paused job");
        session.send("fg\n");
        std::thread::sleep(Duration::from_millis(300));
        session.send("typed\n");
        assert!(wait_for(&dir.join("line")), "{shell} did not continue it");
        assert_eq!(std::fs::read_to_string(dir.join("line")).unwrap(), "typed");
    }
}

#[cfg(unix)]
#[test]
fn a_resumed_shell_keeps_its_own_history_file_and_startup_file() {
    let _env = crate::persist::test_env("resume-shell-setup");
    let root = crate::persist::ensure_session_dir();
    let argv = ["/bin/sh".to_string(), "-c".to_string(), ":".to_string()];
    for (shell, startup) in [("/bin/zsh", ".zshrc"), ("/bin/ksh", ".kshrc")] {
        if !Path::new(shell).is_file() {
            continue;
        }
        let dir = root.join(Path::new(shell).file_name().unwrap());
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join(startup),
            "alias own_alias='echo x > alias'\nprintf '%s\\n' \"${HISTFILE-}\" > history\n",
        )
        .unwrap();
        let prepared = foreground_resume_in(&dir, shell, &argv, &dir).expect("stage");
        let mut session = ShellSession::start(&prepared, &dir);
        session.send("own_alias\n");
        assert!(wait_for(&dir.join("alias")), "{shell} skipped {startup}");
        let history = std::fs::read_to_string(dir.join("history")).unwrap();
        assert!(!history.contains(".zdot"), "{shell}: {history}");
        if shell == "/bin/zsh" && cfg!(target_os = "macos") {
            let expected = dir.join(".zsh_history");
            assert_eq!(Path::new(history.trim()), expected);
        }
    }
}

#[cfg(unix)]
#[test]
fn foreground_arguments_reach_the_program_unchanged_on_its_own_terminal() {
    let _env = crate::persist::test_env("resume-literal-argv");
    let root = crate::persist::ensure_session_dir();
    let hostile = [
        "",
        " lead and trail ",
        "\\",
        "ends with \\",
        "a\\nb",
        "$(echo x > injected)",
        "`echo x > injected`",
        "'; echo x > injected; '",
        "\"; echo x > injected; \"",
        "&& echo x > injected",
        "$HOME ${HOME} ~ * ? [a-z] {a,b} !!",
        "-n",
        "--",
        "=",
        "%s %d %n",
        "\u{3042}\u{8868}\u{80fd} \u{2019} \u{1f600}",
    ];
    for shell in interactive_shells() {
        for locale in ["C", "en_US.UTF-8", "zh_CN.GB18030"] {
            let dir = root.join(format!(
                "{}-{locale}",
                Path::new(shell).file_name().unwrap().to_str().unwrap()
            ));
            std::fs::create_dir(&dir).unwrap();
            let mut argv = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "tty > tty; printf '%s\\0' \"$@\" > part; mv part out".to_string(),
                "sh".to_string(),
            ];
            argv.extend(hostile.iter().map(|arg| arg.to_string()));
            let mut prepared = foreground_resume_in(&dir, shell, &argv, &dir).expect("stage");
            prepared
                .extra_env
                .push(("LC_ALL".to_string(), locale.to_string()));
            let _session = ShellSession::start(&prepared, &dir);
            assert!(wait_for(&dir.join("out")), "{shell} {locale} ran nothing");
            let mut expected = hostile.join("\0").into_bytes();
            expected.push(0);
            assert_eq!(
                std::fs::read(dir.join("out")).unwrap(),
                expected,
                "{shell} {locale} changed an argument"
            );
            let tty = std::fs::read_to_string(dir.join("tty")).unwrap();
            assert!(
                tty.starts_with("/dev/") && tty.trim() != "/dev/tty",
                "{shell} {locale} gave the program {tty}"
            );
            assert!(!dir.join("injected").exists());
        }
    }
}

#[test]
fn an_argument_with_a_line_break_is_never_staged_for_a_posix_shell() {
    let dir = std::env::temp_dir();
    for bad in ["a\nb", "a\rb", "a\0b"] {
        let argv = ["nvim".to_string(), bad.to_string()];
        assert!(foreground_resume_in(&dir, "/bin/sh", &argv, &dir).is_none());
        let mut saved = feed(NVIM, TIME).command().unwrap().to_private();
        saved.argv = argv.to_vec();
        assert!(ProgramResume::restore(Some(saved)).command().is_none());
    }
}

#[cfg(unix)]
#[test]
fn zsh_wrapper_preserves_explicit_unset_zdotdir() {
    if !Path::new("/bin/zsh").is_file() {
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "luvus-resume-zsh-unset-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let home = dir.join("home");
    let old_zdot = dir.join("old-zdot");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&old_zdot).unwrap();
    let home_rc_ran = dir.join("home-rc-ran");
    let old_rc_ran = dir.join("old-rc-ran");
    let job_marker = dir.join("job-ran");
    std::fs::write(old_zdot.join(".zshenv"), "unset ZDOTDIR\n").unwrap();
    std::fs::write(
        old_zdot.join(".zshrc"),
        format!(
            "printf old > {}\n",
            shell_quote(&old_rc_ran.display().to_string())
        ),
    )
    .unwrap();
    std::fs::write(
        home.join(".zshrc"),
        format!(
            "printf home > {}\n",
            shell_quote(&home_rc_ran.display().to_string())
        ),
    )
    .unwrap();
    let argv = [
        "/bin/sh".to_string(),
        "-c".to_string(),
        "printf ok > \"$1\"".to_string(),
        "sh".to_string(),
        job_marker.display().to_string(),
    ];
    let prepared = foreground_resume_in(&dir, "/bin/zsh", &argv, &dir).expect("zsh foreground");
    let mut env = prepared.extra_env.clone();
    env.push(("HOME".to_string(), home.display().to_string()));
    if let Some(origin) = env.iter_mut().find(|(key, _)| key == "LUVUS_ORIG_ZDOTDIR") {
        origin.1 = old_zdot.display().to_string();
    }
    assert!(
        pty_launch(&prepared.argv, &env, b"", &job_marker, &prepared.cleanup),
        "zsh foreground job should run and clean up"
    );
    assert!(
        home_rc_ran.is_file(),
        "unset ZDOTDIR in .zshenv must cause $HOME/.zshrc to run"
    );
    assert!(
        !old_rc_ran.exists(),
        "old ZDOTDIR/.zshrc must not run after .zshenv unsets ZDOTDIR"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn foreground_job_returns_to_the_selected_directory_after_profile_chdir() {
    let shell = ["/bin/bash", "/bin/sh"]
        .into_iter()
        .find(|path| Path::new(path).is_file());
    let Some(shell) = shell else {
        return;
    };
    let dir = std::env::temp_dir().join(format!(
        "luvus-resume-cwd-job-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let home = dir.join("home");
    let work = dir.join("work");
    let elsewhere = dir.join("elsewhere");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let profile = format!("cd {}\n", shell_quote(&elsewhere.display().to_string()));
    std::fs::write(home.join(".bashrc"), &profile).unwrap();
    let env_profile = dir.join("profile");
    std::fs::write(&env_profile, &profile).unwrap();
    let marker = dir.join("pwd");
    let argv = [
        "/bin/sh".to_string(),
        "-c".to_string(),
        "pwd > \"$1\"".to_string(),
        "sh".to_string(),
        marker.display().to_string(),
    ];
    let prepared = foreground_resume_in(&dir, shell, &argv, &work).expect("stage");
    let mut env = prepared.extra_env.clone();
    env.push(("HOME".to_string(), home.display().to_string()));
    if shell.ends_with("/sh") {
        env.push((
            "LUVUS_ORIG_ENV".to_string(),
            env_profile.display().to_string(),
        ));
    }
    assert!(
        pty_launch(&prepared.argv, &env, b"\n", &marker, &prepared.cleanup),
        "{shell} should run the job"
    );
    let recorded = std::fs::read_to_string(&marker).unwrap();
    let expected = work.canonicalize().unwrap();
    let recorded = PathBuf::from(recorded.trim()).canonicalize().unwrap();
    assert_eq!(
        recorded, expected,
        "{shell} ran the job outside the selected directory"
    );

    let missing = dir.join("gone");
    std::fs::create_dir(&missing).unwrap();
    let skipped = dir.join("skipped");
    let argv = [
        "/bin/sh".to_string(),
        "-c".to_string(),
        "pwd > \"$1\"".to_string(),
        "sh".to_string(),
        skipped.display().to_string(),
    ];
    let prepared = foreground_resume_in(&dir, shell, &argv, &missing).expect("stage missing");
    std::fs::remove_dir(&missing).unwrap();
    assert!(
        !pty_launch(&prepared.argv, &env, b"\n", &skipped, &prepared.cleanup),
        "a missing directory must not run the command elsewhere"
    );
    assert!(!skipped.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn env_shell_expands_parameters_without_executing_substitutions() {
    if !Path::new("/bin/sh").is_file() {
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "luvus-resume-env-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let sourced = dir.join("sourced");
    std::fs::write(
        home.join("profile"),
        format!(
            "printf ok > {}\n",
            shell_quote(&sourced.display().to_string())
        ),
    )
    .unwrap();
    let marker = dir.join("job");
    let argv = [
        "/bin/sh".to_string(),
        "-c".to_string(),
        "printf ok > \"$1\"".to_string(),
        "sh".to_string(),
        marker.display().to_string(),
    ];
    let prepared = foreground_resume_in(&dir, "/bin/sh", &argv, &dir).expect("stage");
    let mut env = prepared.extra_env;
    env.push(("HOME".to_string(), home.display().to_string()));
    env.push(("LUVUS_ORIG_ENV".to_string(), "${HOME}/profile".into()));
    assert!(
        pty_launch(&prepared.argv, &env, b"", &marker, &prepared.cleanup),
        "expandable ENV should still reach the foreground job"
    );
    assert!(sourced.is_file(), "${{HOME}}/profile was not sourced");

    let bad = dir.join("bad");
    let prepared = foreground_resume_in(&dir, "/bin/sh", &argv, &dir).expect("stage unsafe");
    let mut env = prepared.extra_env;
    env.push(("HOME".to_string(), home.display().to_string()));
    env.push((
        "LUVUS_ORIG_ENV".to_string(),
        format!("$(touch {})", bad.display()),
    ));
    let _ = pty_launch(
        &prepared.argv,
        &env,
        b"",
        &dir.join("unused"),
        &prepared.cleanup,
    );
    assert!(!bad.exists(), "ENV command substitution must not run");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn windows_resume_snapshot_relaunches_private_argv_and_rejects_inherited_acl() {
    use crate::persist;
    let _env = persist::test_env("windows-resume");
    let dir = persist::ensure_session_dir();
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.config.session.program_resume = true;
    let mut record = feed(NVIM, TIME).command().unwrap().to_private();
    record.argv = vec![
        "powershell.exe".into(),
        "-NoProfile".into(),
        "-Command".into(),
        "[IO.File]::WriteAllText((Join-Path $PWD 'received'), 'private marker')".into(),
    ];
    app.panes
        .values()
        .next()
        .unwrap()
        .resume()
        .lock()
        .unwrap()
        .install_private(record);
    assert!(persist::capture_session(&app).write());
    drop(app);
    let snapshot = persist::load().unwrap();
    let saved = snapshot.workspaces[0].tabs[0].panes[0]
        .1
        .program_resume
        .as_ref()
        .unwrap();
    let prepared = foreground_resume_in(&dir, "powershell.exe", &saved.argv, &dir).unwrap();
    for path in &prepared.cleanup {
        let file = std::fs::File::open(path).unwrap();
        assert!(crate::platform::opened_file_is_user_private(&file));
    }
    assert!(!prepared.argv.join(" ").contains("private marker"));
    // Use the same ConPTY reader and terminal responses as a real pane.
    // An undrained pseudoconsole can block shell startup before -Command.
    let (tx, _events) = std::sync::mpsc::channel();
    let mut argv = prepared.argv;
    argv.insert(1, "-NoProfile".into());
    let shell = crate::terminal::pty::Pane::spawn_shell_with(
        crate::ids::PaneId::alloc(),
        80,
        24,
        dir.clone(),
        tx,
        None,
        &argv[0],
        &argv,
        1024 * 1024,
        crate::terminal::appearance::PaneAppearance::default(),
        &crate::terminal::kitty_graphics::GraphicsRuntime::for_tests(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while prepared.live_path.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !prepared.live_path.exists(),
        "PowerShell did not finish the launch before the deadline"
    );
    drop(shell);
    assert_eq!(
        std::fs::read_to_string(dir.join("received")).unwrap(),
        "private marker"
    );
    assert!(prepared.cleanup.iter().all(|path| !path.exists()));
    // Replace the protected file with identical bytes inheriting the directory ACL.
    let path = dir.join("session.json");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, bytes).unwrap();
    assert!(persist::load().unwrap().workspaces[0].tabs[0].panes[0]
        .1
        .program_resume
        .is_none());
}

#[cfg(windows)]
#[test]
fn powershell_runs_the_native_command_only_when_the_program_cannot_start() {
    let _env = crate::persist::test_env("resume-native");
    let dir = crate::persist::ensure_session_dir();
    let (work, pane) = (dir.join("work"), dir.join("pane's own"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&pane).unwrap();
    let native = "[IO.File]::WriteAllText((Join-Path $PWD 'native'), 'it''s')";
    let run = |argv: &[String], native: Option<(&str, &Path)>| {
        let prepared =
            super::launch::prepare_foreground(&dir, "powershell", argv, &work, native).unwrap();
        // A profile can turn strict mode on before the launch runs.
        let command = format!("Set-StrictMode -Version Latest\n{}", prepared.argv[3]);
        let output = std::process::Command::new("powershell")
            .current_dir(&dir)
            .args(["-NoProfile", "-Command", &command])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.trim().is_empty(), "{stderr}");
        assert!(prepared.cleanup.iter().all(|path| !path.exists()));
    };
    // The launch waits for the program, so its last write is always there.
    let slow = [
        "powershell.exe".to_string(),
        "-NoProfile".into(),
        "-Command".into(),
        "Start-Sleep 1; [IO.File]::WriteAllText((Join-Path $PWD 'done'), 'x')".into(),
    ];
    for native in [None, Some((native, pane.as_path()))] {
        run(&slow, native);
        std::fs::remove_file(work.join("done")).expect("the launch waited");
        assert!(!pane.join("native").exists(), "the program did start");
    }
    run(
        &["luvus-no-such-program".into()],
        Some((native, pane.as_path())),
    );
    assert_eq!(
        std::fs::read_to_string(pane.join("native")).unwrap(),
        "it's"
    );
}

#[cfg(windows)]
#[test]
fn powershell_batch_shim_preserves_safe_literal_args_and_rejects_unsafe_ones() {
    let _env = crate::persist::test_env("resume-batch");
    let dir = crate::persist::ensure_session_dir();
    let out = dir.join("out.txt");
    let run = |argv: &[String]| {
        let prepared = foreground_resume_in(&dir, "powershell", argv, &dir).unwrap();
        let output = std::process::Command::new("powershell")
            .current_dir(&dir)
            .args(["-NoProfile", "-Command", &prepared.argv[3]])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "PowerShell status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(prepared.cleanup.iter().all(|path| !path.exists()));
    };
    // A bare name absent from PATH must not resolve via CreateProcess's cwd.
    let local = "luvus-resume-local-only.exe";
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    std::fs::copy(system.join("System32/cmd.exe"), dir.join(local)).unwrap();
    run(&[
        local.into(),
        "/d".into(),
        "/c".into(),
        "echo bad > out.txt".into(),
    ]);
    assert!(!out.exists());
    for ext in ["cmd", "bat"] {
        let shim = dir.join(format!("echo-args.{ext}"));
        std::fs::write(&shim, "@echo off\r\n>out.txt echo %*\r\n").unwrap();
        let program = shim.display().to_string();
        run(&[
            program.clone(),
            "a&b".into(),
            "two words".into(),
            String::new(),
        ]);
        assert_eq!(
            std::fs::read_to_string(&out).unwrap().trim(),
            r#""a&b" "two words" """#
        );
        std::fs::remove_file(&out).unwrap();
        for arg in ["%PATH%", "a\"b"] {
            run(&[program.clone(), arg.into()]);
            assert!(!out.exists());
        }
        run(&[dir.join(format!("echo-*.{ext}")).display().to_string()]);
        assert!(!out.exists());
    }
}

#[test]
fn long_sequences_are_accepted_until_the_limit() {
    let mut stream = Stream::default();
    let body = vec![b'a'; SEQUENCE_LIMIT - OPEN.len() - 2];
    assert_eq!(stream.feed(&[OPEN, &body, b"\x1b\\"].concat()).len(), 1);
    assert!(stream.feed(&[OPEN, &body, b"a\x1b\\"].concat()).is_empty());
}

#[cfg(unix)]
#[test]
fn launcher_quoting_survives_double_backslashes_in_every_posix_shell() {
    let path = r"/tmp/luvus\\home/it's\/job.sh";
    let quoted = shell_quote(path);
    // fish reads `\\` and `\'` as escapes even inside single quotes.
    let mut fish = String::new();
    let mut inside = false;
    let mut chars = quoted.chars().peekable();
    while let Some(c) = chars.next() {
        match (inside, c) {
            (false, '\'') | (true, '\'') => inside = !inside,
            (false, '\\') => fish.extend(chars.next()),
            (true, '\\') if matches!(chars.peek(), Some('\\' | '\'')) => {
                fish.extend(chars.next());
            }
            _ => fish.push(c),
        }
    }
    assert_eq!(fish, path, "fish would read {quoted}");
    for shell in ["sh", "bash", "zsh", "dash", "ksh"] {
        let Ok(out) = std::process::Command::new(shell)
            .arg("-c")
            .arg(format!("printf %s {quoted}"))
            .output()
        else {
            continue;
        };
        assert_eq!(String::from_utf8_lossy(&out.stdout), path, "{shell}");
    }
}

#[test]
fn arguments_are_hidden_only_while_the_restored_job_runs() {
    let private = feed(NVIM, TIME).command().unwrap().to_private();
    let marker = observed_dir().join("resume-hidden-arguments.live");
    let mut state = ProgramResume::restore(Some(private));
    state.track_foreground_marker(marker.clone());
    state.adopt_spawned_root(50, "shell-start", false);
    let now = std::time::Instant::now();
    state.note_foreground(false, now);
    assert!(state.hide_process_arguments(), "one miss proves nothing");
    state.note_foreground(true, now);
    state.note_foreground(false, now);
    assert!(
        state.hide_process_arguments(),
        "a live job resets the count"
    );
    assert!(
        state.note_foreground(false, now),
        "the change must be saved"
    );
    assert!(!state.hide_process_arguments());
    assert!(!state.watches_restored_job());

    // A cleared hint leaves nothing else that asks for scans, and both misses
    // must still be seen in a quiet pane.
    let private = feed(NVIM, TIME).command().unwrap().to_private();
    let mut state = ProgramResume::restore(Some(private));
    state.track_foreground_marker(observed_dir().join("resume-cleared-hint.live"));
    state.adopt_spawned_root(50, "shell-start", false);
    state.owners.clear();
    state.unfreeze();
    assert!(state.command().is_none());
    for _ in 0..2 {
        assert!(state.needs_liveness());
        assert!(state.foreground_watch().is_some());
        state.note_foreground(false, now);
    }
    assert!(!state.needs_liveness());
    assert!(!state.hide_process_arguments());
}
