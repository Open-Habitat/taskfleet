//! Own exactly one switch under the permanent admission inode. The marker
//! outlives that lock on death. It authorizes only the recorded source and
//! target policies, not a new inference from the current set of run records.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;

use super::*;
use crate::store::PolicyIdentity;

const MAX_INHIBIT: u64 = 2 * MAX_PLAN + 32 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Inhibit {
    upgrade_home: u32,
    operation: String,
    plan_sha256: String,
    uid: u32,
    home: PathBuf,
    target_sha256: String,
    source: PolicyIdentity,
    target: PolicyIdentity,
    required: BTreeMap<PathBuf, String>,
}

fn foreign(path: &Path) -> CliError {
    refusal(
        "foreign_inhibit",
        "resume with the original gate and plan",
        &[],
        &[path],
    )
}

fn changed(home: &Path) -> CliError {
    refusal(
        "plan_changed",
        "restore the recorded plan and policy endpoints before retrying",
        &[],
        &[home],
    )
}

fn read(home: &Path) -> Result<Option<(Inhibit, Vec<u8>)>, CliError> {
    let path = home.join(admission::INHIBIT);
    let file = match regular(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(foreign(&path)),
    };
    let m = file.metadata().map_err(|e| io_failure(&path, &e))?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o600 || m.nlink() != 1 {
        return Err(foreign(&path));
    }
    let mut bytes = Vec::new();
    file.take(MAX_INHIBIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_failure(&path, &e))?;
    if bytes.len() as u64 > MAX_INHIBIT {
        return Err(foreign(&path));
    }
    let record: Inhibit = serde_json::from_slice(&bytes).map_err(|_| foreign(&path))?;
    // Native publication has a single encoding. Reject duplicate map keys,
    // missing fields and records made by a different gate or schema.
    if record.upgrade_home != 1
        || record.source == record.target
        || serde_json::to_vec(&record).ok().as_ref() != Some(&bytes)
    {
        return Err(foreign(&path));
    }
    Ok(Some((record, bytes)))
}

pub(in crate::run) fn is_native_inhibit(home: &Path) -> bool {
    matches!(read(home), Ok(Some(_)))
}

fn publish_marker(home: &Path, record: &Inhibit) -> Result<Vec<u8>, CliError> {
    let path = home.join(admission::INHIBIT);
    let bytes = serde_json::to_vec(record).map_err(|e| io_failure(&path, &io::Error::other(e)))?;
    if bytes.len() as u64 > MAX_INHIBIT {
        return Err(refusal(
            "unknown_state",
            "native inhibit would exceed its read bound",
            &[],
            &[&path],
        ));
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".upgrade-home-pending-")
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(home)
        .map_err(|e| io_failure(&path, &e))?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .and_then(|()| temp.write_all(&bytes))
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|e| io_failure(&path, &e))?;
    rename_no_replace(temp.path(), &path).map_err(|e| {
        if matches!(
            e.raw_os_error(),
            Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
        ) {
            refusal(
                "unknown_state",
                "the home filesystem does not support atomic no-replace rename",
                &[],
                &[home],
            )
        } else {
            io_failure(&path, &e)
        }
    })?;
    admission::sync_root(home)?;
    Ok(bytes)
}

// A link+unlink fallback can leave a multiply linked marker if killed in
// between. Such a marker could not be recovered by either owner.
#[cfg(target_os = "linux")]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt as _};
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: pointers name two live NUL-terminated absolute filenames.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn rename_no_replace(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn clear(home: &Path, expected: &[u8]) -> Result<(), CliError> {
    let path = home.join(admission::INHIBIT);
    if read(home)?.is_none_or(|(_, bytes)| bytes != expected) {
        return Err(foreign(&path));
    }
    fs::remove_file(&path).map_err(|e| io_failure(&path, &e))?;
    admission::sync_root(home)
}

fn verify_saved(plan: &Plan, record: &Inhibit) -> Result<BTreeSet<PathBuf>, CliError> {
    let mut inv = Inventory::new(plan)?;
    for (path, sha) in &record.required {
        let missing = || {
            refusal(
                "continuity_missing",
                "restore the recorded launch path and bytes",
                &[],
                &[path],
            )
        };
        let family = if *path == inv.target {
            Owner::Native
        } else {
            let artifact = inv.artifact(path).ok_or_else(missing)?;
            [Owner::Legacy, Owner::Four, Owner::Native]
                .into_iter()
                .find(|owner| supported(&artifact.version, *owner))
                .ok_or_else(missing)?
        };
        if inv.verify(path, family, None)?.sha256 != *sha {
            return Err(missing());
        }
    }
    Ok(inv.required.into_keys().collect())
}

fn sync_endpoint(home: &Path, stores: Option<&Stores>) -> Result<(), CliError> {
    if let Some(stores) = stores {
        let format = if stores.native_selected() {
            taskfleet_core::FORMAT_FIVE
        } else {
            taskfleet_core::FORMAT_FOUR
        };
        admission::sync_root(&home.join(format))?;
        admission::sync_root(&home.join("formats"))?;
    }
    admission::sync_root(home)
}

fn done(mut result: Preview<'_>, before: Layout) -> Preview<'_> {
    result.dry_run = false;
    result.state = "done";
    result.before = before;
    result.would.clear();
    result
}

pub(super) fn upgrade<'a>(
    plan: &'a Plan,
    digest: &str,
    dry: bool,
) -> Result<Preview<'a>, CliError> {
    let home = &plan.home;
    let path = home.join(admission::INHIBIT);
    let gate = admission::observe(home)?;
    let wait = if dry { 0 } else { APPLY_WAIT_SECS };
    if gate.is_none() && marker(home)? {
        // A protocol owner always held the permanent inode before publishing.
        let pending = read(home)?;
        if pending.as_ref().is_some_and(|(r, _)| {
            r.operation == plan.operation && r.uid == plan.uid && r.home == *home
        }) {
            return Err(refusal(
                "unknown_state",
                "native inhibit has lost its permanent admission lock; inspect the original home",
                &[],
                &[home],
            ));
        }
        return Err(foreign(&path));
    }
    let gate = match gate {
        Some(gate) => gate,
        None if dry => return Ok(classify(plan, false, wait)?.view),
        None => {
            // Never fabricate a missing lock for a populated home. Repeat the
            // same survey under the resulting inode before the first change.
            classify(plan, false, wait)?;
            admission::establish(home)?
        }
    };
    canonical_home(home, plan.uid)?;
    let pending = read(home)?;
    if let Some((record, bytes)) = pending {
        // Recheck under EX: another installer may have established the inode
        // between the initial lockless read and acquisition.
        if record.operation != plan.operation || record.uid != plan.uid || record.home != *home {
            return Err(foreign(&path));
        }
        if record.plan_sha256 != digest || record.target_sha256 != plan.target_sha256 {
            return Err(changed(home));
        }
        return resume(plan, dry, &record, &bytes);
    }
    let assessment = classify(plan, true, wait)?;
    if dry {
        return Ok(assessment.view);
    }
    let before = assessment.view.before;
    let Some(target) = assessment.publication else {
        // No changes. A killed predecessor may have unlinked the marker but
        // not synced that unlink, so make absence durable before admitting.
        admission::sync_root(home)?;
        return Ok(done(assessment.view, before));
    };
    let source = PolicyIdentity::read(home)?;
    let record = Inhibit {
        upgrade_home: 1,
        operation: plan.operation.clone(),
        plan_sha256: digest.to_owned(),
        uid: plan.uid,
        home: home.clone(),
        target_sha256: plan.target_sha256.clone(),
        target: source
            .clone()
            .with_five(target.policy().expect("prepared policy"))?,
        source,
        required: assessment.required,
    };
    gate.sync(home)?;
    let bytes = publish_marker(home, &record)?;
    complete(plan, &record, &bytes, Some(target), before)
}

fn resume<'a>(
    plan: &'a Plan,
    dry: bool,
    record: &Inhibit,
    bytes: &[u8],
) -> Result<Preview<'a>, CliError> {
    let home = &plan.home;
    let stores = store::load(home)?;
    store::validate_legacy_layout(home)?;
    let observed = PolicyIdentity::read(home)?;
    let at_source = observed == record.source;
    if !at_source && observed != record.target {
        return Err(changed(home));
    }
    let retained = verify_saved(plan, record)?;
    let assessment = match classify(plan, true, if dry { 0 } else { APPLY_WAIT_SECS }) {
        Ok(assessment) => assessment,
        // The source store layout, policy bytes and recorded artifacts
        // still define the original routes. Let that owner settle blocked
        // work: reattach and resume need the admission that we fence. A
        // first attempt refused the same way leaves exactly this state. A
        // busy read, an I/O fault or a missing continuation settles nothing.
        Err(err)
            if !dry
                && at_source
                && matches!(
                    err.code.as_str(),
                    "unfinished_create"
                        | "unknown_state"
                        | "unsupported_origin"
                        | "upgrade_state_unverifiable"
                        | "upgrade_state_schema_incompatible"
                ) =>
        {
            sync_endpoint(home, stores.as_ref())?;
            clear(home, bytes)?;
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    let target = assessment.publication;
    if at_source {
        let policy = target
            .as_ref()
            .and_then(Stores::policy)
            .ok_or_else(|| changed(home))?;
        if observed.with_five(policy)? != record.target {
            return Err(changed(home));
        }
    } else if target.is_some() {
        return Err(changed(home));
    }
    let mut view = assessment.view;
    if dry {
        view.state = "resume";
        view.inhibited = true;
        view.would.push("finish-inhibit");
        view.required.extend(retained);
        return Ok(view);
    }
    let before = view.before;
    complete(plan, record, bytes, target, before)
}

fn complete<'a>(
    plan: &'a Plan,
    record: &Inhibit,
    bytes: &[u8],
    target: Option<Stores>,
    before: Layout,
) -> Result<Preview<'a>, CliError> {
    let home = &plan.home;
    if let Some(target) = target {
        // A killed publisher may have made the marker visible before its
        // directory sync. Make the fence durable before touching the policy.
        admission::sync_root(home)?;
        let result = if before == Layout::Isolated5 {
            target.enroll()
        } else {
            target.provision()
        };
        result.map_err(|err| refusal("io_uncertain", err.message, &[], &[home]))?;
        target.verify_policy()?;
    }
    let stores = store::load(home)?;
    if PolicyIdentity::read(home)? != record.target {
        return Err(changed(home));
    }
    sync_endpoint(home, stores.as_ref())?;
    let retained = verify_saved(plan, record)?;
    let assessment = classify(plan, true, APPLY_WAIT_SECS)?;
    if assessment.publication.is_some() {
        return Err(changed(home));
    }
    clear(home, bytes)?;
    let mut view = done(assessment.view, before);
    view.required.extend(retained);
    Ok(view)
}
