//! Ephemeral display only. Never used to infer settlement or rebuild history.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use taskfleet_core::{
    conversation::{Conversation, Phase},
    structured::StructuredAttempt,
    RunPaths,
};
use uuid::Uuid;

use super::history::label;
use crate::error::CliError;
use crate::run::structured_owner::{ensure_private_file, error, writer_fence, State};

const FILE: &str = "pi-rpc-live.json";
const MAX: usize = 96 * 1024;

#[derive(Default)]
pub(in crate::run::structured_owner) struct Live {
    seq: u64,
    last: Option<Instant>,
    dirty: bool,
    message: Option<(u64, BTreeMap<u8, String>)>,
    native_message: Option<String>,
    codex_instruction: Option<Uuid>,
    tools: BTreeMap<String, Value>,
}

impl Live {
    pub(in crate::run::structured_owner) fn observe(&mut self, frame: &Value) {
        let kind = frame["type"].as_str().unwrap_or_default();
        match kind {
            "message_start" if frame["message"]["role"] == "assistant" => {
                self.message = Some((self.seq.saturating_add(1), BTreeMap::new()));
            }
            "message_update" => {
                let update = &frame["assistantMessageEvent"];
                let Some((_, blocks)) = &mut self.message else {
                    return;
                };
                let Some(index) = update["contentIndex"].as_u64().filter(|n| *n < 8) else {
                    return;
                };
                let block = blocks.entry(index as u8).or_default();
                match update["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = update["delta"].as_str() {
                            block.push_str(
                                &text[..text
                                    .floor_char_boundary(2048usize.saturating_sub(block.len()))],
                            );
                        }
                    }
                    Some("text_end") => {
                        if let Some(text) = update["content"].as_str() {
                            *block = text[..text.floor_char_boundary(2048)].into();
                        }
                    }
                    _ => return,
                }
            }
            "message_end" if frame["message"]["role"] == "assistant" => self.message = None,
            "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
                let (Some(call), Some(name)) =
                    (label(&frame["toolCallId"]), label(&frame["toolName"]))
                else {
                    return;
                };
                if kind == "tool_execution_end" {
                    self.tools.remove(call);
                } else if self.tools.len() < 8 || self.tools.contains_key(call) {
                    let text = frame["partialResult"]["content"]
                        .as_array()
                        .and_then(|a| {
                            a.iter().find_map(|v| {
                                (v["type"] == "text").then(|| v["text"].as_str()).flatten()
                            })
                        })
                        .map(|s| &s[..s.floor_char_boundary(1024)]);
                    self.tools.insert(call.into(), json!({"role":"tool","tool_call_id":call,"tool_name":name,
                        "phase":if kind == "tool_execution_start" {"started"} else {"update"},"text":text}));
                }
            }
            "agent_settled" => {
                self.message = None;
                self.tools.clear();
            }
            _ => return,
        }
        self.seq = self.seq.saturating_add(1);
        self.dirty = true;
    }

    pub(in crate::run::structured_owner) fn observe_codex(
        &mut self,
        frame: &Value,
        chat: &Conversation,
    ) {
        let Some(current) = instruction(chat) else {
            return;
        };
        if self.codex_instruction != Some(current) {
            self.codex_instruction = Some(current);
            self.message = None;
            self.native_message = None;
            self.tools.clear();
        }
        let p = &frame["params"];
        let item = &p["item"];
        match frame["method"].as_str() {
            Some("item/agentMessage/delta") => {
                let (Some(id), Some(delta)) = (label(&p["itemId"]), p["delta"].as_str()) else {
                    return;
                };
                if self.native_message.as_deref() != Some(id) {
                    self.message = Some((self.seq.saturating_add(1), BTreeMap::new()));
                    self.native_message = Some(id.to_owned());
                }
                if let Some((_, blocks)) = &mut self.message {
                    let block = blocks.entry(0).or_default();
                    block.push_str(
                        &delta[..delta.floor_char_boundary(2048usize.saturating_sub(block.len()))],
                    );
                }
            }
            Some("item/started") => {
                let (Some(id), Some(kind)) = (label(&item["id"]), super::codex::tool_kind(item))
                else {
                    return;
                };
                if self.tools.len() < 8 || self.tools.contains_key(id) {
                    self.tools.insert(
                        id.into(),
                        json!({"role":"tool","tool_call_id":id,"tool_name":kind,"phase":"started"}),
                    );
                }
            }
            Some("item/completed") => {
                let Some(id) = label(&item["id"]) else { return };
                self.tools.remove(id);
                if self.native_message.as_deref() == Some(id) {
                    self.message = None;
                    self.native_message = None;
                }
            }
            _ => return,
        }
        self.seq = self.seq.saturating_add(1);
        self.dirty = true;
    }

    pub(in crate::run::structured_owner) fn publish(
        &mut self,
        paths: &RunPaths,
        s: &State,
        now: Instant,
    ) -> Result<(), CliError> {
        if !self.dirty
            || self
                .codex_instruction
                .is_some_and(|id| s.chat().and_then(instruction) != Some(id))
            || self
                .last
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(100))
        {
            return Ok(());
        }
        let a = s.attempt()?;
        let Some(session) = &a.session else {
            return Ok(());
        };
        let assistant = self.message.as_ref().map(|(seq, blocks)| {
            let mut view = json!({"seq":seq,"blocks":blocks});
            if let Some(id) = self.native_message.as_ref() {
                view["native_id"] = json!(id);
            }
            view
        });
        let row = json!({"epoch":a.epoch,"session_id":session.session_id,"seq":self.seq,"instruction":s.chat().and_then(instruction),
            "assistant":assistant,"tools":self.tools});
        let bytes = serde_json::to_vec(&row).map_err(error)?;
        if bytes.len() > MAX {
            return Err(error("live display exceeded its byte limit"));
        }
        let dir = writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
        let mut file = writer_fence::open_at(
            &dir,
            FILE,
            libc::O_WRONLY | libc::O_CREAT | libc::O_NONBLOCK,
            0o600,
        )?;
        ensure_private_file(&file)?;
        // Readers hold the run's shared lock. After a crash this is only an
        // optional display cache and is discarded, never repaired or replayed.
        file.set_len(0).map_err(error)?;
        file.write_all(&bytes).map_err(error)?;
        self.last = Some(now);
        self.dirty = false;
        Ok(())
    }
}

fn instruction(chat: &Conversation) -> Option<Uuid> {
    match chat.phase {
        Phase::Busy { instruction, .. } | Phase::Stopping { instruction } => Some(instruction),
        _ => None,
    }
}

pub(super) fn read(
    paths: &RunPaths,
    a: &StructuredAttempt,
    session: &str,
    chat: Option<&Conversation>,
) -> Option<Value> {
    let dir = writer_fence::open_directory(&paths.root, 3, false).ok()?;
    let fd = writer_fence::open_at(&dir, FILE, libc::O_RDONLY | libc::O_NONBLOCK, 0).ok()?;
    ensure_private_file(&fd).ok()?;
    let mut bytes = vec![];
    fd.take((MAX + 1) as u64).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX {
        return None;
    }
    let mut row: Value = serde_json::from_slice(&bytes).ok()?;
    if row["epoch"] != json!(a.epoch)
        || row["session_id"] != session
        || row["seq"].as_u64().is_none()
        || row["instruction"] != json!(chat.and_then(instruction))
    {
        return None;
    }
    row.as_object_mut()?.remove("epoch");
    Some(row)
}
