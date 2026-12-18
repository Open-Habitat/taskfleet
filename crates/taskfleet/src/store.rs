//! ADR 0006 routing. The logical home owns config, admission and key locks;
//! the selected physical root owns run state. The staged admission gate
//! publishes the continuation record under the logical admission lock.

use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use taskfleet_core::{RunId, RunPaths, FORMAT_FOUR};

use crate::error::CliError;
use crate::run::{parse_run_id, RunSelector};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Continuation {
    legacy_writer: PathBuf,
    sha256: String,
}

const LEGACY_VERSIONS: &[&str] = &["0.28.0", "0.28.1"];
pub(crate) const LEGACY_SCHEMA: u32 = 3;

#[derive(Debug, Serialize)]
pub(crate) struct Transition {
    contract_version: u32,
    policy: &'static str,
    new_run_store: &'static str,
    continuations: [ContinuationPolicy; 2],
    qualified_predecessors: &'static [&'static str],
    qualified_predecessor_layout: &'static str,
    qualified_platforms: &'static [&'static str],
}

#[derive(Debug, Serialize)]
struct ContinuationPolicy {
    records: &'static str,
    write_schema: u32,
    writer: &'static str,
}

pub(crate) const fn transition() -> Transition {
    Transition {
        contract_version: 1,
        policy: "isolated-4",
        new_run_store: "formats/4/records",
        continuations: [
            ContinuationPolicy {
                records: "runs",
                write_schema: LEGACY_SCHEMA,
                writer: "retained-predecessor",
            },
            ContinuationPolicy {
                records: "formats/4/records",
                write_schema: taskfleet_core::STATE_SCHEMA_VERSION,
                writer: "native",
            },
        ],
        qualified_predecessors: LEGACY_VERSIONS,
        qualified_predecessor_layout: "unpartitioned-3",
        qualified_platforms: &["linux"],
    }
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
    if let Some(stores) = load(home)? {
        let _ = STORES.set(stores);
        Ok(active())
    } else {
        Ok(None)
    }
}

fn load(home: &Path) -> Result<Option<Stores>, CliError> {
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
    validate_legacy_layout(home)?;
    for (path, private) in [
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
    Ok(Some(Stores {
        home: home.to_owned(),
        native,
        continuation,
    }))
}

fn validate_legacy_layout(home: &Path) -> Result<(), CliError> {
    let staging = taskfleet_core::staging_dir(home);
    for path in [
        taskfleet_core::runs_dir(home),
        staging.clone(),
        taskfleet_core::runs_dir(&staging),
    ] {
        directory(&path, false)?;
    }
    Ok(())
}

impl Stores {
    /// Validate the installer-authenticated predecessor before surveying or
    /// provisioning. The object can be used without binding this process to
    /// the new store (the latter does not exist until `provision`).
    pub(crate) fn prepare(home: &Path, writer: PathBuf, sha256: String) -> Result<Self, CliError> {
        if !transition()
            .qualified_platforms
            .contains(&std::env::consts::OS)
        {
            return Err(CliError::user(
                "unsupported_upgrade_platform",
                "isolated schema-4 activation is qualified on Linux only",
            ));
        }
        if home.canonicalize().map_err(invalid)? != home {
            return Err(invalid("partitioned home must use its canonical path"));
        }
        if !writer.is_absolute()
            || sha256.len() != 64
            || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(CliError::user(
                "invalid_upgrade_predecessor",
                "expected a canonical executable path and SHA-256 digest",
            ));
        }
        validate_legacy_layout(home)?;
        let stores = Self {
            home: home.to_owned(),
            native: home.join(FORMAT_FOUR),
            continuation: Continuation {
                legacy_writer: writer,
                sha256: sha256.to_ascii_lowercase(),
            },
        };
        if active().is_some_and(|active| active.continuation != stores.continuation) {
            return Err(invalid(
                "transition predecessor differs from the committed continuation record",
            ));
        }
        let output = stores
            .legacy_command()?
            .args(["version", "--json"])
            .output()
            .map_err(invalid)?;
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(invalid)?;
        let version = &payload["data"];
        if !output.status.success()
            || !version["version"]
                .as_str()
                .is_some_and(|v| LEGACY_VERSIONS.contains(&v))
            || version["state_schema_version"].as_u64() != Some(u64::from(LEGACY_SCHEMA))
        {
            return Err(CliError::user("unsupported_upgrade_predecessor", format!("expected a qualified 0.28.x predecessor with write schema {LEGACY_SCHEMA}; got {}", version["version"])));
        }
        Ok(stores)
    }

    pub(crate) fn continuation(&self) -> &Continuation {
        &self.continuation
    }

    pub(crate) fn verify_policy(&self) -> Result<(), CliError> {
        if !load(&self.home)?.is_some_and(|stores| stores.continuation == self.continuation) {
            return Err(invalid("committed continuation policy is missing or changed; reconcile under admission inhibition"));
        }
        Ok(())
    }

    /// Publish the complete layout in one rename. A crash before it leaves
    /// legacy layout in effect; after it, recovery keeps the same writers.
    /// The caller holds admission EX and the durable inhibit marker.
    pub(crate) fn provision(&self) -> Result<(), CliError> {
        use std::os::unix::fs::DirBuilderExt as _;
        let temp = tempfile::Builder::new()
            .prefix(".formats-pending-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.home)
            .map_err(invalid)?;
        let native = temp.path().join("4");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&native)
            .map_err(invalid)?;
        let mut policy = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(native.join("continuation.json"))
            .map_err(invalid)?;
        serde_json::to_writer(&mut policy, &self.continuation).map_err(invalid)?;
        policy.sync_all().map_err(invalid)?;
        for path in [&native, temp.path()] {
            std::fs::File::open(path)
                .and_then(|d| d.sync_all())
                .map_err(invalid)?;
        }
        std::fs::rename(temp.path(), self.home.join("formats")).map_err(invalid)?;
        std::fs::File::open(&self.home)
            .and_then(|d| d.sync_all())
            .map_err(invalid)
    }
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
        let digest = executable_digest(writer).map_err(|err| e(&err.to_string()))?;
        if digest != self.continuation.sha256 {
            return Err(e("digest does not match the admission record"));
        }
        let mut command = Command::new(writer);
        command.env(crate::home::HOME_ENV, &self.home);
        Ok(command)
    }
}

pub(crate) fn executable_digest(path: &Path) -> io::Result<String> {
    if path.canonicalize()? != path {
        return Err(io::Error::other("not a canonical executable path"));
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err(io::Error::other("not a regular executable"));
    }
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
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
