//! Live append gates. The journal establishes what happened; the claim below
//! is a no-reassignment reservation shared by all conversation runs in the
//! logical home. Reserve before appending Bind, so a crash can strand a claim
//! but cannot transfer it. Retries converge on the same full run ID and binding.

use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{invalid, BorrowedWorkspace, Change, NativeBinding, Transition, EVENT};
use crate::structured::{AttemptChange, AttemptTransition, ATTEMPT_TRANSITION};
use crate::{read_manifest, Event, Kind, Result, RunId, RunLock, RunPaths};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    run_id: RunId,
    binding: NativeBinding,
}

fn owner_uid() -> u32 {
    // SAFETY: this reads the effective UID without any pointers.
    unsafe { libc::geteuid() }
}

fn private(path: &Path) -> Result<()> {
    let m = path
        .symlink_metadata()
        .map_err(|e| crate::Error::io(path, e))?;
    if !m.is_dir() || m.uid() != owner_uid() || m.mode() & 0o7777 != 0o700 {
        return Err(invalid(
            path,
            "conversation store is not a private directory",
        ));
    }
    Ok(())
}

fn store(paths: &RunPaths, staging_allowed: bool) -> Result<(&Path, &Path)> {
    let bad = || {
        invalid(
            &paths.root,
            "conversations require a private isolated format-5 record",
        )
    };
    if !cfg!(target_os = "linux")
        || paths.root.file_name().and_then(|n| n.to_str()) != Some(paths.run_id.as_str())
    {
        return Err(bad());
    }
    let collection = paths.root.parent().ok_or_else(bad)?;
    if !collection.ends_with("records") {
        return Err(bad());
    }
    let mut store = collection.parent().ok_or_else(bad)?;
    if store.ends_with(".stage") {
        if !staging_allowed {
            return Err(bad());
        }
        private(store)?;
        store = store.parent().ok_or_else(bad)?;
    }
    if !store.ends_with(crate::FORMAT_FIVE) {
        return Err(bad());
    }
    let formats = store.parent().ok_or_else(bad)?;
    let home = formats.parent().ok_or_else(bad)?;
    for path in [formats, store, collection, &paths.root] {
        private(path)?;
    }
    if store
        .canonicalize()
        .map_err(|e| crate::Error::io(store, e))?
        != store
    {
        return Err(bad());
    }
    Ok((home, store))
}

fn claim_path(dir: &Path, binding: &NativeBinding) -> Result<PathBuf> {
    // The resume handle and profile are deliberately not keys: two routes to
    // the same native identity must contend on the same reservation.
    let tuple = (
        &binding.harness,
        &binding.store,
        &binding.session.session_id,
    );
    let encoded = serde_json::to_vec(&tuple).map_err(|e| crate::Error::json(dir, e))?;
    Ok(dir.join(format!("{:x}.json", Sha256::digest(encoded))))
}

fn ensure_claim(
    home: &Path,
    paths: &RunPaths,
    binding: &NativeBinding,
    reserve: bool,
) -> Result<()> {
    let dir = home.join(".conversation-claims");
    if reserve {
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => sync(home)?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(crate::Error::io(&dir, e)),
        }
    }
    private(&dir)?;
    let key = claim_path(&dir, binding)?;
    // Run lock -> reservation lock. No operation under the latter opens
    // another run or waits on an owner. Read-only verification needs no lock:
    // reservations appear by atomic publish and are never removed or replaced.
    let _guard = reserve
        .then(|| RunLock::acquire(&key.with_extension("lock")))
        .transpose()?;
    let expected = Claim {
        run_id: paths.run_id.clone(),
        binding: binding.clone(),
    };
    let mut opts = OpenOptions::new();
    opts.read(true);
    crate::nofollow(&mut opts).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    match opts.open(&key) {
        Ok(file) => {
            let m = file.metadata().map_err(|e| crate::Error::io(&key, e))?;
            if !m.is_file()
                || m.uid() != owner_uid()
                || m.mode() & 0o7777 != 0o600
                || m.len() > 32768
            {
                return Err(invalid(
                    &key,
                    "native session claim is not a private reservation",
                ));
            }
            let claim: Claim = serde_json::from_reader(file.take(32769))
                .map_err(|e| crate::Error::json(&key, e))?;
            if claim != expected {
                return Err(invalid(
                    &key,
                    "native session is already reserved by another binding",
                ));
            }
        }
        Err(e) if reserve && e.kind() == std::io::ErrorKind::NotFound => {
            crate::atomic::write_private_reservation(&key, &expected)?;
        }
        Err(e) => return Err(crate::Error::io(&key, e)),
    }
    if reserve {
        // Flush even on retry: the previous process may have died after rename.
        sync(&dir)?;
        sync(home)?;
    }
    Ok(())
}

use std::os::unix::fs::OpenOptionsExt as _;

pub(super) fn reserve_import(paths: &RunPaths, binding: &NativeBinding) -> Result<()> {
    if binding.harness != "agy" || !binding.valid() {
        return Err(invalid(&paths.root, "invalid ACP import binding"));
    }
    let (home, _) = store(paths, true)?;
    ensure_claim(home, paths, binding, true)
}

pub(super) fn verify_binding(paths: &RunPaths, binding: &NativeBinding) -> Result<()> {
    let (home, _) = store(paths, false)?;
    ensure_claim(home, paths, binding, false)
}

fn sync(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(|e| crate::Error::io(path, e))
}

pub(crate) fn before_append(paths: &RunPaths, ev: &Event) -> Result<()> {
    if ev.kind == "run.created" {
        if ev.data.get("kind").and_then(serde_json::Value::as_str) == Some("conversation") {
            store(paths, true)?;
            let workspace: BorrowedWorkspace =
                serde_json::from_value(ev.data["borrowed_workspace"].clone())
                    .map_err(|e| crate::Error::json(paths.events(), e))?;
            workspace.verify()?;
        }
        return Ok(());
    }
    if !matches!(ev.kind.as_str(), EVENT | ATTEMPT_TRANSITION) {
        return Ok(());
    }
    let m = read_manifest(paths)?;
    if m.kind != Kind::Conversation {
        return Ok(());
    }
    let state = m
        .conversation
        .ok_or_else(|| invalid(&paths.root, "missing conversation state"))?;
    if ev.kind == EVENT {
        let t: Transition = serde_json::from_value(ev.data.clone())
            .map_err(|e| crate::Error::json(paths.events(), e))?;
        // Stop and End must work even when workspace or session evidence was lost.
        if matches!(
            t.change,
            Change::EndRequested | Change::End | Change::StopRequested
        ) {
            return Ok(());
        }
        let (home, _) = store(paths, false)?;
        if matches!(
            t.change,
            Change::Bind { .. }
                | Change::Ready { .. }
                | Change::Begin { .. }
                | Change::Resume { .. }
        ) {
            state.workspace.verify()?;
        }
        if let Change::Bind { binding } = t.change {
            ensure_claim(home, paths, &binding, true)?;
        } else if let Some(binding) = state.binding {
            ensure_claim(home, paths, &binding, false)?;
        }
    } else {
        let t: AttemptTransition = serde_json::from_value(ev.data.clone())
            .map_err(|e| crate::Error::json(paths.events(), e))?;
        if matches!(
            t.change,
            AttemptChange::Prepared { .. }
                | AttemptChange::LaunchRequested { .. }
                | AttemptChange::ChildRegistered { .. }
                | AttemptChange::SessionBound { .. }
        ) {
            let (home, store) = store(
                paths,
                matches!(t.change, AttemptChange::Prepared { .. }) && state.binding.is_none(),
            )?;
            use std::os::unix::ffi::OsStrExt as _;
            if t.epoch.state_home_digest
                != format!("{:x}", Sha256::digest(store.as_os_str().as_bytes()))
            {
                return Err(invalid(
                    &paths.root,
                    "conversation epoch is bound to another store",
                ));
            }
            state.workspace.verify()?;
            if let Some(binding) = state.binding {
                ensure_claim(home, paths, &binding, false)?;
            }
        }
    }
    Ok(())
}
