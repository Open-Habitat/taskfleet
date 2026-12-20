use std::os::unix::fs::symlink;
use std::process::Command;

use taskfleet_core::structured::delivery::{Answer, Phase, Target};

use super::tests::{fixture_with_candidate, register_child, wait_for};
use super::*;

const THREAD: &str = "01a00000-0000-7000-8000-000000000001";
const PEER: &str = r"
import json, os, sys
mode, thread, home = sys.argv[1:]
assert os.read(0, 1) == b'X'
checkout = os.getcwd()
def read(method=None):
    m = json.loads(sys.stdin.buffer.readline())
    assert m.get('method') == method, (m.get('method'), method)
    return m

def line(m): return json.dumps(m).encode() + b'\n'
def emit(m): os.write(1, line(m))
def notice(method, **params): return dict(method=method, params=params)
def ack(m, **result): emit(dict(id=m['id'], result=result))
def tell(method, **p): emit(notice(method, threadId=thread, **p))
def turn(id, status='inProgress', error=None): return dict(id=id, status=status, error=error)
def turn_notice(method, id, status='inProgress', error=None):
    tell(method, turn=turn(id, status, error))
def item(phase, t, kind, i, **data):
    tell('item/'+phase, turnId=t, item=dict(id=i, type=kind, **data), completedAtMs=1234567890000)
def dialog(method, id, t, **data):
    emit(dict(method=method, id=id, params=dict(threadId=thread, turnId=t, itemId='call', **data)))
def resolved(id): tell('serverRequest/resolved', requestId=id)

init = read('initialize')
assert init['params']['capabilities']['experimentalApi'] is True
r = line(dict(id=init['id'], result=dict(userAgent='taskfleet/0.156.1 fixture', platformOs='linux', codexHome=home)))
os.write(1, r[:17]); os.write(1, r[17:])
read('initialized')
bind = read('thread/resume' if mode=='resume' else 'thread/start')
p = bind['params']
assert p['approvalPolicy']=='on-request' and p['approvalsReviewer']=='user'
assert p['sandbox']=='read-only' and p['model']=='fixture-model' and p['cwd']==checkout
assert 'input' not in p and 'path' not in p and 'history' not in p
if mode=='resume':
    assert p['threadId']==thread and p['excludeTurns'] is True
    assert open(os.path.join(home, 'native-session')).read() == thread
bound = dict(thread=dict(id=thread, sessionId=thread, cwd=checkout, canAcceptDirectInput=True,
    status=dict(type='idle'), path='/foreign/native-secret.jsonl'), model='fixture-model', modelProvider='openai',
    cwd=checkout, runtimeWorkspaceRoots=[checkout], approvalPolicy='on-request', approvalsReviewer='user',
    sandbox=dict(type='readOnly',networkAccess=False))
if mode=='mismatch': bound['sandbox']['networkAccess'] = True
ack(bind, **bound)
if mode=='mismatch': assert not sys.stdin.buffer.readline(); sys.exit(0)

initial = read('turn/start')
assert initial['params']['threadId']==thread
payload = initial['params']['input'][0]['text']
assert not payload.startswith('/')
if mode=='resume':
    assert payload.endswith('next round only') and 'fixture payload' not in payload
    ack(initial, turn=turn('resumed'))
    turn_notice('turn/completed','resumed','completed')
    sys.exit(0)
assert payload.endswith('/private fixture payload\n')
if mode=='seed':
    with open(os.path.join(home, 'native-session'), 'w') as state: state.write(thread)
    ack(initial, turn=turn('seed'))
    turn_notice('turn/completed','seed','completed')
    sys.exit(0)
turn_notice('turn/started', 'first')
# Callbacks compete with an unacknowledged turn start. Numeric and string
# IDs with the same spelling must route to different response types.
dialog('item/commandExecution/requestApproval', 7, 'first', kind='command', command='command-secret', cwd=checkout)
item('started','first','fileChange','call',changes=[dict(path='old-secret',kind=dict(type='add'),diff='raw-diff')])
tell('item/fileChange/patchUpdated',turnId='first',itemId='call',changes=[dict(path='new-secret',kind=dict(type='add'),diff='raw-diff')])
dialog('item/fileChange/requestApproval', '7', 'first', reason='file-secret')
dialog('item/tool/requestUserInput', 'question', 'first', isBlocking=True, questions=[dict(
    id='flavor',header='header',question='question-secret',isOther=False,isSecret=False,
    options=[dict(label='one',description='only choice')]),dict(
    id='detail',header='header',question='detail-secret',isOther=True,isSecret=True,options=None)])
expected = {7:dict(decision='accept'), '7':dict(decision='decline'),
    'question':{'answers':{'flavor':{'answers':['one']},'detail':{'answers':['answer-secret']}}}}
for _ in range(3):
    r = read()
    assert r == dict(id=r['id'], result=expected.pop(r['id']))
    resolved(r['id'])
ack(initial, turn=turn('first'))
ack(initial, turn=turn('first'))
item('completed','first','fileChange','call',status='declined')
item('completed','first','userMessage','user',content=[dict(type='text',text=payload)])
item('started','first','commandExecution','tool')
item('completed','first','commandExecution','tool',status='completed',aggregatedOutput='tool-secret')
item('completed','first','agentMessage','assistant',text='assistant-private')
item('completed','first','agentMessage','assistant',text='duplicate-not-a-new-row')
tell('error',turnId='first',willRetry=True,error=dict(message='retry-secret',codexErrorInfo='rateLimitExceeded'))
limits = notice('account/rateLimits/updated',rateLimits=dict(primary=dict(usedPercent=100.)))
usage = notice('thread/tokenUsage/updated',threadId=thread,turnId='first',tokenUsage=dict(total=dict(totalTokens=17),last=dict(totalTokens=9)))
os.write(1, line(limits)+line(usage)+line(usage))
turn_notice('turn/completed','first','completed')

second=read('turn/start')
ack(second, turn=turn('second'))
turn_notice('turn/completed','second','failed',dict(message='failure-secret',codexErrorInfo='rateLimitExceeded'))

third=read('turn/start')
ack(third, turn=turn('third'))
item('started','third','commandExecution','late-tool')
steer=read('turn/steer')
assert steer['params']['expectedTurnId']=='third' and steer['params']['threadId']==thread
ack(steer,turnId='third')
stale=read('turn/steer')
assert stale['params']['expectedTurnId']=='third'
turn_notice('turn/completed','third','interrupted')
emit(dict(id=stale['id'],error=dict(code=-32600,message='stale-secret')))
item('completed','third','commandExecution','late-tool',status='interrupted')

fourth=read('turn/start')
ack(fourth,turn=turn('fourth'))
interrupt=read('turn/interrupt')
assert interrupt['params']==dict(threadId=thread,turnId='fourth')
ack(interrupt)
turn_notice('turn/completed','fourth','interrupted')
item('completed','fourth','commandExecution','after-cancel-tool')
open('interrupted','w').close()
";

fn launch(checkout: &str, paths: &RunPaths, mode: &str) -> HeldChild {
    HeldChild(
        Command::new("/usr/bin/python3")
            .env_clear()
            .current_dir(checkout)
            .args([
                "-c",
                PEER,
                mode,
                THREAD,
                codex::home(paths).to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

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

fn listener(socket: &Path) -> Listener {
    let listener = Listener {
        socket: UnixListener::bind(socket).unwrap(),
        path: socket.to_owned(),
    };
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.socket.set_nonblocking(true).unwrap();
    listener
}

#[test]
fn codex_stdio_owner_separates_receipts_turns_and_private_history() {
    let (dir, paths, epoch, claim) = fixture_with_candidate(
        true,
        Some(codex::candidate("/usr/bin/python3", "a".repeat(64))),
    );
    let checkout = dir.path().to_str().unwrap();
    codex::prepare(&paths).unwrap();
    let mut child = launch(checkout, &paths, "normal");
    register_child(&paths, &epoch, child.0.id());
    let listener = listener(&dir.path().join("codex.sock"));
    let mut pipes = Pipes::take(&mut child.0);
    pipes.codex = true;
    let post = |key: &str, target, bytes: &[u8]| {
        locked(&paths, |paths, w, s| {
            outbox::queue(paths, w, &s, key, target, bytes)
        })
    };
    let wait_phase = |id, phase| {
        wait_for(|| {
            locked(&paths, |_, _, s| {
                Ok((s.ledger.receipts[&id].phase == phase).then_some(()))
            })
            .unwrap()
        });
    };
    let events = || std::fs::read_to_string(paths.events()).unwrap();
    let history_path = paths
        .root
        .join(crate::run::transcripts::codex_history::filename(&epoch));
    let error = || {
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
        let _stop = CancelOnPanic(&paths);
        let current = wait_for(|| {
            locked(&paths, |_, _, s| {
                Ok(s.attempt()?
                    .session
                    .is_some()
                    .then(|| s.attempt().unwrap().clone()))
            })
            .unwrap()
        });
        assert_eq!(current.session.as_ref().unwrap().session_id, THREAD);
        assert!(!events().contains("\"delivery\":\"claim\""));
        let cursor = wait_for(|| {
            read_hello(&listener.path, epoch.generation, &claim, current.owner_seq).ok()
        });
        super::super::authorize_reconnect(&paths, &current, cursor).unwrap();
        let dialogs = wait_for(|| {
            locked(&paths, |_, _, s| {
                Ok((s.ledger.dialogs.len() == 3).then_some(s.ledger.dialogs))
            })
            .unwrap()
        });
        for (i, pending) in dialogs.values().enumerate() {
            let id = pending.dialog.id;
            let detail = outbox::dialog_detail(&paths, id).unwrap();
            let view = codex::dialog_view(&detail).unwrap();
            assert!(view.get("rpc_id").is_none());
            let target = Target::Reply { dialog: id };
            let body: &[u8] = if pending.dialog.answer == Answer::Questions {
                for invalid in [
                    br#"{"flavor":"one"}"#.as_slice(),
                    br#"{"flavor":"other","detail":"x"}"#,
                ] {
                    assert!(post("invalid", target, invalid).is_err());
                }
                br#"{"flavor":"one","detail":"answer-secret"}"#.as_slice()
            } else if view["kind"] == "command_approval" {
                assert_eq!(view["prompt"]["may_run_outside_sandbox"], true);
                b"true"
            } else {
                assert_eq!(view["prompt"]["can_accept"], false);
                assert!(post("blind-file-consent", target, b"true").is_err());
                b"false"
            };
            wait_phase(
                post(&format!("reply{i}"), target, body).unwrap(),
                Phase::SentUnconfirmed,
            );
        }
        wait_for(|| {
            std::fs::read_to_string(&history_path)
                .ok()
                .filter(|v| v.contains("assistant-private"))
        });
        assert!(!events().contains("codex-rate-limit"));
        wait_for(|| events().contains("\"total_tokens\":17").then_some(()));
        assert_eq!(events().matches("\"total_tokens\":17").count(), 1);
        wait_phase(
            post("second", Target::FollowUp, b"second").unwrap(),
            Phase::Accepted,
        );
        let failure = wait_for(error);
        assert_eq!(
            failure.kind,
            crate::run::turn_error::TurnErrorKind::RateLimit
        );
        wait_phase(
            post("third", Target::FollowUp, b"third").unwrap(),
            Phase::Accepted,
        );
        assert!(error().is_none());
        wait_phase(
            post("steer", Target::Message, b"steer").unwrap(),
            Phase::Accepted,
        );
        wait_phase(
            post("stale", Target::Message, b"stale").unwrap(),
            Phase::Rejected,
        );
        wait_phase(
            post("fourth", Target::FollowUp, b"fourth").unwrap(),
            Phase::Accepted,
        );
        locked(&paths, |paths, w, s| s.control(paths, w, Fact::Cancelled)).unwrap();
        assert!(owner.join().unwrap().is_err());
    });
    wait_for(|| dir.path().join("interrupted").exists().then_some(()));
    assert!(wait_for(|| child.0.try_wait().unwrap()).success());
    let hist = std::fs::read_to_string(&history_path).unwrap();
    let rows: Vec<serde_json::Value> = hist
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.last().unwrap()["kind"], "gap");
    assert!(hist.contains("late-tool"));
    assert!(!hist.contains("after-cancel-tool"));
    assert!(!hist.contains("duplicate-not-a-new-row"));
    for private in [
        "failure-secret",
        "retry-secret",
        "stale-secret",
        "tool-secret",
        "answer-secret",
        "file-secret",
        "old-secret",
        "new-secret",
        "raw-diff",
        "question-secret",
        "command-secret",
        "foreign/native-secret",
    ] {
        assert!(!events().contains(private));
        assert!(!hist.contains(private));
    }
    assert!(!events().contains("worker.telemetry"));
    let node = taskfleet_core::read_node(&paths, &epoch.node_id).unwrap();
    assert!(!node.status.is_terminal());
    let manifest = taskfleet_core::read_manifest(&paths).unwrap();
    let root = paths.root.parent().unwrap().parent().unwrap();
    let view = || {
        serde_json::to_value(crate::run::transcripts::views(
            root,
            &paths,
            &manifest,
            std::slice::from_ref(&node),
        ))
        .unwrap()
    };
    assert_eq!(view()[0]["original"]["format"], "codex-conversation-v1");
    assert_eq!(view()[0]["original"]["availability"], "available");
    assert_eq!(view()[0]["session_id"], THREAD);
    assert_eq!(view()[0]["generation"], epoch.generation.to_string());
    let mut exported_view = view()[0].clone();
    let contract = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/codex-conversation-v1/"
    );
    let expected: serde_json::Value =
        serde_json::from_slice(&std::fs::read(format!("{contract}available.json")).unwrap())
            .unwrap();
    for key in ["generation", "original_cwd", "worktree_path"] {
        exported_view[key] = expected[key].clone();
    }
    assert_eq!(exported_view, expected);
    let example = std::fs::read_to_string(format!("{contract}conversation.jsonl")).unwrap();
    for (i, line) in example.lines().enumerate() {
        let expected: serde_json::Value = serde_json::from_str(line).unwrap();
        if i == 0 {
            let mut observed = rows[0].clone();
            for k in ["run_id", "generation", "cwd"] {
                observed[k] = expected[k].clone();
            }
            assert_eq!(observed, expected);
        } else {
            assert!(rows.contains(&expected), "missing contract row {i}");
        }
    }
    assert_eq!(
        std::fs::metadata(&history_path).unwrap().mode() & 0o777,
        0o600
    );
    let exported = dir.path().join("foreign-history");
    std::fs::rename(&history_path, &exported).unwrap();
    symlink(&exported, &history_path).unwrap();
    assert_eq!(view()[0]["original"]["availability"], "unavailable");
    assert!(view()[0]["original"]["path"].is_null());
    std::fs::remove_file(&history_path).unwrap();
    std::fs::rename(&exported, &history_path).unwrap();
    std::fs::write(&history_path, hist.replacen(THREAD, "foreign-thread", 1)).unwrap();
    assert_eq!(view()[0]["original"]["availability"], "unavailable");
}

#[test]
fn codex_policy_mismatch_never_binds_or_authorizes_input() {
    let (dir, paths, epoch, claim) = fixture_with_candidate(
        true,
        Some(codex::candidate("/usr/bin/python3", "a".repeat(64))),
    );
    let checkout = dir.path().to_str().unwrap();
    let mut child = launch(checkout, &paths, "mismatch");
    register_child(&paths, &epoch, child.0.id());
    let listener = listener(&dir.path().join("codex.sock"));
    let mut pipes = Pipes::take(&mut child.0);
    pipes.codex = true;
    assert!(pipes
        .operate(&paths, &listener, &epoch, &claim, checkout, &mut child.0)
        .is_err());
    drop(pipes);
    assert!(wait_for(|| child.0.try_wait().unwrap()).success());
    locked(&paths, |_, _, s| {
        assert!(s.attempt()?.session.is_none());
        assert!(!s.ledger.began(&epoch));
        Ok(())
    })
    .unwrap();
}

#[test]
fn codex_history_writer_cannot_append_after_epoch_advances() {
    let (dir, paths, epoch, claim) = fixture_with_candidate(
        true,
        Some(codex::candidate("/usr/bin/python3", "a".repeat(64))),
    );
    let checkout = dir.path().to_str().unwrap();
    let session = AttemptSession {
        session_id: THREAD.into(),
        resume_handle: THREAD.into(),
    };
    let mut history = locked(&paths, |paths, w, _| {
        History::create(paths, w, &epoch, &session, checkout)
    })
    .unwrap();
    let path = paths
        .root
        .join(crate::run::transcripts::codex_history::filename(&epoch));
    let header = std::fs::read(&path).unwrap();
    locked(&paths, |paths, w, s| {
        let same_generation = History::create(paths, w, &epoch, &session, checkout);
        assert!(same_generation.is_err());
        let candidate = s.attempt()?.candidate.clone();
        transition(
            paths,
            w,
            &epoch,
            AttemptChange::Contained {
                invocation_id: Some(claim.invocation_id),
            },
        )?;
        let next = AttemptEpoch {
            attempt: 1,
            generation: Uuid::new_v4(),
            ..epoch.clone()
        };
        transition(paths, w, &next, AttemptChange::Prepared { candidate })?;
        assert!(history.close(paths, w, false).is_err());
        assert!(History::create(paths, w, &epoch, &session, checkout).is_err());
        Ok(())
    })
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), header);
}

#[test]
fn codex_resume_on_fresh_stdio_peer_sends_only_next_input() {
    let (dir, paths, _, _) = fixture_with_candidate(
        true,
        Some(codex::candidate("/usr/bin/python3", "a".repeat(64))),
    );
    let checkout = dir.path().to_str().unwrap();
    codex::prepare(&paths).unwrap();
    let first = drive_peer(
        checkout,
        &paths,
        "seed",
        None,
        b"/private fixture payload\n",
    );
    let second = drive_peer(checkout, &paths, "resume", Some(&first), b"next round only");
    assert_eq!(first, second);
    let foreign = AttemptSession {
        session_id: THREAD.into(),
        resume_handle: "/foreign/native.jsonl".into(),
    };
    assert!(codex::Adapter::start(
        checkout,
        &codex::home(&paths),
        Some(&foreign),
        &mut duplex::Writer::default()
    )
    .is_err());
}

fn drive_peer(
    checkout: &str,
    paths: &RunPaths,
    mode: &str,
    resume: Option<&AttemptSession>,
    body: &[u8],
) -> AttemptSession {
    let mut child = launch(checkout, paths, mode);
    let mut session = None;
    let mut writer = duplex::Writer::default();
    let mut adapter =
        codex::Adapter::start(checkout, &codex::home(paths), resume, &mut writer).unwrap();
    let mut pipes = Pipes::take(&mut child.0);
    nonblock(&pipes.output).unwrap();
    pipes.input.write_all(&[EXEC]).unwrap();
    wait_for(|| {
        writer.tick(&mut pipes.input, Instant::now()).unwrap();
        let drain = pipes
            .drain_frames(|bytes| {
                let record = serde_json::from_slice(bytes).unwrap();
                match adapter.receive(&record, &mut writer, true)? {
                    codex::Incoming::Bound(bound) => {
                        assert!(session.replace(bound).is_none());
                        let id = Uuid::new_v4();
                        let bytes = adapter.encode(id, Target::Initial, None, body)?;
                        writer.install(id, id, bytes, Instant::now());
                    }
                    codex::Incoming::Ack { id, accepted: true } => {
                        assert_eq!(writer.ack(id, Instant::now()), Some(id));
                    }
                    codex::Incoming::None => (),
                    _ => panic!("unexpected resume response"),
                }
                Ok(())
            })
            .unwrap();
        (drain == Drain::Eof).then_some(())
    });
    assert!(wait_for(|| child.0.try_wait().unwrap()).success());
    assert!(adapter.drained());
    session.unwrap()
}
