use std::sync::atomic::AtomicUsize;

use super::*;

fn spec() -> Spec {
    let top = PathBuf::from("/repo");
    Spec {
        top: top.clone(),
        roots: vec![top.clone()],
        git_dirs: vec![top.join(".git")],
        ignored: [top.join("target"), top.join("web").join("node_modules")]
            .into_iter()
            .collect(),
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
        assert_eq!(classify(&spec, &at(path)), Relevance::Ignore, "{path}");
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
        assert_eq!(classify(&spec, &at(path)), Relevance::Change, "{path}");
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
        assert_eq!(classify(&spec, &at(path)), Relevance::Ignore, "{path}");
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
        assert_eq!(classify(&spec, &at(path)), Relevance::IgnoreRules, "{path}");
    }
}

#[test]
fn a_linked_worktree_watches_its_own_and_the_shared_git_folder() {
    let spec = Spec {
        top: at("/wt"),
        roots: vec![at("/wt"), at("/main/.git")],
        git_dirs: vec![at("/main/.git/worktrees/wt"), at("/main/.git")],
        ignored: HashSet::new(),
    };
    assert_eq!(
        classify(&spec, &at("/main/.git/worktrees/wt/index")),
        Relevance::Change
    );
    assert_eq!(
        classify(&spec, &at("/main/.git/refs/heads/feature")),
        Relevance::Change
    );
    assert_eq!(
        classify(&spec, &at("/main/.git/objects/ab/cd")),
        Relevance::Ignore
    );
    assert_eq!(classify(&spec, &at("/wt/src/lib.rs")), Relevance::Change);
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
    let dir = std::env::temp_dir().join(format!(
        "luvus-repo-watch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(dir.join("build").join("keep.o"), "old\n").unwrap();
    std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
    let mut init = std::process::Command::new("git");
    init.args(["init", "-q"]).current_dir(&dir);
    if cfg!(unix) {
        init.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    let status = init.status().unwrap();
    assert!(status.success());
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

    // Build output in an ignored folder never wakes the app.
    std::fs::write(dir.join("build").join("out.o"), "built\n").unwrap();
    std::fs::write(dir.join("build").join("keep.o"), "rebuilt\n").unwrap();
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(1500))
            .is_err(),
        "a write under build/ was reported"
    );
    assert!(!watch.take_change());

    std::fs::create_dir(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join("new.txt"), "new\n").unwrap();
    rx.recv_timeout(wait).expect("a new file is reported");
    assert!(watch.take_change());

    std::fs::write(dir.join(".gitignore"), "build/\ndist/\n").unwrap();
    assert!(
        wait_for(&watch, WatchStatus::Stale),
        "status {:?}",
        watch.status()
    );

    drop(watch);
    let _ = std::fs::remove_dir_all(&dir);
}
