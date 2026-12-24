//! Installer-facing ADR 0008 classifier and admission transaction. The installer authenticates the
//! inventory (including version and origin) and holds its own launch guard.
//! Home records can name an artifact, but never authenticate one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use taskfleet_core::{RunId, STATE_SCHEMA_VERSION};

use super::{admission, upgrade_survey};
use crate::error::CliError;
use crate::output::{self, OutputFormat, OutputSpec};
use crate::store::{self, Continuation, FivePolicy, Owner, Stores};

mod publication;
pub(super) use publication::is_native_inhibit;

const MAX_PLAN: u64 = 1024 * 1024;

/// Live supervisors hold their run locks briefly but often. Waiting a little
/// keeps an ordinary tick from failing apply between its marker and reply.
const APPLY_WAIT_SECS: u64 = 5;

// Another state schema needs its own qualified edge, not this one.
const _: () = assert!(STATE_SCHEMA_VERSION == 5);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    version: u32,
    operation: String,
    uid: u32,
    home: PathBuf,
    target_sha256: String,
    artifacts: Vec<Artifact>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    source: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    path: PathBuf,
    sha256: String,
    version: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Layout {
    Empty,
    #[serde(rename = "legacy-3")]
    Legacy3,
    #[serde(rename = "isolated-4")]
    Isolated4,
    #[serde(rename = "isolated-5")]
    Isolated5,
}

#[derive(Serialize)]
struct Preview<'a> {
    contract: u32,
    dry_run: bool,
    operation: &'a str,
    state: &'static str,
    before: Layout,
    after: Layout,
    would: Vec<&'static str>,
    live: usize,
    waiting: usize,
    inhibited: bool,
    required: BTreeSet<PathBuf>,
}

fn invalid(message: impl Into<String>) -> CliError {
    CliError::user("invalid_upgrade_plan", message)
}

fn refusal(code: &str, message: impl Into<String>, ids: &[&str], paths: &[&Path]) -> CliError {
    CliError::system(code, message).with_details(json!({"run_ids": ids, "paths": paths}))
}

fn finish_refusal(mut err: CliError, inhibited: Option<bool>) -> CliError {
    let (state, next) = match err.code.as_str() {
        "foreign_inhibit" => ("blocked", "original-owner"),
        "busy" | "admission_busy" | "io_uncertain" | "admission_lock_io" => ("retry", "repeat"),
        "unfinished_create" => ("blocked", "settle"),
        "continuity_missing" => ("blocked", "restore"),
        _ => ("blocked", "inspect"),
    };
    err.code = match err.code.as_str() {
        "admission_busy" => "busy".into(),
        "admission_lock_io" => "io_uncertain".into(),
        "upgrade_state_schema_incompatible" => "unsupported_origin".into(),
        "admission_lock_invalid" | "run_store_unavailable" | "upgrade_state_unverifiable" => {
            "unknown_state".into()
        }
        _ => err.code,
    };
    let details = err.details.take().map_or_default(|d| *d);
    err.with_details(json!({
        "contract": 1, "state": state, "inhibited": inhibited,
        "run_ids": details.get("run_ids").cloned().unwrap_or_else(|| json!([])),
        "paths": details.get("paths").cloned().unwrap_or_else(|| json!([])),
        "next": next,
    }))
}

fn io_failure(path: &Path, e: &io::Error) -> CliError {
    refusal(
        "io_uncertain",
        format!("{}: {e}", path.display()),
        &[],
        &[path],
    )
}

fn hex(value: &str, digits: usize) -> bool {
    value.len() == digits
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|s| !s.bytes().any(|b| b.is_ascii_control()))
        && path.components().all(|part| {
            matches!(
                part,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        })
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

fn regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn read_plan(path: &Path, home: &Path) -> Result<(Plan, String), CliError> {
    if !absolute(path) {
        return Err(invalid("--plan must be a normalized absolute path"));
    }
    let mut bytes = Vec::new();
    regular(path)
        .and_then(|f| f.take(MAX_PLAN + 1).read_to_end(&mut bytes))
        .map_err(|e| invalid(format!("read --plan {}: {e}", path.display())))?;
    if bytes.len() as u64 > MAX_PLAN {
        return Err(invalid("--plan exceeds 1 MiB"));
    }
    let plan: Plan =
        serde_json::from_slice(&bytes).map_err(|e| invalid(format!("invalid v1 JSON: {e}")))?;
    if plan.version != 1 || !hex(&plan.operation, 32) || !hex(&plan.target_sha256, 64) {
        return Err(invalid("expected version 1, a 32-digit lowercase operation and a 64-digit lowercase target_sha256"));
    }
    // SAFETY: geteuid has no memory or process-state side effects.
    if plan.uid != unsafe { libc::geteuid() } || plan.uid == 0 {
        return Err(invalid(
            "plan UID must match the non-root effective account",
        ));
    }
    if !absolute(home) || plan.home.as_os_str() != home.as_os_str() || home == Path::new("/") {
        return Err(invalid(
            "plan home must equal the canonical logical TASKFLEET_HOME",
        ));
    }
    let mut paths = BTreeSet::new();
    for artifact in &plan.artifacts {
        if !absolute(&artifact.path)
            || !hex(&artifact.sha256, 64)
            || semver::Version::parse(&artifact.version).is_err()
            || !paths.insert(&artifact.path)
        {
            return Err(invalid(
                "invalid or duplicate artifact path, digest or version",
            ));
        }
    }
    if plan
        .source
        .as_ref()
        .is_some_and(|source| !absolute(source) || !paths.contains(source))
    {
        return Err(invalid(
            "source must be null or an absolute path in artifacts",
        ));
    }
    // /proc/self/exe identifies the *running bytes* even after a replacement.
    // A deleted executable cannot establish a stable target identity.
    let exe = std::env::current_exe().map_err(|e| invalid(e.to_string()))?;
    if plan.artifacts.iter().any(|a| {
        a.path == exe && (a.sha256 != plan.target_sha256 || a.version != env!("CARGO_PKG_VERSION"))
    }) {
        return Err(invalid("inventory disagrees with the running target"));
    }
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    io::copy(
        &mut File::open("/proc/self/exe").map_err(|e| invalid(e.to_string()))?,
        &mut digest,
    )
    .map_err(|e| invalid(e.to_string()))?;
    if format!("{:x}", digest.finalize()) != plan.target_sha256
        || store::executable_digest(&exe).ok().as_ref() != Some(&plan.target_sha256)
    {
        return Err(invalid(
            "target_sha256 does not match the running and reachable executable",
        ));
    }
    Ok((plan, format!("{:x}", Sha256::digest(&bytes))))
}

fn canonical_home(home: &Path, uid: u32) -> Result<(), CliError> {
    // Validate the existing prefix without creating the absent suffix. Check
    // lstat first: a broken symlink is not an absent directory.
    for prefix in home.ancestors() {
        match prefix.symlink_metadata() {
            Ok(m) if m.is_dir() => {
                if prefix == home && (m.uid() != uid || m.mode() & 0o700 != 0o700) {
                    return Err(refusal(
                        "unknown_state",
                        "logical home must be owned and writable by the bound account",
                        &[],
                        &[home],
                    ));
                }
                return if prefix.canonicalize().map_err(|e| io_failure(prefix, &e))? == prefix {
                    Ok(())
                } else {
                    Err(invalid("logical home uses a symlink alias"))
                };
            }
            Ok(_) => return Err(invalid("logical home or its ancestor is not a directory")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(io_failure(prefix, &e)),
        }
    }
    Err(invalid("logical home has no existing ancestor"))
}

fn marker(home: &Path) -> Result<bool, CliError> {
    let path = home.join(admission::INHIBIT);
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_failure(&path, &e)),
    }
}

fn supported(version: &str, owner: Owner) -> bool {
    match owner {
        Owner::Legacy => matches!(version, "0.28.0" | "0.28.1"),
        Owner::Four => version == "0.29.1",
        // Every release since 0.30.0 writes schema 5. A list would refuse the
        // live work of any predecessor that a release forgot to add.
        Owner::Native => {
            let parse = |v| semver::Version::parse(v).ok();
            parse(version)
                .zip(parse(env!("CARGO_PKG_VERSION")))
                .is_some_and(|(v, target)| {
                    v == target
                        || (v.pre.is_empty() && v >= semver::Version::new(0, 30, 0) && v < target)
                })
        }
    }
}

struct Inventory<'a> {
    plan: &'a Plan,
    target: PathBuf,
    // A path is retained even if a different alias resolves to the same bytes.
    required: BTreeMap<PathBuf, String>,
}

impl<'a> Inventory<'a> {
    fn new(plan: &'a Plan) -> Result<Self, CliError> {
        Ok(Self {
            plan,
            target: std::env::current_exe().map_err(|e| io_failure(&plan.home, &e))?,
            required: BTreeMap::new(),
        })
    }

    fn artifact(&self, path: &Path) -> Option<&Artifact> {
        self.plan.artifacts.iter().find(|art| art.path == path)
    }

    fn verify(
        &mut self,
        path: &Path,
        owner: Owner,
        id: Option<&str>,
    ) -> Result<Continuation, CliError> {
        let ids = id.as_slice();
        let missing = |p: &Path| {
            refusal(
                "continuity_missing",
                "restore the authenticated continuation or launcher artifact",
                ids,
                &[p],
            )
        };
        if !absolute(path) {
            return Err(missing(path));
        }
        let canonical = path.canonicalize().map_err(|_| missing(path))?;
        let mut hop = path.to_owned();
        let mut visited = BTreeSet::new();
        let digest = loop {
            if !visited.insert(hop.clone()) || visited.len() > 40 {
                return Err(missing(path));
            }
            let (digest, version) = if hop == self.target {
                (self.plan.target_sha256.as_str(), env!("CARGO_PKG_VERSION"))
            } else {
                let a = self.artifact(&hop).ok_or_else(|| missing(&hop))?;
                (a.sha256.as_str(), a.version.as_str())
            };
            if !supported(version, owner) {
                return Err(refusal(
                    "unsupported_origin",
                    "artifact release is not qualified for this store",
                    ids,
                    &[&hop],
                ));
            }
            let digest = digest.to_owned();
            // Require both a link path (if used by a launcher) and the target
            // in the inventory. Retaining only one breaks an old invocation.
            if hop.canonicalize().ok().as_ref() != Some(&canonical)
                || self
                    .required
                    .get(&hop)
                    .is_some_and(|prior| prior != &digest)
            {
                return Err(missing(&hop));
            }
            self.required.insert(hop.clone(), digest.clone());
            if hop == canonical {
                break digest;
            }
            // Follow every explicit executable symlink; paths containing a
            // directory alias also retain that alias through the full path.
            let next = match fs::read_link(&hop) {
                Ok(link) => hop.parent().expect("absolute executable path").join(link),
                Err(_) => canonical.clone(),
            };
            let next = lexical_absolute(&next).ok_or_else(|| missing(&hop))?;
            let next_digest = if next == self.target {
                Some(self.plan.target_sha256.as_str())
            } else {
                self.artifact(&next).map(|a| a.sha256.as_str())
            };
            if next_digest != Some(digest.as_str()) {
                return Err(missing(&next));
            }
            hop = next;
        };
        if store::executable_digest(&canonical).ok().as_ref() != Some(&digest) {
            return Err(missing(path));
        }
        Ok(Continuation {
            legacy_writer: canonical,
            sha256: digest,
        })
    }

    fn select(
        &mut self,
        owner: Owner,
        pin: Option<&Continuation>,
    ) -> Result<Continuation, CliError> {
        if let Some(pin) = pin {
            if self.verify(&pin.legacy_writer, owner, None)? != *pin {
                return Err(refusal(
                    "continuity_missing",
                    "artifact differs from the committed writer pin",
                    &[],
                    &[&pin.legacy_writer],
                ));
            }
            return Ok(pin.clone());
        }
        if let Some(source) = &self.plan.source {
            if self
                .artifact(source)
                .is_some_and(|a| supported(&a.version, owner))
            {
                return self.verify(source, owner, None);
            }
        }
        let unambiguous = || {
            refusal(
                "continuity_missing",
                "provide one unambiguous authenticated writer for the store",
                &[],
                &[],
            )
        };
        let mut selected = None;
        for candidate in self.plan.artifacts.iter().filter(|a| {
            supported(&a.version, owner) && (owner != Owner::Legacy || a.version == "0.28.1")
        }) {
            let pin = self.verify(&candidate.path, owner, None)?;
            if selected.as_ref().is_some_and(|prior| prior != &pin) {
                return Err(unambiguous());
            }
            selected = Some(pin);
        }
        selected.ok_or_else(unambiguous)
    }
}

fn lexical_absolute(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut normal = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::RootDir | Component::CurDir => (),
            Component::Normal(word) => normal.push(word),
            Component::ParentDir if normal.pop() => (),
            _ => return None,
        }
    }
    Some(normal)
}

fn evidence_free(path: &Path, scaffolding: &[&str]) -> Result<(), CliError> {
    admission::prove_empty_legacy(path, scaffolding).map_err(|err| {
        if err.code == "admission_lock_io" { err } else {
            refusal("unknown_state", "unqualified archive, fixture or staging evidence; preserve it and inspect with the original writer", &[], &[path])
        }
    })
}

/// Accept only what the owning gate's `--abandon-stale-creations` writes: it
/// proved that nothing can still write the creation before moving it here. A
/// caller-owned retry republishes the same ID, so an archived ID may also be
/// a published run. Returns whether there is any archive.
fn archives(root: &Path) -> Result<bool, CliError> {
    #[derive(Deserialize)]
    struct Record {
        creation_id: String,
        receipt_id: String,
    }
    let dir = upgrade_survey::abandoned_dir(root);
    let mut any = false;
    if !store::directory(&dir, false)? {
        return Ok(false);
    }
    for entry in fs::read_dir(&dir).map_err(|e| io_failure(&dir, &e))? {
        let path = entry.map_err(|e| io_failure(&dir, &e))?.path();
        let id = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let mut bytes = Vec::new();
        let proved = RunId::parse_str(id).is_ok()
            && path.symlink_metadata().is_ok_and(|m| m.is_dir())
            && regular(&path.join("abandoned.json"))
                .and_then(|f| f.take(MAX_PLAN).read_to_end(&mut bytes))
                .is_ok()
            && serde_json::from_slice::<Record>(&bytes)
                .is_ok_and(|r| r.creation_id == id && RunId::parse_str(&r.receipt_id).is_ok());
        if !proved {
            return Err(refusal(
                "unknown_state",
                "archive has no abandonment record from the owning gate; preserve it and inspect",
                &[],
                &[&path],
            ));
        }
        any = true;
    }
    Ok(any)
}

/// Key records are shared at the logical home; materialization leases live
/// with their physical writer. A killed creator can leave a leased child
/// before any staging directory appears.
///
/// Returns whether a schema-3 key outlives its creator without a run. Its
/// first writer still owns the retry, so the router needs that writer's pin.
fn reservations(home: &Path, ids: Option<&BTreeMap<String, Owner>>) -> Result<bool, CliError> {
    let dir = home.join("idempotency");
    let mut unpublished_legacy = false;
    if !store::directory(&dir, false)? {
        return Ok(false);
    }
    for entry in fs::read_dir(&dir).map_err(|e| io_failure(&dir, &e))? {
        let entry = entry.map_err(|e| io_failure(&dir, &e))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| io_failure(&path, &e))?;
        let name = entry.file_name();
        let name = name.to_str().unwrap_or("");
        let unknown = || {
            refusal(
                "unknown_state",
                "unverified reservation evidence",
                &[],
                &[&path],
            )
        };
        if name == "materializers" && kind.is_dir() {
            for lease in fs::read_dir(&path).map_err(|e| io_failure(&path, &e))? {
                let lease = lease.map_err(|e| io_failure(&path, &e))?;
                let lease = lease.path();
                let id = lease.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if lease.extension().is_none_or(|s| s != "lease")
                    || RunId::parse_str(id).is_err()
                    || !lease
                        .symlink_metadata()
                        .map_err(|e| io_failure(&lease, &e))?
                        .is_file()
                {
                    return Err(refusal(
                        "unknown_state",
                        "unverified materializer lease",
                        &[],
                        &[&lease],
                    ));
                }
                match crate::idempotency::materializer_liveness(lease.to_str().ok_or_else(unknown)?)
                {
                    crate::idempotency::LeaseLiveness::Dead => (),
                    _ => {
                        return Err(refusal(
                            "unfinished_create",
                            "materializer lease is not provably idle",
                            &[id],
                            &[&lease],
                        ))
                    }
                }
            }
            continue;
        }
        let ids = ids.ok_or_else(unknown)?;
        let lock_key = name.strip_suffix(".lock");
        if !kind.is_file() || !hex(lock_key.unwrap_or(name), 32) {
            return Err(unknown());
        }
        if lock_key.is_some() {
            continue;
        }
        let record = crate::idempotency::read_record(&path)
            .ok()
            .flatten()
            .ok_or_else(unknown)?;
        let id = record.run_id.as_str();
        if RunId::parse_str(id).is_err() {
            return Err(unknown());
        }
        // The survey already refused every staged creation. What remains of a
        // provably dead creator is only the key, and the router sends its
        // retry to the same writer whether or not the home is upgraded.
        let published = ids.contains_key(id);
        let creator_dead = || {
            record
                .creator
                .as_ref()
                .and_then(|c| c.materializer_lease_path.as_deref())
                .is_some_and(|lease| {
                    crate::idempotency::materializer_liveness(lease)
                        == crate::idempotency::LeaseLiveness::Dead
                })
        };
        if !(published && record.stale_run_ids.is_empty() || creator_dead()) {
            return Err(refusal(
                "unfinished_create",
                "creator of this reservation is not provably dead; repeat its create with the original writer",
                &[id],
                &[&path],
            ));
        }
        let owner = match record.schema_version {
            0 | 1 => Owner::Legacy,
            2 => Owner::Four,
            3 => Owner::Native,
            _ => return Err(unknown()),
        };
        if ids.get(id).is_some_and(|found| *found != owner) || record.structured_request.is_some() {
            return Err(refusal(
                "unknown_state",
                "reservation does not match its store",
                &[id],
                &[&path],
            ));
        }
        unpublished_legacy |= !published && owner == Owner::Legacy;
    }
    Ok(unpublished_legacy)
}

struct Assessment<'a> {
    view: Preview<'a>,
    required: BTreeMap<PathBuf, String>,
    publication: Option<Stores>,
}

fn classify(plan: &Plan, locked: bool, wait_secs: u64) -> Result<Assessment<'_>, CliError> {
    let home = plan.home.as_path();
    let stores = store::load(home)?;
    store::validate_legacy_layout(home)?;
    evidence_free(&home.join(".structured-fixtures"), &[])?;
    let mut inv = Inventory::new(plan)?;
    let mut ids = BTreeMap::new();
    let mut live = 0;
    let mut waiting = 0;
    let mut has_legacy = false;
    for (owner, root) in stores
        .as_ref()
        .map(Stores::owners)
        .into_iter()
        .flatten()
        .chain(stores.is_none().then_some((Owner::Legacy, home)))
    {
        if owner == Owner::Legacy {
            let stage = taskfleet_core::staging_dir(root);
            for path in [
                taskfleet_core::runs_dir(root),
                taskfleet_core::runs_dir(&stage),
                stage,
                root.join("idempotency"),
            ] {
                match path.symlink_metadata() {
                    Ok(m) if m.is_dir() && m.uid() == plan.uid && m.mode() & 0o700 == 0o700 => (),
                    Ok(_) => {
                        return Err(refusal(
                            "unknown_state",
                            "legacy state boundary must be owned and writable by the bound account",
                            &[],
                            &[&path],
                        ))
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(io_failure(&path, &e)),
                }
            }
        }
        let archived = archives(root)?;
        if owner != Owner::Legacy {
            reservations(root, None)?;
        }
        let survey = upgrade_survey::survey_home(root, owner.schema(), wait_secs)?;
        if !survey.unverifiable_runs.is_empty() {
            return Err(refusal(
                "unknown_state",
                "unverifiable supervisor evidence",
                &survey
                    .unverifiable_runs
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                &[root],
            ));
        }
        if !survey.creations.is_empty() {
            return Err(refusal(
                "unfinished_create",
                "settle unfinished creation with its owning release",
                &survey
                    .creations
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                &[root],
            ));
        }
        for id in &survey.published {
            if ids.insert(id.clone(), owner).is_some() {
                return Err(refusal(
                    "unknown_state",
                    "run appears in more than one store",
                    &[id],
                    &[root],
                ));
            }
        }
        has_legacy |= (archived || !survey.published.is_empty()) && owner == Owner::Legacy;
        if owner == Owner::Legacy && survey.published.is_empty() && !archived {
            evidence_free(&taskfleet_core::staging_dir(root).join("pi-sessions"), &[])?;
        }
        for (id, schemas, executables) in survey
            .live
            .iter()
            .map(|r| (&r.run_id, &r.state_schemas, &r.executables))
            .chain(
                survey
                    .waiting_residents
                    .iter()
                    .map(|r| (&r.run_id, &r.state_schemas, &r.executables)),
            )
        {
            if *schemas != BTreeSet::from([owner.schema()]) {
                return Err(refusal(
                    "unsupported_origin",
                    "active run schemas must match their owning writer",
                    &[id],
                    &[root],
                ));
            }
            for exe in executables {
                inv.verify(Path::new(exe), owner, Some(id))?;
            }
        }
        live += survey.live.len();
        waiting += survey.waiting_residents.len();
    }
    has_legacy |= reservations(home, Some(&ids))?;
    if !locked {
        let lock_path = home.join(admission::FILE);
        if marker(home)?
            || lock_path
                .try_exists()
                .map_err(|e| io_failure(&lock_path, &e))?
        {
            return Err(refusal(
                "busy",
                "admission changed during preview",
                &[],
                &[&lock_path],
            ));
        }
        if !ids.is_empty() || stores.is_some() {
            return Err(refusal(
                "unknown_state",
                "populated home has no admission lock; run the original writer's `run upgrade-lock -- /bin/true` to establish it",
                &[],
                &[&lock_path],
            ));
        }
    }
    let source_family = plan
        .source
        .as_deref()
        .map(|source| {
            let art = inv.artifact(source).expect("validated source");
            [Owner::Legacy, Owner::Four, Owner::Native]
                .into_iter()
                .find(|owner| supported(&art.version, *owner))
                .ok_or_else(|| {
                    refusal(
                        "unsupported_origin",
                        "source release is not qualified",
                        &[],
                        &[source],
                    )
                })
        })
        .transpose()?;
    if let (Some(source), Some(family)) = (plan.source.as_deref(), source_family) {
        inv.verify(source, family, None)?;
    }
    let pin = stores.as_ref().and_then(Stores::continuation);
    let before = match &stores {
        Some(existing) if existing.native_selected() => Layout::Isolated5,
        Some(_) => Layout::Isolated4,
        None if source_family == Some(Owner::Legacy) => Layout::Legacy3,
        None if !has_legacy => Layout::Empty,
        None => {
            return Err(refusal(
                "unsupported_origin",
                "unpartitioned home is not a proven schema-3 origin",
                &[],
                &[home],
            ))
        }
    };
    let enroll = pin.is_none() && (has_legacy || before == Layout::Legacy3);
    if enroll && before == Layout::Isolated4 {
        return Err(refusal(
            "unsupported_origin",
            "legacy work must first be enrolled by the isolated-4 owner",
            &[],
            &[home],
        ));
    }
    let legacy = if enroll || pin.is_some() {
        let writer = inv.select(Owner::Legacy, pin)?;
        if pin.is_none()
            && inv
                .artifact(&writer.legacy_writer)
                .is_none_or(|a| a.version != "0.28.1")
        {
            return Err(refusal(
                "unsupported_origin",
                "new schema-3 enrollment requires release 0.28.1",
                &[],
                &[&writer.legacy_writer],
            ));
        }
        Some(writer)
    } else {
        None
    };
    let four = stores.as_ref().and_then(Stores::four_writer);
    let four_writer = (before == Layout::Isolated4 || four.is_some())
        .then(|| inv.select(Owner::Four, four))
        .transpose()?;
    let mut would = Vec::new();
    if enroll {
        would.push("enroll-3");
    }
    if before == Layout::Isolated4 {
        would.push("retain-4");
    }
    if before != Layout::Isolated5 {
        would.push("publish-5");
    }
    let current = would.is_empty();
    let publication = (!current)
        .then(|| {
            Stores::with_native_policy(
                home,
                stores,
                FivePolicy {
                    four_writer,
                    legacy_writer: if enroll { legacy } else { None },
                },
            )
        })
        .transpose()?;
    Ok(Assessment {
        view: Preview {
            contract: 1,
            dry_run: true,
            operation: &plan.operation,
            state: if current { "current" } else { "ready" },
            before,
            after: Layout::Isolated5,
            would,
            live,
            waiting,
            inhibited: false,
            required: inv.required.keys().cloned().collect(),
        },
        required: inv.required,
        publication,
    })
}

pub(super) fn run(path: &Path, dry_run: bool, spec: &OutputSpec) -> Result<(), CliError> {
    store::require_linux()?;
    if spec.file.is_some() || spec.format == OutputFormat::Text {
        return Err(invalid("upgrade-home requires JSON on stdout; use --json"));
    }
    let home = crate::home::logical_root()?;
    if crate::home::home_source()? != crate::home::HomeSource::CanonicalExplicit {
        return Err(invalid(
            "set TASKFLEET_HOME to the canonical logical home explicitly",
        ));
    }
    let (plan, digest) = read_plan(path, &home)?;
    let preview = (|| {
        canonical_home(&home, plan.uid)?;
        publication::upgrade(&plan, &digest, dry_run)
    })()
    .map_err(|err| {
        if matches!(err.kind, crate::error::ExitKind::User) {
            err
        } else {
            finish_refusal(err, marker(&home).ok())
        }
    })?;
    output::emit_envelope(&preview, spec, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_earlier_schema_five_release_can_own_live_work() {
        for version in ["0.30.0", "0.34.0", env!("CARGO_PKG_VERSION")] {
            assert!(supported(version, Owner::Native), "{version}");
        }
        for version in ["0.29.1", "0.30.0-rc.1", "99.0.0", "current"] {
            assert!(!supported(version, Owner::Native), "{version}");
        }
    }
}
