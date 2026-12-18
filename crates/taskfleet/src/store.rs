//! ADR 0006 routing. The logical home owns config, admission and key locks;
//! the selected physical root owns run state. Only the admission successor
//! may provision the private continuation record; no CLI option activates it.

use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use taskfleet_core::{RunId, RunPaths, FORMAT_FOUR};

use crate::error::CliError;
use crate::run::{parse_run_id, RunSelector};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Continuation {
    legacy_writer: PathBuf,
    sha256: String,
}

pub(crate) struct Stores {
    home: PathBuf,
    native: PathBuf,
    continuation: Continuation,
}

static STORES: OnceLock<Stores> = OnceLock::new();

pub(crate) fn active() -> Option<&'static Stores> {
    STORES.get()
}

fn invalid(message: impl std::fmt::Display) -> CliError {
    CliError::system("run_store_unavailable", message.to_string())
}

/// Don't interpret a bad or partly provisioned partition as an unpartitioned
/// home. A missing executable, unlike a missing policy, still permits reads.
pub(crate) fn initialize(home: &Path) -> Result<Option<&'static Stores>, CliError> {
    if home
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(invalid("state home must not contain parent traversal"));
    }
    let formats = home.join("formats");
    let native = home.join(FORMAT_FOUR);
    // Reserve the partition namespace even when selected as an explicit home.
    if home.ancestors().any(|p| p.ends_with(FORMAT_FOUR))
        || home
            .canonicalize()
            .is_ok_and(|p| p.ancestors().any(|p| p.ends_with(FORMAT_FOUR)))
    {
        return Err(invalid(
            "TASKFLEET_HOME must select the logical home, not a run store",
        ));
    }
    if !directory(&formats, true)? {
        return Ok(None);
    }
    // The logical root can be on a symlinked platform prefix (e.g. /var on
    // macOS), but not selected through an alias once it owns two stores.
    if home.canonicalize().map_err(invalid)? != home {
        return Err(invalid("partitioned home must use its canonical path"));
    }
    if !directory(&native, true)? {
        return Err(invalid("formats exists without a schema-4 store"));
    }
    for (path, private) in [
        (taskfleet_core::runs_dir(home), false),
        (taskfleet_core::staging_dir(home), false),
        (
            taskfleet_core::runs_dir(&taskfleet_core::staging_dir(home)),
            false,
        ),
        (taskfleet_core::runs_dir(&native), true),
        (taskfleet_core::staging_dir(&native), true),
        (
            taskfleet_core::runs_dir(&taskfleet_core::staging_dir(&native)),
            true,
        ),
        (native.join("abandoned"), true),
    ] {
        directory(&path, private)?;
    }
    let policy = native.join("continuation.json");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&policy)
        .map_err(|e| invalid(format!("open {}: {e}", policy.display())))?;
    let meta = file.metadata().map_err(invalid)?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.len() > 8192
    {
        return Err(invalid(format!(
            "invalid continuation record {}",
            policy.display()
        )));
    }
    let continuation: Continuation = serde_json::from_reader(file).map_err(invalid)?;
    if !continuation.legacy_writer.is_absolute()
        || continuation.sha256.len() != 64
        || !continuation.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid("invalid continuation writer path or digest"));
    }
    let _ = STORES.set(Stores {
        home: home.to_owned(),
        native,
        continuation,
    });
    Ok(active())
}

fn directory(path: &Path, private: bool) -> Result<bool, CliError> {
    match std::fs::symlink_metadata(path) {
        Ok(m)
            if m.is_dir()
                && (!private
                    || (m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7777 == 0o700)) =>
        {
            Ok(true)
        }
        Ok(_) => Err(invalid(format!(
            "not a real{} store directory: {}",
            if private { " private" } else { "" },
            path.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(invalid(format!("inspect {}: {e}", path.display()))),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    Legacy,
    Native,
}

impl Stores {
    pub(crate) fn root(&self, owner: Owner) -> &Path {
        match owner {
            Owner::Legacy => &self.home,
            Owner::Native => &self.native,
        }
    }

    pub(crate) fn roots(&self) -> [&Path; 2] {
        [&self.home, &self.native]
    }

    pub(crate) fn exact(&self, run_id: &RunId) -> Result<Owner, CliError> {
        self.select(|root| {
            let path = taskfleet_core::run_dir(root, run_id);
            Ok(directory(&path, false)?.then(|| run_id.clone()))
        })?
        .map(|(owner, _)| owner)
        .ok_or_else(|| {
            CliError::user(
                "run_not_found",
                format!("run {run_id} not found in either store"),
            )
        })
    }

    pub(crate) fn selector(&self, arg: &str, names: bool) -> Result<(Owner, RunId), CliError> {
        let id = match RunSelector::parse(arg) {
            Ok(RunSelector::Exact(id)) => id,
            Ok(RunSelector::Prefix(_)) => {
                self.select(|root| match RunSelector::parse(arg)?.resolve(root) {
                    Ok(id) => Ok(Some(id)),
                    Err(e) if e.code == "run_not_found" => Ok(None),
                    Err(e) => Err(e),
                })?
                .map(|(_, id)| id)
                .ok_or_else(|| CliError::user("run_not_found", format!("no run matches {arg:?}")))?
            }
            Err(e) if names && taskfleet_core::ResidentPolicy::validate_name(arg).is_ok() => {
                let cwd = std::env::current_dir().map_err(invalid)?;
                let creator = crate::home::creator_session()?;
                match crate::run::resident::resolve_name_in(
                    &self.roots(),
                    arg,
                    &cwd,
                    creator.as_ref(),
                ) {
                    Err(missing) if missing.code == "run_not_found" => return Err(e),
                    result => result?,
                }
            }
            Err(e) => return Err(e),
        };
        Ok((self.exact(&id)?, id))
    }

    pub(crate) fn current(&self) -> Result<(Owner, RunId), CliError> {
        let cwd = std::env::current_dir().map_err(invalid)?;
        let (_, id) = self
            .select(
                |root| match crate::run::ownership::resolve_current(root, &cwd) {
                    Ok(id) => Ok(Some(id)),
                    Err(e) if e.code == "run_owner_not_found" => Ok(None),
                    Err(e) => Err(e),
                },
            )?
            .ok_or_else(|| CliError::user("run_owner_not_found", "no run owns this worktree"))?;
        Ok((self.exact(&id)?, id))
    }

    fn select(
        &self,
        find: impl Fn(&Path) -> Result<Option<RunId>, CliError>,
    ) -> Result<Option<(Owner, RunId)>, CliError> {
        let legacy = find(&self.home)?;
        let native = find(&self.native)?;
        match (legacy, native) {
            (Some(a), Some(b)) => Err(CliError::user(
                "ambiguous_run_store",
                format!("selector matches both stores: legacy {a}, schema-4 {b}"),
            )),
            (Some(id), None) => Ok(Some((Owner::Legacy, id))),
            (None, Some(id)) => Ok(Some((Owner::Native, id))),
            (None, None) => Ok(None),
        }
    }

    /// Exec the retained verifier-selected executable, never a PATH lookup.
    /// Activation owns artifact authentication and must retain the exact bytes
    /// at this path, not replace the path with a new selector or symlink.
    pub(crate) fn legacy_exec(&self) -> CliError {
        match self.legacy_command() {
            Ok(mut command) => {
                crate::cli::flush_logs();
                CliError::system(
                    "legacy_writer_unavailable",
                    format!(
                        "exec legacy writer: {}",
                        command.args(std::env::args_os().skip(1)).exec()
                    ),
                )
            }
            Err(error) => error,
        }
    }

    pub(crate) fn legacy_command(&self) -> Result<Command, CliError> {
        let writer = &self.continuation.legacy_writer;
        let e = |detail: &str| {
            CliError::system(
                "legacy_writer_unavailable",
                format!(
                    "retained writer {}: {detail}; run state was not changed",
                    writer.display()
                ),
            )
        };
        if writer.canonicalize().ok().as_ref() != Some(writer) {
            return Err(e("not a canonical executable path"));
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(writer)
            .map_err(|err| e(&err.to_string()))?;
        let meta = file.metadata().map_err(|err| e(&err.to_string()))?;
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return Err(e("not a regular executable"));
        }
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest).map_err(|err| e(&err.to_string()))?;
        if format!("{:x}", digest.finalize()) != self.continuation.sha256 {
            return Err(e("digest does not match the admission record"));
        }
        let mut command = Command::new(writer);
        command.env(crate::home::HOME_ENV, &self.home);
        Ok(command)
    }
}

pub(crate) fn exact_path(run: &str) -> Result<Option<(Owner, RunPaths)>, CliError> {
    active()
        .map(|stores| {
            let id = parse_run_id(run)?;
            let owner = stores.exact(&id)?;
            Ok((owner, crate::run::run_paths_exact(stores.root(owner), &id)?))
        })
        .transpose()
}

pub(crate) fn roots(default: &Path) -> Vec<&Path> {
    active().map_or_else(|| vec![default], |stores| stores.roots().to_vec())
}

/// Call under the logical admission lock. A command can have selected the
/// unpartitioned layout before a concurrent activation obtained the lock.
/// Never admit that stale choice after activation releases the lock.
pub(crate) fn check_admission_binding(home: &Path) -> Result<(), CliError> {
    if active().is_some() != directory(&home.join("formats"), true)? {
        return Err(CliError::user(
            "run_store_changed",
            "run store changed before admission; retry the same command",
        ));
    }
    Ok(())
}

pub(crate) fn isolated(root: &Path) -> bool {
    root.ends_with(FORMAT_FOUR)
}

/// Private launchers choose the root before publication. Never turn a lost
/// store binding into a lookup through another format.
pub(crate) fn verify_internal_root(root: &Path) -> Result<(), CliError> {
    let home = if isolated(root) {
        root.parent()
            .and_then(Path::parent)
            .expect("isolated store has home")
    } else {
        root
    };
    match initialize(home)? {
        None if root == home => Ok(()),
        Some(stores) if root == stores.root(Owner::Native) => Ok(()),
        _ => Err(invalid(
            "private launcher is not bound to this binary's run store",
        )),
    }
}

/// Use distinct private wrapper directories for different executable paths;
/// launching a new attempt must not retarget an older worker's PATH.
pub(crate) fn worker_bin(store: &Path, exe: &Path) -> Result<PathBuf, CliError> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::DirBuilderExt;

    let bins = store.join("bin");
    let bin = bins.join(format!("{:x}", Sha256::digest(exe.as_os_str().as_bytes())));
    for path in [&bins, &bin] {
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(invalid(e)),
        }
        directory(path, true)?;
    }
    Ok(bin)
}
