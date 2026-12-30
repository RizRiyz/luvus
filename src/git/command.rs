//! The one way Luvus starts `git` for the reads it does on its own: DIFF and
//! FILES status, the repository watch, file search, and the git tab.
//!
//! Git reads the config of whatever repository it finds, and some settings
//! name a program to run. A project you clone or download must not be able to
//! run one just because Luvus looked at it, so every call sets:
//!
//! - `safe.bareRepository=explicit`: a project can commit a folder laid out as
//!   a bare repository, with its own config. Without this, Git uses that folder
//!   as the repository whenever the working folder is inside it.
//! - `core.fsmonitor=false`: never a file-monitor command.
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
    "core.fsmonitor=false",
    "-c",
    "safe.bareRepository=explicit",
    "-c",
    "log.showSignature=false",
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

    /// Plain Git, isolated from the user's global and system config.
    fn plain_git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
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
        let plain = std::process::Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(&bare)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&plain.stdout).trim(), "true");

        let status = background()
            .args(["status", "--porcelain=v2"])
            .current_dir(&bare)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        let files = background()
            .args(["ls-files", "-co", "--exclude-standard"])
            .current_dir(&bare)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();

        assert!(!status.status.success());
        assert!(!files.status.success());
        assert!(!marker.exists(), "repository data started a program");
    }

    #[test]
    fn background_git_diff_leaves_the_index_alone() {
        let scratch = Scratch::new("refresh");
        let repo = scratch.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        plain_git(&repo, &["init", "-q"]);
        write(&repo.join("same"), "a\n");
        write(&repo.join("edited"), "x\n");
        plain_git(&repo, &["add", "same", "edited"]);
        plain_git(
            &repo,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "init",
            ],
        );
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

        let diff = background()
            .args(["diff", "--numstat", "--no-ext-diff", "--no-textconv"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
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
        let repo = scratch.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        plain_git(&repo, &["init", "-q"]);
        plain_git(&repo, &["config", "user.email", "t@t"]);
        plain_git(&repo, &["config", "user.name", "t"]);
        write(&repo.join("a"), "a\n");
        plain_git(&repo, &["add", "a"]);
        plain_git(&repo, &["commit", "-qm", "a"]);
        // `log.showSignature` makes `git log` run the signature program for
        // every commit, signed or not, when the commit has a signature header.
        plain_git(&repo, &["config", "log.showSignature", "true"]);
        let program = scratch.0.join("gpg.sh");
        write(
            &program,
            &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        );
        plain_git(&repo, &["config", "gpg.program", program.to_str().unwrap()]);
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A signature header, so plain `git log` would call the program.
        let raw = std::process::Command::new("git")
            .args(["cat-file", "commit", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .stdout;
        let text = String::from_utf8(raw).unwrap();
        let (headers, message) = text.split_once("\n\n").unwrap();
        let signed = format!(
            "{headers}\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n -----END PGP SIGNATURE-----\n\n{message}"
        );
        let mut hash = std::process::Command::new("git")
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .current_dir(&repo)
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
        let _ = std::process::Command::new("git")
            .args(["log", "--no-color", "-n1", "--pretty=format:%h %s"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            marker.exists(),
            "control: plain git log did not run the program"
        );
        std::fs::remove_file(&marker).unwrap();

        let log = background()
            .args(["log", "--no-color", "-n1", "--pretty=format:%h %s"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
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
