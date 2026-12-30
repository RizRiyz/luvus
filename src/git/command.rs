//! The one way Luvus starts `git` for the reads it does on its own: DIFF and
//! FILES status, the repository watch, file search, and the git tab.
//!
//! Git reads the config of whatever repository it finds, and some settings
//! name a program to run. A project you clone or download must not be able to
//! run one just because Luvus looked at it, so every call sets:
//!
//! - `safe.bareRepository=explicit`: a project can commit a folder laid out as
//!   a bare repository, with its own config. Without this, Git uses that folder
//!   as the repository whenever the working folder is inside it. Git 2.38 and
//!   later honor it; older Git ignores the setting.
//! - `core.fsmonitor=` (empty): never a file-monitor command. Empty rather
//!   than `false`, because Git before 2.36 reads the value as a program path
//!   and would start a program named `false`; every version reads empty as off.
//! - `log.showSignature=false`: `git log` never runs a signature program.
//! - `--no-optional-locks` and `diff.autoRefreshIndex=false`: neither `status`
//!   nor `diff` rewrites the index. That write would wake the repository watch
//!   for one more scan, and its lock can make the user's own Git command fail.
//!
//! Commands that print a diff also pass `--no-ext-diff --no-textconv`, which
//! belong to the diff commands themselves.
//!
//! Git still trusts the `.git/config` of a repository you open. A downloaded
//! archive that contains `.git/` can name a clean filter that `status` runs,
//! and no option turns that off.

use std::process::Command;

/// Global options for every `git` that Luvus starts on its own.
pub(crate) const BACKGROUND_OPTIONS: [&str; 9] = [
    "--no-optional-locks",
    "-c",
    "diff.autoRefreshIndex=false",
    "-c",
    "core.fsmonitor=",
    "-c",
    "safe.bareRepository=explicit",
    "-c",
    "log.showSignature=false",
];

/// Variables that make Git use another repository than the working folder.
/// Test fixtures remove them, so a test run from a Git hook (which exports
/// `GIT_DIR`) never writes to that repository.
#[cfg(test)]
pub(crate) const REPOSITORY_ENV: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

/// A `git` command with [`BACKGROUND_OPTIONS`] already set.
pub(crate) fn background() -> Command {
    let mut command = Command::new("git");
    command.args(BACKGROUND_OPTIONS);
    command
}

// The fixtures use shell scripts and Unix paths.
#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::background;

    /// A temporary folder, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("luvus-git-command-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs in `dir` only: no global or system config, and no repository
    /// chosen by the environment (a `GIT_DIR` exported by a Git hook would
    /// otherwise point every fixture at that repository).
    fn isolated(mut command: Command, dir: &Path) -> Command {
        command
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for name in super::REPOSITORY_ENV {
            command.env_remove(name);
        }
        command
    }

    /// Plain Git, as the user would run it.
    fn plain(dir: &Path) -> Command {
        isolated(Command::new("git"), dir)
    }

    /// Git as Luvus runs it in the background.
    fn ours(dir: &Path) -> Command {
        isolated(background(), dir)
    }

    fn plain_git(dir: &Path, args: &[&str]) {
        let output = plain(dir).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    /// A script that creates `marker` when run.
    fn marker_program(path: &Path, marker: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        write(
            path,
            &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        );
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn committed_repository(root: &Path) -> PathBuf {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        plain_git(&repo, &["init", "-q"]);
        plain_git(&repo, &["config", "user.email", "t@t"]);
        plain_git(&repo, &["config", "user.name", "t"]);
        write(&repo.join("same"), "a\n");
        write(&repo.join("edited"), "x\n");
        plain_git(&repo, &["add", "same", "edited"]);
        plain_git(&repo, &["commit", "-qm", "init"]);
        repo
    }

    /// A folder committed to look like a bare repository, as a cloned project
    /// could ship it: its config names a clean filter and a file monitor that
    /// would each create `marker` if Git ran them.
    fn embedded_bare_repository(root: &Path, marker: &Path) -> PathBuf {
        let program = format!("touch '{}'", marker.display());
        let bare = root.join("sub");
        write(&bare.join("HEAD"), "ref: refs/heads/main\n");
        write(
            &bare.join("config"),
            &format!(
                "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = .\n\
                 \tfsmonitor = {program}\n[filter \"x\"]\n\tclean = {program}\n"
            ),
        );
        write(&bare.join("info").join("attributes"), "* filter=x\n");
        std::fs::create_dir_all(bare.join("objects")).unwrap();
        std::fs::create_dir_all(bare.join("refs").join("heads")).unwrap();
        write(&bare.join("file.txt"), "data\n");
        bare
    }

    #[test]
    fn background_git_refuses_a_bare_repository_committed_inside_a_project() {
        let scratch = Scratch::new("embedded-bare");
        let marker = scratch.0.join("RAN");
        let bare = embedded_bare_repository(&scratch.0, &marker);
        // Control: plain Git does use the folder as a repository.
        let control = plain(&bare)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&control.stdout).trim(), "true");
        // Git before 2.38 ignores `safe.bareRepository`, so it has nothing to
        // refuse there (Ubuntu 22.04 ships 2.34).
        let supported = !plain(&bare)
            .args([
                "-c",
                "safe.bareRepository=explicit",
                "rev-parse",
                "--git-dir",
            ])
            .output()
            .unwrap()
            .status
            .success();
        if !supported {
            eprintln!("skipped: this Git ignores safe.bareRepository");
            return;
        }

        let status = ours(&bare)
            .args(["status", "--porcelain=v2"])
            .output()
            .unwrap();
        let files = ours(&bare)
            .args(["ls-files", "-co", "--exclude-standard"])
            .output()
            .unwrap();

        assert!(!status.status.success());
        assert!(!files.status.success());
        assert!(!marker.exists(), "repository data started a program");
    }

    #[test]
    fn background_git_never_runs_a_file_monitor_from_repository_config() {
        let scratch = Scratch::new("fsmonitor");
        let marker = scratch.0.join("RAN");
        let repo = committed_repository(&scratch.0);
        let program = scratch.0.join("monitor.sh");
        marker_program(&program, &marker);
        plain_git(
            &repo,
            &["config", "core.fsmonitor", program.to_str().unwrap()],
        );
        // Control: plain `git status` starts the configured program.
        let _ = plain(&repo)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(marker.exists(), "control: plain git status did not run it");
        std::fs::remove_file(&marker).unwrap();

        let status = ours(&repo)
            .args(["status", "--porcelain=v2"])
            .output()
            .unwrap();

        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert!(!marker.exists(), "git status started the file monitor");
    }

    #[test]
    fn background_git_diff_leaves_the_index_alone() {
        let scratch = Scratch::new("refresh");
        let repo = committed_repository(&scratch.0);
        let index = repo.join(".git").join("index");
        let before = std::fs::read(&index).unwrap();
        // Only the time changes on one file; the other really changes.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(repo.join("same"))
            .unwrap()
            .set_modified(later)
            .unwrap();
        write(&repo.join("edited"), "x\ny\n");

        let diff = ours(&repo)
            .args(["diff", "--numstat", "--no-ext-diff", "--no-textconv"])
            .output()
            .unwrap();

        assert!(diff.status.success());
        assert_eq!(String::from_utf8_lossy(&diff.stdout), "1\t0\tedited\n");
        assert_eq!(
            std::fs::read(&index).unwrap(),
            before,
            "the index was rewritten"
        );
    }

    #[test]
    fn background_git_log_never_runs_a_signature_program() {
        let scratch = Scratch::new("signature");
        let marker = scratch.0.join("RAN");
        let repo = committed_repository(&scratch.0);
        // `log.showSignature` makes `git log` run the signature program for
        // every commit, signed or not, when the commit has a signature header.
        plain_git(&repo, &["config", "log.showSignature", "true"]);
        let program = scratch.0.join("gpg.sh");
        marker_program(&program, &marker);
        plain_git(&repo, &["config", "gpg.program", program.to_str().unwrap()]);
        // A signature header, so plain `git log` would call the program.
        let raw = plain(&repo)
            .args(["cat-file", "commit", "HEAD"])
            .output()
            .unwrap()
            .stdout;
        let text = String::from_utf8(raw).unwrap();
        let (headers, message) = text.split_once("\n\n").unwrap();
        let signed = format!(
            "{headers}\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n -----END PGP SIGNATURE-----\n\n{message}"
        );
        let mut hash = plain(&repo)
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            hash.stdin
                .take()
                .unwrap()
                .write_all(signed.as_bytes())
                .unwrap();
        }
        let oid = String::from_utf8(hash.wait_with_output().unwrap().stdout).unwrap();
        plain_git(&repo, &["update-ref", "HEAD", oid.trim()]);
        // Control: plain `git log` does start the program here.
        let _ = plain(&repo)
            .args(["log", "--no-color", "-n1", "--pretty=format:%h %s"])
            .output()
            .unwrap();
        assert!(
            marker.exists(),
            "control: plain git log did not run the program"
        );
        std::fs::remove_file(&marker).unwrap();

        let log = ours(&repo)
            .args(["log", "--no-color", "-n1", "--pretty=format:%h %s"])
            .output()
            .unwrap();

        assert!(
            log.status.success(),
            "{}",
            String::from_utf8_lossy(&log.stderr)
        );
        assert!(!marker.exists(), "git log started the signature program");
    }
}
