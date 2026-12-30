//! `luvus module install owner/repo[/sub]` (docs/13 MOD-4): shallow-clone a git
//! source into a staging dir, **preview every command + confirm**, run
//! `[[build]]` without `LUVUS_*` variables, verify the manifest didn't change, then
//! atomically move it into the managed modules dir with a pinned commit. The CLI
//! registers the result over the socket. Rolls back the staging dir on any error.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};

use super::manifest::{ModuleManifest, MANIFEST_FILE};
use super::paths;

#[derive(Debug)]
pub struct Installed {
    pub root: PathBuf,
    pub source: String,
    pub id: String,
    pub git_ref: Option<String>,
}

/// Identity fence captured before downloading an update.
#[derive(Clone, serde::Deserialize)]
pub struct UpdateTarget {
    pub id: String,
    pub root: PathBuf,
    pub source: String,
    #[serde(default)]
    pub git_ref: Option<String>,
}

impl UpdateTarget {
    pub fn from_module(module: &super::InstalledModule) -> Result<Self> {
        let target = Self {
            id: module.id.clone(),
            root: module.root.clone(),
            source: module.source.clone().ok_or_else(|| {
                anyhow!("linked modules must be updated in their own working directory")
            })?,
            git_ref: module.git_ref.clone(),
        };
        target.spec()?;
        Ok(target)
    }

    pub fn spec(&self) -> Result<&str> {
        if !is_removable(&self.root) {
            bail!("linked modules must be updated in their own working directory");
        }
        self.source
            .rsplit_once('@')
            .map(|(spec, _)| spec)
            .filter(|spec| !spec.is_empty())
            .ok_or_else(|| anyhow!("module has no pinned install source"))
    }
}

/// Build a replacement separately; never modify the registered checkout.
pub fn update(target: &UpdateTarget, git_ref: Option<&str>, yes: bool) -> Result<Installed> {
    let spec = target.spec()?;
    let (url, slug, sub) = parse_spec(spec)?;
    let staging = paths::staging_dir();
    fs::create_dir_all(paths::git_base()).context("create managed modules dir")?;
    let result = install_inner(
        &url,
        &slug,
        &sub,
        git_ref.or(target.git_ref.as_deref()),
        yes,
        &staging,
        spec,
        Some(&target.id),
    );
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

/// Clone, build, and stage a module; returns where it landed + its pinned source.
pub fn install(spec: &str, git_ref: Option<&str>, yes: bool) -> Result<Installed> {
    let (url, slug, sub) = parse_spec(spec)?;
    let staging = paths::staging_dir();
    if let Some(parent) = staging.parent() {
        fs::create_dir_all(parent).context("create managed modules dir")?;
    }
    let result = install_inner(&url, &slug, &sub, git_ref, yes, &staging, spec, None);
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

/// Uninstall guard helper: a path is only deletable by `module uninstall` if
/// it's a managed git checkout.
pub fn is_removable(root: &Path) -> bool {
    paths::is_managed_git_path(root)
}

#[allow(clippy::too_many_arguments)]
fn install_inner(
    url: &str,
    slug: &str,
    sub: &str,
    git_ref: Option<&str>,
    yes: bool,
    staging: &Path,
    spec: &str,
    expected_id: Option<&str>,
) -> Result<Installed> {
    if git_ref.is_some_and(|value| value.is_empty() || value.starts_with('-')) {
        bail!("invalid git ref");
    }
    // 1. Shallow clone.
    git(&["clone", "--depth", "1", url, &staging.to_string_lossy()])
        .with_context(|| format!("git clone {url}"))?;
    if let Some(r) = git_ref {
        git(&[
            "-C",
            &staging.to_string_lossy(),
            "fetch",
            "--depth",
            "1",
            "origin",
            r,
        ])
        .with_context(|| format!("fetch ref {r}"))?;
        git(&["-C", &staging.to_string_lossy(), "checkout", "FETCH_HEAD"])
            .with_context(|| format!("checkout ref {r}"))?;
    }

    let module_root = if sub.is_empty() {
        staging.to_path_buf()
    } else {
        staging.join(sub)
    };

    // 2. Load + validate the manifest, and snapshot it for the immutability check.
    let manifest_path = ModuleManifest::path(&module_root);
    let before = fs::read(&manifest_path)
        .with_context(|| format!("no {MANIFEST_FILE} at {}", module_root.display()))?;
    let manifest = ModuleManifest::load(&module_root).map_err(|e| anyhow!("{e}"))?;
    if expected_id.is_some_and(|id| id != manifest.id) {
        bail!("updated manifest changed module id — refusing to update");
    }
    let sha = git_capture(&["-C", &staging.to_string_lossy(), "rev-parse", "HEAD"])?;
    let sha = sha.trim().to_string();

    // 3. Preview + confirm.
    print_preview(spec, &sha, &manifest, expected_id.is_some());
    if !yes && !confirm()? {
        bail!("aborted");
    }

    // 4. Run [[build]] without LUVUS_*/BOHAY_* variables (see `run_build`).
    // A step gated to other platforms is skipped, so one manifest can carry
    // both a `npm.cmd` step for Windows and a `make` step for Unix.
    for b in &manifest.build {
        if !super::manifest::allowed_on(b.platforms.as_ref()) {
            continue;
        }
        run_build(&module_root, &b.command)
            .with_context(|| format!("build step {:?} failed", b.command))?;
    }

    // 5. The selected manifest must not have changed during the build. Resolve
    // it again because a build that started from the legacy filename could add
    // a higher-priority luvus-module.toml without touching the checked bytes.
    verify_manifest_unchanged(&module_root, &manifest_path, &before)?;

    // 6. Atomically move into the managed dir.
    // Updates need a distinct checkout even when the commit did not change:
    // running panes/commands may still have the old checkout as their CWD.
    let hash = if expected_id.is_some() {
        format!(
            "{}-{}",
            short(&sha),
            crate::terminal::backend::random_id().map_err(|e| anyhow!(e))?
        )
    } else {
        short(&sha)
    };
    let dest = paths::git_dir(slug, &hash);
    if dest.exists() {
        if expected_id.is_some() {
            bail!("replacement checkout already exists");
        }
        let _ = fs::remove_dir_all(&dest);
    }
    fs::rename(&module_root, &dest).with_context(|| format!("move into {}", dest.display()))?;
    // If we moved a subdir out, drop the rest of the clone.
    if !sub.is_empty() {
        let _ = fs::remove_dir_all(staging);
    }

    Ok(Installed {
        root: dest,
        source: format!("{spec}@{sha}"),
        id: manifest.id,
        git_ref: git_ref.map(String::from),
    })
}

fn verify_manifest_unchanged(root: &Path, before_path: &Path, before: &[u8]) -> Result<()> {
    let after_path = ModuleManifest::path(root);
    let after = fs::read(&after_path).context("re-read manifest after build")?;
    if after_path != before_path || after != before {
        bail!("manifest changed during build — refusing to install");
    }
    Ok(())
}

/// Parse `owner/repo[/sub]` → a GitHub URL, or a local path / git URL verbatim.
fn parse_spec(spec: &str) -> Result<(String, String, String)> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("usage: luvus module install owner/repo[/sub]");
    }
    // A path or explicit URL is cloned as-is, with no subdirectory.
    let is_url_or_path = spec.contains("://")
        || spec.starts_with('/')
        || spec.starts_with('.')
        || spec.starts_with('~');
    if is_url_or_path {
        let slug = Path::new(spec.trim_end_matches('/'))
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("module")
            .trim_end_matches(".git")
            .to_string();
        return Ok((spec.to_string(), slug, String::new()));
    }
    let parts: Vec<&str> = spec.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        bail!("expected owner/repo[/sub], got {spec:?}");
    }
    let (owner, repo) = (parts[0], parts[1]);
    let sub = parts[2..].join("/");
    let url = format!("https://github.com/{owner}/{repo}.git");
    Ok((url, format!("{owner}-{repo}"), sub))
}

fn print_preview(spec: &str, sha: &str, m: &ModuleManifest, updating: bool) {
    let label = if updating {
        crate::i18n::cli::Context::configured().text("Update module from")
    } else {
        "Install module from"
    };
    println!("{label} {}", escape_terminal_controls(spec));
    println!("  id:      {}", m.id);
    println!(
        "  name:    {} {}",
        escape_terminal_controls(&m.name),
        escape_terminal_controls(&m.version)
    );
    println!("  commit:  {}", short(sha));
    let commands = preview_commands(m);
    if commands.is_empty() {
        println!("  (no commands declared)");
    } else {
        println!("Commands this module can run:");
        for c in commands {
            println!("{c}");
        }
    }
}

fn preview_commands(m: &ModuleManifest) -> Vec<String> {
    let mut commands = Vec::new();
    for b in &m.build {
        commands.push(format!("  build:   {}", format_argv(&b.command)));
    }
    for (index, startup) in m.startup.iter().enumerate() {
        commands.push(format!(
            "  startup {index}: {}",
            format_argv(&startup.command)
        ));
    }
    for a in &m.actions {
        commands.push(format!("  action {}: {}", a.id, format_argv(&a.command)));
        if let Some(commander) = &a.commander {
            commands.push(format!(
                "    Commander ${}: target={} input={} confirmation={}",
                commander.name,
                commander.target.as_str(),
                commander.input.as_str(),
                commander.confirmation.as_str()
            ));
        }
    }
    for p in &m.panes {
        commands.push(format!("  pane {}: {}", p.id, format_argv(&p.command)));
    }
    for e in &m.events {
        commands.push(format!(
            "  on {}: {}",
            escape_terminal_controls(&e.on),
            format_argv(&e.command)
        ));
    }
    if let Some(provider) = &m.worktree_provider {
        commands.push(format!(
            "  worktree creation provider: {}",
            format_argv(&provider.command)
        ));
        if let Some(command) = &provider.remove_command {
            commands.push(format!(
                "  worktree removal provider: {}",
                format_argv(command)
            ));
        }
    }
    commands
}

fn format_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|argument| format!("{argument:?}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn escape_terminal_controls(value: &str) -> String {
    value.chars().flat_map(char::escape_debug).collect()
}

fn confirm() -> Result<bool> {
    print!("Proceed? [y/N] ");
    io::stdout().flush().ok();
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

/// Run a build command in `dir` without Luvus's control variables, so build
/// steps do not inherit current or retired control data. The build still runs
/// as the user, with the rest of the environment.
fn run_build(dir: &Path, argv: &[String]) -> Result<()> {
    let Some((program, args)) = argv.split_first() else {
        bail!("empty build command");
    };
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(dir);
    cmd.env_clear();
    for (k, v) in std::env::vars() {
        if inherited_build_var_allowed(&k) {
            cmd.env(k, v);
        }
    }
    let status = cmd.status().with_context(|| format!("spawn {program}"))?;
    if !status.success() {
        bail!("exited with {status}");
    }
    Ok(())
}

fn inherited_build_var_allowed(key: &str) -> bool {
    !key.starts_with("LUVUS_") && !key.starts_with("BOHAY_")
}

fn git(args: &[&str]) -> Result<()> {
    let status = Command::new("git")
        .args(args)
        .status()
        .context("running git (is it installed?)")?;
    if !status.success() {
        bail!("git {} failed", args.first().copied().unwrap_or(""));
    }
    Ok(())
}

fn git_capture(args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!("git {} failed", args.first().copied().unwrap_or(""));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn short(sha: &str) -> String {
    sha.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn module_update_builds_separately_and_preserves_old_checkout_on_failure() {
        let _env = crate::persist::test_env("module-update-build");
        let remote = crate::persist::config_dir().join("remote");
        fs::create_dir_all(&remote).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(&remote)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        let manifest = |version: &str, id: &str, build: &str| {
            format!(
            "id = {id:?}\nname = \"Update\"\nversion = {version:?}\nmin_luvus_version = \"0.1.0\"\n[[build]]\ncommand = [\"sh\", \"-c\", {build:?}]\n"
        )
        };
        let write = |text: String| fs::write(remote.join(MANIFEST_FILE), text).unwrap();
        let commit = || {
            git(&["add", "."]);
            git(&[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "fixture",
            ]);
        };
        git(&["init", "-q"]);
        write(manifest("0.1.0", "you.update", "touch built"));
        commit();
        git(&["tag", "v1"]);
        let url = format!("file://{}", remote.display());
        let old = install(&url, Some("v1"), true).unwrap();
        let target = UpdateTarget {
            id: old.id.clone(),
            root: old.root.clone(),
            source: old.source.clone(),
            git_ref: old.git_ref.clone(),
        };
        let old_bytes = fs::read(old.root.join(MANIFEST_FILE)).unwrap();
        write(manifest("0.2.0", "you.update", "touch built"));
        commit();
        git(&["tag", "v2"]);
        // Omitted --ref keeps the original pin; explicit override changes it.
        let pinned = update(&target, None, true).unwrap();
        assert_eq!(pinned.source, old.source);
        assert_ne!(pinned.root, old.root);
        assert_eq!(pinned.git_ref.as_deref(), Some("v1"));
        let fresh = update(&target, Some("v2"), true).unwrap();
        assert_ne!(fresh.source, old.source);
        assert_eq!(fresh.git_ref.as_deref(), Some("v2"));
        assert!(fresh.root.join("built").exists());
        assert_eq!(ModuleManifest::load(&fresh.root).unwrap().version, "0.2.0");
        let mut unpinned = target.clone();
        unpinned.git_ref = None;
        assert_eq!(update(&unpinned, None, true).unwrap().source, fresh.source);
        write(manifest("0.3.0", "you.update", "exit 1"));
        commit();
        assert!(update(&unpinned, None, true).is_err());
        write(manifest("0.4.0", "you.other", "touch should-not-build"));
        commit();
        assert!(update(&unpinned, None, true)
            .unwrap_err()
            .to_string()
            .contains("changed module id"));
        assert_eq!(fs::read(old.root.join(MANIFEST_FILE)).unwrap(), old_bytes);
        assert!(!fs::read_dir(paths::git_base()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".staging-")));
    }

    #[test]
    fn build_environment_scrubs_current_and_retired_control_data() {
        assert!(!inherited_build_var_allowed("LUVUS_SOCKET_PATH"));
        assert!(!inherited_build_var_allowed("BOHAY_SOCKET_PATH"));
        assert!(inherited_build_var_allowed("PATH"));
    }

    #[test]
    fn parse_owner_repo_and_paths() {
        let (url, slug, sub) = parse_spec("you/git-status").unwrap();
        assert_eq!(url, "https://github.com/you/git-status.git");
        assert_eq!(slug, "you-git-status");
        assert!(sub.is_empty());

        let (_, _, sub) = parse_spec("you/repo/modules/board").unwrap();
        assert_eq!(sub, "modules/board");

        let (url, slug, sub) = parse_spec("/tmp/local-mod").unwrap();
        assert_eq!(url, "/tmp/local-mod");
        assert_eq!(slug, "local-mod");
        assert!(sub.is_empty());

        assert!(parse_spec("nope").is_err());
    }

    #[test]
    fn install_preview_includes_startup_and_worktree_provider_commands() {
        let manifest: ModuleManifest = toml::from_str(
            r#"id = "example.provider"
name = "Provider"
version = "0.1.0"
min_luvus_version = "0.1.0"
[[startup]]
command = ["./startup"]
[worktree_provider]
command = ["./create-worktree"]
remove_command = ["./remove-worktree"]
"#,
        )
        .unwrap();
        manifest.validate().unwrap();
        let commands = preview_commands(&manifest);
        assert!(commands
            .iter()
            .any(|line| line.contains("startup 0: \"./startup\"")));
        assert!(commands
            .iter()
            .any(|line| line.contains("worktree creation provider: \"./create-worktree\"")));
        assert!(commands
            .iter()
            .any(|line| line.contains("worktree removal provider: \"./remove-worktree\"")));
    }

    #[test]
    fn install_preview_shows_commander_exposure_and_policy() {
        let manifest: ModuleManifest = toml::from_str(
            r#"id = "example.review"
name = "Review"
version = "0.1.0"
min_luvus_version = "0.1.0"
[[actions]]
id = "review"
title = "Review a pane"
command = ["python3", "review.py"]
commander = { name = "review", target = "pane", input = "text" }
"#,
        )
        .unwrap();
        let lines = preview_commands(&manifest);
        assert!(lines.iter().any(|line| line.contains("action review:")));
        assert!(lines.iter().any(|line| {
            line.contains("Commander $review: target=pane input=text confirmation=required")
        }));
    }

    #[test]
    fn install_preview_escapes_command_arguments_and_terminal_controls() {
        let rendered = format_argv(&[
            "plain".to_string(),
            "two words".to_string(),
            "\u{1b}[2J\nnext".to_string(),
        ]);
        assert_eq!(rendered, r#""plain" "two words" "\u{1b}[2J\nnext""#);
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\n'));

        assert_eq!(escape_terminal_controls("A\u{1b}[2J\nB"), r"A\u{1b}[2J\nB");
        assert_eq!(escape_terminal_controls("A\u{202e}B"), r"A\u{202e}B");
    }

    #[test]
    fn manifest_selection_cannot_change_during_build() {
        let root =
            std::env::temp_dir().join(format!("luvus-manifest-switch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let manifest_path = root.join(MANIFEST_FILE);
        let before = b"module manifest";
        fs::write(&manifest_path, before).unwrap();
        assert_eq!(ModuleManifest::path(&root), manifest_path);

        fs::write(&manifest_path, "replacement manifest").unwrap();
        let error = verify_manifest_unchanged(&root, &manifest_path, before)
            .unwrap_err()
            .to_string();
        assert!(error.contains("manifest changed during build"), "{error}");
        let _ = fs::remove_dir_all(root);
    }
}
