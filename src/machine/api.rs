//! Owner-local machine catalog operations used by the scoped UHP gateway.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::catalog::{self, MachineProfile};
use super::ops::{self, AddRequest, ApprovalPolicy, MutationOutcome, ProfileId};

pub(crate) const READ_METHODS: &[&str] = &[
    "machine.list",
    "machine.get",
    "machine.status",
    "machine.sessions",
];
pub(crate) const CONTROL_METHODS: &[&str] = &[
    "machine.add",
    "machine.rename",
    "machine.enable",
    "machine.disable",
    "machine.remove",
];

pub(crate) fn allowed(method: &str, control: bool) -> bool {
    READ_METHODS.contains(&method) || (control && CONTROL_METHODS.contains(&method))
}

pub(crate) fn dispatch(method: &str, params: &Value) -> Result<Value> {
    dispatch_with(method, params, &mut ops::SshPreparer)
}

pub(super) fn dispatch_with(
    method: &str,
    params: &Value,
    preparer: &mut impl ops::RemotePreparer,
) -> Result<Value> {
    let result = match method {
        "machine.list" => list(params),
        "machine.get" => get(params),
        "machine.status" => status(params),
        "machine.sessions" => sessions(params),
        "machine.add" => add(params, preparer),
        "machine.rename" => rename(params, preparer),
        "machine.enable" => set_enabled(params, true, preparer),
        "machine.disable" => set_enabled(params, false, preparer),
        "machine.remove" => remove(params, preparer),
        _ => Err(anyhow!("unknown machine method `{method}`")),
    };
    result.map_err(project_uhp_error)
}

/// Preserve the `machine catalog revision conflict:` outer prefix expected by
/// `src/uhp/gateway.rs` while retaining `catalog::prepared_commit_error` and
/// its recovery guidance in the error chain.
fn project_uhp_error(error: anyhow::Error) -> anyhow::Error {
    if !error
        .to_string()
        .starts_with("machine catalog revision conflict:")
    {
        if let Some(conflict) = error
            .chain()
            .map(ToString::to_string)
            .find(|message| message.starts_with("machine catalog revision conflict:"))
        {
            return error.context(conflict);
        }
    }
    error
}

fn list(params: &Value) -> Result<Value> {
    reject_unknown(params, &[])?;
    let loaded = catalog::load()?;
    Ok(
        json!({"type":"machine_list","revision":loaded.catalog.revision,
        "machines":loaded.catalog.machines.iter().map(project).collect::<Vec<_>>(),
        "warnings":public_warnings(&loaded.warnings)}),
    )
}

fn get(params: &Value) -> Result<Value> {
    reject_unknown(params, &["id"])?;
    let id = string(params, "id")?;
    catalog::validate_id(id)?;
    let loaded = catalog::load()?;
    Ok(json!({"type":"machine","revision":loaded.catalog.revision,
        "machine":project(ops::find(&loaded.catalog, id)?),"warnings":public_warnings(&loaded.warnings)}))
}

fn public_warnings(warnings: &[String]) -> Vec<&'static str> {
    if warnings.is_empty() {
        Vec::new()
    } else {
        vec!["catalog_entries_invalid"]
    }
}

#[cfg(test)]
#[test]
fn catalog_warning_projection_never_exposes_owner_details() {
    assert!(public_warnings(&[]).is_empty());
    assert_eq!(
        public_warnings(&["private-user@host /private/catalog.json".into()]),
        vec!["catalog_entries_invalid"]
    );
}

fn status(params: &Value) -> Result<Value> {
    reject_unknown(params, &["id"])?;
    let id = string(params, "id")?;
    catalog::validate_id(id)?;
    let loaded = catalog::load()?;
    match super::inspect_profile(ops::find(&loaded.catalog, id)?) {
        Ok((probe, endpoint)) => Ok(json!({"type":"machine_status","machine":id,
            "state":"online","probe":project_probe(&probe),
            "session":endpoint.session,"workspaces":endpoint.workspace_count})),
        Err(_) => Ok(json!({"type":"machine_status","machine":id,
            "state":"attention","error":"machine probe failed"})),
    }
}

fn sessions(params: &Value) -> Result<Value> {
    reject_unknown(params, &["id"])?;
    let id = string(params, "id")?;
    catalog::validate_id(id)?;
    let loaded = catalog::load()?;
    Ok(json!({"type":"machine_sessions","machine":id,
        "sessions":super::ssh::sessions(ops::find(&loaded.catalog, id)?)?}))
}

fn add(params: &Value, preparer: &mut impl ops::RemotePreparer) -> Result<Value> {
    reject_unknown(
        params,
        &[
            "id",
            "host",
            "label",
            "preferred_session",
            "remote_binary",
            "enabled",
            "if_revision",
        ],
    )?;
    let request = AddRequest {
        id: ProfileId::Explicit(string(params, "id")?.to_string()),
        label: optional_string(params, "label")?.map(str::to_string),
        destination: string(params, "host")?.to_string(),
        preferred_session: optional_string(params, "preferred_session")?.map(str::to_string),
        remote_binary: optional_string(params, "remote_binary")?.map(str::to_string),
        enabled: optional_bool(params, "enabled")?.unwrap_or(true),
        automatic_provisioning: false,
        expected_revision: Some(required_revision(params)?),
    };
    let committed = match ops::add(request, ApprovalPolicy::Deny, preparer)? {
        MutationOutcome::Committed(committed) => committed,
        MutationOutcome::ApprovalRequired(reason) => return Err(anyhow!(reason)),
    };
    Ok(json!({"type":"machine","revision":committed.revision,
        "machine":project(&committed.machine),
        "probe":committed.probe.as_ref().map(project_probe)}))
}

fn rename(params: &Value, preparer: &mut impl ops::RemotePreparer) -> Result<Value> {
    reject_unknown(params, &["id", "label", "if_revision"])?;
    let id = string(params, "id")?;
    let label = string(params, "label")?;
    let committed = ops::rename(id, label, Some(required_revision(params)?), preparer)?;
    Ok(mutation_result(&committed))
}

fn set_enabled(
    params: &Value,
    enabled: bool,
    preparer: &mut impl ops::RemotePreparer,
) -> Result<Value> {
    reject_unknown(params, &["id", "if_revision"])?;
    let id = string(params, "id")?;
    let expected = required_revision(params)?;
    let committed = if enabled {
        match ops::enable(id, Some(expected), ApprovalPolicy::Deny, preparer)? {
            MutationOutcome::Committed(committed) => *committed,
            MutationOutcome::ApprovalRequired(reason) => return Err(anyhow!(reason)),
        }
    } else {
        ops::disable(id, Some(expected), preparer)?
    };
    Ok(mutation_result(&committed))
}

fn remove(params: &Value, preparer: &mut impl ops::RemotePreparer) -> Result<Value> {
    reject_unknown(params, &["id", "if_revision"])?;
    let id = string(params, "id")?;
    let committed = ops::remove(id, Some(required_revision(params)?), preparer)?;
    Ok(
        json!({"type":"machine_removed","revision":committed.revision,
        "machine":project(&committed.machine)}),
    )
}

fn mutation_result(committed: &ops::CommittedMachine) -> Value {
    json!({"type":"machine","revision":committed.revision,
        "machine":project(&committed.machine)})
}

fn project(profile: &MachineProfile) -> Value {
    json!({
        "id":profile.id,
        "label":profile.label,
        "transport":profile.transport,
        "enabled":profile.enabled,
        "prepared":profile.remote_binary.is_some(),
        "automatic_provisioning":profile.automatic_provisioning,
        "preferred_session":profile.preferred_session,
        "connection_policy":profile.connection_policy,
    })
}

fn project_probe(probe: &super::ssh::ProbeResult) -> Value {
    json!({
        "version":probe.version,
        "os":probe.os,
        "arch":probe.arch,
    })
}

fn string<'a>(params: &'a Value, key: &str) -> Result<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("`{key}` must be a non-empty string"))
}

fn optional_string<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match params.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|value| !value.is_empty())
            .map(Some)
            .ok_or_else(|| anyhow!("`{key}` must be a non-empty string")),
    }
}

fn optional_bool(params: &Value, key: &str) -> Result<Option<bool>> {
    match params.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| anyhow!("`{key}` must be a boolean")),
    }
}

fn required_revision(params: &Value) -> Result<u64> {
    match params.get("if_revision") {
        None => Err(anyhow!("`if_revision` is required")),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| anyhow!("`if_revision` must be an unsigned integer")),
    }
}

fn reject_unknown(params: &Value, allowed: &[&str]) -> Result<()> {
    let object = params
        .as_object()
        .ok_or_else(|| anyhow!("params must be an object"))?;
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(anyhow!("unknown parameter `{key}`"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uhp_catalog_mutations_are_revision_checked_and_shape_strict() {
        let _env = crate::persist::test_env("machine-api");
        let added = dispatch(
            "machine.add",
            &json!({
                "id":"build","host":"dev@build","preferred_session":"review",
                "enabled":false,"if_revision":0
            }),
        )
        .unwrap();
        assert_eq!(added["revision"], 1);
        assert_eq!(added["machine"]["automatic_provisioning"], false);
        assert_eq!(added["machine"]["preferred_session"], "review");
        assert_eq!(
            dispatch("machine.list", &json!({})).unwrap()["machines"][0]["id"],
            "build"
        );
        assert!(dispatch(
            "machine.rename",
            &json!({
                "id":"build","label":"Builder","if_revision":0
            })
        )
        .unwrap_err()
        .to_string()
        .contains("revision conflict"));
        assert!(dispatch(
            "machine.add",
            &json!({
                "id":"x","host":"x","extra":true
            })
        )
        .is_err());
        assert!(dispatch("machine.disable", &json!({"id":"build"}))
            .unwrap_err()
            .to_string()
            .contains("if_revision"));
        assert!(dispatch(
            "machine.add",
            &json!({"id":"network-must-not-run","host":"invalid","enabled":true})
        )
        .unwrap_err()
        .to_string()
        .contains("if_revision"));
    }
}
