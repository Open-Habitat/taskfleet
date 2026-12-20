//! A bounded read of the native Pi file, never a second history writer.
//! Each follow record replaces the entire window; reconnect starts with a
//! fresh snapshot, not an attempt to replay private EOF fragments.

use std::collections::{BTreeSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::time::Duration;

use serde_json::{json, Value};
use taskfleet_core::{conversation::Phase, RunLock, RunPaths};

use super::{emit, error, from_core, home_digest, node_id, outbox, pi};
use crate::error::CliError;
use crate::output::{OutputFormat, OutputSpec};
use crate::run::structured_owner::published_root;

use super::live;

const MAX_TAIL: u64 = 512 * 1024;
const MAX_ENTRIES: usize = 96;
const MAX_TEXT: usize = 8192;

pub(crate) fn history(
    run: &str,
    follow: bool,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    if spec.file.is_some() || (follow && spec.format == OutputFormat::Json) {
        return Err(CliError::user(
            "private_conversation_stdout_only",
            "read on stdout; --follow emits JSONL (not --output json)",
        ));
    }
    let paths = crate::run::resident::resolve_run_ref(&crate::home::root_dir()?, run)?;
    if !follow {
        return emit(&snapshot(&paths)?.0, spec, warnings);
    }
    let mut previous: Option<Value> = None;
    loop {
        let (snapshot, terminal) = snapshot(&paths)?;
        if previous.as_ref() != Some(&snapshot) {
            let row = json!({"schema_version":1,"event":if previous.is_none() {"snapshot"} else {"replace"},
                "previous_cursor":previous.as_ref().map(|p| &p["cursor"]), "snapshot":snapshot});
            // stdout is private caller output, never the generic file sink or audit journal.
            let mut out = std::io::stdout().lock();
            let mut data = serde_json::to_vec(&row).map_err(error)?;
            data.push(b'\n');
            match out.write_all(&data).and_then(|()| out.flush()) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                Err(e) => return Err(error(e)),
            }
            previous = Some(snapshot);
        }
        if terminal || previous.as_ref().is_some_and(|p| p["history"] == "legacy") {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn snapshot(paths: &RunPaths) -> Result<(Value, bool), CliError> {
    RunLock::with_shared_lock(&paths.lock(), || Ok(snapshot_locked(paths))).map_err(from_core)?
}

fn snapshot_locked(paths: &RunPaths) -> Result<(Value, bool), CliError> {
    let m = taskfleet_core::read_manifest(paths).map_err(from_core)?;
    let n = taskfleet_core::read_node_opt(paths, &node_id()).map_err(from_core)?;
    let a = n.as_ref().and_then(|n| n.structured_attempt.as_deref());
    let chat = m.conversation.as_deref();
    let mut view = json!({"schema_version":1, "run_id":paths.run_id,
        "role":if chat.is_some() { "interactive" } else { "worker" },
        "status":m.status, "history":"legacy", "entries":[],
        "cursor":{"seq":m.applied_seq,"attempt":a.map(|a| a.epoch.attempt),"generation":a.map(|a| a.epoch.generation),"native_bytes":0}});
    let terminal = m.status.is_terminal();
    let Some(a) = a.filter(|a| {
        pi::released(&a.candidate) && chat.is_none()
            || pi::conversation(&a.candidate) && chat.is_some()
    }) else {
        if chat.is_some() {
            view["history"] = json!("unavailable");
        }
        return Ok((view, terminal));
    };
    view["history"] = json!("missing");
    let binding = chat.and_then(|c| c.binding.as_ref());
    let expected = if chat.is_some() {
        binding.map(|b| &b.session)
    } else {
        a.session.as_ref()
    };
    let Some(expected) = expected else {
        return Ok((view, terminal));
    };
    let Some(cwd) = chat
        .and_then(|c| c.workspace.cwd().to_str())
        .or_else(|| n.as_ref().and_then(|n| n.worktree_path.as_deref()))
    else {
        view["history"] = json!("unsafe");
        return Ok((view, terminal));
    };
    let source = pi::session_path(paths);
    if published_root(paths).is_err()
        || a.epoch.state_home_digest != home_digest(outbox::root(paths))
        || binding.is_some_and(|b| taskfleet_core::conversation::verify_binding(paths, b).is_err())
    {
        view["history"] = json!("unsafe");
        return Ok((view, terminal));
    }
    let history = if source
        .symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return Ok((view, terminal));
    } else {
        pi::open_session(paths, cwd)
    };
    match history {
        Ok((identity, mut reader)) if identity == *expected => {
            view["session_id"] = json!(identity.session_id);
            let cut = window(&mut reader);
            if let Ok((entries, end, truncated, gap)) = cut {
                view["entries"] = json!(entries);
                view["history"] = json!(if gap {
                    "gap"
                } else if truncated {
                    "truncated"
                } else {
                    "available"
                });
                view["cursor"]["native_bytes"] = json!(end);
                if !terminal
                    && !a.contained
                    && n.as_ref().is_some_and(|node| node.worker_exit.is_none())
                    && chat.is_none_or(|c| {
                        matches!(c.phase, Phase::Busy { .. } | Phase::Stopping { .. })
                    })
                {
                    if let Some(mut live) = live::read(paths, a, &identity.session_id, chat) {
                        // A final result wins if a poll lands between Pi's
                        // append and publication of the cleared tool cache.
                        if let Some(tools) = live["tools"].as_object_mut() {
                            tools.retain(|call, _| {
                                !view["entries"].as_array().is_some_and(|items| {
                                    items.iter().any(|e| e["tool_call_id"] == *call)
                                })
                            });
                        }
                        view["cursor"]["live_seq"] = live["seq"].clone();
                        view["live"] = live;
                    }
                }
            } else {
                view["history"] = json!("unsafe");
            }
        }
        _ => view["history"] = json!("unsafe"),
    }
    Ok((view, terminal))
}

fn window(reader: &mut std::io::BufReader<File>) -> io::Result<(VecDeque<Value>, u64, bool, bool)> {
    let length = reader.get_ref().metadata()?.len();
    let header = reader.stream_position()?;
    let offset = header.max(length.saturating_sub(MAX_TAIL));
    reader.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![];
    // Capture only the bounded bytes present at this cut, not later appends.
    reader
        .take(length.saturating_sub(offset))
        .read_to_end(&mut buf)?;
    let mut truncated = offset > header;
    let mut entries = VecDeque::new();
    let mut gap = false;
    let mut seen = BTreeSet::new();
    let mut end = offset;
    for (i, line) in buf.split_inclusive(|&byte| byte == b'\n').enumerate() {
        if !line.ends_with(b"\n") {
            break;
        }
        end += line.len() as u64;
        if i == 0 && offset > header {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            gap = true;
            continue;
        };
        if value["type"] != "message"
            || matches!(
                value["message"]["role"].as_str(),
                Some("system" | "developer")
            )
        {
            continue; // Private native context is not a timeline entry.
        }
        if let Some((id, entry, shortened)) = entry(&value) {
            if !seen.insert(id.to_owned()) {
                gap = true;
                continue;
            }
            if entries.len() == MAX_ENTRIES {
                entries.pop_front();
                truncated = true;
            }
            entries.push_back(entry);
            truncated |= shortened;
        } else {
            gap = true;
        }
    }
    Ok((entries, end, truncated, gap))
}

pub(super) fn label(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
}

fn limit(s: &str) -> &str {
    &s[..s.floor_char_boundary(MAX_TEXT)]
}

fn entry(value: &Value) -> Option<(&str, Value, bool)> {
    let id = label(&value["id"])?;
    let msg = &value["message"];
    let role = msg["role"].as_str()?;
    if !matches!(
        role,
        "user" | "assistant" | "toolResult" | "bashExecution" | "custom"
    ) {
        return None;
    }
    let mut content = Vec::new();
    let mut shortened = false;
    if let Some(s) = msg["content"].as_str().or_else(|| msg["output"].as_str()) {
        content.push(json!({"kind":"text","text":limit(s)}));
        shortened = s.len() > MAX_TEXT;
    } else if let Some(blocks) = msg["content"].as_array() {
        shortened = blocks.len() > 32;
        for block in blocks.iter().take(32) {
            match block["type"].as_str() {
                Some("text") => {
                    if let Some(s) = block["text"].as_str() {
                        content.push(json!({"kind":"text","text":limit(s)}));
                        shortened |= s.len() > MAX_TEXT;
                    }
                }
                Some("toolCall") => {
                    if let (Some(call), Some(name)) = (label(&block["id"]), label(&block["name"])) {
                        content.push(json!({"kind":"tool_call","id":call,"name":name}));
                    }
                }
                _ => (), // Never expose arbitrary payloads, thinking or attached bytes.
            }
        }
    }
    Some((
        id,
        json!({"id":id,"parent_id":label(&value["parentId"]),"timestamp":label(&value["timestamp"]),
        "role":role,"content":content,"tool_call_id":label(&msg["toolCallId"]),"tool_name":label(&msg["toolName"]),"tool_error":msg["isError"].as_bool()}),
        shortened,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_final_entries_and_marks_complete_gaps_without_raw_context() {
        let mut file = tempfile::tempfile().unwrap();
        let system = json!({"type":"message","id":"system","message":{"role":"system","content":"do-not-display"}});
        let assistant = json!({"type":"message","id":"final","parentId":"user","message":{"role":"assistant","content":[{"type":"text","text":"final text"},{"type":"thinking","thinking":"do-not-display"},{"type":"toolCall","id":"call","name":"test","arguments":{"secret":"do-not-display"}}]}});
        writeln!(file, "{system}\n{assistant}").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let (entries, cut, truncated, gap) =
            window(&mut std::io::BufReader::new(file.try_clone().unwrap())).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], "final");
        assert_eq!(entries[0]["parent_id"], "user");
        assert!(!truncated && !gap);
        assert!(!entries[0].to_string().contains("do-not-display"));
        file.seek(SeekFrom::End(0)).unwrap();
        write!(file, "broken\n{{").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let (after, end, _, gap) = window(&mut std::io::BufReader::new(file)).unwrap();
        assert_eq!(after, entries);
        assert_eq!(end, cut + 7);
        assert!(gap);
    }
}
