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
fn ignored() -> HashSet<PathBuf> {
    [
        PathBuf::from("target"),
        PathBuf::from("web").join("node_modules"),
    ]
    .into_iter()
    .collect()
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
    let none = HashSet::new();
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
    let spec = resolve_spec(&dir, &shared).expect("a repository");
    assert!(shared.ignored().is_empty(), "no ignored folder exists yet");

    for folder in ["dist", "node_modules", "src"] {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
    }
    let appeared: Vec<PathBuf> = ["dist", "node_modules", "src"]
        .iter()
        .map(|folder| spec.top.join(folder))
        .collect();
    shared.note_new_folders(&spec, &appeared);

    let relevance = |path: &Path| classify(&spec, &shared.ignored(), path);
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
    assert!(watch.skips("web/node_modules"));
    assert!(watch.skips("web/node_modules/pkg/index.js"));
    assert!(!watch.skips("web/src/app.ts"));
    assert!(!watch.skips("web"));
}

#[test]
fn an_edit_to_the_global_ignore_file_makes_the_watch_start_again() {
    let dir = temp_repo("global-ignore");
    let file = dir.join("global-ignore");
    let stamp = |watch: &RepoWatch| {
        *watch.shared.excludes.lock().unwrap() = Some((file.clone(), modified(&file)));
    };

    let watch = RepoWatch::for_test(dir.clone(), WatchStatus::Active, false);
    stamp(&watch);
    assert!(!watch.global_ignore_changed(), "no file yet, no change");
    std::fs::write(&file, "*.tmp\n").unwrap();
    assert!(watch.global_ignore_changed(), "a new global ignore file");
    assert_eq!(watch.status(), WatchStatus::Stale);

    let watch = RepoWatch::for_test(dir.clone(), WatchStatus::Active, false);
    stamp(&watch);
    assert!(!watch.global_ignore_changed());
    let handle = std::fs::File::options().write(true).open(&file).unwrap();
    handle
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(30))
        .unwrap();
    drop(handle);
    assert!(
        watch.global_ignore_changed(),
        "an edited global ignore file"
    );
    let _ = std::fs::remove_dir_all(&dir);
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

#[cfg(target_os = "linux")]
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
