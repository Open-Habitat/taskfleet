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
use taskfleet_core::{RunId, RunPaths, FORMAT_FIVE, FORMAT_FOUR};

use crate::error::CliError;
use crate::run::{parse_run_id, RunSelector};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Continuation {
    pub(crate) legacy_writer: PathBuf,
    pub(crate) sha256: String,
}

const LEGACY_VERSIONS: &[&str] = &["0.28.0", "0.28.1"];
const FOUR_VERSIONS: &[&str] = &["0.29.1"];
pub(crate) const LEGACY_SCHEMA: u32 = 3;
pub(crate) const FOUR_SCHEMA: u32 = 4;

#[derive(Debug, Serialize)]
pub(crate) struct Transition {
    contract_version: u32,
    policy: &'static str,
    new_run_store: &'static str,
    empty_home_init_platforms: &'static [&'static str],
    active_policy: Option<ActivePolicy>,
    continuations: [ContinuationPolicy; 3],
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
    schema_four_writer: &'static str,
}

const POLICY: &str = "isolated-5";
const RECORDS: &str = "formats/5/records";
const FOUR_POLICY: &str = "isolated-4";
const FOUR_RECORDS: &str = "formats/4/records";
const QUALIFIED_PLATFORMS: &[&str] = &["linux"];
const CONTINUATION_FILE: &str = "continuation.json";
const POLICY_FILE: &str = "policy.json";
const MAX_POLICY: u64 = 8192;

// A fresh home has a positive policy decision, not a missing or placeholder
// continuation. Enrollment atomically replaces this decision only after proof.
#[derive(Deserialize, Serialize)]
#[serde(tag = "legacy", rename_all = "snake_case", deny_unknown_fields)]
enum HomePolicy {
    Unqualified {},
    Enrolled { continuation: Continuation },
}

// Published in formats/5 only. Never rewrite schema 4's policy: a running
// 0.29.1 still uses it, including for newly-created work after activation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FivePolicy {
    // Explicit null means a first install with no 0.29.1 predecessor.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(crate) four_writer: Option<Continuation>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(crate) legacy_writer: Option<Continuation>,
}

/// The exact policy bytes at an endpoint, including which schema-4 decision
/// file exists. Run records aren't part of the identity: their writers keep
/// reporting and merging during a switch.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolicyIdentity {
    four_policy: Option<String>,
    four_continuation: Option<String>,
    five_policy: Option<String>,
}

impl PolicyIdentity {
    pub(crate) fn read(home: &Path) -> Result<Self, CliError> {
        let four = home.join(FORMAT_FOUR);
        let digest = |path: &Path| {
            policy_bytes(path).map(|bytes| bytes.map(|b| format!("{:x}", Sha256::digest(b))))
        };
        Ok(Self {
            four_policy: digest(&four.join(POLICY_FILE))?,
            four_continuation: digest(&four.join(CONTINUATION_FILE))?,
            five_policy: digest(&home.join(FORMAT_FIVE).join(POLICY_FILE))?,
        })
    }

    pub(crate) fn with_five(mut self, policy: &FivePolicy) -> Result<Self, CliError> {
        self.five_policy = Some(format!("{:x}", Sha256::digest(encode_policy(policy)?)));
        Ok(self)
    }
}

pub(crate) fn transition(active: Option<&Stores>) -> Transition {
    Transition {
        contract_version: 1,
        policy: POLICY,
        new_run_store: RECORDS,
        empty_home_init_platforms: QUALIFIED_PLATFORMS,
        active_policy: active.map(|stores| ActivePolicy {
            policy: if stores.native_selected() {
                POLICY
            } else {
                FOUR_POLICY
            },
            new_run_store: if stores.native_selected() {
                RECORDS
            } else {
                FOUR_RECORDS
            },
            schema_four_writer: if !stores.native_selected() {
                "native"
            } else if stores.four_writer().is_some() {
                "retained-predecessor"
            } else {
                "absent"
            },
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
                records: FOUR_RECORDS,
                write_schema: FOUR_SCHEMA,
                writer: "retained-predecessor",
            },
            ContinuationPolicy {
                records: RECORDS,
                write_schema: taskfleet_core::STATE_SCHEMA_VERSION,
                writer: "native",
            },
        ],
        qualified_predecessors: FOUR_VERSIONS,
        qualified_predecessor_layout: FOUR_POLICY,
        qualified_platforms: QUALIFIED_PLATFORMS,
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Stores {
    home: PathBuf,
    four: Option<PathBuf>,
    native: PathBuf,
    // Read through the old layout independently; 0.29.1 can still enroll it.
    legacy_four: Option<Continuation>,
    policy: Option<FivePolicy>,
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
    let native = home.join(FORMAT_FIVE);
    let four = home.join(FORMAT_FOUR);
    // Reserve the partition namespace even when selected as an explicit home.
    if home.ancestors().any(taskfleet_core::format_root)
        || home
            .canonicalize()
            .is_ok_and(|p| p.ancestors().any(taskfleet_core::format_root))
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
    for entry in std::fs::read_dir(&formats).map_err(invalid)? {
        let entry = entry.map_err(invalid)?;
        if entry.file_name() != "4" && entry.file_name() != "5" {
            return Err(invalid(format!(
                "unknown run store {}",
                entry.path().display()
            )));
        }
    }
    validate_legacy_layout(home)?;
    let four = validate_store(&four)?.then_some(four);
    let legacy_four = four.as_deref().map(load_four).transpose()?.flatten();
    let policy = if validate_store(&native)? {
        Some(
            read_policy::<FivePolicy>(&native.join(POLICY_FILE))?
                .ok_or_else(|| invalid("schema-5 store has no policy record"))?,
        )
    } else {
        None
    };
    if policy.is_none() && four.is_none() {
        return Err(invalid("formats exists without a known run store"));
    }
    if let Some(policy) = &policy {
        if policy.four_writer.is_some() != four.is_some() {
            return Err(invalid(
                "schema-4 store and retained writer policy disagree",
            ));
        }
        for pin in [&policy.four_writer, &policy.legacy_writer]
            .into_iter()
            .flatten()
        {
            pin.validate()?;
        }
        if let (Some(a), Some(b)) = (&policy.legacy_writer, &legacy_four) {
            if a != b {
                return Err(invalid("legacy writer policies disagree"));
            }
        }
    }
    Ok(Some(Stores {
        home: home.to_owned(),
        four,
        native,
        legacy_four,
        policy,
    }))
}

fn validate_store(root: &Path) -> Result<bool, CliError> {
    if !directory(root, true)? {
        return Ok(false);
    }
    let stage = taskfleet_core::staging_dir(root);
    for path in [
        taskfleet_core::runs_dir(root),
        taskfleet_core::runs_dir(&stage),
        stage,
        root.join("abandoned"),
    ] {
        directory(&path, true)?;
    }
    Ok(true)
}

fn load_four(root: &Path) -> Result<Option<Continuation>, CliError> {
    let decision = read_policy::<HomePolicy>(&root.join(POLICY_FILE))?;
    let retained = read_policy::<Continuation>(&root.join(CONTINUATION_FILE))?;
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
    if let Some(pin) = &continuation {
        pin.validate()?;
    }
    Ok(continuation)
}

fn read_policy<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, CliError> {
    policy_bytes(path)?
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|e| invalid(format!("invalid policy record {}: {e}", path.display())))
        })
        .transpose()
}

fn policy_bytes(path: &Path) -> Result<Option<Vec<u8>>, CliError> {
    use std::io::Read as _;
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
        || meta.len() > MAX_POLICY
    {
        return Err(invalid(format!("invalid policy record {}", path.display())));
    }
    let mut bytes = Vec::new();
    file.take(MAX_POLICY + 1)
        .read_to_end(&mut bytes)
        .map_err(invalid)?;
    if bytes.len() as u64 > MAX_POLICY {
        return Err(invalid(format!("invalid policy record {}", path.display())));
    }
    Ok(Some(bytes))
}

pub(crate) fn validate_legacy_layout(home: &Path) -> Result<(), CliError> {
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
            "isolated schema-5 activation is qualified on Linux only",
        ));
    }
    Ok(())
}

impl Continuation {
    fn validate(&self) -> Result<(), CliError> {
        if !self.legacy_writer.is_absolute()
            || self.sha256.len() != 64
            || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid(
                "expected a canonical executable path and SHA-256 digest",
            ));
        }
        Ok(())
    }

    fn command(&self, home: &Path, owner: Owner) -> Result<Command, CliError> {
        let writer = &self.legacy_writer;
        let error = |detail: &str| {
            writer_unavailable(
                owner,
                format!(
                    "retained writer {}: {detail}; run state was not changed",
                    writer.display()
                ),
            )
        };
        if executable_digest(writer).map_err(|err| error(&err.to_string()))? != self.sha256 {
            return Err(error("digest does not match the admission record"));
        }
        let mut command = Command::new(writer);
        command.env(crate::home::HOME_ENV, home);
        Ok(command)
    }

    fn qualify(&self, home: &Path, owner: Owner) -> Result<(), CliError> {
        let out = self
            .command(home, owner)?
            .args(["version", "--json"])
            .output()
            .map_err(invalid)?;
        let payload: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(invalid)?;
        let data = &payload["data"];
        let schemas_match =
            data["state_schema_version"].as_u64() == Some(u64::from(owner.schema()));
        let versions = if owner == Owner::Four {
            FOUR_VERSIONS
        } else {
            LEGACY_VERSIONS
        };
        let exact_version = data["version"]
            .as_str()
            .is_some_and(|v| versions.contains(&v));
        let layout_matches = owner != Owner::Four
            || (data["state_transition"]["policy"] == FOUR_POLICY
                && data["state_transition"]["active_policy"]["policy"] == FOUR_POLICY
                && data["state_transition"]["active_policy"]["new_run_store"] == FOUR_RECORDS);
        if !out.status.success() || !exact_version || !schemas_match || !layout_matches {
            return Err(CliError::user(
                "unsupported_upgrade_predecessor",
                format!(
                    "expected {versions:?} with active schema-{} layout; got {}",
                    owner.schema(),
                    data["version"]
                ),
            ));
        }
        Ok(())
    }
}

impl Stores {
    /// A populated home must cross from a provisioned schema-4 policy with a
    /// retained 0.29.1. On a native home the same flags may enroll late legacy
    /// work, but cannot change a writer that was already committed.
    pub(crate) fn prepare(home: &Path, writer: PathBuf, sha256: String) -> Result<Self, CliError> {
        require_linux()?;
        let mut stores = load(home)?.ok_or_else(|| CliError::user(
            "unsupported_upgrade_predecessor",
            "schema-5 transition requires an active isolated-4 home; for first install use run init-isolated",
        ))?;
        let pin = Continuation {
            legacy_writer: writer,
            sha256: sha256.to_ascii_lowercase(),
        };
        pin.validate()?;
        let owner = if !stores.native_selected() || stores.four_writer() == Some(&pin) {
            Owner::Four
        } else {
            Owner::Legacy
        };
        if stores.pin(owner).is_some_and(|record| record != &pin) {
            return Err(invalid(
                "transition predecessor differs from the committed writer",
            ));
        }
        pin.qualify(home, owner)?;
        let policy = stores.policy.get_or_insert(FivePolicy {
            four_writer: None,
            legacy_writer: None,
        });
        if owner == Owner::Four {
            policy.four_writer = Some(pin);
        } else if stores.legacy_four.is_none() {
            policy.legacy_writer = Some(pin);
        }
        Ok(stores)
    }

    pub(crate) fn empty_home(home: &Path) -> Self {
        Self {
            home: home.to_owned(),
            four: None,
            native: home.join(FORMAT_FIVE),
            legacy_four: None,
            policy: Some(FivePolicy {
                four_writer: None,
                legacy_writer: None,
            }),
        }
    }

    pub(crate) fn with_native_policy(
        home: &Path,
        prior: Option<Self>,
        policy: FivePolicy,
    ) -> Result<Self, CliError> {
        encode_policy(&policy)?;
        let mut stores = prior.unwrap_or_else(|| Self::empty_home(home));
        stores.policy = Some(policy);
        Ok(stores)
    }

    pub(crate) fn native_selected(&self) -> bool {
        self.policy.is_some()
    }

    pub(crate) fn policy(&self) -> Option<&FivePolicy> {
        self.policy.as_ref()
    }

    pub(crate) fn four_writer(&self) -> Option<&Continuation> {
        self.policy.as_ref()?.four_writer.as_ref()
    }

    pub(crate) fn continuation(&self) -> Option<&Continuation> {
        self.legacy_four
            .as_ref()
            .or_else(|| self.policy.as_ref()?.legacy_writer.as_ref())
    }

    pub(crate) fn unqualified(&self) -> bool {
        self.continuation().is_none()
    }

    pub(crate) fn warn_unqualified(root: &Path, run_id: &RunId, warnings: &mut Vec<String>) {
        if active().is_some_and(|s| s.unqualified() && s.home == root) {
            warnings.push(format!(
                "legacy run {run_id} has an unqualified writer; use the staged run upgrade-lock gate for a qualified 0.28.x predecessor, or reconcile an incompatible origin first",
            ));
        }
    }

    pub(crate) fn verify_policy(&self) -> Result<(), CliError> {
        if load(&self.home)?.as_ref() != Some(self) {
            return Err(invalid("committed writer policy is missing or changed; reconcile under admission inhibition"));
        }
        Ok(())
    }

    /// Publish once under admission EX and the durable inhibit marker. An
    /// incomplete schema-5 preparation must not masquerade as an active store.
    pub(crate) fn provision(&self) -> Result<(), CliError> {
        use std::os::unix::fs::DirBuilderExt as _;
        let temp = tempfile::Builder::new()
            .prefix(".formats-pending-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.home)
            .map_err(invalid)?;
        let native = temp.path().join("5");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&native)
            .map_err(invalid)?;
        // mkdir inherits setgid from some logical homes. The published
        // directories must already satisfy the router's exact mode check.
        for dir in [temp.path(), &native] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(invalid)?;
        }
        write_policy(
            &native.join(POLICY_FILE),
            self.policy.as_ref().expect("prepared schema-5 policy"),
        )?;
        sync_dir(temp.path())?;
        if self.four.is_some() {
            std::fs::rename(native, &self.native).map_err(invalid)?;
            sync_dir(&self.home.join("formats"))?;
        } else {
            std::fs::rename(temp.path(), self.home.join("formats")).map_err(invalid)?;
        }
        sync_dir(&self.home)
    }

    pub(crate) fn enroll(&self) -> Result<(), CliError> {
        write_policy(
            &self.native.join(POLICY_FILE),
            self.policy.as_ref().expect("prepared schema-5 policy"),
        )
    }

    pub(crate) fn sync_policy(&self) -> Result<(), CliError> {
        sync_dir(&self.native)?;
        sync_dir(&self.home.join("formats"))?;
        sync_dir(&self.home)
    }
}

fn sync_dir(path: &Path) -> Result<(), CliError> {
    std::fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(invalid)
}

fn encode_policy(record: &impl Serialize) -> Result<Vec<u8>, CliError> {
    let bytes = serde_json::to_vec(record).map_err(invalid)?;
    if bytes.len() as u64 > MAX_POLICY {
        return Err(invalid("writer policy exceeds maximum readable size"));
    }
    Ok(bytes)
}

fn write_policy(path: &Path, record: &impl Serialize) -> Result<(), CliError> {
    use std::io::Write as _;
    let bytes = encode_policy(record)?;
    let parent = path.parent().expect("store policy has a parent");
    let mut temp = tempfile::Builder::new()
        .prefix(".policy-pending-")
        .permissions(std::fs::Permissions::from_mode(0o600))
        .tempfile_in(parent)
        .map_err(invalid)?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(invalid)?;
    temp.write_all(&bytes).map_err(invalid)?;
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
    Four,
    Native,
}

impl Owner {
    pub(crate) fn schema(self) -> u32 {
        match self {
            Self::Legacy => LEGACY_SCHEMA,
            Self::Four => FOUR_SCHEMA,
            Self::Native => taskfleet_core::STATE_SCHEMA_VERSION,
        }
    }
}

impl Stores {
    pub(crate) fn root(&self, owner: Owner) -> &Path {
        match owner {
            Owner::Legacy => &self.home,
            Owner::Four => self.four.as_deref().expect("resolved schema-4 store"),
            Owner::Native => &self.native,
        }
    }

    pub(crate) fn owners(&self) -> impl Iterator<Item = (Owner, &Path)> {
        std::iter::once((Owner::Legacy, self.home.as_path()))
            .chain(self.four.as_deref().map(|root| (Owner::Four, root)))
            .chain(
                self.native_selected()
                    .then_some((Owner::Native, self.native.as_path())),
            )
    }

    pub(crate) fn roots(&self) -> Vec<&Path> {
        self.owners().map(|(_, root)| root).collect()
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
                format!("run {run_id} not found in any store"),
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
        let mut found = None;
        for (owner, root) in self.owners() {
            if let Some(id) = find(root)? {
                if let Some((_, prior)) = found.replace((owner, id.clone())) {
                    return Err(CliError::user(
                        "ambiguous_run_store",
                        format!("selector matches multiple stores: {prior}, {id}"),
                    ));
                }
            }
        }
        Ok(found)
    }

    /// Exec the retained verifier-selected executable, never a PATH lookup.
    /// Activation owns artifact authentication and must retain the exact bytes
    /// at this path, not replace the path with a new selector or symlink.
    pub(crate) fn exec(&self, owner: Owner) -> CliError {
        match self.command(owner) {
            Ok(mut command) => {
                crate::cli::flush_logs();
                writer_unavailable(
                    owner,
                    format!(
                        "exec owning writer: {}",
                        command.args(std::env::args_os().skip(1)).exec()
                    ),
                )
            }
            Err(error) => error,
        }
    }

    fn pin(&self, owner: Owner) -> Option<&Continuation> {
        match owner {
            Owner::Legacy => self.continuation(),
            Owner::Four => self.four_writer(),
            Owner::Native => None,
        }
    }

    pub(crate) fn command(&self, owner: Owner) -> Result<Command, CliError> {
        let pin = self.pin(owner).ok_or_else(|| match owner {
            Owner::Legacy => CliError::user(
                "legacy_writer_unqualified",
                "no qualified writer for runs/; enroll an authenticated 0.28.x writer using run upgrade-lock --legacy-predecessor <path> --predecessor-sha256 <digest>, or reconcile an incompatible origin first",
            ),
            _ => writer_unavailable(owner, "no retained schema-4 writer; use the original 0.29.1 or complete staged activation"),
        })?;
        pin.command(&self.home, owner)
    }

    pub(crate) fn verify_writers(&self) -> Result<(), CliError> {
        for owner in [Owner::Legacy, Owner::Four] {
            if self.pin(owner).is_some() {
                self.command(owner)?;
            }
        }
        Ok(())
    }
}

fn writer_unavailable(owner: Owner, detail: impl Into<String>) -> CliError {
    CliError::system(
        if owner == Owner::Legacy {
            "legacy_writer_unavailable"
        } else {
            "schema_four_writer_unavailable"
        },
        detail,
    )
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
    active().map_or_else(|| vec![default], Stores::roots)
}

/// Call under the logical admission lock. A command can have selected the
/// unpartitioned layout before a concurrent activation obtained the lock.
/// Never admit that stale choice after activation releases the lock.
pub(crate) fn check_admission_binding(home: &Path) -> Result<(), CliError> {
    if active() != load(home)?.as_ref() {
        return Err(CliError::user(
            "run_store_changed",
            "run store changed before admission; retry the same command",
        ));
    }
    Ok(())
}

pub(crate) fn isolated(root: &Path) -> bool {
    taskfleet_core::format_root(root)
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
        Some(stores) if stores.native_selected() && root == stores.root(Owner::Native) => Ok(()),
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
