//! Saved remote-machine profiles and direct remote-session lifecycle.
//!
//! The catalog is owner-local and contains routing metadata only. It is kept
//! outside every selected server session so choosing a remote endpoint cannot
//! transfer ownership of the user's SSH profiles to that server.

pub(crate) mod api;
pub(crate) mod catalog;
mod cli;
pub(crate) mod command;
pub(crate) mod link;
mod mux;
mod ops;
mod provision;
mod recovery;
mod ssh;

pub(crate) use ssh::ssh_command;

pub(crate) use cli::run as run_cli;

/// Stable capability advertised by binaries that support saved-machine
/// endpoint preparation and the non-destructive persistent bridge contract.
pub(crate) const MACHINE_ENDPOINT_CAPABILITY: &str = "machine_endpoint_v1";
pub(crate) const MACHINE_ENDPOINT_VERSION: u32 = 1;

pub(crate) enum ProfileSetupOutcome {
    Ready(catalog::MachineProfile),
    ApprovalRequired(String),
}

/// Wake machine-aware clients attached to the selected owner-local session.
/// Notification is best-effort: committing the owner-local catalog remains
/// valid when no server or display client is currently running.
pub(crate) fn notify_catalog_changed(revision: u64) {
    let _ = crate::cli::send_request(
        "__machine.catalog_changed",
        serde_json::json!({"revision": revision}),
    );
}

fn verify_prepared_endpoint(
    profile: &catalog::MachineProfile,
    prepared: &ssh::ProbeResult,
) -> anyhow::Result<link::EndpointProof> {
    let mut verified = profile.clone();
    verified.remote_binary = Some(prepared.remote_binary.clone());
    let session = verified
        .preferred_session
        .as_deref()
        .unwrap_or(crate::session::DEFAULT_SESSION_NAME);
    link::verify_endpoint(&verified, session)
}

fn inspect_profile(
    profile: &catalog::MachineProfile,
) -> anyhow::Result<(ssh::ProbeResult, link::EndpointProof)> {
    let probe = ssh::prepare(profile)?;
    let mut verified = profile.clone();
    verified.remote_binary = Some(probe.remote_binary.clone());
    let session = verified
        .preferred_session
        .as_deref()
        .unwrap_or(crate::session::DEFAULT_SESSION_NAME);
    let endpoint = link::verify_existing_endpoint(&verified, session)?;
    Ok((probe, endpoint))
}

/// Create one enabled owner-local profile from the TUI form. Preparation stays
/// outside the catalog lock because SSH and optional provisioning may take
/// seconds; the revision fence prevents that delay from overwriting another
/// CLI, UHP, or client mutation.
pub(crate) fn add_profile(
    label: String,
    destination: String,
    preferred_session: Option<String>,
    allow_install: bool,
) -> anyhow::Result<ProfileSetupOutcome> {
    add_profile_with(
        label,
        destination,
        preferred_session,
        allow_install,
        &mut ops::SshPreparer,
    )
}

fn add_profile_with(
    label: String,
    destination: String,
    preferred_session: Option<String>,
    allow_install: bool,
    preparer: &mut impl ops::RemotePreparer,
) -> anyhow::Result<ProfileSetupOutcome> {
    let policy = if allow_install {
        ops::ApprovalPolicy::Approved
    } else {
        ops::ApprovalPolicy::RequestApproval
    };
    let request = ops::AddRequest {
        id: ops::ProfileId::FromLabel,
        label: Some(label.trim().to_string()),
        destination: destination.trim().to_string(),
        preferred_session,
        remote_binary: None,
        enabled: true,
        automatic_provisioning: allow_install,
        expected_revision: None,
    };
    map_outcome(ops::add(request, policy, preparer)?)
}

/// Enable an existing catalog entry from the saved list. Preparation stays
/// off-loop and approval applies only to this explicit operation.
pub(crate) fn enable_profile(id: &str, approved: bool) -> anyhow::Result<ProfileSetupOutcome> {
    enable_profile_with(id, approved, &mut ops::SshPreparer)
}

fn enable_profile_with(
    id: &str,
    approved: bool,
    preparer: &mut impl ops::RemotePreparer,
) -> anyhow::Result<ProfileSetupOutcome> {
    let policy = if approved {
        ops::ApprovalPolicy::Approved
    } else {
        ops::ApprovalPolicy::RequestApproval
    };
    map_outcome(ops::enable(id, None, policy, preparer)?)
}

/// Remove one owner-local profile without contacting or mutating the remote
/// server. The revision fence prevents a stale TUI action from overwriting a
/// concurrent CLI or UHP catalog mutation.
pub(crate) fn remove_profile(id: &str) -> anyhow::Result<()> {
    ops::remove(id, None, &mut ops::SshPreparer)?;
    Ok(())
}

fn map_outcome(outcome: ops::MutationOutcome) -> anyhow::Result<ProfileSetupOutcome> {
    Ok(match outcome {
        ops::MutationOutcome::Committed(committed) => ProfileSetupOutcome::Ready(committed.machine),
        ops::MutationOutcome::ApprovalRequired(reason) => {
            ProfileSetupOutcome::ApprovalRequired(reason)
        }
    })
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn remove_profile_removes_only_the_exact_saved_machine() {
        let _env = crate::persist::test_env("machine-profile-remove");
        catalog::mutate(None, |catalog| {
            catalog.machines = vec![
                catalog::MachineProfile::new("build".into(), "root@host".into()),
                catalog::MachineProfile::new("review".into(), "root@host".into()),
            ];
            Ok(())
        })
        .unwrap();

        remove_profile("build").unwrap();

        let loaded = catalog::load().unwrap();
        assert_eq!(loaded.catalog.machines.len(), 1);
        assert_eq!(loaded.catalog.machines[0].id, "review");
    }
}
