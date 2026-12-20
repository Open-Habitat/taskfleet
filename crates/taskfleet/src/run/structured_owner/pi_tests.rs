use std::process::Command;

use taskfleet_core::structured::delivery::{Phase, Target};

use super::tests::{fixture_with_candidate, register_child, wait_for};
use super::*;

const PEER: &str = r"
import json, os, sys
assert os.read(0, 1) == b'X'
def read(t):
    m = json.loads(sys.stdin.buffer.readline())
    assert m['type'] == t, (m['type'], t)
    return m
def frame(t, **o): return json.dumps(dict(type=t, **o)).encode() + b'\n'
def emit(t, **o): os.write(1, frame(t, **o))
def ack(m, **data): emit('response', id=m['id'], command=m['type'], success=True, data=data)
state = read('get_state')
path = sys.argv[1]
head = json.loads(open(path).readline())
r = frame('response', id=state['id'], command='get_state', success=True,
    data=dict(sessionFile=path, sessionId=head['id'], model=dict(provider='fixture', id='model'),
        isStreaming=False, isCompacting=False, pendingMessageCount=0))
os.write(1, r[:32]); os.write(1, r[32:])
initial = read('prompt')
assert not initial['message'].startswith('/')
assert initial['message'].endswith('/private fixture payload\n')
dialog = 'b790a711-55b1-42b0-8d85-04f281509d9d'
emit('extension_ui_request', method='select', id=dialog, title='dialog-canary', options=['other', 'reply-canary'])
assert read('extension_ui_response') == dict(type='extension_ui_response', id=dialog, value='reply-canary')
ack(initial, disposition='handled')
ack(initial, disposition='handled')

def start():
    p = read('prompt')
    ack(p, disposition='started')
    emit('agent_start'); emit('turn_start')
def response(reason, tokens, error=None):
    emit('message_start', message=dict(role='assistant'))
    m = dict(role='assistant', stopReason=reason, usage=dict(totalTokens=tokens), errorMessage=error)
    emit('message_end', message=m)
    emit('message_end', message=m) # duplicate final record
    emit('turn_end')
    emit('agent_end')
start()
response('error', 5, '429 raw-error-canary')
emit('auto_retry_start')
emit('agent_start'); emit('turn_start')
emit('tool_execution_start', toolCallId='outer', args={'private':'tool-canary'})
emit('tool_execution_start', toolCallId='inner')
emit('tool_execution_end', toolCallId='inner')
emit('tool_execution_end', toolCallId='inner')
emit('tool_execution_end', toolCallId='outer')
emit('auto_retry_end', success=True)
response('stop', 7)
emit('agent_settled', aborted=False)
# A journal-like native event has no lifecycle authority.
emit('node.report', success=True)
emit('merge.completed', landed=True)
start()
response('error', 3, 'quota 429 raw-error-canary')
emit('auto_retry_end', success=False, finalError='429 raw-error-canary')
emit('agent_settled', aborted=False)
start()
emit('agent_start'); emit('turn_start')
steer = read('steer')
emit('queue_update', steering=['private'], followUp=[])
ack(steer, disposition='queued')
followup = read('follow_up')
emit('queue_update', steering=['private'], followUp=['private'])
ack(followup, disposition='queued')
clear = read('clear_queue')
emit('queue_update', steering=[], followUp=[])
ack(clear)
abort = read('abort')
response('aborted', 0)
emit('agent_settled', aborted=True)
ack(abort)
open('aborted', 'w').close()
";

// If an assertion fails, stop the owner before thread::scope joins it.
// Otherwise a peer waiting for the next command can hide the real assertion.
struct CancelOnPanic<'a>(&'a RunPaths);

impl Drop for CancelOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = locked(self.0, |paths, w, s| {
                if !s.cancelled {
                    s.control(paths, w, Fact::Cancelled)?;
                }
                Ok(())
            });
        }
    }
}

#[test]
fn scripted_pi_drains_dialog_before_ack_retries_usage_and_clears_native_queue_before_abort() {
    let (dir, paths, epoch, claim) = fixture_with_candidate(
        true,
        Some(pi::candidate("/usr/bin/python3", "a".repeat(64))),
    );
    let checkout = dir.path().to_str().unwrap();
    let session = pi::prepare(&paths, checkout).unwrap();
    assert_eq!(pi::prepare(&paths, checkout).unwrap(), session);
    let mut child = HeldChild(
        Command::new("/usr/bin/python3")
            .env_clear()
            .current_dir(checkout)
            .args(["-c", PEER, &session.resume_handle])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    register_child(&paths, &epoch, child.0.id());
    let socket = dir.path().join("pi.sock");
    let listener = Listener {
        socket: UnixListener::bind(&socket).unwrap(),
        path: socket.clone(),
    };
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.socket.set_nonblocking(true).unwrap();
    let mut pipes = Pipes::take(&mut child.0);
    pipes.pi_session = Some((session.clone(), "fixture/model".into(), false));
    let post = |key: &str, target, bytes: &[u8]| {
        locked(&paths, |paths, w, state| {
            outbox::queue(paths, w, &state, key, target, bytes)
        })
        .unwrap()
    };
    let accepted = |id| {
        wait_for(|| {
            locked(&paths, |_, _, s| {
                Ok((s.ledger.receipts[&id].phase == Phase::Accepted).then_some(()))
            })
            .unwrap()
        });
    };
    let events = || std::fs::read_to_string(paths.events()).unwrap();
    let turn_error = || {
        taskfleet_core::RunLock::with_shared_lock(&paths.lock(), || {
            let manifest = taskfleet_core::read_manifest(&paths)?;
            let node = taskfleet_core::read_node(&paths, &epoch.node_id)?;
            Ok(crate::run::turn_error::detect(
                &paths,
                &manifest,
                &node,
                false,
                jiff::Timestamp::now(),
            ))
        })
        .unwrap()
    };
    std::thread::scope(|threads| {
        let owner = threads
            .spawn(|| pipes.operate(&paths, &listener, &epoch, &claim, checkout, &mut child.0));
        let _stop_on_panic = CancelOnPanic(&paths);
        let current = wait_for(|| {
            locked(&paths, |_, _, s| {
                let a = s.attempt()?;
                Ok(a.session.as_ref().map(|_| a.clone()))
            })
            .unwrap()
        });
        assert_eq!(current.session.as_ref(), Some(&session));
        assert!(!events().contains("\"delivery\":\"claim\""));
        let cursor =
            wait_for(|| read_hello(&socket, epoch.generation, &claim, current.owner_seq).ok());
        super::super::authorize_reconnect(&paths, &current, cursor).unwrap();
        let dialog = wait_for(|| {
            locked(&paths, |_, _, s| {
                Ok(s.ledger.dialogs.keys().next().copied())
            })
            .unwrap()
        });
        let reply = post("reply", Target::Reply { dialog }, b"1");
        let initial = locked(&paths, |_, _, s| {
            Ok(s.ledger
                .receipts
                .values()
                .find(|r| r.target == Target::Initial)
                .unwrap()
                .id)
        })
        .unwrap();
        accepted(initial);
        super::super::maintain_outbox(&paths).unwrap();
        locked(&paths, |paths, _, s| {
            let receipt = &s.ledger.receipts[&reply];
            assert_eq!(receipt.phase, Phase::SentUnconfirmed);
            assert!(!receipt.body_available);
            assert!(outbox::payload(paths, receipt).is_err());
            Ok(())
        })
        .unwrap();
        accepted(post("retry", Target::Message, b"retry"));
        wait_for(|| events().contains("\"total_tokens\":12").then_some(()));
        assert!(!events().contains("pi-rate-limit"));
        accepted(post("error", Target::Message, b"quota"));
        let error = wait_for(turn_error);
        assert_eq!(error.kind, crate::run::turn_error::TurnErrorKind::RateLimit);
        accepted(post("clear", Target::Message, b"new turn"));
        wait_for(|| events().contains("pi-error-cleared").then_some(()));
        assert!(turn_error().is_none());
        // Observe the active turn before queueing either live operation.
        wait_for(|| {
            taskfleet_core::read_telemetry(&paths, &epoch.node_id)
                .ok()
                .filter(|s| s.state == Some(taskfleet_core::TelemetryState::AgentActive))
        });
        accepted(post("steer", Target::Message, b"steer"));
        accepted(post("follow", Target::FollowUp, b"follow"));
        locked(&paths, |paths, w, s| s.control(paths, w, Fact::Cancelled)).unwrap();
        assert!(owner.join().unwrap().is_err());
    });
    wait_for(|| dir.path().join("aborted").exists().then_some(()));
    assert!(wait_for(|| child.0.try_wait().unwrap()).success());
    let text = events();
    for private in [
        "raw-error-canary",
        "reply-canary",
        "dialog-canary",
        "tool-canary",
        "private fixture payload",
    ] {
        assert!(!text.contains(private));
    }
    let node = taskfleet_core::read_node(&paths, &epoch.node_id).unwrap();
    assert!(!node.status.is_terminal());
    assert!(!text.contains("merge.completed"));
    assert!(!text.contains("node.report"));
}

#[test]
fn resume_rejects_foreign_or_public_session_files() {
    let (dir, paths, _, _) = fixture_with_candidate(
        true,
        Some(pi::candidate("/usr/bin/python3", "a".repeat(64))),
    );
    let checkout = dir.path().to_str().unwrap();
    let s = pi::prepare(&paths, checkout).unwrap();
    std::fs::set_permissions(&s.resume_handle, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(pi::prepare(&paths, checkout).is_err());
    std::fs::set_permissions(&s.resume_handle, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(pi::prepare(&paths, "/foreign").is_err());
    std::fs::rename(&s.resume_handle, dir.path().join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("elsewhere"), &s.resume_handle).unwrap();
    assert!(pi::prepare(&paths, checkout).is_err());
}
