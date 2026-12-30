use std::sync::atomic::AtomicUsize;

use super::*;

fn spec() -> Spec {
    let top = PathBuf::from("/repo");
    Spec {
        top: top.clone(),
        git_cwd: top.clone(),
        roots: vec![top.clone()],
        git_dirs: vec![top.join(".git")],
    }
}

/// Worktree-relative ignored folders for `spec()`.
fn ignored() -> Skips {
    Skips {
        folders: [
            PathBuf::from("target"),
            PathBuf::from("web").join("node_modules"),
        ]
        .into_iter()
        .collect(),
        tracked: HashSet::new(),
    }
}

fn at(path: &str) -> PathBuf {
    path.split('/')
        .filter(|part| !part.is_empty())
        .fold(PathBuf::from("/"), |dir, part| dir.join(part))
}

#[test]
fn nested_ignored_folders_join_part_by_part() {
    let top = PathBuf::from("/repo");
    assert_eq!(
        join_git_path(&top, "web/node_modules"),
        top.join("web").join("node_modules")
    );
    assert_eq!(
        join_git_path(&top, "web/node_modules"),
        at("/repo/web/node_modules")
    );
}

#[test]
fn git_internals_that_status_never_reads_are_skipped() {
    let spec = spec();
    for path in [
        "/repo/.git/objects/ab/cdef",
        "/repo/.git/logs/HEAD",
        "/repo/.git/hooks/pre-commit",
        "/repo/.git/index.lock",
        "/repo/.git/refs/heads/main.lock",
    ] {
        assert_eq!(
            classify(&spec, &ignored(), &at(path)),
            Relevance::Ignore,
            "{path}"
        );
    }
}

#[test]
fn git_state_and_worktree_edits_are_changes() {
    let spec = spec();
    for path in [
        "/repo/.git",
        "/repo/.git/index",
        "/repo/.git/HEAD",
        "/repo/.git/refs/heads/main",
        "/repo/src/main.rs",
        "/repo/web/src/app.ts",
    ] {
        assert_eq!(
            classify(&spec, &ignored(), &at(path)),
            Relevance::Change,
            "{path}"
        );
    }
}

#[test]
fn folders_git_ignores_are_skipped_with_everything_inside() {
    let spec = spec();
    for path in [
        "/repo/target",
        "/repo/target/debug/luvus",
        "/repo/web/node_modules/pkg/index.js",
        // An ignore file inside an ignored folder cannot change anything.
        "/repo/target/.gitignore",
    ] {
        assert_eq!(
            classify(&spec, &ignored(), &at(path)),
            Relevance::Ignore,
            "{path}"
        );
    }
}

#[test]
fn ignore_file_edits_ask_for_a_fresh_watch() {
    let spec = spec();
    for path in [
        "/repo/.gitignore",
        "/repo/web/.gitignore",
        "/repo/.git/info/exclude",
        // The repository's config can name another global ignore file.
        "/repo/.git/config",
        "/repo/.git/config.worktree",
    ] {
        assert_eq!(
            classify(&spec, &ignored(), &at(path)),
            Relevance::IgnoreRules,
            "{path}"
        );
    }
}

#[test]
fn a_linked_worktree_watches_its_own_and_the_shared_git_folder() {
    let spec = Spec {
        top: at("/wt"),
        git_cwd: at("/wt"),
        roots: vec![at("/wt"), at("/main/.git")],
        git_dirs: vec![at("/main/.git/worktrees/wt"), at("/main/.git")],
    };
    let none = Skips::default();
    assert_eq!(
        classify(&spec, &none, &at("/main/.git/worktrees/wt/index")),
        Relevance::Change
    );
    assert_eq!(
        classify(&spec, &none, &at("/main/.git/refs/heads/feature")),
        Relevance::Change
    );
    assert_eq!(
        classify(&spec, &none, &at("/main/.git/objects/ab/cd")),
        Relevance::Ignore
    );
    assert_eq!(
        classify(&spec, &none, &at("/wt/src/lib.rs")),
        Relevance::Change
    );
}

#[test]
fn a_burst_of_changes_wakes_the_app_once_until_it_looks() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    let shared = Shared::new(Box::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    shared.signal();
    shared.signal();
    shared.signal();
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    assert!(shared.take_change());
    assert!(!shared.take_change());
    shared.signal();
    assert_eq!(wakes.load(Ordering::SeqCst), 2);
}

#[test]
fn an_ignore_rule_change_marks_the_watch_stale() {
    let shared = Shared::new(Box::new(|| {}));
    shared.set_status(WatchStatus::Active);
    shared.handle(&spec(), &at("/repo/.gitignore"));
    assert_eq!(shared.status(), WatchStatus::Stale);
    assert!(shared.take_change());
    shared.set_status(WatchStatus::Active);
    shared.handle(&spec(), &at("/repo/.git/objects/ab/cd"));
    assert_eq!(shared.status(), WatchStatus::Active);
    assert!(!shared.take_change(), "object storage is not a change");
}

/// A new, empty repository in the system temp folder.
fn temp_repo(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "luvus-repo-watch-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut init = std::process::Command::new("git");
    init.args(["init", "-q"]).current_dir(&dir);
    if cfg!(unix) {
        init.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    assert!(init.status().unwrap().success());
    dir
}

#[test]
fn a_watch_that_stops_working_asks_for_one_scan() {
    let shared = Shared::new(Box::new(|| {}));
    shared.set_status(WatchStatus::Active);
    shared.fail();
    assert_eq!(shared.status(), WatchStatus::Failed);
    assert!(
        shared.take_change(),
        "so a change it already saw is not lost"
    );
}

#[test]
fn lost_events_make_the_watch_start_again() {
    let shared = Shared::new(Box::new(|| {}));
    shared.set_status(WatchStatus::Active);
    shared.go_stale();
    assert_eq!(shared.status(), WatchStatus::Stale);
    assert!(shared.take_change(), "and the app rescans");
}

#[test]
fn folders_git_ignores_are_learned_when_they_appear() {
    let dir = temp_repo("new-folders");
    std::fs::write(dir.join(".gitignore"), "dist/\nnode_modules\n").unwrap();
    let shared = Shared::new(Box::new(|| {}));
    let (spec, _) = resolve_spec(&dir, &shared).expect("a repository");
    assert!(
        shared.skips().folders.is_empty(),
        "no ignored folder exists yet"
    );

    for folder in ["dist", "node_modules", "src"] {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
    }
    let appeared: Vec<PathBuf> = ["dist", "node_modules", "src"]
        .iter()
        .map(|folder| spec.top.join(folder))
        .collect();
    assert!(shared.prepare_batch(&spec, &appeared, false).is_empty());

    let relevance = |path: &Path| classify(&spec, &shared.skips(), path);
    assert_eq!(
        relevance(&spec.top.join("dist").join("bundle.js")),
        Relevance::Ignore
    );
    assert_eq!(
        relevance(&spec.top.join("node_modules").join("pkg").join("index.js")),
        Relevance::Ignore
    );
    assert_eq!(
        relevance(&spec.top.join("src").join("main.rs")),
        Relevance::Change
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_changed_file_inside_a_skipped_folder_is_noticed() {
    let watch = RepoWatch::for_test(PathBuf::from("/repo"), WatchStatus::Active, false);
    watch.skip_for_test("web/node_modules");
    assert!(watch.skips_any(["web/node_modules"]));
    assert!(watch.skips_any(["web/src/app.ts", "web/node_modules/pkg/index.js"]));
    assert!(!watch.skips_any(["web/src/app.ts", "web"]));
    assert!(!watch.skips_any([]));
}

#[test]
fn an_edit_to_the_global_ignore_file_makes_the_watch_start_again() {
    let dir = temp_repo("global-ignore");
    let file = dir.join("global-ignore");
    let stamp = |watch: &RepoWatch| {
        *watch.shared.outside.lock().unwrap() = vec![(file.clone(), modified(&file))];
    };

    let watch = RepoWatch::for_test(dir.clone(), WatchStatus::Active, false);
    stamp(&watch);
    assert!(!watch.out_of_date(), "no file yet, no change");
    std::fs::write(&file, "*.tmp\n").unwrap();
    assert!(watch.out_of_date(), "a new global ignore file");
    assert_eq!(watch.status(), WatchStatus::Stale);

    let watch = RepoWatch::for_test(dir.clone(), WatchStatus::Active, false);
    stamp(&watch);
    assert!(!watch.out_of_date());
    let handle = std::fs::File::options().write(true).open(&file).unwrap();
    handle
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(30))
        .unwrap();
    drop(handle);
    assert!(watch.out_of_date(), "an edited global ignore file");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_global_config_files_are_stamped_too() {
    let dir = temp_repo("outside-files");
    let files = outside_files(&dir);
    assert!(
        files.len() >= 2,
        "the global ignore file and at least one global config file: {files:?}"
    );
    assert!(
        files
            .iter()
            .any(|path| file_name(path) == Some(".gitconfig")
                || file_name(path) == Some("config")
                || std::env::var_os("GIT_CONFIG_GLOBAL").is_some()),
        "{files:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run Git in `dir` with no global or system config, so the user's own
/// settings never change a test.
fn git(dir: &Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    command.args(args).current_dir(dir);
    if cfg!(unix) {
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    assert!(command.status().unwrap().success(), "git {args:?}");
}

#[test]
fn a_folder_listed_only_for_its_ignored_files_is_not_skipped() {
    let dir = temp_repo("collapsed");
    std::fs::write(dir.join(".gitignore"), "*.log\nbuild/\n").unwrap();
    std::fs::create_dir_all(dir.join("logs")).unwrap();
    std::fs::write(dir.join("logs").join("a.log"), "old\n").unwrap();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(dir.join("build").join("out.o"), "built\n").unwrap();

    let skips = list_skips(&dir);
    assert!(skips.folders.contains(Path::new("build")), "{skips:?}");
    // Git lists `logs/` because its only file is ignored, but a new
    // `logs/new.txt` would show in the status.
    assert!(!skips.folders.contains(Path::new("logs")), "{skips:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tracked_files_inside_skipped_folders_stay_visible() {
    let dir = temp_repo("tracked");
    std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
    std::fs::create_dir_all(dir.join("build").join("sub")).unwrap();
    std::fs::create_dir_all(dir.join("build").join("obj")).unwrap();
    std::fs::write(dir.join("build").join("sub").join("keep.txt"), "kept\n").unwrap();
    std::fs::write(dir.join("build").join("obj").join("out.o"), "built\n").unwrap();
    git(&dir, &["add", "-f", "build/sub/keep.txt"]);

    let shared = Shared::new(Box::new(|| {}));
    let (spec, _) = resolve_spec(&dir, &shared).expect("a repository");
    let relevance = |path: &Path| classify(&spec, &shared.skips(), path);
    let build = spec.top.join("build");
    assert_eq!(
        relevance(&build.join("sub").join("keep.txt")),
        Relevance::Change
    );
    assert_eq!(relevance(&build.join("sub")), Relevance::Change);
    assert_eq!(
        relevance(&build.join("obj").join("out.o")),
        Relevance::Ignore
    );
    // In a folder that holds tracked files Git lists only the ignored
    // folders below it, so the rest is watched. That only costs scans.
    assert_eq!(
        relevance(&build.join("sub").join("new.o")),
        Relevance::Change
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_index_change_reopens_folders_that_gain_tracked_files() {
    let dir = temp_repo("force-added");
    std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(dir.join("build").join("keep.txt"), "kept\n").unwrap();
    let shared = Shared::new(Box::new(|| {}));
    let (spec, _) = resolve_spec(&dir, &shared).expect("a repository");
    let keep = spec.top.join("build").join("keep.txt");
    assert_eq!(
        classify(&spec, &shared.skips(), &keep),
        Relevance::Ignore,
        "ignored and untracked"
    );

    git(&dir, &["add", "-f", "build/keep.txt"]);
    let index = spec.git_dirs[0].join("index");
    assert!(spec.touches_index(&index));
    assert!(!spec.touches_index(&spec.top.join("index")));
    let reopened = shared.prepare_batch(&spec, &[], true);
    assert_eq!(reopened, vec![spec.top.join("build")]);
    assert_eq!(classify(&spec, &shared.skips(), &keep), Relevance::Change);

    // Nothing new to reopen the next time.
    assert!(shared.prepare_batch(&spec, &[], true).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_new_folder_that_holds_tracked_files_is_never_skipped() {
    let dir = temp_repo("checkout");
    std::fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    std::fs::write(dir.join("dist").join("keep.js"), "kept\n").unwrap();
    git(&dir, &["add", "-f", "dist/keep.js"]);
    std::fs::remove_dir_all(dir.join("dist")).unwrap();
    let shared = Shared::new(Box::new(|| {}));
    let (spec, _) = resolve_spec(&dir, &shared).expect("a repository");

    // A checkout restores the folder; the index may not change at all.
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    std::fs::write(dir.join("dist").join("keep.js"), "kept\n").unwrap();
    let _ = shared.prepare_batch(&spec, &[spec.top.join("dist")], false);
    let dist = spec.top.join("dist");
    // Git does not count a folder with tracked files in it as ignored.
    assert!(shared.skips().folders.is_empty());
    assert_eq!(
        classify(&spec, &shared.skips(), &dist.join("keep.js")),
        Relevance::Change
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_watch_that_went_stale_while_starting_stays_stale() {
    let dir = temp_repo("start-stale");
    let shared = Shared::new(Box::new(|| {}));
    let (spec, listed) = resolve_spec(&dir, &shared).expect("a repository");
    shared.go_stale();
    assert!(shared.take_change());
    shared.activate(&spec.git_cwd, &listed);
    assert_eq!(shared.status(), WatchStatus::Stale);
    assert!(shared.take_change(), "and the app still rescans");

    let shared = Shared::new(Box::new(|| {}));
    let (spec, listed) = resolve_spec(&dir, &shared).expect("a repository");
    shared.activate(&spec.git_cwd, &listed);
    assert_eq!(shared.status(), WatchStatus::Active);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ignore_rules_that_change_while_starting_make_the_watch_start_again() {
    let dir = temp_repo("start-rules");
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(dir.join("build").join("out.o"), "built\n").unwrap();
    let shared = Shared::new(Box::new(|| {}));
    let (spec, listed) = resolve_spec(&dir, &shared).expect("a repository");
    assert!(listed.folders.is_empty());

    // Edited after the rules were read but before the watch was armed, so
    // no event reports it.
    std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
    shared.activate(&spec.git_cwd, &listed);
    assert_eq!(shared.status(), WatchStatus::Stale);
    assert!(shared.take_change());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_checkout_replaced_at_the_same_path_makes_the_watch_out_of_date() {
    let dir = temp_repo("replaced");
    let shared = Arc::new(Shared::new(Box::new(|| {})));
    let _ = resolve_spec(&dir, &shared).expect("a repository");
    let watch = RepoWatch {
        root: dir.clone(),
        shared: Arc::clone(&shared),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        _stop: None,
    };
    shared.set_status(WatchStatus::Active);
    assert!(!watch.out_of_date(), "the same folder");

    let moved = dir.with_extension("moved");
    std::fs::rename(&dir, &moved).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    assert!(watch.out_of_date(), "another folder at the same path");
    assert_eq!(watch.status(), WatchStatus::Stale);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&moved);
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn wait_for(watch: &RepoWatch, status: WatchStatus) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if watch.status() == status {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_real_watch_reports_new_files_and_ignore_rule_changes() {
    let dir = temp_repo("real");
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(dir.join("build").join("keep.o"), "old\n").unwrap();
    std::fs::write(dir.join(".gitignore"), "build/\ndist/\n").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let watch = RepoWatch::start(dir.clone(), move || {
        let _ = tx.send(());
    })
    .expect("the watch thread starts");
    assert!(
        wait_for(&watch, WatchStatus::Active),
        "status {:?}",
        watch.status()
    );

    let wait = std::time::Duration::from_secs(10);
    rx.recv_timeout(wait).expect("activation asks for one scan");
    assert!(watch.take_change());

    // Build output in an ignored folder never wakes the app, even in one
    // that appears after the watch started.
    std::fs::write(dir.join("build").join("out.o"), "built\n").unwrap();
    std::fs::write(dir.join("build").join("keep.o"), "rebuilt\n").unwrap();
    std::fs::create_dir(dir.join("dist")).unwrap();
    std::fs::write(dir.join("dist").join("bundle.js"), "built\n").unwrap();
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(1500))
            .is_err(),
        "a write under build/ or dist/ was reported"
    );
    assert!(!watch.take_change());

    std::fs::create_dir(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join("new.txt"), "new\n").unwrap();
    rx.recv_timeout(wait).expect("a new file is reported");
    assert!(watch.take_change());

    std::fs::write(dir.join(".gitignore"), "build/\ndist/\ntmp/\n").unwrap();
    assert!(
        wait_for(&watch, WatchStatus::Stale),
        "status {:?}",
        watch.status()
    );

    drop(watch);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn moving_the_checkout_away_makes_the_watch_start_again() {
    let dir = temp_repo("moved");
    let watch = RepoWatch::start(dir.clone(), || {}).expect("the watch thread starts");
    assert!(
        wait_for(&watch, WatchStatus::Active),
        "status {:?}",
        watch.status()
    );
    let moved = dir.with_extension("moved");
    std::fs::rename(&dir, &moved).unwrap();
    assert!(
        wait_for(&watch, WatchStatus::Stale),
        "status {:?}",
        watch.status()
    );
    drop(watch);
    let _ = std::fs::remove_dir_all(&moved);
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_folder_moved_into_an_ignored_place_stops_reporting() {
    let dir = temp_repo("moved-folder");
    std::fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
    std::fs::create_dir_all(dir.join("staging").join("deep")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let watch = RepoWatch::start(dir.clone(), move || {
        let _ = tx.send(());
    })
    .expect("the watch thread starts");
    assert!(
        wait_for(&watch, WatchStatus::Active),
        "status {:?}",
        watch.status()
    );
    let wait = std::time::Duration::from_secs(10);
    rx.recv_timeout(wait).expect("activation asks for one scan");
    assert!(watch.take_change());

    std::fs::rename(dir.join("staging"), dir.join("dist")).unwrap();
    rx.recv_timeout(wait).expect("the move is reported");
    // Let the move's events settle, then start counting.
    std::thread::sleep(std::time::Duration::from_millis(800));
    while rx.try_recv().is_ok() {}
    let _ = watch.take_change();

    std::fs::write(dir.join("dist").join("bundle.js"), "built\n").unwrap();
    std::fs::write(dir.join("dist").join("deep").join("chunk.js"), "built\n").unwrap();
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(1500))
            .is_err(),
        "a write in the moved, now ignored folder was reported"
    );
    assert!(!watch.take_change());
    assert_eq!(watch.status(), WatchStatus::Active);

    drop(watch);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_edit_to_an_included_config_file_makes_the_watch_out_of_date() {
    let dir = temp_repo("include");
    std::fs::write(dir.join("extra.inc"), "[core]\n\texcludesFile = ignore-a\n").unwrap();
    std::fs::write(dir.join("empty.inc"), "").unwrap();
    git(&dir, &["config", "--add", "include.path", "../extra.inc"]);
    git(&dir, &["config", "--add", "include.path", "../empty.inc"]);
    let files = config_files(&dir, None);
    for name in ["config", "extra.inc", "empty.inc"] {
        assert!(
            files.iter().any(|path| file_name(path) == Some(name)),
            "{name} in {files:?}"
        );
    }

    let shared = Arc::new(Shared::new(Box::new(|| {})));
    let _ = resolve_spec(&dir, &shared).expect("a repository");
    let watch = RepoWatch {
        root: dir.clone(),
        shared: Arc::clone(&shared),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        _stop: None,
    };
    shared.set_status(WatchStatus::Active);
    assert!(!watch.out_of_date());
    // An empty included file can start naming another ignore file.
    let handle = std::fs::File::options()
        .write(true)
        .open(dir.join("empty.inc"))
        .unwrap();
    handle
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(30))
        .unwrap();
    drop(handle);
    assert!(watch.out_of_date(), "an edited included config file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Swap `a/` and `b/` under a running watch, then write only into `folder`.
/// Returns whether that write was reported, or `None` when this file system
/// cannot swap folders.
#[cfg(target_os = "linux")]
fn swap_then_write(folder: &str) -> Option<bool> {
    let dir = temp_repo(&format!("exchange-{folder}"));
    std::fs::create_dir_all(dir.join("a")).unwrap();
    std::fs::create_dir_all(dir.join("b")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let watch = RepoWatch::start(dir.clone(), move || {
        let _ = tx.send(());
    })
    .expect("the watch thread starts");
    assert!(
        wait_for(&watch, WatchStatus::Active),
        "status {:?}",
        watch.status()
    );
    let wait = std::time::Duration::from_secs(10);
    rx.recv_timeout(wait).expect("activation asks for one scan");
    assert!(watch.take_change());

    let a = std::ffi::CString::new(dir.join("a").as_os_str().as_encoded_bytes()).unwrap();
    let b = std::ffi::CString::new(dir.join("b").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: both paths are NUL-terminated and outlive the call.
    let swapped = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if swapped != 0 {
        eprintln!(
            "this file system cannot swap folders: {}",
            std::io::Error::last_os_error()
        );
        let _ = std::fs::remove_dir_all(&dir);
        return None;
    }
    rx.recv_timeout(wait).expect("the swap is reported");
    std::thread::sleep(std::time::Duration::from_millis(500));
    while rx.try_recv().is_ok() {}
    let _ = watch.take_change();

    std::fs::write(dir.join(folder).join("new.txt"), "new\n").unwrap();
    let reported = rx.recv_timeout(wait).is_ok();
    drop(watch);
    let _ = std::fs::remove_dir_all(&dir);
    Some(reported)
}

#[cfg(target_os = "linux")]
#[test]
fn two_folders_that_swap_places_both_stay_watched() {
    // Each folder gets its own run, so a late event from one can never
    // stand in for a missing watch on the other.
    for folder in ["a", "b"] {
        if let Some(reported) = swap_then_write(folder) {
            assert!(reported, "a new file in {folder}/ was not reported");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_folder_that_cannot_be_watched_leaves_timed_scans_in_charge() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: plain syscall with no arguments.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("root can watch any folder");
        return;
    }
    let dir = temp_repo("unreadable");
    let locked = dir.join("src");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let watch = RepoWatch::start(dir.clone(), || {}).expect("the watch thread starts");
    let failed = wait_for(&watch, WatchStatus::Failed);
    let status = watch.status();
    drop(watch);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failed, "status {status:?}");
}
