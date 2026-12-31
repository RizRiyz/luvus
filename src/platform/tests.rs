#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "freebsd",
    windows
))]
#[test]
fn process_starts_and_the_process_clock_agree() {
    use std::time::Duration;
    #[cfg(not(windows))]
    let mut command = std::process::Command::new("sleep");
    #[cfg(windows)]
    let mut command = std::process::Command::new("ping");
    #[cfg(not(windows))]
    command.arg("30");
    #[cfg(windows)]
    command.args(["-n", "30", "127.0.0.1"]);
    command.stdout(std::process::Stdio::null());
    let before = super::process_clock().expect("process clock");
    let mut child = command.spawn().expect("child");
    let after = super::process_clock().expect("process clock");
    let started = super::process_started_at(child.id());
    let _ = child.kill();
    let _ = child.wait();
    let started = started.expect("start of a live process");
    // Linux rounds the start down to a clock tick.
    let tick = Duration::from_millis(20);
    assert!(started + tick >= before, "{started:?} before {before:?}");
    assert!(started <= after + tick, "{started:?} after {after:?}");
}

#[cfg(unix)]
#[test]
fn open_file_target_raises_a_low_soft_limit_within_the_hard_limit() {
    use super::{open_files_soft_target, OPEN_FILES_TARGET};
    let unlimited = libc::RLIM_INFINITY;
    assert_eq!(
        open_files_soft_target(256, unlimited),
        Some(OPEN_FILES_TARGET)
    );
    assert_eq!(open_files_soft_target(256, 1_024), Some(1_024));
    assert_eq!(open_files_soft_target(1_024, 1_024), None);
    assert_eq!(open_files_soft_target(OPEN_FILES_TARGET, unlimited), None);
    assert_eq!(open_files_soft_target(1_048_576, unlimited), None);
}

/// The raise is best effort: success must reach the bounded target, and a
/// refused `setrlimit` must leave the inherited soft limit untouched.
#[cfg(unix)]
#[test]
fn raise_open_file_limit_reaches_the_target_or_keeps_the_inherited_limit() {
    let current = || {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        limit
    };
    let before = current();
    let result = super::raise_open_file_limit();
    let after = current();
    match result {
        Ok(()) => assert!(after.rlim_cur >= super::OPEN_FILES_TARGET.min(after.rlim_max)),
        Err(_) => assert_eq!(after.rlim_cur, before.rlim_cur),
    }
}

#[cfg(unix)]
#[test]
fn sync_accepts_a_target_that_cannot_sync_but_not_a_real_failure() {
    // The null device rejects sync, as some shared filesystems do.
    let null = std::fs::File::open("/dev/null").unwrap();
    assert!(null.sync_all().is_err());
    assert!(super::sync_file(&null).is_ok());
    for code in [libc::EIO, libc::ENOSPC, libc::EDQUOT, libc::EBADF] {
        let error = std::io::Error::from_raw_os_error(code);
        assert!(!super::sync_is_unsupported(&error), "{error}");
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn process_ancestry_matches_the_full_table() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let parents = super::process_ancestry(&[child.id(), u32::MAX]).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let own = std::process::id();
    assert_eq!(parents.get(&child.id()), Some(&own));
    assert_eq!(
        parents.get(&own),
        super::process_parents().unwrap().get(&own)
    );
    assert!(!parents.contains_key(&u32::MAX));
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn process_start_marker_is_stable_for_the_current_process() {
    let pid = std::process::id();
    let first = super::process_start_marker(pid).expect("supported platform marker");
    let second = super::process_start_marker(pid).expect("same live process marker");
    assert_eq!(first, second);
    assert!(!first.is_empty());
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
#[test]
fn child_tree_guard_rejects_a_stale_root_identity() {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut command = Command::new("sh");
    command
        .args(["-c", "sleep 30"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = command.spawn().expect("spawn isolated child");
    let pid = child.id();
    let mut guard = super::ChildTreeGuard::attach(&mut child).expect("attach guard");

    guard.root_marker = Some("stale-process-lifetime".into());
    guard.descendants.clear();
    guard.refresh_descendants();
    assert!(guard.descendants.is_empty(), "stale root was scanned");
    guard.terminate();
    assert!(
        child.try_wait().expect("query child").is_none(),
        "stale root identity was signalled"
    );

    unsafe {
        let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
    child.wait().expect("reap child");
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
#[test]
fn child_tree_guard_kills_the_group_before_reaping_an_exited_root() {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut command = Command::new("sh");
    command
        .args(["-c", "sleep 30 </dev/null >/dev/null 2>&1 & echo $!"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = command.spawn().expect("spawn isolated process group");
    let mut guard = super::ChildTreeGuard::attach(&mut child).expect("attach guard");
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().expect("shell output"))
        .read_line(&mut line)
        .expect("read background pid");
    let background_pid: u32 = line.trim().parse().expect("background pid");
    let background_marker =
        super::process_start_marker(background_pid).expect("background process is live");

    // Model a child created after the final tree scan. The process group
    // still contains it, but PID-safe descendant tracking does not.
    guard.descendants.clear();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !super::child_exited_unreaped(&child).expect("inspect child") && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        super::child_exited_unreaped(&child).expect("root remains waitable"),
        "shell did not exit"
    );
    guard
        .terminate_unreaped_root(&child)
        .expect("owned unreaped root permits safe group cleanup");
    child.wait().expect("reap root after group cleanup");
    let deadline = Instant::now() + Duration::from_secs(2);
    let group_child_stopped = loop {
        if super::process_start_marker(background_pid).as_deref()
            != Some(background_marker.as_str())
        {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if !group_child_stopped {
        unsafe {
            let _ = libc::kill(background_pid as libc::pid_t, libc::SIGKILL);
        }
    }
    assert!(
        group_child_stopped,
        "background group member survived cleanup"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
#[test]
fn descendant_walk_does_not_truncate_after_sixty_four_processes() {
    let descendants = super::collect_descendant_pids(1, |pid| {
        if pid == 1 {
            (2..=71).collect()
        } else {
            Vec::new()
        }
    });
    assert_eq!(descendants.len(), 71);
    assert!((1..=71).all(|pid| descendants.contains(&pid)));
}

/// A fire-and-forget opener must not stay a zombie under a long-running
/// client once it exits.
#[cfg(unix)]
#[test]
fn spawned_helpers_are_reaped_after_they_exit() {
    let pid = super::spawn_reaped(&mut std::process::Command::new("true"))
        .expect("spawn a helper that exits at once");
    // A zombie still answers signal 0; a reaped process no longer exists.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "helper {pid} exited but was never reaped"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

/// The hidden-window flag must not break output capture: a command routed
/// through [`no_window`] still runs and still reports its exit code. On
/// Windows that is the whole contract (no window, same result); elsewhere
/// the helper is a no-op and this pins that it stays one.
#[test]
fn no_window_keeps_the_command_working() {
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "echo captured & exit /b 3"]);
        c
    } else {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "printf captured; exit 3"]);
        c
    };
    let output = super::no_window(&mut cmd).output().expect("spawns");
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "captured");
}

#[cfg(unix)]
#[test]
fn process_tree_finds_this_process_and_its_children() {
    // Our own pid must resolve, with its full command line intact.
    let me = std::process::id();
    let tree = super::process_tree(me);
    assert!(!tree.is_empty(), "the root process itself is listed");
    let root = &tree[0];
    assert_eq!(root.pid, me);
    assert_eq!(root.depth, 0);
    assert!(!root.command.is_empty(), "the command line is captured");

    // A child shows up nested under it, with its arguments unabridged —
    // the whole point of reading this from the OS instead of the screen.
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep");
    let tree = super::process_tree(me);
    let found = tree
        .iter()
        .find(|p| p.pid == child.id())
        .expect("the child is in the tree");
    assert!(found.depth >= 1, "the child nests under us");
    assert!(
        found.command.contains("sleep") && found.command.contains("30"),
        "full argv, not truncated: {:?}",
        found.command
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn ps_command_line_handles_padded_numeric_columns() {
    assert_eq!(
        super::parse_ps_command_line(" 5555 91833 /bin/zsh"),
        Some((5555, 91833, "/bin/zsh"))
    );
    assert_eq!(
        super::parse_ps_command_line(" 6647  5555 opencode2 --model  gpt"),
        Some((6647, 5555, "opencode2 --model  gpt"))
    );
    assert_eq!(
        super::parse_ps_command_line("15818 91833 /bin/zsh"),
        Some((15818, 91833, "/bin/zsh"))
    );
}

#[cfg(any(unix, windows))]
#[test]
fn pane_runtime_scan_projects_cwd_and_commands_from_one_snapshot() {
    let pid = std::process::id();
    let (evidence, commands) = super::scan_pane_runtime(&[pid], true);
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0].pid, pid);
    assert!(
        evidence[0].owner_cwd.is_some(),
        "the current process cwd is visible"
    );
    let commands = commands.expect("the process table is supported");
    assert!(
        commands.get(&pid).is_some_and(|items| !items.is_empty()),
        "the same snapshot includes the root command"
    );

    let (cwd_only, commands) = super::scan_pane_runtime(&[pid], false);
    assert_eq!(cwd_only.len(), 1);
    assert!(commands.is_none(), "command projection is demand-driven");
    let (no_cwds, commands) = super::scan_pane_runtime_scoped(&[], Some(&[pid]), None);
    assert!(
        no_cwds.is_empty(),
        "unrequested CWDs do not receive Git probes"
    );
    assert!(
        commands.unwrap().contains_key(&pid),
        "independent process demand remains represented"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn proc_stat_identity_keeps_spaced_comm_and_ppid() {
    let stat = "42 (my proc) S 7 1 1 0 -1";
    assert_eq!(
        super::proc_stat_identity(stat),
        Some(("my proc".to_string(), 7))
    );
    let nested = "9 (a) b) R 3";
    assert_eq!(
        super::proc_stat_identity(nested),
        Some(("a) b".to_string(), 3))
    );
}

#[cfg(unix)]
#[test]
fn names_only_inspection_lists_children_without_argv() {
    let mut child = std::process::Command::new("sleep")
        .arg("31")
        .spawn()
        .expect("spawn sleep");
    let names = super::inspect_process_tree(std::process::id(), true);
    let full = super::process_tree(std::process::id());
    let _ = child.kill();
    let _ = child.wait();
    let found = names
        .iter()
        .find(|process| process.pid == child.id())
        .expect("names-only tree includes the child");
    assert!(found.command.contains("sleep"), "comm is kept: {found:?}");
    assert!(
        !found.command.contains("31"),
        "names-only must not read argv: {found:?}"
    );
    let full = full
        .iter()
        .find(|process| process.pid == child.id())
        .expect("full tree includes the child");
    assert!(
        full.command.contains("31"),
        "the argv path still reads arguments: {full:?}"
    );
}

#[cfg(unix)]
#[test]
fn unix_stoppable_pid_rejects_self_and_missing() {
    assert!(!super::is_stoppable_luvus_pid(0));
    assert!(!super::is_stoppable_luvus_pid(std::process::id()));
}

#[cfg(unix)]
#[test]
fn unix_stoppable_pid_accepts_a_luvus_executable_with_arguments() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("stoppable-pid-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("test executable directory");
    let executable = dir.join("luvus");
    let _ = std::fs::remove_file(&executable);
    // Copying a macOS platform binary such as /bin/sleep out of /bin is
    // SIGKILL'd by AMFI (exit 137), so the kill guard never sees a live
    // process. Compile a tiny unsigned helper named `luvus` instead.
    let mut compile = std::process::Command::new("cc")
        .arg("-o")
        .arg(&executable)
        .args(["-x", "c", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn cc for luvus-named helper");
    {
        use std::io::Write;
        let mut stdin = compile.stdin.take().expect("cc stdin");
        stdin
            .write_all(b"#include <unistd.h>\nint main(void) { for (;;) pause(); }\n")
            .expect("write helper source");
    }
    let output = compile.wait_with_output().expect("wait cc");
    assert!(
        output.status.success(),
        "cc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut child = std::process::Command::new(&executable)
        .arg("30")
        .spawn()
        .expect("spawn luvus-named process");

    let mut stoppable = false;
    for _ in 0..50 {
        if super::is_stoppable_luvus_pid(child.id()) {
            stoppable = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&executable);
    let _ = std::fs::remove_dir(&dir);
    assert!(
        stoppable,
        "a live luvus executable must pass the kill guard"
    );
}

#[cfg(unix)]
#[test]
fn force_terminate_kills_a_setsid_child() {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new("sleep");
    command
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().expect("spawn sleep");
    super::force_terminate(child.id()).expect("kill setsid child");
    let status = child.wait().expect("reap sleep");
    assert!(!status.success());
}

#[test]
fn run_then_interactive_covers_shell_families() {
    // POSIX shells must start normally and receive the command through their
    // PTY so profile-managed executables are available.
    assert!(super::shell_run_then_interactive("/bin/zsh", "claude --resume 'abc'").is_none());
    assert!(super::shell_run_then_interactive("/bin/bash", "x").is_none());
    assert!(super::shell_run_then_interactive("/usr/bin/fish", "x").is_none());
    // PowerShell: -NoExit -Command cmd.
    let ps = super::shell_run_then_interactive("pwsh.exe", "codex resume 'a'").unwrap();
    assert_eq!(ps[1], "-NoExit");
    assert_eq!(ps[3], "codex resume 'a'");
    // Unrecognised families (and quoted paths) fall back to typing.
    assert!(super::shell_run_then_interactive("cmd.exe", "x").is_none());
    assert!(super::shell_run_then_interactive("/opt/o'dd/zsh", "x").is_none());
}

#[cfg(unix)]
#[test]
fn shell_override_is_honored() {
    // Use a real shell so any concurrent pane spawn still succeeds.
    std::env::set_var("LUVUS_SHELL", "/bin/sh");
    // The override wins over any choice (even an explicit one).
    assert_eq!(super::resolve_shell("default"), "/bin/sh");
    assert_eq!(super::resolve_shell("zsh"), "/bin/sh");
    std::env::remove_var("LUVUS_SHELL");
}

#[test]
fn same_path_ignores_verbatim_prefix_and_trailing_separator() {
    use std::path::Path;
    // The `\\?\` prefix `canonicalize` returns names the same folder.
    assert!(super::same_path(
        Path::new(r"\\?\C:\proj"),
        Path::new(r"C:\proj")
    ));
    // A trailing separator is not a different folder.
    assert!(super::same_path(
        Path::new("/work/app/"),
        Path::new("/work/app")
    ));
    // ...but a bare root must not collapse to the empty path.
    assert!(!super::same_path(Path::new("/"), Path::new("")));
    // Genuinely different folders still differ.
    assert!(!super::same_path(
        Path::new("/work/app"),
        Path::new("/work/api")
    ));
    assert!(!super::same_path(
        Path::new("/work/app"),
        Path::new("/work/app2")
    ));
}

#[cfg(windows)]
#[test]
fn same_path_folds_case_and_separators_on_windows() {
    use std::path::Path;
    // Windows paths are case-insensitive; `PathBuf` comparison is not.
    assert!(super::same_path(
        Path::new(r"C:\Users\Riz\proj"),
        Path::new(r"c:\users\riz\proj")
    ));
    // Windows accepts `/` as a separator.
    assert!(super::same_path(
        Path::new("C:/proj"),
        Path::new(r"C:\proj")
    ));
    // A bare drive root keeps its separator rather than collapsing.
    assert!(super::same_path(Path::new(r"C:\"), Path::new(r"c:\")));
    assert!(!super::same_path(Path::new(r"C:\"), Path::new(r"D:\")));
}

#[cfg(unix)]
#[test]
fn same_path_stays_case_sensitive_on_unix() {
    use std::path::Path;
    // Unix filesystems can be case-sensitive, so folding case here would
    // wrongly merge two real, distinct folders.
    assert!(!super::same_path(
        Path::new("/work/App"),
        Path::new("/work/app")
    ));
}

/// The whitelist is the security boundary for docs/58: this text comes from
/// whatever is running in a pane, and a click ends at the OS handler for
/// whatever scheme it names. Anything but http/https must be refused.
#[test]
fn only_http_and_https_urls_are_openable() {
    for ok in [
        "https://luvus.dev",
        "http://localhost:3000/x?y=1#z",
        "https://user:pw@example.com/a(b)",
    ] {
        assert!(super::is_openable_url(ok), "{ok:?} should open");
    }
    for bad in [
        // Scheme handlers that run code or reach the filesystem.
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,<script>x</script>",
        "vscode://file/etc/passwd",
        "smb://host/share",
        "ssh://host",
        // Not a URL at all.
        "luvus.dev",
        "https://",
        "https:///no-host",
        "",
        // Case tricks: the check is on the exact scheme, not a prefix match.
        "HTTPS://luvus.dev",
        "xhttps://luvus.dev",
        // Whitespace and control characters have no business in one argv entry.
        "https://a b.dev",
        "https://a\nb.dev",
        "https://a\u{7}b.dev",
    ] {
        assert!(!super::is_openable_url(bad), "{bad:?} must be refused");
    }
}

#[cfg(windows)]
#[test]
fn shell_choices_have_labels() {
    // Every offered choice resolves to a non-empty label and command.
    for (keyword, label) in super::shell_choices() {
        assert!(!label.is_empty());
        assert_eq!(super::shell_label(keyword), *label);
    }
    // An unknown keyword falls back to itself.
    assert_eq!(super::shell_label("nu"), "nu");
}

#[test]
fn git_root_walks_every_ancestor() {
    let root = std::env::temp_dir().join(format!(
        "luvus-git-deep-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let mut nested = root.clone();
    for i in 0..12 {
        nested = nested.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&nested).expect("nested dirs");
    std::fs::create_dir_all(root.join(".git")).expect("git root");
    let found = super::git_root(&nested).expect("uncapped ancestor walk");
    assert!(
        super::same_path(&found, &root),
        "git_root={found:?} repo={root:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn git_root_recognizes_worktree_git_file() {
    let root = std::env::temp_dir().join(format!(
        "luvus-git-wt-file-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let gitdir = root.join("main.git");
    let worktree = root.join("linked");
    std::fs::create_dir_all(&gitdir).expect("gitdir");
    std::fs::create_dir_all(&worktree).expect("worktree");
    std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feat\n").expect("HEAD");
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", gitdir.display()),
    )
    .expect("worktree git file");
    let found = super::git_root(&worktree).expect("worktree .git file");
    assert!(
        super::same_path(&found, &worktree),
        "git_root={found:?} worktree={worktree:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn same_repository_joins_worktrees_and_nothing_else() {
    let root = std::env::temp_dir().join(format!(
        "luvus-same-repo-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    // A checkout, a linked worktree of it, and a submodule inside it.
    write("main/.git/HEAD", "ref: refs/heads/main\n");
    write("main/.git/worktrees/linked/commondir", "../..\n");
    let linked = root.join("main/.git/worktrees/linked");
    write("linked/.git", &format!("gitdir: {}\n", linked.display()));
    write("main/.git/modules/sub/HEAD", "ref: refs/heads/main\n");
    write("main/sub/.git", "gitdir: ../.git/modules/sub\n");
    // An unrelated clone, and the `.git` -> `.bare` layout.
    write("clone/.git/HEAD", "ref: refs/heads/main\n");
    write("bare/.bare/worktrees/wt/commondir", "../..\n");
    write("bare/.git", "gitdir: ./.bare\n");
    write("bare/wt/.git", "gitdir: ../.bare/worktrees/wt\n");
    let same = |a: &str, b: &str| super::same_repository(&root.join(a), &root.join(b));

    assert!(same("main", "main"));
    assert!(same("main", "linked"));
    assert!(same("linked", "main"));
    assert!(same("bare", "bare/wt"));
    assert!(!same("main", "clone"));
    assert!(
        !same("main", "main/sub"),
        "a submodule is its own repository"
    );
    assert!(!same("main", "missing"));
    assert!(!same("missing", "gone"), "two unknown folders never match");

    #[cfg(unix)]
    {
        // Opening a named pipe waits for a writer that never comes.
        std::fs::create_dir_all(root.join("pipe")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(root.join("pipe/.git"))
            .status()
            .unwrap();
        assert!(made.success());
        assert!(!same("main", "pipe"));
    }
    // Only Linux file systems accept names that are not UTF-8.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        for (checkout, name) in [("one", b"repo-\xfe"), ("two", b"repo-\xff")] {
            let git_dir = root.join(std::ffi::OsStr::from_bytes(name));
            std::fs::create_dir_all(git_dir.join("worktrees/wt")).unwrap();
            std::fs::write(git_dir.join("worktrees/wt/commondir"), "../..\n").unwrap();
            for (folder, target) in [
                (checkout.to_string(), git_dir.clone()),
                (format!("{checkout}-linked"), git_dir.join("worktrees/wt")),
            ] {
                std::fs::create_dir_all(root.join(&folder)).unwrap();
                let line = [b"gitdir: ", target.as_os_str().as_bytes(), b"\n"].concat();
                std::fs::write(root.join(&folder).join(".git"), line).unwrap();
            }
        }
        assert!(same("one", "one-linked"));
        assert!(same("two", "two-linked"));
        assert!(!same("one", "two"), "names that differ in one raw byte");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn git_path_keeps_every_byte_but_the_line_end() {
    assert_eq!(super::git_path(b"../..\n"), Some("../..".into()));
    assert_eq!(super::git_path(b"a b \r\n"), Some("a b ".into()));
    assert_eq!(super::git_path(b"\n"), None);
    assert_eq!(super::git_path(b""), None);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = super::git_path(b"/repo-\xff/.git\n").expect("not UTF-8");
        assert_eq!(path.as_os_str().as_bytes(), b"/repo-\xff/.git");
    }
}
