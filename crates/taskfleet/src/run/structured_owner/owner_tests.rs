use std::os::unix::fs::DirBuilderExt;

use taskfleet_core::structured::AttemptCandidate;
use taskfleet_core::{RunId, RunLock};

use super::*;

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn fake_claim() -> AttemptClaim {
    AttemptClaim {
        invocation_id: Uuid::new_v4(),
        boot_id: manager::boot_id().unwrap(),
        uid: uid(),
        owner: manager::birth(std::process::id()).unwrap(),
    }
}

#[test]
fn reconnect_rejects_recycled_birth_wrong_invocation_and_partial_cursor() {
    let dir = private_dir();
    let path = dir.path().join("control.sock");
    let listener = UnixListener::bind(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let generation = Uuid::new_v4();
    let claim = fake_claim();
    let mut frame = [0; HELLO_SIZE];
    frame[..16].copy_from_slice(generation.as_bytes());
    frame[16..32].copy_from_slice(claim.invocation_id.as_bytes());
    frame[32..].copy_from_slice(&12_u64.to_be_bytes());
    let check = |frame: &[u8], claim: &AttemptClaim, floor| {
        std::thread::scope(|s| {
            let worker = s.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                for chunk in frame.chunks(7) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                }
            });
            let result = read_hello(&path, generation, claim, floor);
            worker.join().unwrap();
            result
        })
    };
    assert_eq!(check(&frame, &claim, 10).unwrap(), 12);
    assert!(check(&frame, &claim, 13).is_err());
    assert!(check(&frame[..32], &claim, 10).is_err());
    let mut foreign = claim.clone();
    foreign.invocation_id = Uuid::new_v4();
    assert!(check(&frame, &foreign, 10).is_err());
    let mut recycled = claim.clone();
    recycled.owner.start_ticks += 1;
    assert!(check(&frame, &recycled, 10).is_err());
    let alias = dir.path().join("alias.sock");
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    assert!(read_hello(&alias, generation, &claim, 10).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660)).unwrap();
    assert!(read_hello(&path, generation, &claim, 10).is_err());
}

pub(super) fn fixture(v2: bool) -> (tempfile::TempDir, RunPaths, AttemptEpoch, AttemptClaim) {
    fixture_with_candidate(v2, None)
}

pub(super) fn fixture_with_candidate(
    v2: bool,
    candidate: Option<taskfleet_core::structured::AttemptCandidate>,
) -> (tempfile::TempDir, RunPaths, AttemptEpoch, AttemptClaim) {
    use super::super::{home_digest, node_id, ADAPTER, REQUEST};
    use taskfleet_core::structured::delivery::FIXTURE;
    let adapter = if v2 { FIXTURE } else { ADAPTER };
    let dir = private_dir();
    let root = dir.path().canonicalize().unwrap();
    let checkout = root.to_str().unwrap();
    let run_id = RunId::parse_str(&taskfleet_core::new_run_id()).unwrap();
    let paths =
        RunPaths::from_validated(root.join("runs").join(run_id.as_str()), run_id.clone()).unwrap();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&paths.root)
        .unwrap();
    if !v2 {
        std::fs::write(paths.root.join(REQUEST), b"private fixture payload\n").unwrap();
        std::fs::set_permissions(
            paths.root.join(REQUEST),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let epoch = AttemptEpoch {
        state_home_digest: home_digest(&root),
        run_id,
        node_id: node_id(),
        attempt: 0,
        generation: Uuid::new_v4(),
    };
    let claim = fake_claim();
    let unit = manager::unit(&epoch);
    let input: &[u8] = if candidate.is_some() {
        b"/private fixture payload\n"
    } else {
        b"private fixture payload\n"
    };
    let candidate = candidate.unwrap_or_else(|| AttemptCandidate {
        candidate_index: 0,
        harness: adapter.into(),
        executable: "/usr/bin/python3".into(),
        version: "fixture".into(),
        executable_digest: "a".repeat(64),
        adapter_revision: adapter.into(),
        model: "fake".into(),
        settings_sources: vec![],
        trust_policy: "fixture-only".into(),
        capabilities: vec!["initial-frame".into()],
    });
    RunLock::with_lock(&paths, |w| {
        taskfleet_core::append_and_apply_unlocked(w, &paths, "run.created", None, None, json!({"kind":"spinoff", "title":"fake child", "lifecycle":"autonomous", "transport":"structured"}))?;
        taskfleet_core::append_and_apply_unlocked(w, &paths, "node.created", Some(&epoch.node_id), None, json!({"kind":"spinoff", "worktree_path":checkout}))?;
        Ok(())
    }).unwrap();
    let lock = RunLock::acquire_existing(&paths.lock()).unwrap();
    let w = &lock.witness();
    transition(&paths, w, &epoch, AttemptChange::Prepared { candidate }).unwrap();
    if v2 {
        outbox::stage(&paths, w, &epoch, false, input).unwrap();
    }
    transition(
        &paths,
        w,
        &epoch,
        AttemptChange::LaunchRequested { unit: unit.clone() },
    )
    .unwrap();
    transition(
        &paths,
        w,
        &epoch,
        AttemptChange::Claimed {
            unit,
            claim: claim.clone(),
        },
    )
    .unwrap();
    drop(lock);
    (dir, paths, epoch, claim)
}

#[track_caller]
pub(super) fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for fixture");
        std::thread::sleep(TICK);
    }
}

pub(super) fn register_child(paths: &RunPaths, epoch: &AttemptEpoch, pid: u32) {
    locked(paths, |paths, w, s| {
        s.control(
            paths,
            w,
            Fact::Scope {
                cgroup: "/fake.service".into(),
            },
        )?;
        transition(
            paths,
            w,
            epoch,
            AttemptChange::ChildRegistered {
                observation: observe(s.attempt()?)?,
                child: manager::birth(pid)?,
            },
        )
    })
    .unwrap();
}

#[test]
fn reopened_supervisor_reads_the_durable_cursor_without_dispatching_twice() {
    use super::super::authorize_reconnect;
    let (dir, paths, epoch, claim) = fixture(false);
    let root = dir.path();
    let checkout = root.to_str().unwrap();
    let script = r"import os, select, time
assert os.read(0, 1) == b'X'
os.write(1, b'RE')
os.write(1, b'ADY\n')
if not select.select([0],[],[],5)[0]: raise SystemExit(4)
assert os.read(0, 4096) == b'private fixture payload\n'
os.write(1, b'TOOL_STARTED\n')
until = time.monotonic() + 5
while not os.path.exists('finish'):
    if time.monotonic() >= until: raise SystemExit(5)
    if select.select([0],[],[],0.02)[0]: raise SystemExit(6)
if select.select([0],[],[],0)[0]: raise SystemExit(7)
# A final burst of complete observations fits in an atomic pipe write.
# Once the child exits, buffered frames are still durable facts to drain.
os.write(1, b'TOOL_FINISHED\n' + b'TOOL_STARTED\nTOOL_FINISHED\n' * 120)";
    let mut child = HeldChild(
        Command::new("/usr/bin/python3")
            .args(["-c", script])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    register_child(&paths, &epoch, child.0.id());
    let path = root.join("worker.sock");
    let listener = Listener {
        socket: UnixListener::bind(&path).unwrap(),
        path: path.clone(),
    };
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.socket.set_nonblocking(true).unwrap();
    let mut pipes = Pipes::take(&mut child.0);
    let await_seq = |seq| {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let a = locked(&paths, |_, _, s| Ok(s.attempt()?.clone())).unwrap();
            if a.owner_seq >= seq {
                break a;
            }
            assert!(Instant::now() < until, "no owner observation {seq}");
            std::thread::sleep(TICK);
        }
    };
    std::thread::scope(|threads| {
        let owner = threads
            .spawn(|| pipes.operate(&paths, &listener, &epoch, &claim, checkout, &mut child.0));
        let ready = await_seq(2);
        assert!(locked(&paths, |_, _, s| Ok(s.dispatch == Dispatch::Held)).unwrap());
        let cursor = read_hello(&path, epoch.generation, &claim, ready.owner_seq).unwrap();
        authorize_reconnect(&paths, &ready, cursor).unwrap();
        let tool = await_seq(3);
        // A new supervisor has no in-memory state. Its first reconnect
        // discovers the missed tool observation and the existing send claim.
        let cursor = read_hello(&path, epoch.generation, &claim, tool.owner_seq).unwrap();
        assert_eq!(cursor, 3);
        authorize_reconnect(&paths, &tool, cursor).unwrap();
        std::fs::write(root.join("finish"), []).unwrap();
        assert!(owner.join().unwrap().unwrap().success());
    });
    assert_eq!(await_seq(244).owner_seq, 244);
    let log = std::fs::read_to_string(paths.events()).unwrap();
    assert_eq!(log.matches("\"sending\"").count(), 1);
    assert!(!log.contains("private fixture payload"));
}

#[cfg(target_arch = "x86_64")]
#[test]
fn structured_pi_retries_only_before_the_one_use_claim() {
    for possible_dispatch in [false, true] {
        let (_dir, paths, epoch, claim) =
            fixture_with_candidate(true, Some(pi::recorded_release_for_test()));
        locked(&paths, |paths, w, state| {
            state.control(
                paths,
                w,
                Fact::Scope {
                    cgroup: "/synthetic-test.service".into(),
                },
            )?;
            transition(
                paths,
                w,
                &epoch,
                AttemptChange::ChildRegistered {
                    observation: observe(state.attempt()?)?,
                    child: taskfleet_core::structured::ProcessBirth {
                        pid: claim.owner.pid + 1,
                        start_ticks: 1,
                    },
                },
            )
        })
        .unwrap();
        let initial = locked(&paths, |paths, w, state| {
            let a = state.attempt()?;
            let id = state.ledger.receipts.values().next().unwrap().id;
            transition(
                paths,
                w,
                &epoch,
                AttemptChange::SessionBound {
                    observation: observe(a)?,
                    session: AttemptSession {
                        session_id: "synthetic-session".into(),
                        resume_handle: "/nonexistent/fixture".into(),
                    },
                },
            )?;
            state.control(paths, w, Fact::Authorize)?;
            if possible_dispatch {
                state.delivery(
                    paths,
                    w,
                    Delivery::Claim {
                        id,
                        native: Uuid::new_v4(),
                    },
                )?;
            }
            state.control(paths, w, Fact::TransportLost)?;
            transition(
                paths,
                w,
                &epoch,
                AttemptChange::Contained {
                    invocation_id: Some(claim.invocation_id),
                },
            )?;
            Ok(id)
        })
        .unwrap();
        assert!(!super::super::worker::settle(&paths).unwrap());
        locked(&paths, |paths, _, s| {
            let a = s.attempt()?;
            if possible_dispatch {
                assert_eq!(a.epoch, epoch);
                assert_eq!(s.ledger.receipts.len(), 1);
                assert_eq!(s.ledger.receipts[&initial].phase, Phase::Sending);
            } else {
                assert_eq!(a.epoch.attempt, 1);
                assert_ne!(a.epoch.generation, epoch.generation);
                assert_eq!(s.ledger.receipts[&initial].phase, Phase::Withdrawn);
                let request = s
                    .ledger
                    .receipts
                    .values()
                    .find(|r| r.epoch == a.epoch)
                    .unwrap();
                assert_eq!(request.phase, Phase::Unsent);
                assert_eq!(
                    outbox::payload(paths, request)?,
                    b"/private fixture payload\n"
                );
            }
            Ok(())
        })
        .unwrap();
    }
}
