//! Preview is read-only; publication is repeatable without touching runs.
#![cfg(target_os = "linux")]

mod common;
#[path = "upgrade_home/publication.rs"]
mod publication;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::LazyLock;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const BIN: &str = env!("CARGO_BIN_EXE_taskfleet");
const GATE: &str = ".worker-admission.lock";
const MARKER: &str = ".worker-admission-inhibited";
static TARGET_SHA: LazyLock<String> =
    LazyLock::new(|| format!("{:x}", Sha256::digest(fs::read(BIN).unwrap())));

struct Fixture {
    root: tempfile::TempDir,
    home: PathBuf,
    plan: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        common::reap_supervisors_under(&self.home);
    }
}

impl Fixture {
    fn new() -> Self {
        let root = common::private_tempdir();
        let fixture = Self {
            home: root.path().join("selected"),
            plan: root.path().join("plan.json"),
            root,
        };
        fixture.write_plan(&fixture.empty_plan());
        fixture
    }

    fn empty_plan(&self) -> Value {
        json!({
            "version": 1,
            "operation": "0123456789abcdef0123456789abcdef",
            "uid": unsafe { libc::geteuid() },
            "home": self.home,
            "target_sha256": *TARGET_SHA,
            "artifacts": [],
            "source": null,
        })
    }

    fn write_plan(&self, value: &Value) {
        fs::write(&self.plan, serde_json::to_vec(value).unwrap()).unwrap();
    }

    fn command(&self, exe: impl AsRef<Path>) -> Command {
        let mut cmd = Command::new(exe.as_ref());
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir(self.root.path())
            .env("HOME", self.root.path())
            .env("TMPDIR", self.root.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TASKFLEET_HOME", &self.home)
            .env("TASKFLEET_LOG", "off");
        common::configure_linux_units(&mut cmd, self.root.path());
        cmd
    }

    fn call(&self, args: &[&str]) -> Output {
        self.command(BIN).args(args).output().unwrap()
    }

    fn upgrade_args(&self) -> [&str; 5] {
        [
            "run",
            "upgrade-home",
            "--plan",
            self.plan.to_str().unwrap(),
            "--json",
        ]
    }

    fn apply(&self) -> Output {
        self.call(&self.upgrade_args())
    }

    fn preview(&self) -> Output {
        let before = tree(&self.home);
        let out = self.preview_live();
        assert_eq!(tree(&self.home), before);
        out
    }

    /// Old supervisors keep writing their own files, so only a home without
    /// running processes can be compared byte for byte.
    fn preview_live(&self) -> Output {
        self.call(&[
            "run",
            "upgrade-home",
            "--plan",
            self.plan.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
    }

    fn seed_native(&self) -> (String, PathBuf) {
        success(&self.call(&["run", "init-isolated", "--json"]));
        self.seed(&self.home.join("formats/5/records"))
    }

    fn seed(&self, records: &Path) -> (String, PathBuf) {
        let id = taskfleet_core::new_run_id();
        let dir = records.join(&id);
        common::create_private_dir_all(&dir);
        let paths = taskfleet_core::RunPaths::new(dir.clone(), &id).unwrap();
        let node = taskfleet_core::NodeId::parse_str("n-0001").unwrap();
        taskfleet_core::RunLock::with_lock(&paths, |lock| {
            taskfleet_core::append_and_apply_unlocked(
                lock,
                &paths,
                "run.created",
                None,
                None,
                json!({"kind":"spinoff","title":"fixture","lifecycle":"autonomous","node_count":1}),
            )?;
            taskfleet_core::append_and_apply_unlocked(
                lock,
                &paths,
                "node.created",
                Some(&node),
                None,
                json!({"kind":"spinoff","branch":"worker","worktree_path":self.root.path()}),
            )?;
            Ok(())
        })
        .unwrap();
        fs::write(
            dir.join("candidate-launch-n-0001-attempt-0.sh"),
            format!("'{BIN}' 'worker-handshake' --other args\n"),
        )
        .unwrap();
        (id, dir)
    }
}

// Snapshot content, link targets, permissions and path names, but not atimes
// (the kernel can update those for ordinary reads).
fn tree(root: &Path) -> Vec<(PathBuf, u32, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt as _;
    fn walk(path: &Path, out: &mut Vec<(PathBuf, u32, Vec<u8>)>) {
        match path.symlink_metadata() {
            Ok(m) if m.is_symlink() => out.push((
                path.to_owned(),
                m.mode(),
                fs::read_link(path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes(),
            )),
            Ok(m) if m.is_dir() => {
                out.push((path.to_owned(), m.mode(), Vec::new()));
                for e in fs::read_dir(path).unwrap() {
                    walk(&e.unwrap().path(), out);
                }
            }
            Ok(m) => out.push((path.to_owned(), m.mode(), fs::read(path).unwrap())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => panic!("{}: {e}", path.display()),
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

fn success(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stderr, [] as [u8; 0]);
    serde_json::from_slice(&out.stdout).unwrap()
}

fn error(out: &Output, exit: i32, code: &str) -> Value {
    assert_eq!(
        out.status.code(),
        Some(exit),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, [] as [u8; 0]);
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"]["code"], code, "{err}");
    err
}

#[test]
fn absent_and_empty_have_the_same_preview_without_mkdir_log_or_lock() {
    let f = Fixture::new();
    let absent = success(&f.preview());
    insta::assert_json_snapshot!("upgrade_home_ready", absent);
    common::create_private_dir_all(&f.home);
    assert_eq!(success(&f.preview()), absent);
    assert!(fs::read_dir(&f.home).unwrap().next().is_none());
}

#[test]
fn upgrade_output_cannot_be_written_to_a_file() {
    let f = Fixture::new();
    let plan = f.plan.to_str().unwrap();
    let output = f.home.join("out.json");
    error(
        &f.call(&[
            "run",
            "upgrade-home",
            "--plan",
            plan,
            "--dry-run",
            "--output",
            output.to_str().unwrap(),
        ]),
        1,
        "invalid_upgrade_plan",
    );
    assert!(!f.home.exists());
}

#[test]
fn strict_plan_refuses_invalid_bindings_and_duplicate_fields_without_writes() {
    let f = Fixture::new();
    let plan = f.empty_plan();
    for (field, value) in [
        ("version", json!(3)),
        ("operation", json!("0A".repeat(16))),
        ("uid", json!(0)),
        ("home", json!("/example/home")),
        ("target_sha256", json!("0".repeat(64))),
        ("extra", json!(true)),
        ("source", json!("/example/absent")),
    ] {
        let mut bad = plan.clone();
        bad[field] = value;
        f.write_plan(&bad);
        error(&f.preview(), 1, "invalid_upgrade_plan");
    }
    let art =
        json!({"path":"/example/retained/taskfleet","version":"0.29.1","sha256":"1".repeat(64)});
    let mut bad = plan.clone();
    bad["artifacts"] = json!([art, art]);
    f.write_plan(&bad);
    error(&f.preview(), 1, "invalid_upgrade_plan");
    let mut missing = plan.clone();
    missing.as_object_mut().unwrap().remove("source");
    f.write_plan(&missing);
    error(&f.preview(), 1, "invalid_upgrade_plan");
    let duplicate = format!("{{\"version\":1,{}", &plan.to_string()[1..]);
    fs::write(&f.plan, duplicate).unwrap();
    error(&f.preview(), 1, "invalid_upgrade_plan");
}

#[test]
fn marker_beats_unknown_layout_and_is_never_cleared() {
    let f = Fixture::new();
    common::create_private_dir_all(&f.home.join("formats/junk"));
    for raw in ["", "broken marker", "{\"init_isolated\":2}"] {
        fs::write(f.home.join(MARKER), raw).unwrap();
        let before = tree(&f.home);
        let mut err = error(&f.preview(), 2, "foreign_inhibit");
        assert_eq!(error(&f.apply(), 2, "foreign_inhibit"), err);
        assert_eq!(tree(&f.home), before);
        assert_eq!(
            err["error"]["details"]["paths"],
            json!([f.home.join(MARKER)])
        );
        err["error"]["details"]["paths"] = json!(["[HOME]/.worker-admission-inhibited"]);
        insta::assert_json_snapshot!("upgrade_home_foreign", err);
    }
    fs::remove_file(f.home.join(MARKER)).unwrap();
    error(&f.preview(), 2, "unknown_state");
}

#[test]
fn unfinished_creates_and_archives_are_not_an_empty_home() {
    let f = Fixture::new();
    let id = taskfleet_core::new_run_id();
    let stage = f.home.join(".creating/runs").join(&id);
    common::create_private_dir_all(&stage);
    let err = error(&f.preview(), 2, "unfinished_create");
    assert_eq!(err["error"]["details"]["run_ids"], json!([id]));
    fs::remove_dir(&stage).unwrap();
    common::create_private_dir_all(&f.home.join("abandoned-creations").join(&id));
    error(&f.preview(), 2, "unknown_state");
    // Even a proved archive shows that a writer was here before.
    archive(&f.home.join("abandoned-creations"), &id);
    error(&f.preview(), 2, "unsupported_origin");
}

/// The record that `--abandon-stale-creations` leaves beside a moved creation.
fn archive(archives: &Path, id: &str) {
    let dir = archives.join(id);
    common::create_private_dir_all(&dir.join("run"));
    let record = json!({"creation_id": id, "receipt_id": taskfleet_core::new_run_id()});
    fs::write(dir.join("abandoned.json"), record.to_string()).unwrap();
}

#[test]
fn proved_archives_do_not_lock_out_an_isolated_home() {
    let f = Fixture::new();
    let (run, _) = f.seed_native();
    let archives = f.home.join("formats/5/abandoned");
    // A caller-owned retry publishes under its archived ID.
    for id in [&run, &taskfleet_core::new_run_id()] {
        archive(&archives, id);
    }
    let before = tree(&f.home);
    assert_eq!(success(&f.apply())["data"]["state"], "done");
    assert_eq!(tree(&f.home), before);
}

#[test]
fn isolated_four_preview_retains_its_source_and_refuses_replaced_bytes() {
    let f = Fixture::new();
    let four = f.home.join("formats/4");
    common::create_private_dir_all(&four);
    common::write_private_file(&four.join("policy.json"), br#"{"legacy":"unqualified"}"#);
    common::write_private_file(&f.home.join(GATE), b"");
    // Synthetic executable: the installer attests the version; the router
    // checks the reachable bytes and never invokes the retained artifact.
    let old = f.root.path().join("v4-taskfleet");
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(&old, b"write nothing").unwrap();
    fs::set_permissions(&old, fs::Permissions::from_mode(0o700)).unwrap();
    let mut plan = f.empty_plan();
    plan["source"] = json!(old);
    plan["artifacts"] = json!([{"path":old,"version":"0.29.1","sha256":format!("{:x}", Sha256::digest(b"write nothing"))}]);
    f.write_plan(&plan);
    let ready = success(&f.preview());
    assert_eq!(ready["data"]["before"], "isolated-4");
    assert_eq!(ready["data"]["would"], json!(["retain-4", "publish-5"]));
    assert_eq!(ready["data"]["required"], json!([old]));
    let four_bytes = fs::read(four.join("policy.json")).unwrap();
    let data = success(&f.apply())["data"].clone();
    assert_eq!(data["before"], "isolated-4");
    assert_eq!(data["required"], json!([old]));
    assert_eq!(fs::read(four.join("policy.json")).unwrap(), four_bytes);
    assert!(f.home.join("formats/5/policy.json").is_file());
    fs::write(&old, b"replacement bytes").unwrap();
    error(&f.preview(), 2, "continuity_missing");
    error(&f.apply(), 2, "continuity_missing");
}

#[test]
fn unpartitioned_native_records_do_not_prove_a_legacy_origin() {
    let f = Fixture::new();
    let (id, _) = f.seed(&f.home.join("runs"));
    common::write_private_file(&f.home.join(GATE), b"");
    let err = error(&f.preview(), 2, "unsupported_origin");
    assert_eq!(err["error"]["details"]["run_ids"], json!([id]));
}

#[test]
fn published_model_refusal_is_settled_history_without_nodes() {
    let f = Fixture::new();
    success(&f.call(&["run", "init-isolated", "--json"]));
    let id = taskfleet_core::new_run_id();
    let dir = f.home.join("formats/5/records").join(&id);
    common::create_private_dir_all(&dir);
    let paths = taskfleet_core::RunPaths::new(dir, id).unwrap();
    taskfleet_core::RunLock::with_lock(&paths, |lock| {
        taskfleet_core::append_and_apply_unlocked(
            lock,
            &paths,
            "run.created",
            None,
            None,
            json!({"kind":"spinoff","title":"fixture","lifecycle":"autonomous"}),
        )?;
        taskfleet_core::append_and_apply_unlocked(
            lock,
            &paths,
            "run.model_refused",
            None,
            None,
            json!({"code":"not_allowed","message":"Choose another model."}),
        )?;
        Ok(())
    })
    .unwrap();
    assert!(!paths.nodes_dir().exists());
    let data = success(&f.preview())["data"].clone();
    assert_eq!(data["state"], "current");
    assert_eq!(data["live"], 0);
}

#[test]
fn verified_supervisor_path_can_differ_from_the_worker_launcher() {
    let f = Fixture::new();
    let (id, dir) = f.seed_native();
    // The test process is the stand-in for an independently reattached
    // supervisor; the fixture launcher names the real CLI instead.
    let pid = std::process::id();
    let supervisor = std::env::current_exe().unwrap();
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let ticks = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    common::write_private_file(
        &dir.join("supervisor.pid"),
        format!("{pid} - linux:{ticks}\n"),
    );
    let err = error(&f.preview(), 2, "continuity_missing");
    assert_eq!(err["error"]["details"]["run_ids"], json!([id]));
    assert_eq!(err["error"]["details"]["paths"], json!([supervisor]));

    let mut plan = f.empty_plan();
    let sha = format!("{:x}", Sha256::digest(fs::read(&supervisor).unwrap()));
    plan["artifacts"] =
        json!([{"path":supervisor,"sha256":sha,"version":env!("CARGO_PKG_VERSION")}]);
    f.write_plan(&plan);
    let data = success(&f.preview())["data"].clone();
    assert_eq!(
        data["required"],
        json!(std::collections::BTreeSet::from([
            PathBuf::from(BIN),
            supervisor
        ]))
    );
}

#[test]
fn native_snapshot_requires_consistency_and_existing_locks() {
    let f = Fixture::new();
    let (id, dir) = f.seed_native();
    let data = success(&f.preview())["data"].clone();
    assert_eq!(data["state"], "current");
    assert_eq!(data["before"], "isolated-5");
    assert_eq!(data["live"], 1);
    assert_eq!(data["required"], json!([BIN]));

    let lock = fs::File::open(f.home.join(GATE)).unwrap();
    lock.lock().unwrap();
    error(&f.preview(), 2, "busy");
    drop(lock);
    let lock = fs::File::open(dir.join(".lock")).unwrap();
    lock.lock().unwrap();
    let error_busy = error(&f.preview(), 2, "busy");
    assert_eq!(error_busy["error"]["details"]["run_ids"], json!([id]));
    drop(lock);
    let manifest = dir.join("manifest.json");
    let mut projection: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let original = projection.clone();
    projection["applied_seq"] = json!(1);
    fs::write(&manifest, serde_json::to_vec(&projection).unwrap()).unwrap();
    error(&f.preview(), 2, "unknown_state");
    fs::write(&manifest, serde_json::to_vec(&original).unwrap()).unwrap();
    fs::remove_file(dir.join(".lock")).unwrap();
    error(&f.preview(), 2, "unknown_state");
    assert!(!dir.join(".lock").exists());
}
