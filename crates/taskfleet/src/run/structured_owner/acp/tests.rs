use super::*;

struct Peer {
    adapter: Adapter,
    writer: duplex::Writer,
}

impl Peer {
    fn start(expected: Option<&str>) -> (Self, Value) {
        let mut writer = duplex::Writer::default();
        let adapter = Adapter::start("/example/work", expected, &mut writer).unwrap();
        let mut peer = Self { adapter, writer };
        let init = peer.take();
        assert_eq!(init["method"], "initialize");
        peer.receive(json!({"id":init["id"],"result":{"protocolVersion":1,
            "agentInfo":{"name":"Antigravity ACP Server","version":VERSION},"agentCapabilities":{"loadSession":true}}})).unwrap();
        let setup = peer.take();
        (peer, setup)
    }

    fn take(&mut self) -> Value {
        let mut bytes = vec![];
        self.writer.tick(&mut bytes, Instant::now()).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn receive(&mut self, mut row: Value) -> Result<Incoming, CliError> {
        row["jsonrpc"] = json!("2.0");
        self.adapter.receive(&row, &mut self.writer)
    }

    fn update(&mut self, update: Value) -> Result<Incoming, CliError> {
        self.receive(
            json!({"method":"session/update","params":{"sessionId":"chat-one","update":update}}),
        )
    }

    fn chunk(&mut self, kind: &str, text: &str) {
        self.update(json!({"sessionUpdate":kind,"content":{"text":text,"type":"text"}}))
            .unwrap();
    }

    fn ready() -> Self {
        let (mut peer, setup) = Self::start(None);
        assert_eq!(setup["method"], "session/new");
        assert!(
            matches!(peer.receive(json!({"id":setup["id"],"result":{"sessionId":"chat-one"}})).unwrap(), Incoming::Bound(s) if s.session_id == "chat-one")
        );
        peer
    }

    fn prompt(&mut self, text: &str) -> Uuid {
        let id = Uuid::new_v4();
        let frame = self
            .adapter
            .encode(
                id,
                Target::ConversationPrompt { revision: 1 },
                None,
                text.as_bytes(),
            )
            .unwrap();
        self.writer
            .install_turn_result(id, id, frame, Instant::now());
        let sent = self.take();
        assert_eq!(sent["method"], "session/prompt");
        assert_eq!(sent["params"]["prompt"][0]["text"], text);
        id
    }

    fn permission(&mut self, id: u64, action: &Value) -> (Dialog, Vec<u8>) {
        let incoming = self
            .receive(
                json!({"id":id,"method":"session/request_permission","params":{
                "sessionId":"chat-one","toolCall":action,"options":[
                    {"optionId":"only-once","name":"Once","kind":"allow_once"},
                    {"optionId":"never-persist-this","name":"Always","kind":"allow_always"},
                    {"optionId":"reject-this","name":"Deny","kind":"reject_once"}
                ]}}),
            )
            .unwrap();
        let Incoming::Dialog(dialog, detail) = incoming else {
            panic!("expected typed permission")
        };
        (dialog, detail)
    }

    fn action(&mut self) -> Value {
        let action = json!({"toolCallId":"tool-one","kind":"execute","title":"Local command","rawInput":{"command":"printf hello","cwd":"/example/work"}});
        let mut start = action.clone();
        start["sessionUpdate"] = json!("tool_call");
        self.update(start).unwrap();
        action
    }
}

#[test]
fn acp_ordered_chunks_and_partial_tool_updates() {
    let mut peer = Peer::ready();
    let id = peer.prompt("/literal");
    peer.chunk("agent_message_chunk", "one ");
    peer.chunk("agent_message_chunk", "two");
    peer.chunk("agent_thought_chunk", "optional thought");
    peer.action();
    peer.update(json!({"sessionUpdate":"tool_call_update","toolCallId":"tool-one","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":"progress"}}]})).unwrap();
    peer.update(
        json!({"sessionUpdate":"tool_call_update","toolCallId":"tool-one","status":"completed"}),
    )
    .unwrap();
    peer.chunk("agent_message_chunk", "three");
    let done = peer
        .receive(json!({"id":id,"result":{"stopReason":"end_turn"}}))
        .unwrap();
    assert!(matches!(done, Incoming::Ack { id: got, accepted: true } if got == id));
    assert_eq!(peer.adapter.outcome(), Some(TurnOutcome::Completed));
    assert_eq!(peer.writer.ack(id, Instant::now()), Some(id));
    let rows = peer.adapter.timeline.test_rows();
    assert_eq!(
        rows.iter()
            .map(|r| r["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["user", "assistant", "thinking", "tool", "assistant"]
    );
    assert_eq!(rows[1]["content"][0]["text"], "one two");
    assert_eq!(rows[3]["tool_name"], "Local command");
    assert_eq!(rows[3]["tool_status"], "completed");
    assert_eq!(rows[3]["content"][0]["text"], "progress");
    assert!(rows[3].get("rawInput").is_none());
    assert!(peer.update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"unsolicited"}})).is_err());
}

#[test]
fn acp_permission_once_deny_missing_and_changed_details() {
    for (answer, choice) in [(true, "only-once"), (false, "reject-this")] {
        let mut peer = Peer::ready();
        peer.prompt("a private manual turn");
        let action = peer.action();
        let (dialog, detail) = peer.permission(17, &action);
        let consumer: Value = serde_json::from_str(include_str!(
            "../../../../../../contracts/acp-conversation-v1/dialog.json"
        ))
        .unwrap();
        assert_eq!(dialog_view(&detail).unwrap(), consumer["detail"]);
        let target = Target::ConversationReply {
            revision: 2,
            dialog: dialog.id,
        };
        assert!(validate_reply(&detail, b"\"only-once\"").is_err());
        assert!(validate_reply(&detail, b"\"never-persist-this\"").is_err());
        let mut different = detail.clone();
        different.push(b' ');
        assert!(peer
            .adapter
            .encode(
                Uuid::new_v4(),
                target,
                Some((dialog.native, dialog.answer, different)),
                b"true"
            )
            .is_err());
        let body: &[u8] = if answer { b"true" } else { b"false" };
        let reply = peer
            .adapter
            .encode(
                Uuid::new_v4(),
                target,
                Some((dialog.native, dialog.answer, detail)),
                body,
            )
            .unwrap();
        let row: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(row["id"], 17);
        assert_eq!(row["result"]["outcome"]["optionId"], choice);
        assert!(!peer.adapter.can_encode(target));
    }
    let mut peer = Peer::ready();
    peer.prompt("manual turn");
    let mut action = peer.action();
    action["rawInput"] = Value::Null;
    let (_, detail) = peer.permission(1, &action);
    assert!(validate_reply(&detail, b"true").is_err());
    assert_eq!(validate_reply(&detail, b"false").unwrap(), "reject-this");
    assert!(peer.update(json!({"sessionUpdate":"tool_call_update","toolCallId":"tool-one","title":"Changed action"})).is_err());

    let mut peer = Peer::ready();
    peer.prompt("manual turn");
    let mut action = peer.action();
    action["rawInput"]["command"] = json!("different");
    let (_, detail) = peer.permission(1, &action);
    assert!(validate_reply(&detail, b"true").is_err());
}

#[test]
fn acp_cancel_and_lost_final_response_are_not_worker_outcomes() {
    let mut peer = Peer::ready();
    assert!(!peer.adapter.can_encode(Target::Initial));
    assert!(!peer.adapter.can_encode(Target::Message));
    let id = peer.prompt("manual turn");
    let action = peer.action();
    let (dialog, _) = peer.permission(7, &action);
    let frames = peer.adapter.interrupt().unwrap();
    let rows = frames
        .split(|b| *b == b'\n')
        .filter(|b| !b.is_empty())
        .map(|b| serde_json::from_slice::<Value>(b).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows[0]["method"], "session/cancel");
    assert_eq!(rows[1]["id"], 7);
    assert_eq!(rows[1]["result"]["outcome"]["outcome"], "cancelled");
    assert!(!peer.adapter.can_encode(Target::ConversationReply {
        revision: 2,
        dialog: dialog.id
    }));
    assert_eq!(peer.adapter.outcome(), None);
    let late = peer.receive(json!({"id":"late-8","method":"session/request_permission","params":{"sessionId":"chat-one","toolCall":action}})).unwrap();
    assert!(matches!(late, Incoming::None));
    let response: Value = serde_json::from_slice(&peer.adapter.take_cancelled().unwrap()).unwrap();
    assert_eq!(response["id"], "late-8");
    assert_eq!(response["result"]["outcome"]["outcome"], "cancelled");
    assert!(matches!(
        peer.receive(json!({"id":id,"result":{"stopReason":"cancelled"}}))
            .unwrap(),
        Incoming::Ack { .. }
    ));
    assert_eq!(peer.adapter.outcome(), Some(TurnOutcome::Interrupted));

    let mut lost = Peer::ready();
    let id = lost.prompt("not replayed");
    lost.chunk("agent_message_chunk", "a chunk is not an acknowledgement");
    assert_eq!(lost.adapter.outcome(), None);
    assert!(!lost
        .adapter
        .can_encode(Target::ConversationPrompt { revision: 3 }));
    assert!(lost
        .receive(json!({"id":id,"error":{"code":-32000,"message":"broken"}}))
        .is_err());
    assert!(lost
        .writer
        .tick(&mut Vec::new(), Instant::now() + Duration::from_secs(361))
        .unwrap()
        .is_none());
    assert_eq!(lost.adapter.outcome(), None); // neither elapsed time nor an RPC error is a receipt
    assert!(!lost.adapter.can_park());
}

#[test]
fn acp_replay_does_not_count_historical_tools_against_live_limit() {
    let (mut peer, load) = Peer::start(Some("chat-one"));
    peer.chunk("user_message_chunk", "prior turn");
    for i in 0..MAX_TOOLS * 3 {
        let call = format!("historic-{i}");
        peer.update(
            json!({"sessionUpdate":"tool_call","toolCallId":call,"title":"Historical action"}),
        )
        .unwrap();
        if i < MAX_TOOLS {
            peer.update(
                json!({"sessionUpdate":"tool_call_update","toolCallId":call,"status":"completed"}),
            )
            .unwrap();
        } // Previously interrupted tools need not have terminal history rows.
    }
    assert!(matches!(
        peer.receive(json!({"id":load["id"],"result":{}})).unwrap(),
        Incoming::Bound(_)
    ));
    assert!(peer.adapter.tools.is_empty());
    assert_eq!(peer.adapter.timeline.test_rows().len(), 64);
    assert_eq!(
        peer.adapter.timeline.test_rows()[63]["tool_call_id"],
        format!("historic-{}", MAX_TOOLS * 3 - 1)
    );
}

#[test]
fn acp_restart_refuses_a_replaced_or_different_native_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().canonicalize().unwrap();
    let home = path.join("profile");
    writer_fence::open_directory(&home, 1, true).unwrap();
    let recorded = candidate("/example/agy", home.to_str().unwrap()).unwrap();
    let initial = binding(&recorded, "chat-one").unwrap();
    assert_eq!(binding(&recorded, "chat-one").unwrap(), initial);
    std::fs::rename(&home, path.join("old-profile")).unwrap();
    writer_fence::open_directory(&home, 1, true).unwrap();
    assert!(binding(&recorded, "chat-one").is_err());
}

#[test]
fn acp_restart_loads_the_exact_session_and_never_uses_session_new() {
    for _ in 0..2 {
        let (mut peer, load) = Peer::start(Some("chat-one"));
        assert_eq!(load["method"], "session/load");
        assert_eq!(load["params"]["sessionId"], "chat-one");
        assert_eq!(load["params"]["cwd"], "/example/work");
        peer.chunk("user_message_chunk", "previous text");
        peer.chunk("agent_message_chunk", "previous response");
        assert!(
            matches!(peer.receive(json!({"id":load["id"],"result":{}})).unwrap(), Incoming::Bound(s) if s.session_id == "chat-one")
        );
        assert!(!peer.writer.writing());
        assert_eq!(peer.adapter.timeline.test_rows().len(), 2);
    }
    for response in [
        json!({"result":{}}),
        json!({"error":{"code":-32001,"message":"missing"}}),
    ] {
        let (mut peer, load) = Peer::start(Some("chat-one"));
        let mut row = response;
        row["id"] = load["id"].clone();
        assert!(peer.receive(row).is_err());
        assert!(!peer.writer.writing());
        assert!(!peer
            .adapter
            .can_encode(Target::ConversationPrompt { revision: 1 }));
    }
    let (mut foreign, _) = Peer::start(Some("chat-one"));
    assert!(foreign.receive(json!({"method":"session/update","params":{"sessionId":"another","update":{"sessionUpdate":"agent_message_chunk"}}})).is_err());
}
