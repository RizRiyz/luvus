/// `repo_check` reports `Repo` inside a work tree and `NotRepo` outside
/// one, matching `is_repo`'s existing bool for those two cases (issue/67).
#[test]
fn repo_check_matches_is_repo_for_repo_and_non_repo() {
    use super::{is_repo, repo_check, RepoCheck};

    let dir = std::env::temp_dir().join(format!("luvus-rc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(is_repo(&dir));
    assert!(matches!(repo_check(&dir), RepoCheck::Repo));

    let outside = std::env::temp_dir().join(format!("luvus-rc-not-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&outside).unwrap();
    assert!(!is_repo(&outside));
    assert!(matches!(repo_check(&outside), RepoCheck::NotRepo));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

/// Plain Git for a test fixture: no global or system config, and never a
/// repository chosen by the environment.
fn fixture_git(dir: &std::path::Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    command
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for name in crate::git::command::REPOSITORY_ENV {
        command.env_remove(name);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Luvus's own Git calls inherit the environment. When it names another
/// repository, a test of those calls would act on that repository instead.
fn repository_chosen_by_environment() -> bool {
    let chosen = crate::git::command::REPOSITORY_ENV
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    if chosen {
        eprintln!("skipped: a GIT_DIR-style variable is set");
    }
    chosen
}

/// A bare repository is not a work tree. Background Git refuses to open
/// it, and that must stay a quiet `NotRepo`, so the git tab can still use
/// a linked checkout the pane moved into.
#[test]
fn repo_check_treats_a_bare_repository_as_not_a_repo() {
    use super::{repo_check, RepoCheck};
    if repository_chosen_by_environment() {
        return;
    }

    let root = std::env::temp_dir().join(format!("luvus-rc-bare-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    fixture_git(&root, &["init", "-q", "--bare", "repo.git"]);

    assert!(matches!(
        repo_check(&root.join("repo.git")),
        RepoCheck::NotRepo
    ));

    let _ = std::fs::remove_dir_all(&root);
}

/// A worktree whose main repository is bare (the `.git` → `.bare` layout)
/// can still be listed and removed from that main entry, even though
/// background Git refuses to discover a bare repository on its own.
#[test]
fn worktrees_of_a_bare_main_repository_can_be_removed() {
    use super::{repo_worktrees, worktree_remove, worktrees};
    if repository_chosen_by_environment() {
        return;
    }

    let root = std::env::temp_dir().join(format!("luvus-wt-bare-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // Start from a commit: Git before 2.42 cannot add a worktree to a
    // repository whose HEAD has none.
    fixture_git(&root, &["init", "-q", "--initial-branch=main", "source"]);
    fixture_git(
        &root.join("source"),
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "i",
        ],
    );
    fixture_git(&root, &["clone", "-q", "--bare", "source", ".bare"]);
    std::fs::write(root.join(".git"), "gitdir: ./.bare\n").unwrap();
    fixture_git(&root, &["worktree", "add", "-q", "main", "main"]);
    fixture_git(
        &root.join("main"),
        &["worktree", "add", "-q", "-b", "feature", "../feature"],
    );
    let feature = root.join("feature");

    // The removal flow finds the main entry from the linked checkout.
    let bare = worktrees(&feature)
        .unwrap()
        .into_iter()
        .find(|worktree| worktree.is_main)
        .unwrap()
        .path;
    assert!(repo_worktrees(&bare)
        .unwrap()
        .iter()
        .any(|worktree| worktree.branch.as_deref() == Some("feature")));
    worktree_remove(&bare, &feature).unwrap();
    assert!(!feature.exists());

    let _ = std::fs::remove_dir_all(&root);
}

/// A `.git` with a malformed config makes `git rev-parse` exit non-zero
/// for a reason that isn't "not a git repository". That's a real problem,
/// not an ordinary non-repo folder, so it must surface as `Error`, not
/// get folded into the same silent `NotRepo`.
#[test]
fn repo_check_surfaces_malformed_git_config_as_error() {
    use super::{repo_check, RepoCheck};

    let dir = std::env::temp_dir().join(format!("luvus-rc-badcfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::process::Command::new("git")
        .args(["init", "-q", dir.to_str().unwrap()])
        .output()
        .unwrap();
    std::fs::write(dir.join(".git/config"), "[core\n").unwrap(); // unterminated section

    match repo_check(&dir) {
        RepoCheck::Error(e) => assert!(!e.is_empty()),
        _ => panic!("expected Error for a malformed git config"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The origin slug parser accepts ssh + https GitHub URLs and rejects others,
/// so PRs/Issues pin to the repo you're in (not gh's default base repo).
#[test]
fn github_slug_parses_ssh_and_https() {
    use super::parse_github_slug;
    assert_eq!(
        parse_github_slug("git@github.com:RizRiyz/luvus.git").as_deref(),
        Some("RizRiyz/luvus")
    );
    assert_eq!(
        parse_github_slug("https://github.com/RizRiyz/luvus.git").as_deref(),
        Some("RizRiyz/luvus")
    );
    assert_eq!(
        parse_github_slug("https://github.com/RizRiyz/luvus").as_deref(),
        Some("RizRiyz/luvus")
    );
    // Non-GitHub host → None (fall back to gh's cwd resolution).
    assert_eq!(parse_github_slug("git@gitlab.com:me/proj.git"), None);
    assert_eq!(parse_github_slug("https://github.com/"), None);
}

#[test]
fn tree_status_maps_changes_and_dirties_parents() {
    // A throwaway repo with a modified + an untracked file in a subdir.
    let dir = std::env::temp_dir().join(format!("luvus-gs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let g = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
    };
    g(&["init", "-q"]);
    g(&["config", "user.email", "t@t"]);
    g(&["config", "user.name", "t"]);
    // Git for Windows ships `core.autocrlf=true` system-wide; keep checkouts byte-exact.
    g(&["config", "core.autocrlf", "false"]);
    std::fs::write(dir.join("src/a.rs"), b"one\n").unwrap();
    g(&["add", "-A"]);
    g(&["commit", "-qm", "init"]);
    std::fs::write(dir.join("src/a.rs"), b"one\ntwo\n").unwrap(); // modified
    std::fs::write(dir.join("src/b.rs"), b"new\n").unwrap(); // untracked
    let map = super::tree_status(&dir);
    let canon = std::fs::canonicalize(&dir).unwrap();
    assert_eq!(
        map.get(&canon.join("src/a.rs")).copied(),
        Some(super::FileStatus::Modified)
    );
    assert_eq!(
        map.get(&canon.join("src/b.rs")).copied(),
        Some(super::FileStatus::Untracked)
    );
    // the `src` dir is marked dirty (contains changes)
    assert_eq!(
        map.get(&canon.join("src")).copied(),
        Some(super::FileStatus::DirDirty)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
use super::*;

#[test]
fn commit_log_always_requests_plain_output() {
    let args = commit_log_args("-n100", "--pretty=format:%h", true);
    assert!(args.contains(&"--no-color"));
    assert!(args.contains(&"--graph"));
    assert!(args.contains(&"--all"));
}

#[test]
fn colored_git_graph_is_sanitized_before_rendering() {
    let raw = "\x1b[31m* \x1b[0mabc1234\x1fsubject\x1fauthor\x1f2 days ago\x1f\x1b[32m(HEAD -> main)\x1b[0m\n";
    let commits = parse_commits(raw);
    assert_eq!(commits.len(), 1);
    let commit = &commits[0];
    assert_eq!(commit.graph, "* ");
    assert_eq!(commit.sha, "abc1234");
    assert_eq!(commit.subject, "subject");
    assert_eq!(commit.refs, "(HEAD -> main)");
    assert!(
        [
            commit.graph.as_str(),
            commit.sha.as_str(),
            commit.subject.as_str(),
            commit.author.as_str(),
            commit.when.as_str(),
            commit.refs.as_str(),
        ]
        .iter()
        .all(|field| !field.contains('\x1b')),
        "native Git UI fields must never receive ANSI escapes"
    );
}

#[test]
fn parses_remote_forms() {
    assert_eq!(
        parse_remote("git@github.com:owner/repo.git"),
        (Some("github.com".into()), Some("owner/repo".into()))
    );
    assert_eq!(
        parse_remote("https://github.com/owner/repo.git"),
        (Some("github.com".into()), Some("owner/repo".into()))
    );
    assert_eq!(
        parse_remote("https://gitlab.com/group/sub/repo"),
        (Some("gitlab.com".into()), Some("group/sub/repo".into()))
    );
}

#[test]
fn parses_shortlog() {
    let out = "     8\tAda <ada@x.com>\n     3\tLin <lin@y.com>\n";
    let c = parse_contributors(out);
    assert_eq!(c.len(), 2);
    assert_eq!(c[0].name, "Ada");
    assert_eq!(c[0].email, "ada@x.com");
    assert_eq!(c[0].commits, 8);
}

#[test]
fn parses_worktree_porcelain() {
    let out = "\
worktree /repo/main
HEAD aaaa1111
branch refs/heads/main

worktree /repo/../wt-feature
HEAD bbbb2222
branch refs/heads/feature

worktree /repo/detached
HEAD cccc3333
detached
";
    let wts = parse_worktrees(out.lines());
    assert_eq!(wts.len(), 3);
    assert!(wts[0].is_main, "first listed worktree is the main one");
    assert_eq!(wts[0].branch.as_deref(), Some("main"));
    assert!(!wts[0].bare);
    assert_eq!(wts[1].branch.as_deref(), Some("feature"));
    assert!(!wts[1].is_main);
    assert_eq!(wts[2].branch, None, "detached worktree has no branch");
    assert_eq!(wts[2].head, "cccc3333");
}

#[test]
fn parses_bare_worktree_entry() {
    // A bare clone lists the repo itself first, flagged `bare` — it has no
    // working files, so callers offering checkouts to open must skip it.
    let out = "\
worktree /repo.git
bare

worktree /repo-wt
HEAD dddd4444
branch refs/heads/main
";
    let wts = parse_worktrees(out.lines());
    assert_eq!(wts.len(), 2);
    assert!(wts[0].bare);
    assert!(wts[0].is_main);
    assert!(!wts[1].bare);
    assert_eq!(wts[1].branch.as_deref(), Some("main"));
}

#[test]
fn parses_nul_terminated_porcelain_with_newline_in_path() {
    // `--porcelain -z` (git ≥ 2.36) NUL-terminates every field and puts an
    // empty field between worktrees, exactly so a path holding a newline
    // survives — the newline-delimited form would split it into two junk
    // lines and the checkout would silently vanish from the list.
    let out = "worktree /repo/main\0HEAD aaaa1111\0branch refs/heads/main\0\0\
worktree /repo/odd\nname\0HEAD bbbb2222\0branch refs/heads/odd\0\0";
    let wts = parse_worktrees(out.split('\0'));
    assert_eq!(wts.len(), 2);
    assert!(wts[0].is_main);
    assert_eq!(wts[0].branch.as_deref(), Some("main"));
    assert_eq!(wts[1].path, PathBuf::from("/repo/odd\nname"));
    assert_eq!(wts[1].branch.as_deref(), Some("odd"));
    assert_eq!(wts[1].head, "bbbb2222");
}

#[test]
fn worktrees_lists_a_checkout_whose_path_contains_a_newline() {
    // End to end against the installed git: a linked worktree at a path
    // with an embedded newline is listed with its path intact (via `-z`).
    // Skipped, not failed, where git refuses such a path outright.
    let base = std::env::temp_dir().join(format!("luvus-wtnl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &Path, args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let odd = base.join("odd\nname");
    let added = git(
        &repo,
        &["worktree", "add", "-q", &odd.to_string_lossy(), "-b", "odd"],
    );
    if !added.status.success() {
        let _ = std::fs::remove_dir_all(&base);
        return;
    }
    let wts = worktrees(&repo).unwrap();
    let listed = wts
        .iter()
        .find(|w| w.branch.as_deref() == Some("odd"))
        .expect("newline-path worktree is listed");
    assert_eq!(
        std::fs::canonicalize(&listed.path).unwrap(),
        std::fs::canonicalize(&odd).unwrap()
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_and_repo_share_common_dir() {
    // A repo and a worktree of it resolve to the same git common dir — the
    // grouping key the sidebar nests on (docs/18 WT).
    let base = std::env::temp_dir().join(format!("luvus-wtcommon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &Path, args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let wt = base.join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );

    let a = common_dir(&repo);
    let b = common_dir(&wt);
    assert!(a.is_some(), "repo has a common dir");
    assert_eq!(a, b, "the worktree shares the repo's common dir");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn integrate_branch_merges_clean_then_flags_a_conflict() {
    // ORCH-6: a non-overlapping branch integrates cleanly; a branch that
    // clashes with already-integrated work is reported as a conflict and
    // aborted — and the user's own checkout is never touched throughout.
    let base_dir = std::env::temp_dir().join(format!("luvus-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    let repo = base_dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let g = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
    };
    let write = |name: &str, content: &str| std::fs::write(repo.join(name), content).unwrap();

    g(&["init", "-q", "-b", "main"]);
    g(&["config", "user.email", "t@t"]);
    g(&["config", "user.name", "t"]);
    // Git for Windows ships `core.autocrlf=true` system-wide; keep checkouts byte-exact.
    g(&["config", "core.autocrlf", "false"]);
    write("X", "base\n");
    g(&["add", "."]);
    g(&["commit", "-q", "-m", "base"]);
    // feat1: changes X and adds A.
    g(&["checkout", "-q", "-b", "feat1"]);
    write("X", "one\n");
    write("A", "a\n");
    g(&["add", "."]);
    g(&["commit", "-q", "-m", "feat1"]);
    // feat2: changes X differently, off the same base.
    g(&["checkout", "-q", "main"]);
    g(&["checkout", "-q", "-b", "feat2"]);
    write("X", "two\n");
    g(&["add", "."]);
    g(&["commit", "-q", "-m", "feat2"]);
    g(&["checkout", "-q", "main"]);

    let integ_dir = base_dir.join("integ");
    // feat1 integrates cleanly.
    let r1 = integrate_branch(&repo, &integ_dir, "luvus/integration", "main", "feat1").unwrap();
    let MergeOutcome::Merged { commit } = r1 else {
        panic!("expected a clean merge")
    };
    assert!(
        commit.len() >= 40 && commit.chars().all(|ch| ch.is_ascii_hexdigit()),
        "integration commit is reported"
    );
    // The user's checkout is untouched (still main, X == base).
    assert_eq!(std::fs::read_to_string(repo.join("X")).unwrap(), "base\n");

    // feat2 now conflicts with the integrated feat1 change to X.
    let r2 = integrate_branch(&repo, &integ_dir, "luvus/integration", "main", "feat2").unwrap();
    match r2 {
        MergeOutcome::Conflict(files) => {
            assert!(
                files.iter().any(|f| f == "X"),
                "X should conflict: {files:?}"
            )
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
    // Still untouched after the aborted merge.
    assert_eq!(std::fs::read_to_string(repo.join("X")).unwrap(), "base\n");

    let _ = std::fs::remove_dir_all(&base_dir);
}
