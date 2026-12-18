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
    empty_home_init_platforms: &'static [&'static str],
    active_policy: Option<ActivePolicy>,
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

#[derive(Debug, Serialize)]
struct ActivePolicy {
    policy: &'static str,
    new_run_store: &'static str,
    legacy_writer: &'static str,
}

const POLICY: &str = "isolated-4";
const RECORDS: &str = "formats/4/records";
const QUALIFIED_PLATFORMS: &[&str] = &["linux"];
const CONTINUATION_FILE: &str = "continuation.json";
const POLICY_FILE: &str = "policy.json";

// A fresh home has a positive policy decision, not a missing or placeholder
// continuation. Enrollment atomically replaces this decision only after proof.
#[derive(Deserialize, Serialize)]
#[serde(tag = "legacy", rename_all = "snake_case", deny_unknown_fields)]
enum HomePolicy {
    Unqualified {},
    Enrolled { continuation: Continuation },
}

pub(crate) fn transition(active: Option<&Stores>) -> Transition {
    Transition {
        contract_version: 1,
        policy: POLICY,
        new_run_store: RECORDS,
        empty_home_init_platforms: QUALIFIED_PLATFORMS,
        active_policy: active.map(|stores| ActivePolicy {
            policy: POLICY,
            new_run_store: RECORDS,
            legacy_writer: if stores.unqualified() {
                "unqualified"
            } else {
                "retained-predecessor"
            },
        }),
        continuations: [
            ContinuationPolicy {
                records: "runs",
                write_schema: LEGACY_SCHEMA,
                writer: "retained-predecessor",
            },
            ContinuationPolicy {
                records: RECORDS,
                write_schema: taskfleet_core::STATE_SCHEMA_VERSION,
                writer: "native",
            },
        ],
        qualified_predecessors: LEGACY_VERSIONS,
        qualified_predecessor_layout: "unpartitioned-3",
        qualified_platforms: QUALIFIED_PLATFORMS,
    }
}

pub(crate) struct Stores {
    home: PathBuf,
    native: PathBuf,
    continuation: Option<Continuation>,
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

pub(crate) fn load(home: &Path) -> Result<Option<Stores>, CliError> {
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
    let decision = read_policy::<HomePolicy>(&native.join(POLICY_FILE))?;
    let retained = read_policy::<Continuation>(&native.join(CONTINUATION_FILE))?;
    let continuation = match (decision, retained) {
        (Some(HomePolicy::Unqualified {}), None) => None,
        (Some(HomePolicy::Enrolled { continuation }), None) | (None, Some(continuation)) => {
            Some(continuation)
        }
        _ => {
            return Err(invalid(
                "isolated store must have exactly one valid policy record",
            ))
        }
    };
    if continuation.as_ref().is_some_and(|c| {
        !c.legacy_writer.is_absolute()
            || c.sha256.len() != 64
            || !c.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(invalid("invalid continuation writer path or digest"));
    }
    Ok(Some(Stores {
        home: home.to_owned(),
        native,
        continuation,
    }))
}

fn read_policy<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, CliError> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(invalid(format!("open {}: {e}", path.display()))),
    };
    let meta = file.metadata().map_err(invalid)?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.len() > 8192
    {
        return Err(invalid(format!("invalid policy record {}", path.display())));
    }
    serde_json::from_reader(file)
        .map(Some)
        .map_err(|e| invalid(format!("invalid policy record {}: {e}", path.display())))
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

pub(crate) fn require_linux() -> Result<(), CliError> {
    if !cfg!(target_os = "linux") {
        return Err(CliError::user(
            "unsupported_upgrade_platform",
            "isolated schema-4 activation is qualified on Linux only",
        ));
    }
    Ok(())
}

impl Stores {
    /// Validate the installer-authenticated predecessor before surveying or
    /// provisioning. The object can be used without binding this process to
    /// the new store (the latter does not exist until `provision`).
    pub(crate) fn prepare(home: &Path, writer: PathBuf, sha256: String) -> Result<Self, CliError> {
        require_linux()?;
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
            continuation: Some(Continuation {
                legacy_writer: writer,
                sha256: sha256.to_ascii_lowercase(),
            }),
        };
        if active()
            .filter(|active| !active.unqualified())
            .is_some_and(|active| active.continuation != stores.continuation)
        {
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

    pub(crate) fn empty_home(home: &Path) -> Self {
        Self {
            home: home.to_owned(),
            native: home.join(FORMAT_FOUR),
            continuation: None,
        }
    }

    pub(crate) fn continuation(&self) -> Option<&Continuation> {
        self.continuation.as_ref()
    }

    pub(crate) fn unqualified(&self) -> bool {
        self.continuation.is_none()
    }

    pub(crate) fn warn_unqualified(root: &Path, run_id: &RunId, warnings: &mut Vec<String>) {
        if active().is_some_and(|s| s.unqualified() && s.home == root) {
            warnings.push(format!(
                "legacy run {run_id} has an unqualified writer; use the staged run upgrade-lock gate for a qualified 0.28.x predecessor, or reconcile an incompatible origin first",
            ));
        }
    }

    pub(crate) fn legacy_unqualified() -> CliError {
        CliError::user(
            "legacy_writer_unqualified",
            "no qualified writer for runs/; enroll an authenticated 0.28.x writer using run upgrade-lock --legacy-predecessor <path> --predecessor-sha256 <digest>, or reconcile an incompatible origin first",
        )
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
        match &self.continuation {
            Some(continuation) => write_policy(&native.join(CONTINUATION_FILE), continuation)?,
            None => write_policy(&native.join(POLICY_FILE), &HomePolicy::Unqualified {})?,
        }
        sync_dir(temp.path())?;
        std::fs::rename(temp.path(), self.home.join("formats")).map_err(invalid)?;
        sync_dir(&self.home)
    }

    /// The staged gate has accepted both stores and durably recorded the
    /// authenticated continuation. Change only the legacy routing decision.
    pub(crate) fn enroll(&self) -> Result<(), CliError> {
        let continuation = self.continuation.clone().expect("prepared continuation");
        write_policy(
            &self.native.join(POLICY_FILE),
            &HomePolicy::Enrolled { continuation },
        )
    }

    pub(crate) fn sync_policy(&self) -> Result<(), CliError> {
        sync_dir(&self.native)?;
        sync_dir(&self.home)
    }
}

fn sync_dir(path: &Path) -> Result<(), CliError> {
    std::fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(invalid)
}

fn write_policy(path: &Path, record: &impl Serialize) -> Result<(), CliError> {
    let parent = path.parent().expect("store policy has a parent");
    let mut temp = tempfile::Builder::new()
        .prefix(".policy-pending-")
        .permissions(std::fs::Permissions::from_mode(0o600))
        .tempfile_in(parent)
        .map_err(invalid)?;
    serde_json::to_writer(&mut temp, record).map_err(invalid)?;
    temp.as_file().sync_all().map_err(invalid)?;
    temp.persist(path).map_err(|e| invalid(e.error))?;
    sync_dir(parent)
}

pub(crate) fn directory(path: &Path, private: bool) -> Result<bool, CliError> {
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
        let continuation = self.continuation().ok_or_else(Self::legacy_unqualified)?;
        let writer = &continuation.legacy_writer;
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
        if digest != continuation.sha256 {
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
    if active().map(Stores::continuation) != load(home)?.as_ref().map(Stores::continuation) {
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
