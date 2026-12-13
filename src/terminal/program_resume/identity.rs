//! Bind reports to a live process inside the owning PTY.
use super::*;

/// Process facts required before a report can replace a record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProcessIdentity {
    pub start: String,
    pub user: String,
    pub cwd: Option<PathBuf>,
    pub direct: bool,
}

pub(crate) fn current_user_marker() -> Option<String> {
    #[cfg(unix)]
    {
        let effective = unsafe { libc::geteuid() };
        let real = unsafe { libc::getuid() };
        (effective != 0 && effective == real).then(|| format!("unix:{effective}"))
    }
    #[cfg(windows)]
    {
        crate::platform::current_resume_user()
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

pub(crate) fn user_marker_matches(recorded: &str) -> bool {
    current_user_marker().is_some_and(|current| current == recorded)
}

/// Observe every report in one batch against a single process-parent snapshot.
///
/// Each reporting pid's start marker is read before the snapshot and checked
/// again afterwards, along with the root and every walked ancestor. A pid
/// recycled during the read fails closed instead of binding a different
/// process instance.
pub(crate) fn observe_batch(
    root: u32,
    root_start: Option<&str>,
    reports: &[Report],
) -> Vec<Option<(ProcessIdentity, u16)>> {
    let starts: Vec<Option<String>> = reports
        .iter()
        .map(|report| crate::platform::process_start_marker(report.pid))
        .collect();
    let parents = crate::platform::process_parents();
    reports
        .iter()
        .zip(starts)
        .map(|(report, start_before)| {
            let parents = parents.as_ref()?;
            let start_before = start_before?;
            observe_with_parents(parents, root, root_start, report.pid, &start_before)
        })
        .collect()
}

fn observe_with_parents(
    parents: &HashMap<u32, u32>,
    root: u32,
    root_start: Option<&str>,
    pid: u32,
    start_before: &str,
) -> Option<(ProcessIdentity, u16)> {
    if root == 0 || pid == 0 || start_before.is_empty() {
        return None;
    }
    let root_start = root_start?;
    let chain = ancestor_chain(parents, root, pid)?;
    if crate::platform::process_start_marker(pid).as_deref() != Some(start_before) {
        return None;
    }
    if crate::platform::process_start_marker(root).as_deref() != Some(root_start) {
        return None;
    }
    let mut markers = Vec::with_capacity(chain.len());
    for hop in &chain {
        markers.push((*hop, crate::platform::process_start_marker(*hop)?));
    }
    for (hop, marker) in &markers {
        if crate::platform::process_start_marker(*hop).as_deref() != Some(marker.as_str()) {
            return None;
        }
    }
    let user = crate::platform::process_user_marker(pid)?;
    if current_user_marker().as_deref() != Some(user.as_str()) {
        return None;
    }
    let depth = u16::try_from(chain.len().saturating_sub(1)).ok()?;
    Some((
        ProcessIdentity {
            start: start_before.to_string(),
            user,
            cwd: crate::platform::process_cwd(pid).filter(|path| path.is_absolute()),
            direct: pid == root,
        },
        depth,
    ))
}

/// `pid` through `root`, inclusive. `None` when the chain is broken, cyclic,
/// or longer than 64 hops.
fn ancestor_chain(parents: &HashMap<u32, u32>, root: u32, pid: u32) -> Option<Vec<u32>> {
    if pid == 0 || root == 0 {
        return None;
    }
    let mut chain = vec![pid];
    if pid == root {
        return Some(chain);
    }
    let mut current = pid;
    let mut seen = HashSet::from([pid]);
    while chain.len() <= 64 {
        let parent = *parents.get(&current)?;
        if parent == 0 || parent == current || !seen.insert(parent) {
            return None;
        }
        chain.push(parent);
        if parent == root {
            return Some(chain);
        }
        current = parent;
    }
    None
}
