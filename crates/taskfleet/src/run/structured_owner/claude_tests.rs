use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use super::tests::{fixture_with_candidate, register_child, wait_for};
use super::*;

const PEER: &str = r#"
import json, os, sys, uuid
assert os.read(0, 1) == b'X'
def read(t):
    m = json.loads(sys.stdin.buffer.readline())
    assert m['type'] == t, (m['type'], t)
    return m
init = read('start')
assert init['revision'] == 'claude-agent-sdk-v1'
assert init['role'] == 'worker' and init['subscription'] is False
session = init['session']
def emit(t, **data):
    line = json.dumps(dict(type=t, session=session, **data)).encode()+b'\n'
    os.write(1, line[:3]); os.write(1, line[3:])
emit('ready', revision=init['revision'])
if sys.argv[1] == 'broken':
    # The helper's handshake cannot be reused or replaced mid-process.
    emit('ready', revision=init['revision'])
    sys.exit(0)
prompt = read('prompt')
turn = prompt['id']
dialog = str(uuid.uuid4())
emit('dialog', turn=turn, dialog=dialog, timeout_ms=10000, detail={
    'kind':'question', 'tool':'AskUserQuestion', 'input':{'private':'canary-tool-input', 'bulk':'x'*5000},
    'offered':[{'question':'Color?', 'multiple':False, 'options':['red','blue']}]})
reply = read('reply')
assert reply['dialog'] == dialog and reply['turn'] == turn and reply['session'] == session
assert reply['answer'] == {'answers':{'Color?':['red']}}
emit('resolved', turn=turn, dialog=dialog)
emit('ack', id=turn)
emit('settled', turn=turn, outcome='success')
"#;

#[test]
fn claude_sdk_fixture_dialog_precedes_ack_and_native_settlement_is_not_done() {
    run_fixture("normal");
}

#[test]
fn claude_sdk_rejects_repeated_handshake() {
    run_fixture("broken");
}

fn run_fixture(mode: &str) {
    let (dir, paths, epoch, claim) = fixture_with_candidate(
        true,
        Some(claude::candidate("/usr/bin/python3", "a".repeat(64))),
    );
    let checkout = dir.path().to_str().unwrap();
    let mut child = HeldChild(
        Command::new("/usr/bin/python3")
            .args(["-I", "-c", PEER, mode])
            .env_clear()
            .current_dir(checkout)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    register_child(&paths, &epoch, child.0.id());
    let socket = dir.path().join("sdk.sock");
    let listener = Listener {
        socket: UnixListener::bind(&socket).unwrap(),
        path: socket,
    };
    std::fs::set_permissions(&listener.path, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.socket.set_nonblocking(true).unwrap();
    let mut pipes = Pipes::take(&mut child.0);
    pipes.claude = true;
    if mode == "broken" {
        assert!(pipes
            .operate(&paths, &listener, &epoch, &claim, checkout, &mut child.0)
            .is_err());
        return;
    }
    let post = |target, bytes: &[u8]| {
        locked(&paths, |paths, w, s| {
            outbox::queue(paths, w, &s, "test-reply", target, bytes)
        })
    };
    std::thread::scope(|threads| {
        let owner = threads
            .spawn(|| pipes.operate(&paths, &listener, &epoch, &claim, checkout, &mut child.0));
        let result = {
            let current = wait_for(|| {
                locked(&paths, |_, _, s| {
                    Ok(s.attempt()?
                        .session
                        .is_some()
                        .then(|| s.attempt().unwrap().clone()))
                })
                .unwrap()
            });
            let cursor = wait_for(|| {
                read_hello(&listener.path, epoch.generation, &claim, current.owner_seq).ok()
            });
            super::super::authorize_reconnect(&paths, &current, cursor).unwrap();
            let dialog = wait_for(|| {
                locked(&paths, |_, _, s| {
                    Ok(s.ledger.dialogs.values().next().map(|d| d.dialog.id))
                })
                .unwrap()
            });
            let private = outbox::dialog_detail(&paths, dialog).unwrap();
            assert_eq!(
                claude::dialog_view(&private).unwrap()["input"]["bulk"],
                "x".repeat(5000)
            );
            let target = Target::Reply { dialog };
            assert!(post(target, br#"{"allow":true}"#).is_err());
            assert!(post(target, br#"{"answers":{"Color?":["yellow"]}}"#).is_err());
            post(target, br#"{"answers":{"Color?":["red"]}}"#).unwrap()
        };
        assert!(owner.join().unwrap().unwrap().success());
        locked(&paths, |_, _, s| {
            assert_eq!(s.ledger.receipts[&result].phase, Phase::SentUnconfirmed);
            let initial = s
                .ledger
                .receipts
                .values()
                .find(|r| r.target == Target::Initial)
                .unwrap();
            assert_eq!(initial.phase, Phase::Accepted);
            assert!(!s.node.status.is_terminal());
            Ok(())
        })
        .unwrap();
    });
    let events = std::fs::read_to_string(paths.events()).unwrap();
    assert!(!events.contains("canary-tool-input"));
    assert!(!events.contains("Color?"));
}
