use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use taskfleet_core::structured::delivery::{Phase, Target};

use super::tests::{fixture, register_child, wait_for};
use super::*;

const SCRIPT: &str = r"import json, os, sys, time
assert os.read(0, 1) == b'X'
os.write(1, b'RE')
os.write(1, b'ADY\n')
os.write(2, b'stderr-canary\n' * 20000)
def read(): return json.loads(sys.stdin.buffer.readline())
def frame(**o): return json.dumps(o).encode() + b'\n'
initial = read()
assert initial['text'] == 'private fixture payload\n'
assert initial['kind'] == 'initial'
native = 'b790a711-55b1-42b0-8d85-04f281509d9d'
os.write(1, frame(kind='dialog', id=native, answer={'kind':'text'}, timeout_ms=15000, detail='dialog-detail-canary'))
reply = read()
assert reply['kind'] == 'reply' and reply['dialog'] == native
assert reply['answer'] in ('reply-canary-one','reply-canary-two')
ack = frame(kind='ack', id=reply['id'], accepted=True)
os.write(1, ack + ack + frame(kind='ack', id=initial['id'], accepted=True))
# Let the owner's pipe fill, then read the whole escaped 32 KiB message.
time.sleep(.12)
message = read()
assert message['kind'] == 'message' and message['text'] == '\x01' * 32768
os.write(1, frame(kind='ack', id=message['id'], accepted=False))
for _ in range(15):
    m = read()
    assert m['kind'] == 'message' and m['text'] == 'next'
    os.write(1, frame(kind='ack', id=m['id'], accepted=True))
";

#[test]
fn dialog_before_ack_has_reserved_capacity_and_one_typed_winner() {
    let (dir, paths, epoch, claim) = fixture(true);
    let root = dir.path();
    let checkout = root.to_str().unwrap();
    let script_path = root.join("fake-peer.py");
    std::fs::write(&script_path, SCRIPT).unwrap();
    let mut child = HeldChild(
        Command::new("/usr/bin/python3")
            .arg(&script_path)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    register_child(&paths, &epoch, child.0.id());
    let socket = root.join("worker.sock");
    let listener = Listener {
        socket: UnixListener::bind(&socket).unwrap(),
        path: socket.clone(),
    };
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.socket.set_nonblocking(true).unwrap();
    let mut pipes = Pipes::take(&mut child.0);
    let post = |key: &str, target, bytes: &[u8]| {
        locked(&paths, |paths, w, state| {
            outbox::queue(paths, w, &state, key, target, bytes)
        })
    };
    let ids = std::thread::scope(|threads| {
        let owner = threads
            .spawn(|| pipes.operate(&paths, &listener, &epoch, &claim, checkout, &mut child.0));
        let current = wait_for(|| {
            locked(&paths, |_, _, s| {
                let a = s.attempt()?;
                Ok(a.session.as_ref().map(|_| a.clone()))
            })
            .unwrap()
        });
        let cursor =
            wait_for(|| read_hello(&socket, epoch.generation, &claim, current.owner_seq).ok());
        super::super::authorize_reconnect(&paths, &current, cursor).unwrap();
        let oversized_frame = vec![1; 32768];
        let first = post("message", Target::Message, &oversized_frame).unwrap();
        for n in 1..16 {
            post(&format!("message-{n}"), Target::Message, b"next").unwrap();
        }
        assert!(post("excess", Target::Message, b"not queued").is_err());
        assert_eq!(
            post("message", Target::Message, &oversized_frame).unwrap(),
            first
        );
        assert!(post("message", Target::Message, b"different").is_err());
        let dialog = wait_for(|| {
            locked(&paths, |_, _, s| {
                Ok(s.ledger.dialogs.keys().next().copied())
            })
            .unwrap()
        });
        let target = Target::Reply { dialog };
        assert!(post(
            "wrong-dialog",
            Target::Reply {
                dialog: Uuid::new_v4()
            },
            b"true"
        )
        .is_err());
        assert!(post("wrong-type", target, b"true").is_err());
        let one = threads.spawn(move || post("reply-one", target, br#""reply-canary-one""#));
        let two = threads.spawn(move || post("reply-two", target, br#""reply-canary-two""#));
        let (one, two) = (one.join().unwrap(), two.join().unwrap());
        let reply = match (one, two) {
            (Ok(id), Err(_)) | (Err(_), Ok(id)) => id,
            other => panic!("expected one winner: {other:?}"),
        };
        assert!(owner.join().unwrap().unwrap().success());
        (first, reply)
    });
    locked(&paths, |paths, w, s| {
        let a = s.attempt()?;
        let r = &s.ledger.receipts;
        assert_eq!(r[&ids.0].phase, Phase::Rejected);
        assert_eq!(r[&ids.1].phase, Phase::Accepted);
        assert!(r
            .values()
            .find(|r| r.target == Target::Initial)
            .is_some_and(|r| r.phase == Phase::Accepted));
        let exit = StructuredExit {
            epoch: epoch.clone(),
            observation: observe(a)?,
        };
        append(
            paths,
            w,
            "worker.exited",
            json!({"attempt":0,"structured_exit":exit,"exit_code":0}),
        )
    })
    .unwrap();
    super::super::maintain_outbox(&paths).unwrap();
    super::super::maintain_outbox(&paths).unwrap();
    let directory = paths.root.join("structured-bodies");
    assert_eq!(
        std::fs::read_dir(directory).unwrap().count(),
        1,
        "only the private key remains"
    );
    let raw = std::fs::read_to_string(paths.events()).unwrap();
    for canary in [
        "private fixture payload",
        "stderr-canary",
        "dialog-detail-canary",
        "reply-canary",
    ] {
        assert!(!raw.contains(canary));
    }
    assert_eq!(raw.matches("\"delivery\":\"ack\"").count(), 18);
}

#[test]
fn one_final_maintenance_pass_removes_withdrawn_bodies() {
    let (_dir, paths, _, _) = fixture(true);
    let request = locked(&paths, |p, w, s| {
        let r = s.ledger.receipts.values().next().unwrap();
        assert!(outbox::payload(p, r).is_ok());
        s.control(p, w, Fact::Cancelled)?;
        Ok(r.id)
    })
    .unwrap();
    super::super::maintain_outbox(&paths).unwrap();
    locked(&paths, |p, _, s| {
        let r = &s.ledger.receipts[&request];
        assert_eq!(r.phase, Phase::Withdrawn);
        assert!(!r.body_available);
        assert!(outbox::payload(p, r).is_err());
        assert_eq!(
            std::fs::read_dir(p.root.join("structured-bodies"))
                .unwrap()
                .count(),
            1
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn dispatch_refuses_changed_missing_and_unsafe_bodies() {
    let (_dir, paths, _, _) = fixture(true);
    locked(&paths, |paths, _, s| {
        let r = s.ledger.receipts.values().next().unwrap();
        let original = outbox::payload(paths, r).unwrap();
        let path = paths
            .root
            .join("structured-bodies")
            .join(format!("r-{}", r.id));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.write_all(b"z").unwrap();
        assert!(outbox::payload(paths, r).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(outbox::payload(paths, r).is_err());
        let foreign = paths.root.join("foreign");
        std::fs::write(&foreign, &original).unwrap();
        std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        assert!(outbox::payload(paths, r).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&foreign, &path).unwrap();
        assert!(outbox::payload(paths, r).is_err());
        let parent = path.parent().unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(outbox::payload(paths, r).is_err());
        Ok(())
    })
    .unwrap();
}

#[test]
fn eof_without_receipt_and_malformed_peer_never_replay_a_claim() {
    for malformed in [false, true] {
        let (dir, paths, epoch, claim) = fixture(true);
        let root = dir.path();
        let script = format!("import os, sys\nassert os.read(0, 1) == b'X'\nos.write(1,b'READY\\n')\nopen('seen', 'ab').write(sys.stdin.buffer.readline())\n{}", if malformed { "os.write(1,b'{malformed-canary}\\n')" } else { "" });
        let script_path = root.join("fake-peer.py");
        std::fs::write(&script_path, script).unwrap();
        let mut child = HeldChild(
            Command::new("/usr/bin/python3")
                .arg(&script_path)
                .current_dir(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        register_child(&paths, &epoch, child.0.id());
        let socket = root.join("worker.sock");
        let listener = Listener {
            socket: UnixListener::bind(&socket).unwrap(),
            path: socket,
        };
        listener.socket.set_nonblocking(true).unwrap();
        let mut pipes = Pipes::take(&mut child.0);
        std::thread::scope(|t| {
            let owner = t.spawn(|| {
                pipes.operate(
                    &paths,
                    &listener,
                    &epoch,
                    &claim,
                    root.to_str().unwrap(),
                    &mut child.0,
                )
            });
            let observed = wait_for(|| {
                locked(&paths, |_, _, s| {
                    let a = s.attempt()?;
                    Ok(a.session.as_ref().map(|_| a.clone()))
                })
                .unwrap()
            });
            super::super::authorize_reconnect(&paths, &observed, observed.owner_seq).unwrap();
            assert!(owner.join().unwrap().is_err());
        });
        locked(&paths, |p, w, s| s.control(p, w, Fact::TransportLost)).unwrap();
        super::super::maintain_outbox(&paths).unwrap();
        locked(&paths, |p, w, s| {
            let r = s.ledger.receipts.values().next().unwrap();
            assert_eq!(r.phase, Phase::Uncertain);
            assert!(!s.ledger.can_claim(r, jiff::Timestamp::now()));
            assert!(s
                .delivery(
                    p,
                    w,
                    Delivery::Claim {
                        id: r.id,
                        native: Uuid::new_v4()
                    }
                )
                .is_err());
            let before = std::fs::read_to_string(p.events()).unwrap();
            assert!(!before.contains("malformed-canary"));
            Ok(())
        })
        .unwrap();
        let seen = std::fs::read_to_string(root.join("seen")).unwrap();
        assert_eq!(seen.lines().count(), 1);
    }
}

// A fresh copy of the test binary owns the pipe so the production crash
// seams can kill it without mutating this test process's environment.
#[test]
fn delivery_crash_actor() {
    let Some(run) = std::env::var_os("TASKFLEET_TEST_DELIVERY_CRASH_RUN") else {
        return;
    };
    let path = PathBuf::from(run);
    let paths = RunPaths::new(&path, path.file_name().unwrap().to_str().unwrap()).unwrap();
    let (a, claim) = locked(&paths, |_, _, s| {
        let a = s.attempt()?.clone();
        let claim = a.claim.clone().unwrap();
        Ok((a, claim))
    })
    .unwrap();
    let root = outbox::root(&paths);
    let script_path = root.join("crash-peer.py");
    std::fs::write(&script_path, r"import json, os, select, sys
assert os.read(0, 1) == b'X'
os.write(1, b'READY\n')
if select.select([0],[],[],5)[0]:
    for line in sys.stdin.buffer:
        open('dispatches', 'ab').write(line)
        os.write(1, (json.dumps(dict(kind='ack', id=json.loads(line)['id'], accepted=True)) + '\n').encode())
").unwrap();
    let mut child = HeldChild(
        Command::new("/usr/bin/python3")
            .arg(script_path)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    register_child(&paths, &a.epoch, child.0.id());
    let socket = root.join("crash.sock");
    let listener = Listener {
        socket: UnixListener::bind(&socket).unwrap(),
        path: socket,
    };
    listener.socket.set_nonblocking(true).unwrap();
    let mut pipes = Pipes::take(&mut child.0);
    let epoch = &a.epoch;
    std::thread::scope(|t| {
        let auth = t.spawn(|| {
            let observed = wait_for(|| {
                locked(&paths, |_, _, s| {
                    let a = s.attempt()?;
                    Ok(a.session.as_ref().map(|_| a.clone()))
                })
                .unwrap()
            });
            assert_eq!(epoch, &observed.epoch);
            super::super::authorize_reconnect(&paths, &observed, observed.owner_seq).unwrap();
        });
        let result = pipes.operate(
            &paths,
            &listener,
            epoch,
            &claim,
            root.to_str().unwrap(),
            &mut child.0,
        );
        auth.join().unwrap();
        panic!("expected a crash cut, got {result:?}");
    });
}

#[test]
fn kill_at_pipe_and_ack_boundaries_preserves_one_dispatch_and_receipt() {
    for (cut, bytes_possible, expected) in [
        ("delivery-claimed", false, Phase::Uncertain),
        ("delivery-written", true, Phase::Uncertain),
        ("delivery-ack-received", true, Phase::Uncertain),
        ("delivery-ack-committed", true, Phase::Accepted),
    ] {
        let (dir, paths, _, _) = fixture(true);
        let test = format!(
            "{}::delivery_crash_actor",
            module_path!().split_once("::").unwrap().1
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env("TASKFLEET_TEST_DELIVERY_CRASH_RUN", &paths.root)
            .env("TASKFLEET_TEST_DIRECT_CRASH_AT", cut)
            .output()
            .unwrap();
        assert_eq!(
            output.status.signal(),
            Some(libc::SIGKILL),
            "{cut}: {output:?}"
        );
        if bytes_possible {
            let seen = wait_for(|| {
                std::fs::read_to_string(dir.path().join("dispatches"))
                    .ok()
                    .filter(|s| s.ends_with('\n'))
            });
            assert_eq!(seen.lines().count(), 1);
        } else {
            assert!(!dir.path().join("dispatches").exists());
        }
        locked(&paths, |p, w, s| s.control(p, w, Fact::TransportLost)).unwrap();
        super::super::maintain_outbox(&paths).unwrap();
        super::super::maintain_outbox(&paths).unwrap();
        locked(&paths, |p, w, s| {
            let r = s.ledger.receipts.values().next().unwrap();
            assert_eq!(r.phase, expected, "{cut}");
            assert_eq!(r.body_available, expected == Phase::Uncertain);
            assert!(s
                .delivery(
                    p,
                    w,
                    Delivery::Claim {
                        id: r.id,
                        native: Uuid::new_v4()
                    }
                )
                .is_err());
            Ok(())
        })
        .unwrap();
    }
}
