use super::*;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::ExitStatusExt as _;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

const RECORDS: &str = "formats/5/records";
const POLICY: &str = "formats/5/policy.json";

#[test]
fn lost_success_reply_and_healthy_retry_do_not_republish() {
    let f = Fixture::new();
    let initial = f.apply(); // The installer loses this result.
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_json_snapshot!("upgrade_home_done", success(&initial));
    });
    let (id, dir) = f.seed(&f.home.join(RECORDS));
    let history = fs::read(dir.join("events.jsonl")).unwrap();
    let before = tree(&f.home);
    let data = success(&f.apply())["data"].clone();
    assert_eq!(data["before"], "isolated-5");
    assert_eq!(data["state"], "done");
    assert_eq!(data["live"], 1);
    assert_eq!(tree(&f.home), before);
    assert_eq!(histories(&f.home).get(&dir), Some(&history), "{id}");
}

#[test]
fn empty_home_under_setgid_parent_publishes_a_readable_store() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::new();
    fs::set_permissions(f.root.path(), fs::Permissions::from_mode(0o2700)).unwrap();
    assert_eq!(success(&f.apply())["data"]["state"], "done");
    assert_eq!(success(&f.apply())["data"]["before"], "isolated-5");
}

#[test]
fn materializer_in_a_physical_store_blocks_without_a_staged_run() {
    let f = Fixture::new();
    success(&f.apply());
    let id = taskfleet_core::new_run_id();
    let leases = f.home.join("formats/5/idempotency/materializers");
    common::create_private_dir_all(&leases);
    let lease = leases.join(format!("{id}.lease"));
    common::write_private_file(&lease, b"");
    let held = fs::File::open(lease).unwrap();
    held.try_lock().unwrap();
    let err = error(&f.preview(), 2, "unfinished_create");
    assert_eq!(err["error"]["details"]["run_ids"], json!([id]));
    error(&f.apply(), 2, "unfinished_create");
    drop(held);
    assert_eq!(success(&f.apply())["data"]["state"], "done");
}

#[test]
fn active_pre_three_and_unpartitioned_four_are_not_admitted() {
    for schema in [2, 4] {
        let f = Fixture::new();
        let (id, dir) = f.seed(&f.home.join("runs"));
        common::write_private_file(&f.home.join(GATE), b"");
        for path in [dir.join("manifest.json"), dir.join("nodes/n-0001.json")] {
            let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            value["schema_version"] = json!(schema);
            fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        }
        let before = tree(&f.home);
        let err = error(&f.apply(), 2, "unsupported_origin");
        assert_eq!(err["error"]["details"]["run_ids"], json!([id]));
        assert_eq!(tree(&f.home), before);
    }
}

#[test]
fn two_installers_have_one_publication_and_retry_the_same_plan() {
    let f = Fixture::new();
    race(&f, "empty");
    assert_eq!(fs::read_dir(f.home.join("formats")).unwrap().count(), 1);
}

fn race(f: &Fixture, before: &str) {
    let start = || {
        f.command(BIN)
            .args(f.upgrade_args())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (first, second) = (start(), start());
    let mut created = 0;
    for child in [first, second] {
        let out = child.wait_with_output().unwrap();
        if out.status.success() {
            let data = success(&out)["data"].clone();
            created += u32::from(data["before"] == before);
            assert_eq!(data["state"], "done");
        } else {
            error(&out, 2, "busy");
        }
    }
    assert_eq!(created, 1);
    assert_eq!(success(&f.apply())["data"]["before"], "isolated-5");
    assert!(!f.home.join(MARKER).exists());
}

/// What a killed apply leaves on an empty home, in the marker's one encoding.
/// The ignored release tests check the same endpoints with real kills.
fn strand(f: &Fixture, published: bool) {
    let policy = br#"{"four_writer":null,"legacy_writer":null}"#;
    let sha = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let marker = format!(
        concat!(
            r#"{{"upgrade_home":1,"operation":"0123456789abcdef0123456789abcdef","#,
            r#""plan_sha256":"{}","uid":{},"home":{},"target_sha256":"{}","#,
            r#""source":{{"four_policy":null,"four_continuation":null,"five_policy":null}},"#,
            r#""target":{{"four_policy":null,"four_continuation":null,"five_policy":"{}"}},"#,
            r#""required":{{}}}}"#
        ),
        sha(&fs::read(&f.plan).unwrap()),
        unsafe { libc::geteuid() },
        json!(f.home),
        *TARGET_SHA,
        sha(policy),
    );
    common::create_private_dir_all(&f.home);
    common::write_private_file(&f.home.join(GATE), b"");
    common::write_private_file(&f.home.join(MARKER), marker);
    if published {
        common::create_private_dir_all(&f.home.join("formats/5"));
        common::write_private_file(&f.home.join(POLICY), policy);
    }
}

fn artifact(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

// Release archives are independently authenticated outside the test. The
// binaries here are the extracted originals, never wrappers claiming a version.
fn releases() -> BTreeMap<&'static str, PathBuf> {
    let dir = PathBuf::from(
        std::env::var_os("TASKFLEET_TEST_UPGRADE_RELEASES")
            .expect("directory with <version>/taskfleet for each qualified release"),
    );
    ["0.28.1", "0.29.1", "0.33.0", "0.34.0"]
        .into_iter()
        .map(|version| {
            let file = dir.join(version).join("taskfleet").canonicalize().unwrap();
            (version, file)
        })
        .collect()
}

fn plan(f: &Fixture, releases: &BTreeMap<&str, PathBuf>, source: &str) {
    let mut input = f.empty_plan();
    input["source"] = json!(releases[source]);
    input["artifacts"] = json!(releases
        .iter()
        .map(|(version, path)| json!({
            "path": path, "version": version, "sha256": artifact(path)
        }))
        .collect::<Vec<_>>());
    f.write_plan(&input);
}

fn histories(home: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    ["runs", "formats/4/records", RECORDS]
        .into_iter()
        .flat_map(|sub| {
            fs::read_dir(home.join(sub))
                .into_iter()
                .flatten()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    let history = fs::read(path.join("events.jsonl")).unwrap();
                    (path, history)
                })
        })
        .collect()
}

fn check_old_prefixes(home: &Path, baseline: &BTreeMap<PathBuf, Vec<u8>>, count: usize) {
    let now = histories(home);
    assert_eq!(now.len(), count);
    for (path, history) in baseline {
        assert!(
            now[path].starts_with(history),
            "changed prefix: {}",
            path.display()
        );
    }
}

fn setup_store(f: &Fixture, releases: &BTreeMap<&str, PathBuf>, source: &str) {
    match source {
        "0.28.1" => {
            common::create_private_dir_all(&f.home.join(".creating/runs"));
            common::create_private_dir_all(&f.home.join("runs"));
        }
        "0.29.1" => {
            let legacy = &releases["0.28.1"];
            common::create_private_dir_all(&f.home.join(".creating/runs"));
            common::create_private_dir_all(&f.home.join("runs"));
            success(
                &f.command(&releases[source])
                    .args(["run", "upgrade-lock", "--legacy-predecessor"])
                    .arg(legacy)
                    .arg("--predecessor-sha256")
                    .arg(artifact(legacy))
                    .args(["--json", "--", "/bin/true"])
                    .output()
                    .unwrap(),
            );
        }
        _ => {
            success(
                &f.command(&releases[source])
                    .args(["run", "init-isolated", "--json"])
                    .output()
                    .unwrap(),
            );
        }
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("/usr/bin/git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn create(f: &Fixture, exe: &Path, repo: &Path, key: &str) -> Command {
    let mut cmd = f.command(exe);
    cmd.args([
        "run",
        "create",
        "--kind",
        "spinoff",
        "--title",
        "Upgrade fixture",
        "--source-repo",
    ])
    .arg(repo)
    .args([
        "--source-branch",
        "main",
        "--task",
        "Upgrade fixture",
        "--idempotency-key",
        key,
        "--json",
    ]);
    cmd
}

fn id(out: &Value) -> &str {
    out["data"]["run_id"].as_str().unwrap()
}

fn wait_for(mut condition: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_event(history: &Path, kind: &str, count: usize) {
    let needle = format!("\"kind\":\"{kind}\"");
    wait_for(
        || fs::read_to_string(history).is_ok_and(|text| text.matches(&needle).count() >= count),
        kind,
    );
}

// Releases all use the original generated launchers, supervisors and Git
// transactions. Only the harness, workmux/tmux and user-manager boundaries
// are fixture-backed. Both rounds record the real launch argv.
//
// `killed` stops the first apply just before (false) or after (true) the
// policy is visible, and lets the old worker finish behind the fence.
fn live_release(
    source: &str,
    releases: &BTreeMap<&str, PathBuf>,
    resident: bool,
    killed: Option<bool>,
) {
    let f = Fixture::new();
    let tools = common::NativeSpawnTools::new();
    let repo = tools.repo_path();
    let worktree = tools.worktree("fixture");
    let ctrl = f.root.path();
    let old = &releases[source];
    let target = Path::new(BIN);
    let unrelated = ctrl.join("other-checkout");
    git(
        repo,
        &[
            "worktree",
            "add",
            "-qb",
            "unrelated",
            unrelated.to_str().unwrap(),
        ],
    );
    fs::write(unrelated.join("keep.txt"), "not part of any run\n").unwrap();
    let run_dir = match source {
        "0.28.1" => "runs",
        "0.29.1" => "formats/4/records",
        _ => RECORDS,
    };
    let worker = ctrl.join("worker");
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(&worker, format!("#!/bin/sh\nset -eu\ncd '{}'\nn=0\n[ ! -f argv-0 ] || n=1\nprintf '%s\\n' \"$@\" > \"argv-$n\"\nwhile [ ! -f \"exit-$n\" ]; do /bin/sleep .05; done\n", ctrl.display())).unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    setup_store(&f, releases, source);
    common::create_private_dir_all(&f.home);
    fs::write(f.home.join("config.toml"), format!("[profiles.fixture]\ndescription='upgrade fixture'\ncapability='fast'\nresidency='local'\nagents=[{{harness='claude',command=['{}']}}]\n[profile]\ndefault='fixture'\n", worker.display())).unwrap();
    plan(&f, releases, source);
    let mut start = create(&f, old, repo, "first");
    tools.configure(&mut start, &worktree, "headless");
    start.arg("--headless");
    if resident {
        start.args(["--resident", "--name", "fixture"]);
    }
    let started = success(&start.output().unwrap());
    let run = id(&started);
    let dir = f.home.join(run_dir).join(run);
    let history = dir.join("events.jsonl");
    let fixture_call = |exe: &Path, args: &[&str]| {
        let mut cmd = f.command(exe);
        tools.configure(&mut cmd, &worktree, "headless");
        cmd.args(args).output().unwrap()
    };
    // Reap only our fixture's own supervisors, even if an assertion fails.
    struct Reap<'a>(&'a Path);
    impl Drop for Reap<'_> {
        fn drop(&mut self) {
            common::reap_supervisors_under(self.0);
        }
    }
    let _reap = Reap(&f.home);
    wait_for(|| ctrl.join("argv-0").is_file(), "live original worker");
    wait_event(&history, "supervisor.started", 1);
    if resident {
        success(&fixture_call(
            old,
            &[
                "node",
                "round-report",
                run,
                "--summary",
                "first round",
                "--json",
            ],
        ));
        fs::write(ctrl.join("exit-0"), "exit").unwrap();
        wait_event(&history, "worker.exited", 1);
    }
    let caller = |exe: &Path, key: &str| {
        success(
            &create(&f, exe, repo, key)
                .args(["--agent-owner", "caller"])
                .output()
                .unwrap(),
        )
    };
    let key = caller(old, "replayed");
    let key_history = f.home.join(run_dir).join(id(&key)).join("events.jsonl");
    wait_event(&key_history, "supervisor.started", 1);
    let baseline = histories(&f.home);
    assert_eq!(baseline.len(), 2);
    let before = match source {
        "0.28.1" => "legacy-3",
        "0.29.1" => "isolated-4",
        _ => "isolated-5",
    };
    let surveyed = retry_busy(|| f.preview_live());
    assert_eq!(surveyed["data"]["before"], before);
    assert_eq!(
        surveyed["data"][if resident { "waiting" } else { "live" }],
        if resident { 1 } else { 2 }
    );
    let finish = || {
        fs::write(worktree.join("fixture.txt"), "old work\n").unwrap();
        git(&worktree, &["add", "-A"]);
        git(
            &worktree,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "old work",
            ],
        );
        let report = ctrl.join("report.json");
        fs::write(&report, br#"{"success":true,"summary":"old work"}"#).unwrap();
        success(&fixture_call(
            old,
            &[
                "run",
                "merge",
                run,
                "--report-file",
                report.to_str().unwrap(),
                "--json",
            ],
        ));
        wait_event(&history, "node.report", 1);
        if !resident {
            fs::write(ctrl.join("exit-0"), "exit").unwrap();
        }
        assert_eq!(git(repo, &["show", "main:fixture.txt"]), "old work");
        wait_for(
            || {
                success(&fixture_call(old, &["run", "show", run, "--json"]))["data"]["status"]
                    == "done"
            },
            "old supervisor roll-up",
        );
    };
    if let Some(published) = killed {
        kill_apply(&f, published);
        let fence = fs::read(f.home.join(MARKER)).unwrap();
        let fenced = |exe: &Path| {
            create(&f, exe, repo, "fenced")
                .args(["--agent-owner", "caller"])
                .output()
                .unwrap()
        };
        error(&fenced(old), 2, "upgrade_inhibited");
        assert!(!fenced(target).status.success());
        if resident {
            let refused = fixture_call(old, &["run", "message", run, "too early", "--json"]);
            error(&refused, 2, "upgrade_inhibited");
            assert_eq!(histories(&f.home), baseline);
        } else {
            finish();
        }
        assert_eq!(fs::read(f.home.join(MARKER)).unwrap(), fence);
        check_old_prefixes(&f.home, &baseline, 2);
    }
    let baseline = if killed.is_some() {
        wait_event(&history, "supervisor.exited", usize::from(!resident));
        histories(&f.home)
    } else {
        baseline
    };
    let applied = retry_busy(|| f.apply());
    assert_eq!(
        applied["data"]["before"],
        if killed == Some(true) {
            "isolated-5"
        } else {
            before
        }
    );
    assert_eq!(applied["data"]["state"], "done");
    if source == "0.28.1" {
        assert!(!f.home.join("formats/4").exists());
        let without_four = create(&f, &releases["0.29.1"], repo, "no-four")
            .arg("--skip-materialize")
            .output()
            .unwrap();
        assert!(!without_four.status.success());
    }
    assert_eq!(histories(&f.home), baseline);
    assert_eq!(id(&caller(target, "replayed")), id(&key));
    assert_eq!(histories(&f.home), baseline);
    let fresh = caller(target, "fresh");
    assert!(f.home.join(RECORDS).join(id(&fresh)).is_dir());
    let delayed = caller(old, "late-original");
    assert!(f.home.join(run_dir).join(id(&delayed)).is_dir());
    let expected_count = if resident {
        4
    } else {
        let spawn = || {
            success(
                &create(&f, target, repo, "child")
                    .args([
                        "--parent-run-id",
                        id(&key),
                        "--parent-node-id",
                        "n-0001",
                        "--skip-materialize",
                    ])
                    .output()
                    .unwrap(),
            )
        };
        let child = spawn();
        assert_eq!(id(&spawn()), id(&child));
        assert!(f.home.join(run_dir).join(id(&child)).is_dir());
        let parent_events =
            fs::read_to_string(f.home.join(run_dir).join(id(&key)).join("events.jsonl")).unwrap();
        assert_eq!(
            parent_events.matches("\"kind\":\"child.spawned\"").count(),
            1
        );
        5
    };
    if resident {
        let resumed = success(&fixture_call(
            target,
            &["run", "message", run, "round two", "--json"],
        ));
        assert_eq!(resumed["data"]["delivery"], "resumed");
        wait_for(|| ctrl.join("argv-1").is_file(), "resumed original worker");
        let a = fs::read_to_string(ctrl.join("argv-0")).unwrap();
        let b = fs::read_to_string(ctrl.join("argv-1")).unwrap();
        let started_id = a
            .lines()
            .skip_while(|arg| *arg != "--session-id")
            .nth(1)
            .unwrap();
        assert!(
            b.lines()
                .skip_while(|arg| *arg != "--resume")
                .nth(1)
                .is_some_and(|s| s == started_id),
            "{b}"
        );
        success(&fixture_call(
            old,
            &[
                "node",
                "round-report",
                run,
                "--summary",
                "second round",
                "--json",
            ],
        ));
        fs::write(ctrl.join("exit-1"), "exit").unwrap();
        wait_event(&history, "worker.exited", 2);
    }
    if resident || killed.is_none() {
        finish();
    }
    check_old_prefixes(&f.home, &baseline, expected_count);
    assert_eq!(
        fs::read_to_string(unrelated.join("keep.txt")).unwrap(),
        "not part of any run\n"
    );
    for record in [dir, f.home.join(run_dir).join(id(&key))] {
        let manifest: Value =
            serde_json::from_slice(&fs::read(record.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(
            manifest["schema_version"],
            match source {
                "0.28.1" => 3,
                "0.29.1" => 4,
                _ => 5,
            }
        );
    }
    eprintln!(
        "released {source}, {before}: {} kept original store and event prefix{}",
        if resident { "resident" } else { "live worker" },
        match killed {
            None => "",
            Some(false) => " across a kill before publication",
            Some(true) => " across a kill after publication",
        }
    );
}

fn retry_busy(mut call: impl FnMut() -> Output) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = call();
        if out.status.success() {
            return success(&out);
        }
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert!(
            error["error"]["code"] == "busy" && Instant::now() < deadline,
            "{error}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[ignore = "needs strace and TASKFLEET_TEST_UPGRADE_RELEASES"]
fn released_writers_finish_live_work_and_resume_waiting_residents() {
    let releases = releases();
    for (release, exe) in &releases {
        let f = Fixture::new();
        let out = success(&f.command(exe).args(["version", "--json"]).output().unwrap());
        assert_eq!(out["data"]["version"], *release);
        for resident in [false, true] {
            live_release(release, &releases, resident, None);
            // An isolated-5 home has nothing to publish, so nothing to fence.
            if matches!(*release, "0.28.1" | "0.29.1") {
                for published in [false, true] {
                    live_release(release, &releases, resident, Some(published));
                }
            }
        }
    }
}

// Observe the actual release binary at the kernel boundary, not a product
// failpoint. Every successful fsync/rename/marker change in a discovery run
// gets a fresh trial: SIGKILL before the syscall, or before the very next
// boundary (after it completed). Never attach to a live worker or supervisor.
const BOUNDARIES: &str = "fsync,rename,renameat,renameat2,unlink,unlinkat,mkdir,mkdirat,write";

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Boundary(String, usize);

fn trace(f: &Fixture, fault: Option<&Boundary>) -> (Output, Vec<(Boundary, String)>) {
    let mut apply = f.command(BIN);
    apply.args(f.upgrade_args());
    trace_command(f, &apply, fault)
}

fn trace_command(
    f: &Fixture,
    traced: &Command,
    fault: Option<&Boundary>,
) -> (Output, Vec<(Boundary, String)>) {
    let trace = f.root.path().join("trace");
    let mut cmd = f.command("/usr/bin/strace");
    cmd.args(["-qq", "-s", "8192", "-o"])
        .arg(&trace)
        .args(["-e", BOUNDARIES]);
    if let Some(Boundary(name, ordinal)) = fault {
        cmd.args([
            "-e",
            &format!("inject={name}:signal=SIGKILL:when={ordinal}"),
        ]);
    }
    let out = cmd
        .arg(traced.get_program())
        .args(traced.get_args())
        .output()
        .unwrap();
    let mut counts = BTreeMap::new();
    let lines = fs::read_to_string(trace)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let (call, _) = line.split_once('(')?;
            if !BOUNDARIES.split(',').any(|name| name == call) {
                return None;
            }
            let n = counts.entry(call.to_owned()).or_insert(0);
            *n += 1;
            Some((Boundary(call.to_owned(), *n), line.to_owned()))
        })
        .collect();
    (out, lines)
}

fn stop(f: &Fixture, boundary: &Boundary) {
    let mut apply = f.command(BIN);
    apply.args(f.upgrade_args());
    stop_command(f, &apply, boundary);
}

fn stop_command(f: &Fixture, traced: &Command, boundary: &Boundary) {
    let (out, _) = trace_command(f, traced, Some(boundary));
    // Depending on strace, tracee SIGKILL propagates as a signal or 128+9.
    assert!(
        out.status.signal() == Some(9) || out.status.code() == Some(137),
        "{boundary:?}: {out:?}"
    );
    assert!(out.stdout.is_empty(), "published reply before {boundary:?}");
}

fn find(calls: &[(Boundary, String)], call: &str, path: &str) -> Boundary {
    let found = calls
        .iter()
        .find(|(b, line)| b.0.starts_with(call) && line.contains(path));
    found
        .unwrap_or_else(|| panic!("no {call} of {path}"))
        .0
        .clone()
}

fn kill_apply(f: &Fixture, after_publication: bool) {
    let fresh = Fixture::new();
    let (out, calls) = trace(&fresh, None);
    success(&out);
    let boundary = if after_publication {
        find(&calls, "unlink", MARKER)
    } else {
        find(&calls, "rename", ".policy-pending-")
    };
    stop(f, &boundary);
    assert!(f.home.join(MARKER).is_file());
    assert_eq!(f.home.join(POLICY).exists(), after_publication);
}

fn source_repo(f: &Fixture) -> PathBuf {
    let repo = f.root.path().join("source");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-qb", "main"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ],
    );
    repo
}

// The live fixture checks genuine continuation. Settled history lets the
// crash matrix compare bytes that no supervisor is still appending to.
fn settled_run(f: &Fixture, exe: &Path) {
    let repo = source_repo(f);
    let data = success(
        &create(f, exe, &repo, "before")
            .args(["--agent-owner", "caller"])
            .output()
            .unwrap(),
    );
    let dir = Path::new(data["data"]["dir"].as_str().unwrap());
    success(
        &f.command(exe)
            .args(["run", "cancel", id(&data)])
            .args(["--settlement-key", "settle-fixture"])
            .args(["--note", "settled before the upgrade rehearsal", "--json"])
            .output()
            .unwrap(),
    );
    // Its last writes follow that event: the PID file, then its exit line.
    wait_for(
        || {
            !dir.join("supervisor.pid").exists()
                && fs::read(dir.join("supervisor.stderr.log")).is_ok_and(|log| !log.is_empty())
        },
        "settled supervisor to finish writing",
    );
}

/// Kill a real 0.28.1 creator, then follow the documented recovery. Its key
/// must still belong to it, and must create exactly one run.
#[test]
#[ignore = "needs strace and TASKFLEET_TEST_UPGRADE_RELEASES"]
fn a_killed_original_creator_does_not_lock_the_home_out() {
    let releases = releases();
    let old = &releases["0.28.1"];
    for staged in [false, true] {
        let make = || {
            let f = Fixture::new();
            setup_store(&f, &releases, "0.28.1");
            plan(&f, &releases, "0.28.1");
            let repo = source_repo(&f);
            let mut cmd = create(&f, old, &repo, "killed");
            cmd.args(["--agent-owner", "caller"]);
            (f, repo, cmd)
        };
        let (twin, _, cmd) = make();
        let (out, calls) = trace_command(&twin, &cmd, None);
        success(&out);
        let boundary = if staged {
            find(&calls, "rename", ".creating/runs/")
        } else {
            find(&calls, "mkdir", ".creating/runs/")
        };
        let (f, repo, cmd) = make();
        stop_command(&f, &cmd, &boundary);
        let stage = f.home.join(".creating/runs");
        assert_eq!(fs::read_dir(&stage).unwrap().count(), usize::from(staged));
        assert!(histories(&f.home).is_empty());
        if staged {
            let before = tree(&f.home);
            let err = error(&f.apply(), 2, "unfinished_create");
            assert_eq!(err["error"]["details"]["inhibited"], false);
            assert_eq!(tree(&f.home), before);
            success(
                &f.command(old)
                    .args(["run", "upgrade-lock", "--abandon-stale-creations"])
                    .args(["--json", "--", "/bin/true"])
                    .output()
                    .unwrap(),
            );
        }
        let applied = success(&f.apply());
        assert_eq!(applied["data"]["before"], "legacy-3");
        assert_eq!(applied["data"]["required"], json!([old]));
        let retry = || {
            let mut cmd = create(&f, Path::new(BIN), &repo, "killed");
            success(&cmd.args(["--agent-owner", "caller"]).output().unwrap())
        };
        let first = retry();
        assert_eq!(id(&retry()), id(&first));
        assert!(f.home.join("runs").join(id(&first)).is_dir());
        assert_eq!(histories(&f.home).len(), 1);
        assert_eq!(success(&f.apply())["data"]["state"], "done");
    }
}

/// History older than the admission lock: the refusal's own advice must work.
#[test]
#[ignore = "needs strace and TASKFLEET_TEST_UPGRADE_RELEASES"]
fn a_populated_home_without_an_admission_lock_can_follow_the_advice() {
    let releases = releases();
    let old = &releases["0.28.1"];
    let f = Fixture::new();
    setup_store(&f, &releases, "0.28.1");
    plan(&f, &releases, "0.28.1");
    settled_run(&f, old);
    fs::remove_file(f.home.join(GATE)).unwrap();
    let history = histories(&f.home);
    let before = tree(&f.home);
    error(&f.apply(), 2, "unknown_state");
    assert_eq!(tree(&f.home), before);
    success(
        &f.command(old)
            .args(["run", "upgrade-lock", "--json", "--", "/bin/true"])
            .output()
            .unwrap(),
    );
    assert_eq!(success(&f.apply())["data"]["before"], "legacy-3");
    assert_eq!(histories(&f.home), history);
}

/// Neither side may clear, or read past, the other's marker.
#[test]
#[ignore = "needs strace and TASKFLEET_TEST_UPGRADE_RELEASES"]
fn released_gates_and_this_one_leave_each_others_markers_alone() {
    let releases = releases();
    let recover = [
        "run",
        "upgrade-lock",
        "--recover",
        "--confirm-quiescent",
        "--json",
        "--",
        "/bin/true",
    ];
    let init: &[&str] = &["run", "init-isolated", "--json"];
    for published in [false, true] {
        let f = Fixture::new();
        kill_apply(&f, published);
        let before = tree(&f.home);
        for (version, exe) in &releases {
            for args in [&recover[..], init] {
                let out = f.command(exe).args(args).output().unwrap();
                assert!(!out.status.success(), "{version} {args:?}: {out:?}");
                // The command may log its refusal, but touches nothing else.
                let after = tree(&f.home);
                assert!(before.iter().all(|entry| after.contains(entry)));
                assert!(after
                    .iter()
                    .filter(|entry| !before.contains(entry))
                    .all(|(path, ..)| path.starts_with(f.home.join("logs"))));
            }
        }
        assert_eq!(success(&f.apply())["data"]["state"], "done");
    }
    let start = |f: &Fixture| {
        let mut cmd = f.command(&releases["0.34.0"]);
        cmd.args(init);
        cmd
    };
    let twin = Fixture::new();
    let (out, calls) = trace_command(&twin, &start(&twin), None);
    success(&out);
    let f = Fixture::new();
    stop_command(&f, &start(&f), &find(&calls, "rename", ".policy-pending-"));
    let before = tree(&f.home);
    error(&f.apply(), 2, "foreign_inhibit");
    assert_eq!(tree(&f.home), before);
    success(&start(&f).output().unwrap());
    assert_eq!(success(&f.apply())["data"]["before"], "isolated-5");
}

#[test]
fn interrupted_apply_preserves_owner_and_verifies_exact_endpoints() {
    for published in [false, true] {
        let f = Fixture::new();
        strand(&f, published);
        let original = fs::read(&f.plan).unwrap();
        let mut changed = original.clone();
        changed.push(b'\n');
        fs::write(&f.plan, changed).unwrap();
        let stopped = tree(&f.home);
        error(&f.apply(), 2, "plan_changed");
        assert_eq!(tree(&f.home), stopped);
        let mut foreign = f.empty_plan();
        foreign["operation"] = json!("0".repeat(32));
        f.write_plan(&foreign);
        error(&f.apply(), 2, "foreign_inhibit");
        assert_eq!(tree(&f.home), stopped);
        fs::write(&f.plan, original).unwrap();
        let preview = success(&f.preview());
        assert_eq!(preview["data"]["state"], "resume");
        assert_eq!(
            preview["data"]["would"].as_array().unwrap().last().unwrap(),
            "finish-inhibit"
        );
        if published {
            let policy = f.home.join(POLICY);
            let original = fs::read(&policy).unwrap();
            let mut other = original.clone();
            other.push(b'\n');
            fs::write(&policy, other).unwrap();
            error(&f.apply(), 2, "plan_changed");
            fs::write(&policy, original).unwrap();
        }
        let id = taskfleet_core::new_run_id();
        let stage = f
            .home
            .join(if published {
                "formats/5/.stage/records"
            } else {
                ".creating/runs"
            })
            .join(id);
        common::create_private_dir_all(&stage);
        let err = error(&f.apply(), 2, "unfinished_create");
        assert_eq!(err["error"]["details"]["inhibited"], published);
        assert!(stage.exists());
        fs::remove_dir(&stage).unwrap(); // operator settles the fixture
                                         // Same rule for evidence that nobody can classify.
        if !published {
            strand(&f, published);
            let unknown = f
                .home
                .join("abandoned-creations")
                .join(taskfleet_core::new_run_id());
            common::create_private_dir_all(&unknown);
            let err = error(&f.apply(), 2, "unknown_state");
            assert_eq!(err["error"]["details"]["inhibited"], false);
            fs::remove_dir(&unknown).unwrap();
        }
        assert_eq!(success(&f.apply())["data"]["state"], "done");
        assert!(!f.home.join(MARKER).exists());
    }
}

#[test]
#[ignore = "needs strace and TASKFLEET_TEST_UPGRADE_RELEASES"]
fn released_source_homes_survive_sigkill_at_publication_boundaries() {
    let releases = &releases();
    for mode in ["empty", "legacy-3", "isolated-4", "late-3", "current"] {
        let make = || {
            let mut f = Fixture::new();
            if mode == "empty" {
                f.home = f.home.join("nested/home");
                f.write_plan(&f.empty_plan());
            } else {
                let (version, writer) = match mode {
                    "legacy-3" => ("0.28.1", "0.28.1"),
                    "isolated-4" => ("0.29.1", "0.29.1"),
                    "late-3" => ("0.34.0", "0.28.1"),
                    _ => ("0.33.0", "0.33.0"),
                };
                setup_store(&f, releases, version);
                plan(&f, releases, version);
                settled_run(&f, &releases[writer]);
            }
            f
        };
        if mode == "legacy-3" {
            race(&make(), mode);
        }
        let f = make();
        let (out, steps) = trace(&f, None);
        success(&out);
        let mut faults = BTreeSet::new();
        for (index, (step, line)) in steps.iter().enumerate() {
            let before_reply = line.starts_with("write(1,");
            let boundary = step.0 == "fsync"
                || step.0.starts_with("rename")
                || step.0.starts_with("mkdir")
                || (step.0.starts_with("unlink") && line.contains(MARKER));
            if (boundary && line.ends_with("= 0")) || before_reply {
                faults.insert(step.clone());
                if boundary {
                    faults.insert(steps[index + 1].0.clone());
                }
            }
        }
        assert!(!faults.is_empty());
        eprintln!("{mode}: SIGKILL at {} distinct boundaries", faults.len());
        for boundary in &faults {
            let f = make();
            let original = histories(&f.home);
            stop(&f, boundary);
            assert_eq!(
                success(&f.apply())["data"]["state"],
                "done",
                "{mode} {boundary:?}"
            );
            assert_eq!(histories(&f.home), original);
            assert!(!f.home.join(MARKER).exists());
            let settled = tree(&f.home);
            assert_eq!(success(&f.apply())["data"]["before"], "isolated-5");
            assert_eq!(tree(&f.home), settled);
        }
    }
}
