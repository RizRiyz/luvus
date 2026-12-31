use anyhow::{anyhow, Result};
use serde_json::json;
use std::io::{IsTerminal, Write};

use super::catalog::{self, MachineProfile};
use super::ops::{self, AddRequest, ApprovalPolicy, MutationOutcome, ProfileId, PromptDecision};

pub(crate) fn run(args: &[String], context: crate::i18n::cli::Context) -> Result<i32> {
    run_with(args, context, &mut ops::SshPreparer, &mut cli_prompt)
}

pub(super) fn run_with(
    args: &[String],
    context: crate::i18n::cli::Context,
    preparer: &mut impl ops::RemotePreparer,
    prompt: &mut dyn FnMut(&MachineProfile, &anyhow::Error) -> Result<PromptDecision>,
) -> Result<i32> {
    let command = args.first().map(String::as_str).unwrap_or("list");
    match command {
        "list" => list(),
        "show" => show(required(args, 1, "usage: luvus machine show <id>")?),
        "add" => add(args, preparer, prompt),
        "rename" => rename(args, preparer),
        "enable" => set_enabled(args, true, preparer, prompt),
        "disable" => set_enabled(args, false, preparer, prompt),
        "remove" => remove(args, preparer),
        "status" => status(args),
        "sessions" => sessions(args),
        "open" => open(args),
        "help" | "--help" | "-h" => {
            print!(
                "{}",
                crate::i18n::cli::help(machine_help(), context.language())
            );
            Ok(0)
        }
        other => Err(anyhow!(
            "unknown machine command `{other}`. Try `luvus help machine`."
        )),
    }
}

fn list() -> Result<i32> {
    let loaded = catalog::load()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "revision": loaded.catalog.revision,
            "machines": loaded.catalog.machines,
            "warnings": loaded.warnings,
            "preparations": super::recovery::pending()?,
        }))?
    );
    Ok(0)
}

fn show(id: &str) -> Result<i32> {
    catalog::validate_id(id)?;
    let loaded = catalog::load()?;
    let profile = ops::find(&loaded.catalog, id)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "revision": loaded.catalog.revision,
            "machine": profile,
            "warnings": loaded.warnings,
        }))?
    );
    Ok(0)
}

fn add(
    args: &[String],
    preparer: &mut impl ops::RemotePreparer,
    prompt: &mut dyn FnMut(&MachineProfile, &anyhow::Error) -> Result<PromptDecision>,
) -> Result<i32> {
    let usage = "usage: luvus machine add <id> --host <ssh-alias> [--label <label>] [--session <name>] [--remote-binary <absolute-path>] [--install] [--disabled] [--revision <n>]";
    let id = required(args, 1, usage)?.to_string();
    let host = option(args, "--host")
        .ok_or_else(|| anyhow!(usage))?
        .to_string();
    let approved = flag(args, "--install");
    let request = AddRequest {
        id: ProfileId::Explicit(id),
        label: option(args, "--label").map(str::to_string),
        destination: host,
        preferred_session: option(args, "--session").map(str::to_string),
        remote_binary: option(args, "--remote-binary").map(str::to_string),
        enabled: !flag(args, "--disabled"),
        automatic_provisioning: approved,
        expected_revision: revision(args)?,
    };
    let policy = if approved {
        ApprovalPolicy::Approved
    } else {
        ApprovalPolicy::Prompt(prompt)
    };
    let committed = match ops::add(request, policy, preparer)? {
        MutationOutcome::Committed(committed) => committed,
        MutationOutcome::ApprovalRequired(reason) => return Err(anyhow!(reason)),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "revision": committed.revision,
            "machine": committed.machine,
            "probe": committed.probe,
        }))?
    );
    Ok(0)
}

fn rename(args: &[String], preparer: &mut impl ops::RemotePreparer) -> Result<i32> {
    let usage = "usage: luvus machine rename <id> <label> [--revision <n>]";
    let id = required(args, 1, usage)?;
    let label = required(args, 2, usage)?;
    let committed = ops::rename(id, label, revision(args)?, preparer)?;
    print_mutation(&committed)
}

fn set_enabled(
    args: &[String],
    enabled: bool,
    preparer: &mut impl ops::RemotePreparer,
    prompt: &mut dyn FnMut(&MachineProfile, &anyhow::Error) -> Result<PromptDecision>,
) -> Result<i32> {
    let usage = if enabled {
        "usage: luvus machine enable <id> [--install] [--revision <n>]"
    } else {
        "usage: luvus machine disable <id> [--revision <n>]"
    };
    let id = required(args, 1, usage)?;
    let expected = revision(args)?;
    let committed = if enabled {
        let policy = if flag(args, "--install") {
            ApprovalPolicy::Approved
        } else {
            ApprovalPolicy::Prompt(prompt)
        };
        match ops::enable(id, expected, policy, preparer)? {
            MutationOutcome::Committed(committed) => *committed,
            MutationOutcome::ApprovalRequired(reason) => return Err(anyhow!(reason)),
        }
    } else {
        ops::disable(id, expected, preparer)?
    };
    print_mutation(&committed)
}

fn remove(args: &[String], preparer: &mut impl ops::RemotePreparer) -> Result<i32> {
    let usage = "usage: luvus machine remove <id> [--revision <n>]";
    let id = required(args, 1, usage)?;
    let committed = ops::remove(id, revision(args)?, preparer)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "revision": committed.revision,
            "removed": committed.machine,
        }))?
    );
    Ok(0)
}

fn cli_prompt(profile: &MachineProfile, initial: &anyhow::Error) -> Result<PromptDecision> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(PromptDecision::Unavailable);
    }
    eprintln!("{initial:#}");
    eprint!(
        "{} ({} @ {})? [y/N] ",
        crate::i18n::cli::machine_install_label(crate::i18n::cli::Context::configured().language()),
        env!("CARGO_PKG_VERSION"),
        profile.destination
    );
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(PromptDecision::Approved)
    } else {
        Ok(PromptDecision::Cancelled)
    }
}

fn status(args: &[String]) -> Result<i32> {
    let usage = "usage: luvus machine status <id>";
    let id = required(args, 1, usage)?;
    let loaded = catalog::load()?;
    let profile = ops::find(&loaded.catalog, id)?;
    match super::inspect_profile(profile) {
        Ok((probe, endpoint)) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "machine": id,
                    "state": "online",
                    "probe": probe,
                    "session": endpoint.session,
                    "workspaces": endpoint.workspace_count,
                }))?
            );
            Ok(0)
        }
        Err(error) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "machine": id,
                    "state": "attention",
                    "error": error.to_string(),
                }))?
            );
            Ok(1)
        }
    }
}

fn sessions(args: &[String]) -> Result<i32> {
    let usage = "usage: luvus machine sessions <id>";
    let id = required(args, 1, usage)?;
    let loaded = catalog::load()?;
    let profile = ops::find(&loaded.catalog, id)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&super::ssh::sessions(profile)?)?
    );
    Ok(0)
}

fn open(args: &[String]) -> Result<i32> {
    let usage = "usage: luvus machine open <id> [--session <name>]";
    let id = required(args, 1, usage)?;
    let session = option(args, "--session");
    if let Some(session) = session {
        crate::session::validate_name(session).map_err(anyhow::Error::msg)?;
    }
    let loaded = catalog::load()?;
    let profile = ops::find(&loaded.catalog, id)?;
    if !profile.enabled {
        return Err(anyhow!("machine `{id}` is disabled"));
    }
    super::ssh::open(profile, session)?;
    Ok(0)
}

fn print_mutation(committed: &ops::CommittedMachine) -> Result<i32> {
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "revision": committed.revision,
            "machine": committed.machine,
        }))?
    );
    Ok(0)
}

fn required<'a>(args: &'a [String], index: usize, usage: &'static str) -> Result<&'a str> {
    args.get(index)
        .map(String::as_str)
        .ok_or_else(|| anyhow!(usage))
}

fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|argument| argument == name)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|argument| argument == name)
}

fn revision(args: &[String]) -> Result<Option<u64>> {
    option(args, "--revision")
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|_| anyhow!("--revision must be an unsigned integer"))
        })
        .transpose()
}

fn machine_help() -> &'static str {
    r#"luvus machine <command> [args]

Saved SSH machines:
  machine add <id> --host <ssh-alias> [--label <label>] [--session <name>] [--remote-binary <path>] [--install] [--disabled] [--revision <n>]
      validate one SSH machine; --install permits user-local installation
  machine list
      List saved profiles and the current catalog revision.
  machine show <id>
      Show one saved owner-local profile.
  machine rename <id> <label> [--revision <n>]
      Change the display label with optional optimistic concurrency.
  machine enable <id> [--install] [--revision <n>]
      provision and enable after a bounded SSH probe, or disable locally
  machine disable <id> [--revision <n>]
      disconnect this machine without stopping its remote server
  machine remove <id> [--revision <n>]
      Remove only the local profile. Remote sessions and panes stay alive.
  machine status <id>
      Verify the running selected server and its workspace projection.
  machine sessions <id>
      List named Luvus sessions through a bounded SSH request.
  machine open <id> [--session <name>]
      Attach to a saved machine using its verified absolute Luvus path.

Profiles contain no passwords, keys, tokens, or shell commands. OpenSSH config
remains authoritative for aliases, keys, jump hosts, and host verification.
"#
}

#[cfg(test)]
mod tests {
    use super::super::ops::test_support::FakePreparer;
    use super::*;

    #[test]
    fn implicit_revision_rejects_a_concurrent_writer() {
        let _env = crate::persist::test_env("machine-cli-implicit-revision");
        let mut fake = FakePreparer::with_ready("/opt/luvus");
        fake.on_verify = Some(Box::new(|_, _| {
            catalog::mutate(Some(0), |_| Ok(())).unwrap();
        }));
        let args = vec![
            "add".into(),
            "buildbox".into(),
            "--host".into(),
            "dev@buildbox".into(),
        ];
        let mut prompt = |_: &MachineProfile, _: &anyhow::Error| Ok(PromptDecision::Cancelled);
        let error = run_with(
            &args,
            crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En),
            &mut fake,
            &mut prompt,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("revision conflict"));
    }

    #[test]
    fn disabled_profile_round_trip_never_needs_ssh() {
        let _env = crate::persist::test_env("machine-cli-disabled");
        let args = vec![
            "add".into(),
            "buildbox".into(),
            "--host".into(),
            "dev@buildbox".into(),
            "--session".into(),
            "review".into(),
            "--disabled".into(),
        ];
        assert_eq!(
            run(
                &args,
                crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En)
            )
            .unwrap(),
            0
        );
        let loaded = catalog::load().unwrap();
        assert_eq!(loaded.catalog.machines[0].id, "buildbox");
        assert!(!loaded.catalog.machines[0].enabled);
        assert_eq!(
            loaded.catalog.machines[0].preferred_session.as_deref(),
            Some("review")
        );
        assert!(loaded.catalog.machines[0].remote_binary.is_none());
        assert!(!loaded.catalog.machines[0].automatic_provisioning);
    }

    #[test]
    fn revision_option_is_checked() {
        let args = vec![
            "rename".into(),
            "box".into(),
            "Box".into(),
            "--revision".into(),
            "12".into(),
        ];
        assert_eq!(revision(&args).unwrap(), Some(12));
        let invalid = vec![
            "remove".into(),
            "box".into(),
            "--revision".into(),
            "no".into(),
        ];
        assert!(revision(&invalid).is_err());
    }

    #[test]
    fn explicit_remote_binary_disables_managed_provisioning() {
        let _env = crate::persist::test_env("machine-cli-explicit-binary");
        let args = vec![
            "add".into(),
            "buildbox".into(),
            "--host".into(),
            "dev@buildbox".into(),
            "--remote-binary".into(),
            "/opt/luvus/bin/luvus".into(),
            "--disabled".into(),
        ];
        run(
            &args,
            crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En),
        )
        .unwrap();
        let profile = &catalog::load().unwrap().catalog.machines[0];
        assert_eq!(
            profile.remote_binary.as_deref(),
            Some("/opt/luvus/bin/luvus")
        );
        assert!(!profile.automatic_provisioning);
    }
}
