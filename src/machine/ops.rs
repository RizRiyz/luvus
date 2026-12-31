//! Unified saved-machine mutation protocol shared by TUI, CLI, and UHP.
//!
//! Every catalog mutation follows the same transaction boundary:
//! validate -> preflight_mutation -> preflight_profile -> prepare/provision ->
//! verify_prepared_endpoint -> revision-fenced catalog::mutate ->
//! notify_catalog_changed.
//!
//! Preparation and endpoint verification run outside the catalog lock; the
//! revision fence prevents stale writes from overwriting concurrent mutations,
//! and any commit failure after preparation wraps the error with owner-local
//! recovery details while preserving the durable install receipt.

use anyhow::{anyhow, Result};

use super::catalog::{self, Catalog, ConnectionPolicy, MachineProfile};
use super::link;
use super::ssh::{self, ProbeResult, TransportError};

/// Outcome of asking an interactive caller whether to install a managed binary.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) enum PromptDecision {
    Unavailable,
    Approved,
    Cancelled,
}

/// Caller policy controlling whether a missing or incompatible managed remote
/// binary may be installed or updated during this single operation.
pub(super) enum ApprovalPolicy<'a> {
    /// Never install or update remotely; read-only prepare only (UHP).
    Deny,
    /// Return `MutationOutcome::ApprovalRequired(reason)` when managed
    /// installation requires explicit consent (TUI).
    RequestApproval,
    /// Ask the caller before installing; fail closed when non-interactive or
    /// declined (CLI).
    Prompt(&'a mut dyn FnMut(&MachineProfile, &anyhow::Error) -> Result<PromptDecision>),
    /// Fresh foreground approval granted for this single operation.
    Approved,
}

/// Adapter boundary for remote SSH preparation, endpoint verification, journal
/// receipt cleanup, and catalog-change notification.
pub(super) trait RemotePreparer {
    fn prepare(&mut self, profile: &MachineProfile) -> Result<ProbeResult>;
    fn provision_after(
        &mut self,
        profile: &MachineProfile,
        initial: anyhow::Error,
    ) -> Result<ProbeResult>;
    fn verify_install_target(&mut self, destination: &str) -> Result<()>;
    fn verify_endpoint(
        &mut self,
        profile: &MachineProfile,
        probe: &ProbeResult,
    ) -> Result<link::EndpointProof>;
    fn committed(&mut self, probe: &ProbeResult) {
        probe.committed();
    }
    fn notify_catalog_changed(&mut self, revision: u64) {
        super::notify_catalog_changed(revision);
    }
}

/// Production preparer backed by OpenSSH, managed provisioning, and the
/// owner-local durable receipt journal.
pub(super) struct SshPreparer;

impl RemotePreparer for SshPreparer {
    fn prepare(&mut self, profile: &MachineProfile) -> Result<ProbeResult> {
        ssh::prepare(profile)
    }

    fn provision_after(
        &mut self,
        profile: &MachineProfile,
        initial: anyhow::Error,
    ) -> Result<ProbeResult> {
        ssh::provision_after(profile, true, initial)
    }

    fn verify_install_target(&mut self, destination: &str) -> Result<()> {
        super::provision::verify_install_target(destination)
    }

    fn verify_endpoint(
        &mut self,
        profile: &MachineProfile,
        probe: &ProbeResult,
    ) -> Result<link::EndpointProof> {
        super::verify_prepared_endpoint(profile, probe)
    }
}

pub(super) enum ProfileId {
    Explicit(String),
    FromLabel,
}

pub(super) struct AddRequest {
    pub id: ProfileId,
    pub label: Option<String>,
    pub destination: String,
    pub preferred_session: Option<String>,
    pub remote_binary: Option<String>,
    pub enabled: bool,
    pub automatic_provisioning: bool,
    pub expected_revision: Option<u64>,
}

pub(super) struct CommittedMachine {
    pub revision: u64,
    pub machine: MachineProfile,
    pub probe: Option<ProbeResult>,
}

pub(super) enum MutationOutcome {
    Committed(Box<CommittedMachine>),
    ApprovalRequired(String),
}

enum Preparation {
    Ready(ProbeResult),
    ApprovalRequired(String),
}

/// Create one owner-local saved machine profile using the unified 7-step
/// mutation protocol.
pub(super) fn add(
    request: AddRequest,
    policy: ApprovalPolicy<'_>,
    preparer: &mut impl RemotePreparer,
) -> Result<MutationOutcome> {
    // 1. Validate inputs before reading or touching the catalog or network.
    match &request.id {
        ProfileId::Explicit(id) => catalog::validate_id(id)?,
        ProfileId::FromLabel => catalog::validate_label(request.label.as_deref().unwrap_or(""))?,
    }
    if let Some(label) = request.label.as_deref() {
        catalog::validate_label(label)?;
    }
    catalog::validate_destination(&request.destination)?;
    if let Some(session) = request.preferred_session.as_deref() {
        crate::session::validate_name(session).map_err(anyhow::Error::msg)?;
    }
    if let Some(binary) = request.remote_binary.as_deref() {
        catalog::validate_remote_binary(binary)?;
    }
    if request.automatic_provisioning && request.remote_binary.is_some() {
        return Err(anyhow!(
            "--install cannot replace an explicitly configured remote binary"
        ));
    }

    // 2. Preflight catalog state and capture the revision fence.
    let current = catalog::preflight_mutation(request.expected_revision)?;
    let expected_revision = current.revision;

    let id = match request.id {
        ProfileId::Explicit(id) => id,
        ProfileId::FromLabel => unique_profile_id(
            request.label.as_deref().unwrap_or_default(),
            &current.machines,
        ),
    };
    if current.machines.iter().any(|machine| machine.id == id) {
        return Err(anyhow!("machine `{id}` already exists"));
    }

    let mut profile = MachineProfile::new(id.clone(), request.destination);
    if let Some(label) = request.label {
        profile.label = label;
    }
    profile.preferred_session = request.preferred_session;
    profile.remote_binary = request.remote_binary;
    profile.automatic_provisioning = if profile.remote_binary.is_some() {
        false
    } else {
        request.automatic_provisioning
    };
    profile.enabled = request.enabled;
    profile.connection_policy = if profile.enabled {
        ConnectionPolicy::PersistentWhileOpen
    } else {
        ConnectionPolicy::Manual
    };
    profile.validate()?;

    // 3. Preflight the proposed catalog state before remote side effects.
    catalog::preflight_profile(&current, &profile)?;

    // 4 & 5. Prepare/provision and verify endpoint outside the catalog lock.
    let probe = if profile.enabled {
        match prepare_and_verify(&mut profile, policy, preparer)? {
            Preparation::Ready(probe) => Some(probe),
            Preparation::ApprovalRequired(reason) => {
                return Ok(MutationOutcome::ApprovalRequired(reason));
            }
        }
    } else {
        None
    };

    // 6 & 7. Revision-fenced commit, journal cleanup, and notification.
    let (_, saved) = commit(expected_revision, probe.as_ref(), preparer, |catalog| {
        if catalog.machines.iter().any(|machine| machine.id == id) {
            return Err(anyhow!("machine `{id}` already exists"));
        }
        catalog.machines.push(profile.clone());
        Ok(())
    })?;
    Ok(MutationOutcome::Committed(Box::new(CommittedMachine {
        revision: saved.revision,
        machine: profile,
        probe,
    })))
}

/// Enable an existing saved machine profile using the unified 7-step mutation
/// protocol.
pub(super) fn enable(
    id: &str,
    expected_revision: Option<u64>,
    policy: ApprovalPolicy<'_>,
    preparer: &mut impl RemotePreparer,
) -> Result<MutationOutcome> {
    catalog::validate_id(id)?;
    let current = catalog::preflight_mutation(expected_revision)?;
    let fence = current.revision;
    let mut profile = find(&current, id)?.clone();
    profile.enabled = true;
    catalog::preflight_profile(&current, &profile)?;
    if matches!(policy, ApprovalPolicy::Approved) && profile.remote_binary.is_none() {
        profile.automatic_provisioning = true;
    }
    let probe = match prepare_and_verify(&mut profile, policy, preparer)? {
        Preparation::Ready(probe) => probe,
        Preparation::ApprovalRequired(reason) => {
            return Ok(MutationOutcome::ApprovalRequired(reason));
        }
    };
    profile.enabled = true;
    profile.connection_policy = ConnectionPolicy::PersistentWhileOpen;
    let (_, saved) = commit(fence, Some(&probe), preparer, |catalog| {
        *find_mut(catalog, id)? = profile.clone();
        Ok(())
    })?;
    Ok(MutationOutcome::Committed(Box::new(CommittedMachine {
        revision: saved.revision,
        machine: profile,
        probe: Some(probe),
    })))
}

/// Disable an existing saved machine profile without contacting or stopping
/// the remote server.
pub(super) fn disable(
    id: &str,
    expected_revision: Option<u64>,
    preparer: &mut impl RemotePreparer,
) -> Result<CommittedMachine> {
    catalog::validate_id(id)?;
    let current = catalog::preflight_mutation(expected_revision)?;
    let mut profile = find(&current, id)?.clone();
    profile.enabled = false;
    profile.connection_policy = ConnectionPolicy::Manual;
    catalog::preflight_profile(&current, &profile)?;
    let (_, saved) = commit(current.revision, None, preparer, |catalog| {
        let saved = find_mut(catalog, id)?;
        saved.enabled = false;
        saved.connection_policy = ConnectionPolicy::Manual;
        Ok(())
    })?;
    Ok(CommittedMachine {
        revision: saved.revision,
        machine: profile,
        probe: None,
    })
}

/// Rename an existing saved machine profile's display label.
pub(super) fn rename(
    id: &str,
    label: &str,
    expected_revision: Option<u64>,
    preparer: &mut impl RemotePreparer,
) -> Result<CommittedMachine> {
    catalog::validate_id(id)?;
    catalog::validate_label(label)?;
    let current = catalog::preflight_mutation(expected_revision)?;
    let mut profile = find(&current, id)?.clone();
    profile.label = label.to_string();
    catalog::preflight_profile(&current, &profile)?;
    let (_, saved) = commit(current.revision, None, preparer, |catalog| {
        find_mut(catalog, id)?.label = label.to_string();
        Ok(())
    })?;
    Ok(CommittedMachine {
        revision: saved.revision,
        machine: profile,
        probe: None,
    })
}

/// Remove one owner-local saved machine profile without contacting or mutating
/// the remote server.
pub(super) fn remove(
    id: &str,
    expected_revision: Option<u64>,
    preparer: &mut impl RemotePreparer,
) -> Result<CommittedMachine> {
    catalog::validate_id(id)?;
    let current = catalog::preflight_mutation(expected_revision)?;
    let _ = find(&current, id)?;
    let (removed, saved) = commit(current.revision, None, preparer, |catalog| {
        let index = catalog
            .machines
            .iter()
            .position(|machine| machine.id == id)
            .ok_or_else(|| anyhow!("machine `{id}` was not found"))?;
        Ok(catalog.machines.remove(index))
    })?;
    Ok(CommittedMachine {
        revision: saved.revision,
        machine: removed,
        probe: None,
    })
}

pub(super) fn find<'a>(catalog: &'a Catalog, id: &str) -> Result<&'a MachineProfile> {
    catalog
        .machines
        .iter()
        .find(|machine| machine.id == id)
        .ok_or_else(|| anyhow!("machine `{id}` was not found"))
}

fn find_mut<'a>(catalog: &'a mut Catalog, id: &str) -> Result<&'a mut MachineProfile> {
    catalog
        .machines
        .iter_mut()
        .find(|machine| machine.id == id)
        .ok_or_else(|| anyhow!("machine `{id}` was not found"))
}

fn prepare_and_verify(
    profile: &mut MachineProfile,
    policy: ApprovalPolicy<'_>,
    preparer: &mut impl RemotePreparer,
) -> Result<Preparation> {
    let probe = match preparer.prepare(profile) {
        Ok(probe) => probe,
        // An unreachable host has nothing to install on; never offer or attempt to.
        Err(initial) if initial.is::<TransportError>() => return Err(initial),
        Err(initial) => {
            let pinned = profile.remote_binary.is_some() && !profile.automatic_provisioning;
            match policy {
                ApprovalPolicy::Deny => return Err(initial),
                ApprovalPolicy::Approved => {
                    if pinned {
                        return Err(initial);
                    }
                    preparer.provision_after(profile, initial)?
                }
                ApprovalPolicy::RequestApproval => {
                    if pinned {
                        return Err(initial);
                    }
                    match preparer.verify_install_target(&profile.destination) {
                        Ok(()) => {
                            return Ok(Preparation::ApprovalRequired(format!("{initial:#}")));
                        }
                        Err(target) => {
                            return Err(initial.context(format!(
                                "SSH target cannot be prepared automatically: {target:#}"
                            )));
                        }
                    }
                }
                ApprovalPolicy::Prompt(prompt) => {
                    if pinned {
                        return Err(initial.context(
                            "no remote changes made; use machine add --install to permit managed installation",
                        ));
                    }
                    match prompt(profile, &initial)? {
                        PromptDecision::Unavailable => {
                            return Err(initial.context(
                                "no remote changes made; use machine add --install to permit managed installation",
                            ));
                        }
                        PromptDecision::Cancelled => {
                            return Err(anyhow!("machine setup cancelled; no remote changes made"));
                        }
                        PromptDecision::Approved => {
                            profile.automatic_provisioning = true;
                            preparer.provision_after(profile, initial)?
                        }
                    }
                }
            }
        }
    };
    profile.remote_binary = Some(probe.remote_binary.clone());
    preparer.verify_endpoint(profile, &probe)?;
    Ok(Preparation::Ready(probe))
}

fn commit<T>(
    expected_revision: u64,
    prepared_probe: Option<&ProbeResult>,
    preparer: &mut impl RemotePreparer,
    mutate_catalog: impl FnOnce(&mut Catalog) -> Result<T>,
) -> Result<(T, Catalog)> {
    let committed = catalog::mutate(Some(expected_revision), mutate_catalog).map_err(|error| {
        match prepared_probe {
            Some(probe) => catalog::prepared_commit_error(error, &probe.remote_binary),
            None => error,
        }
    })?;
    if let Some(probe) = prepared_probe {
        preparer.committed(probe);
    }
    preparer.notify_catalog_changed(committed.1.revision);
    Ok(committed)
}

fn unique_profile_id(label: &str, existing: &[MachineProfile]) -> String {
    const MAX_ID_BYTES: usize = 48;
    let mut base = String::new();
    let mut separator = false;
    for byte in label.bytes() {
        if byte.is_ascii_alphanumeric() {
            if separator && !base.is_empty() && base.len() < MAX_ID_BYTES {
                base.push('-');
            }
            separator = false;
            if base.len() < MAX_ID_BYTES {
                base.push(byte.to_ascii_lowercase() as char);
            }
        } else {
            separator = true;
        }
    }
    while base.ends_with('-') {
        base.pop();
    }
    if base.is_empty() {
        base.push_str("machine");
    }
    if !existing.iter().any(|machine| machine.id == base) {
        return base;
    }
    for suffix in 2u32.. {
        let suffix = format!("-{suffix}");
        let keep = MAX_ID_BYTES.saturating_sub(suffix.len());
        let mut candidate = base.chars().take(keep).collect::<String>();
        while candidate.ends_with('-') {
            candidate.pop();
        }
        candidate.push_str(&suffix);
        if !existing.iter().any(|machine| machine.id == candidate) {
            return candidate;
        }
    }
    unreachable!("the numeric machine id suffix is unbounded")
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;

    type PrepareFn = Box<dyn FnMut(&MachineProfile) -> Result<ProbeResult>>;
    type ProvisionFn = Box<dyn FnMut(&MachineProfile, anyhow::Error) -> Result<ProbeResult>>;
    type Hook = Box<dyn FnMut(&MachineProfile, &ProbeResult)>;

    pub(in crate::machine) struct FakePreparer {
        pub prepare_result: Option<PrepareFn>,
        pub provision_result: Option<ProvisionFn>,
        pub install_target_result: Option<Result<()>>,
        pub verify_result: Option<Result<link::EndpointProof>>,
        pub on_verify: Option<Hook>,
        pub events: Vec<String>,
        pub notifications: Vec<u64>,
        pub committed_binaries: Vec<String>,
        pub clean_real_journal: bool,
    }

    impl Default for FakePreparer {
        fn default() -> Self {
            Self {
                prepare_result: None,
                provision_result: None,
                install_target_result: Some(Ok(())),
                verify_result: None,
                on_verify: None,
                events: Vec::new(),
                notifications: Vec::new(),
                committed_binaries: Vec::new(),
                clean_real_journal: true,
            }
        }
    }

    impl FakePreparer {
        pub(in crate::machine) fn ready_probe(binary: &str) -> ProbeResult {
            ProbeResult::test_ready(binary)
        }

        pub(in crate::machine) fn with_ready(binary: &'static str) -> Self {
            Self {
                prepare_result: Some(Box::new(move |_| Ok(Self::ready_probe(binary)))),
                ..Self::default()
            }
        }

        pub(in crate::machine) fn with_missing_and_provision(binary: &'static str) -> Self {
            Self {
                prepare_result: Some(Box::new(|profile| {
                    Err(anyhow!(
                        "compatible Luvus was not found on `{}`",
                        profile.destination
                    ))
                })),
                provision_result: Some(Box::new(move |profile, _initial| {
                    let (installed, operation) =
                        super::super::recovery::install(profile, |plan| {
                            plan(binary)?;
                            Ok(binary.to_string())
                        })?;
                    Ok(Self::ready_probe(&installed).with_recovery(operation))
                })),
                ..Self::default()
            }
        }

        pub(in crate::machine) fn with_missing_no_provision() -> Self {
            Self {
                prepare_result: Some(Box::new(|profile| {
                    Err(anyhow!(
                        "compatible Luvus was not found on `{}`",
                        profile.destination
                    ))
                })),
                provision_result: Some(Box::new(|_, _| {
                    Err(anyhow!("provision_after must not be called"))
                })),
                ..Self::default()
            }
        }

        pub(in crate::machine) fn with_transport_error() -> Self {
            Self {
                prepare_result: Some(Box::new(|profile| {
                    Err(TransportError::new(format!(
                        "SSH connection to `{}` failed: Connection refused",
                        profile.destination
                    ))
                    .into())
                })),
                ..Self::default()
            }
        }
    }

    impl RemotePreparer for FakePreparer {
        fn prepare(&mut self, profile: &MachineProfile) -> Result<ProbeResult> {
            self.events.push(format!("prepare:{}", profile.id));
            match self.prepare_result.as_mut() {
                Some(prepare) => prepare(profile),
                None => Err(anyhow!("unexpected prepare call for `{}`", profile.id)),
            }
        }

        fn provision_after(
            &mut self,
            profile: &MachineProfile,
            initial: anyhow::Error,
        ) -> Result<ProbeResult> {
            self.events.push(format!("provision:{}", profile.id));
            match self.provision_result.as_mut() {
                Some(provision) => provision(profile, initial),
                None => Err(anyhow!("unexpected provision call for `{}`", profile.id)),
            }
        }

        fn verify_install_target(&mut self, destination: &str) -> Result<()> {
            self.events.push(format!("verify_target:{destination}"));
            match self.install_target_result.take() {
                Some(result) => result,
                None => Ok(()),
            }
        }

        fn verify_endpoint(
            &mut self,
            profile: &MachineProfile,
            probe: &ProbeResult,
        ) -> Result<link::EndpointProof> {
            self.events.push(format!("verify:{}", profile.id));
            if let Some(hook) = self.on_verify.as_mut() {
                hook(profile, probe);
            }
            match self.verify_result.take() {
                Some(result) => result,
                None => Ok(link::EndpointProof {
                    session: profile
                        .preferred_session
                        .clone()
                        .unwrap_or_else(|| crate::session::DEFAULT_SESSION_NAME.to_string()),
                    boot_id: 1,
                    workspace_count: 1,
                }),
            }
        }

        fn committed(&mut self, probe: &ProbeResult) {
            self.events
                .push(format!("committed:{}", probe.remote_binary));
            self.committed_binaries.push(probe.remote_binary.clone());
            if self.clean_real_journal {
                probe.committed();
            }
        }

        fn notify_catalog_changed(&mut self, revision: u64) {
            self.events.push(format!("notify:{revision}"));
            self.notifications.push(revision);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::FakePreparer;
    use super::*;
    use crate::machine::{api, cli, recovery};
    use serde_json::json;

    #[test]
    fn profile_ids_are_stable_and_allow_duplicate_destinations() {
        let existing = vec![
            MachineProfile::new("build-server".into(), "root@host".into()),
            MachineProfile::new("build-server-2".into(), "root@host".into()),
        ];
        assert_eq!(
            unique_profile_id("Build Server", &existing),
            "build-server-3"
        );
        assert_eq!(unique_profile_id("東京", &existing), "machine");
    }

    #[test]
    fn revision_conflict_after_ssh_preparation_retains_receipt_and_wraps_error_across_all_surfaces()
    {
        // TUI add
        {
            let _env = crate::persist::test_env("machine-ops-conflict-tui-add");
            let mut fake = FakePreparer::with_missing_and_provision("/opt/luvus");
            fake.on_verify = Some(Box::new(|_, _| {
                catalog::mutate(Some(0), |catalog| {
                    catalog
                        .machines
                        .push(MachineProfile::new("other".into(), "dev@other".into()));
                    Ok(())
                })
                .unwrap();
            }));
            let error = super::super::add_profile_with(
                "Build".into(),
                "dev@build".into(),
                None,
                true,
                &mut fake,
            )
            .err()
            .expect("revision conflict must fail");
            assert!(error.to_string().contains("catalog was not saved"));
            assert!(error.to_string().contains("/opt/luvus"));
            assert!(format!("{error:#}").contains("revision conflict"));
            assert!(fake.committed_binaries.is_empty());
            assert!(fake.notifications.is_empty());
            assert_eq!(recovery::pending().unwrap().len(), 1);
            assert_eq!(catalog::load().unwrap().catalog.machines.len(), 1);
            assert_eq!(catalog::load().unwrap().catalog.machines[0].id, "other");
        }

        // TUI enable
        {
            let _env = crate::persist::test_env("machine-ops-conflict-tui-enable");
            catalog::mutate(Some(0), |catalog| {
                let mut profile = MachineProfile::new("build".into(), "dev@build".into());
                profile.enabled = false;
                profile.connection_policy = ConnectionPolicy::Manual;
                catalog.machines.push(profile);
                Ok(())
            })
            .unwrap();
            let mut fake = FakePreparer::with_missing_and_provision("/opt/luvus");
            fake.on_verify = Some(Box::new(|_, _| {
                catalog::mutate(Some(1), |catalog| {
                    catalog.machines[0].label = "Renamed".into();
                    Ok(())
                })
                .unwrap();
            }));
            let error = super::super::enable_profile_with("build", true, &mut fake)
                .err()
                .expect("revision conflict must fail");
            assert!(error.to_string().contains("catalog was not saved"));
            assert!(format!("{error:#}").contains("revision conflict"));
            assert!(fake.committed_binaries.is_empty());
            assert!(fake.notifications.is_empty());
            assert_eq!(recovery::pending().unwrap().len(), 1);
            assert!(!catalog::load().unwrap().catalog.machines[0].enabled);
        }

        // CLI add
        {
            let _env = crate::persist::test_env("machine-ops-conflict-cli-add");
            let mut fake = FakePreparer::with_missing_and_provision("/opt/luvus");
            fake.on_verify = Some(Box::new(|_, _| {
                catalog::mutate(Some(0), |catalog| {
                    catalog
                        .machines
                        .push(MachineProfile::new("other".into(), "dev@other".into()));
                    Ok(())
                })
                .unwrap();
            }));
            let args = vec![
                "add".into(),
                "build".into(),
                "--host".into(),
                "dev@build".into(),
                "--install".into(),
            ];
            let mut prompt = |_: &MachineProfile, _: &anyhow::Error| Ok(PromptDecision::Approved);
            let error = cli::run_with(
                &args,
                crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En),
                &mut fake,
                &mut prompt,
            )
            .unwrap_err();
            assert!(error.to_string().contains("catalog was not saved"));
            assert!(error.to_string().contains("/opt/luvus"));
            assert!(format!("{error:#}").contains("revision conflict"));
            assert!(fake.committed_binaries.is_empty());
            assert!(fake.notifications.is_empty());
            assert_eq!(recovery::pending().unwrap().len(), 1);
        }

        // CLI enable
        {
            let _env = crate::persist::test_env("machine-ops-conflict-cli-enable");
            catalog::mutate(Some(0), |catalog| {
                let mut profile = MachineProfile::new("build".into(), "dev@build".into());
                profile.enabled = false;
                profile.connection_policy = ConnectionPolicy::Manual;
                catalog.machines.push(profile);
                Ok(())
            })
            .unwrap();
            let mut fake = FakePreparer::with_missing_and_provision("/opt/luvus");
            fake.on_verify = Some(Box::new(|_, _| {
                catalog::mutate(Some(1), |catalog| {
                    catalog.machines[0].label = "Renamed".into();
                    Ok(())
                })
                .unwrap();
            }));
            let args = vec!["enable".into(), "build".into(), "--install".into()];
            let mut prompt = |_: &MachineProfile, _: &anyhow::Error| Ok(PromptDecision::Approved);
            let error = cli::run_with(
                &args,
                crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En),
                &mut fake,
                &mut prompt,
            )
            .unwrap_err();
            assert!(error.to_string().contains("catalog was not saved"));
            assert!(format!("{error:#}").contains("revision conflict"));
            assert!(fake.committed_binaries.is_empty());
            assert!(fake.notifications.is_empty());
            assert_eq!(recovery::pending().unwrap().len(), 1);
        }

        // UHP add: preserves both revision_conflict outer prefix and
        // prepared_commit_error recovery chain.
        {
            let _env = crate::persist::test_env("machine-ops-conflict-uhp-add");
            let mut fake = FakePreparer::with_ready("/opt/luvus");
            fake.on_verify = Some(Box::new(|_, _| {
                catalog::mutate(Some(0), |catalog| {
                    catalog
                        .machines
                        .push(MachineProfile::new("other".into(), "dev@other".into()));
                    Ok(())
                })
                .unwrap();
            }));
            let error = api::dispatch_with(
                "machine.add",
                &json!({"id":"build","host":"dev@build","if_revision":0}),
                &mut fake,
            )
            .unwrap_err();
            assert!(error
                .to_string()
                .starts_with("machine catalog revision conflict:"));
            assert!(format!("{error:#}").contains("catalog was not saved"));
            assert!(format!("{error:#}").contains("/opt/luvus"));
            assert!(fake.committed_binaries.is_empty());
            assert!(fake.notifications.is_empty());
        }

        // UHP enable: preserves both revision_conflict outer prefix and
        // prepared_commit_error recovery chain.
        {
            let _env = crate::persist::test_env("machine-ops-conflict-uhp-enable");
            catalog::mutate(Some(0), |catalog| {
                let mut profile = MachineProfile::new("build".into(), "dev@build".into());
                profile.enabled = false;
                profile.connection_policy = ConnectionPolicy::Manual;
                catalog.machines.push(profile);
                Ok(())
            })
            .unwrap();
            let mut fake = FakePreparer::with_ready("/opt/luvus");
            fake.on_verify = Some(Box::new(|_, _| {
                catalog::mutate(Some(1), |catalog| {
                    catalog.machines[0].label = "Renamed".into();
                    Ok(())
                })
                .unwrap();
            }));
            let error = api::dispatch_with(
                "machine.enable",
                &json!({"id":"build","if_revision":1}),
                &mut fake,
            )
            .unwrap_err();
            assert!(error
                .to_string()
                .starts_with("machine catalog revision conflict:"));
            assert!(format!("{error:#}").contains("catalog was not saved"));
            assert!(format!("{error:#}").contains("/opt/luvus"));
            assert!(fake.committed_binaries.is_empty());
            assert!(fake.notifications.is_empty());
        }
    }

    #[test]
    fn journal_cleanup_and_notifications_run_on_commit_across_all_surfaces() {
        // TUI add provisions and cleans up its durable receipt on commit.
        {
            let _env = crate::persist::test_env("machine-ops-journal-tui");
            let mut fake = FakePreparer::with_missing_and_provision("/opt/luvus");
            let outcome = super::super::add_profile_with(
                "Build".into(),
                "dev@build".into(),
                Some("review".into()),
                true,
                &mut fake,
            )
            .unwrap();
            assert!(matches!(
                outcome,
                super::super::ProfileSetupOutcome::Ready(_)
            ));
            assert_eq!(fake.committed_binaries, vec!["/opt/luvus"]);
            assert_eq!(fake.notifications, vec![1]);
            assert!(recovery::pending().unwrap().is_empty());
            assert_eq!(
                fake.events,
                vec![
                    "prepare:build",
                    "provision:build",
                    "verify:build",
                    "committed:/opt/luvus",
                    "notify:1"
                ]
            );
        }

        // CLI enable provisions and cleans up its durable receipt on commit.
        {
            let _env = crate::persist::test_env("machine-ops-journal-cli");
            catalog::mutate(Some(0), |catalog| {
                let mut profile = MachineProfile::new("build".into(), "dev@build".into());
                profile.enabled = false;
                profile.connection_policy = ConnectionPolicy::Manual;
                catalog.machines.push(profile);
                Ok(())
            })
            .unwrap();
            let mut fake = FakePreparer::with_missing_and_provision("/opt/luvus");
            let args = vec!["enable".into(), "build".into(), "--install".into()];
            let mut prompt = |_: &MachineProfile, _: &anyhow::Error| Ok(PromptDecision::Cancelled);
            assert_eq!(
                cli::run_with(
                    &args,
                    crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En),
                    &mut fake,
                    &mut prompt,
                )
                .unwrap(),
                0
            );
            assert_eq!(fake.committed_binaries, vec!["/opt/luvus"]);
            assert_eq!(fake.notifications, vec![2]);
            assert!(recovery::pending().unwrap().is_empty());
            let saved = &catalog::load().unwrap().catalog.machines[0];
            assert!(saved.enabled);
            assert!(saved.automatic_provisioning);
            assert_eq!(saved.remote_binary.as_deref(), Some("/opt/luvus"));
        }

        // UHP add & enable always invoke probe.committed() on commit.
        {
            let _env = crate::persist::test_env("machine-ops-journal-uhp");
            let mut add_fake = FakePreparer::with_ready("/opt/luvus");
            let added = api::dispatch_with(
                "machine.add",
                &json!({"id":"build","host":"dev@build","if_revision":0}),
                &mut add_fake,
            )
            .unwrap();
            assert_eq!(added["revision"], 1);
            assert_eq!(add_fake.committed_binaries, vec!["/opt/luvus"]);
            assert_eq!(add_fake.notifications, vec![1]);

            let mut disable_fake = FakePreparer::default();
            let disabled = api::dispatch_with(
                "machine.disable",
                &json!({"id":"build","if_revision":1}),
                &mut disable_fake,
            )
            .unwrap();
            assert_eq!(disabled["revision"], 2);
            assert_eq!(disable_fake.notifications, vec![2]);

            let mut enable_fake = FakePreparer::with_ready("/opt/luvus");
            let enabled = api::dispatch_with(
                "machine.enable",
                &json!({"id":"build","if_revision":2}),
                &mut enable_fake,
            )
            .unwrap();
            assert_eq!(enabled["revision"], 3);
            assert_eq!(enable_fake.committed_binaries, vec!["/opt/luvus"]);
            assert_eq!(enable_fake.notifications, vec![3]);
        }
    }

    #[test]
    fn approval_gating_enforces_surface_policies_and_never_provisions_unreachable_or_pinned_hosts()
    {
        // UHP Deny never provisions or verifies target.
        {
            let _env = crate::persist::test_env("machine-ops-approval-uhp-deny");
            let mut fake = FakePreparer::with_missing_no_provision();
            let error = api::dispatch_with(
                "machine.add",
                &json!({"id":"build","host":"dev@build","if_revision":0}),
                &mut fake,
            )
            .unwrap_err();
            assert!(error.to_string().contains("compatible Luvus was not found"));
            assert_eq!(fake.events, vec!["prepare:build"]);
            assert!(catalog::load().unwrap().catalog.machines.is_empty());
        }

        // TUI RequestApproval returns ApprovalRequired without provisioning.
        {
            let _env = crate::persist::test_env("machine-ops-approval-tui-request");
            let mut fake = FakePreparer::with_missing_no_provision();
            let outcome = super::super::add_profile_with(
                "Build".into(),
                "dev@build".into(),
                None,
                false,
                &mut fake,
            )
            .unwrap();
            assert!(matches!(
                outcome,
                super::super::ProfileSetupOutcome::ApprovalRequired(_)
            ));
            assert_eq!(
                fake.events,
                vec!["prepare:build", "verify_target:dev@build"]
            );
            assert!(catalog::load().unwrap().catalog.machines.is_empty());
        }

        // CLI Prompt: Unavailable fails closed; Cancelled aborts; Approved installs.
        for (decision, expected_err) in [
            (
                PromptDecision::Unavailable,
                Some("use machine add --install"),
            ),
            (PromptDecision::Cancelled, Some("machine setup cancelled")),
            (PromptDecision::Approved, None),
        ] {
            let _env = crate::persist::test_env("machine-ops-approval-cli-prompt");
            let mut fake = if expected_err.is_none() {
                FakePreparer::with_missing_and_provision("/opt/luvus")
            } else {
                FakePreparer::with_missing_no_provision()
            };
            let args = vec![
                "add".into(),
                "build".into(),
                "--host".into(),
                "dev@build".into(),
            ];
            let mut prompt = |_: &MachineProfile, _: &anyhow::Error| match decision {
                PromptDecision::Unavailable => Ok(PromptDecision::Unavailable),
                PromptDecision::Cancelled => Ok(PromptDecision::Cancelled),
                PromptDecision::Approved => Ok(PromptDecision::Approved),
            };
            let result = cli::run_with(
                &args,
                crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En),
                &mut fake,
                &mut prompt,
            );
            match expected_err {
                Some(needle) => {
                    assert!(result.unwrap_err().to_string().contains(needle));
                    assert!(catalog::load().unwrap().catalog.machines.is_empty());
                }
                None => {
                    assert_eq!(result.unwrap(), 0);
                    let saved = &catalog::load().unwrap().catalog.machines[0];
                    assert!(saved.automatic_provisioning);
                    assert_eq!(saved.remote_binary.as_deref(), Some("/opt/luvus"));
                }
            }
        }

        // TransportError never triggers approval prompt, target check, or install.
        {
            let _env = crate::persist::test_env("machine-ops-approval-transport");
            let mut fake = FakePreparer::with_transport_error();
            let error = super::super::add_profile_with(
                "Build".into(),
                "dev@build".into(),
                None,
                true,
                &mut fake,
            )
            .err()
            .expect("transport error must fail immediately");
            assert!(error.is::<TransportError>());
            assert_eq!(fake.events, vec!["prepare:build"]);
        }

        // Pinned non-managed binary is never provisioned even when Approved.
        {
            let _env = crate::persist::test_env("machine-ops-approval-pinned");
            catalog::mutate(Some(0), |catalog| {
                let mut profile = MachineProfile::new("build".into(), "dev@build".into());
                profile.enabled = false;
                profile.remote_binary = Some("/custom/luvus".into());
                profile.automatic_provisioning = false;
                profile.connection_policy = ConnectionPolicy::Manual;
                catalog.machines.push(profile);
                Ok(())
            })
            .unwrap();
            let mut fake = FakePreparer::with_missing_no_provision();
            let error = super::super::enable_profile_with("build", true, &mut fake)
                .err()
                .expect("pinned binary must not be replaced");
            assert!(error.to_string().contains("compatible Luvus was not found"));
            assert_eq!(fake.events, vec!["prepare:build"]);
        }
    }

    #[test]
    fn duplicate_id_race_is_rejected_across_all_surfaces() {
        // Explicit ID race during add (simulated same-revision insert bypassing
        // preflight): duplicate check inside mutate rejects cleanly and wraps
        // with prepared_commit_error.
        for surface in ["tui", "cli", "uhp"] {
            let _env = crate::persist::test_env(&format!("machine-ops-dup-race-{surface}"));
            let mut fake = FakePreparer::with_ready("/opt/luvus");
            fake.on_verify = Some(Box::new(|_, _| {
                let mut injected = catalog::load().unwrap().catalog;
                injected
                    .machines
                    .push(MachineProfile::new("build".into(), "dev@racer".into()));
                // Write directly without bumping revision to exercise the
                // in-lock duplicate-ID guard independently of revision conflict.
                catalog::write_private_json(
                    &catalog::path(),
                    &serde_json::to_vec_pretty(&injected).unwrap(),
                )
                .unwrap();
            }));

            let error = match surface {
                "tui" => super::super::add_profile_with(
                    "Build".into(),
                    "dev@build".into(),
                    None,
                    false,
                    &mut fake,
                )
                .err()
                .expect("duplicate id must fail"),
                "cli" => {
                    let args = vec![
                        "add".into(),
                        "build".into(),
                        "--host".into(),
                        "dev@build".into(),
                    ];
                    let mut prompt =
                        |_: &MachineProfile, _: &anyhow::Error| Ok(PromptDecision::Cancelled);
                    cli::run_with(
                        &args,
                        crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::En),
                        &mut fake,
                        &mut prompt,
                    )
                    .unwrap_err()
                }
                _ => api::dispatch_with(
                    "machine.add",
                    &json!({"id":"build","host":"dev@build","if_revision":0}),
                    &mut fake,
                )
                .unwrap_err(),
            };
            assert!(
                error.to_string().contains("catalog was not saved"),
                "{surface}: {error:#}"
            );
            assert!(
                format!("{error:#}").contains("already exists"),
                "{surface}: {error:#}"
            );
            assert!(fake.committed_binaries.is_empty());
            assert!(fake.notifications.is_empty());
            assert_eq!(catalog::load().unwrap().catalog.machines.len(), 1);
            assert_eq!(
                catalog::load().unwrap().catalog.machines[0].destination,
                "dev@racer"
            );
        }
    }

    #[test]
    fn rename_disable_remove_share_revision_fenced_protocol_without_ssh() {
        let _env = crate::persist::test_env("machine-ops-local-mutations");
        let mut fake = FakePreparer::with_ready("/opt/luvus");
        let added = add(
            AddRequest {
                id: ProfileId::Explicit("build".into()),
                label: Some("Build".into()),
                destination: "dev@build".into(),
                preferred_session: None,
                remote_binary: None,
                enabled: false,
                automatic_provisioning: false,
                expected_revision: Some(0),
            },
            ApprovalPolicy::Deny,
            &mut fake,
        )
        .unwrap();
        let MutationOutcome::Committed(added) = added else {
            panic!("disabled add should commit without approval");
        };
        assert_eq!(added.revision, 1);
        assert!(fake
            .events
            .iter()
            .all(|event| !event.starts_with("prepare:")));

        let renamed = rename("build", "Builder", Some(1), &mut fake).unwrap();
        assert_eq!(renamed.revision, 2);
        assert_eq!(renamed.machine.label, "Builder");

        let disabled = disable("build", Some(2), &mut fake).unwrap();
        assert_eq!(disabled.revision, 3);
        assert!(!disabled.machine.enabled);

        assert!(rename("build", "Stale", Some(1), &mut fake)
            .err()
            .expect("stale revision must fail")
            .to_string()
            .contains("revision conflict"));

        let removed = remove("build", Some(3), &mut fake).unwrap();
        assert_eq!(removed.revision, 4);
        assert_eq!(removed.machine.id, "build");
        assert!(catalog::load().unwrap().catalog.machines.is_empty());
        assert_eq!(fake.notifications, vec![1, 2, 3, 4]);
    }
}
