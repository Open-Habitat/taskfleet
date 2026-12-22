//! A bounded read of native Pi history or the normalized Codex fallback.
//! Each follow record replaces the entire window; reconnect starts with a
//! fresh snapshot, not an attempt to replay private EOF fragments.

use std::collections::{BTreeSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::time::Duration;

use serde_json::{json, Value};
use taskfleet_core::{conversation::Phase, RunLock, RunPaths};

use super::{
    acp, codex, emit, error, from_core, home_digest, node_id, outbox, pi, verify_codex_binding,
};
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
    RunLock::with_shared_lock(&paths.lock(), || Ok(snapshot_locked(paths)))
        .map_err(from_core)?
        .map(|(mut view, terminal)| {
            if view["conversation"]["ready_for_input"] == true
                && !matches!(
                    view["history"].as_str(),
                    Some("available" | "truncated" | "gap")
                )
            {
                view["conversation"]["ready_for_input"] = json!(false);
                view["conversation"]["startup"] =
                    json!({"phase":"refused","reason":"native_history_unavailable"});
            }
            (view, terminal)
        })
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
            || super::recorded(&a.candidate) && chat.is_some()
    }) else {
        if chat.is_some() {
            view["history"] = json!("unavailable");
        }
        return Ok((view, terminal));
    };
    view["history"] = json!("missing");
    let mut keep_pi_live = true;
    if let Some(chat) = chat.filter(|_| pi::checkout_reviewed(&a.candidate)) {
        view["conversation_contract_version"] = json!(super::CONTRACT_VERSION);
        view["checkout"] = json!(chat.workspace);
        let state = published_root(paths)
            .and_then(|root| super::read_state(paths, root, true))
            .ok();
        keep_pi_live = state
            .as_ref()
            .is_some_and(|s| !s.lost && super::live_invocation(s));
        view["conversation"] = state
            .as_ref()
            .map_or(Value::Null, |s| super::browser_view(paths, s));
        if !state.is_some_and(|s| s.journal_complete) || chat.workspace.verify().is_err() {
            view["history"] = json!("unsafe");
            return Ok((view, terminal));
        }
    }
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
    if acp::recorded(&a.candidate) {
        let binding = binding.expect("bound conversation checked above");
        if !acp::binding(&a.candidate, &expected.session_id).is_ok_and(|b| b == *binding)
            || chat.is_none_or(|c| c.workspace.verify().is_err())
        {
            view["history"] = json!("unsafe");
        } else {
            acp::read_history(paths, a, &expected.session_id, cwd, &mut view)?;
        }
        return Ok((view, terminal));
    }
    if let Some(chat) = chat.filter(|_| codex::conversation(&a.candidate)) {
        let binding = binding.expect("bound conversation checked above");
        if verify_codex_binding(&a.candidate, binding).is_err() {
            view["history"] = json!("unsafe");
        } else {
            codex_window(paths, &m, a, binding, cwd, &mut view)?;
            if !terminal
                && !a.contained
                && n.as_ref().is_some_and(|node| node.worker_exit.is_none())
                && matches!(chat.phase, Phase::Busy { .. } | Phase::Stopping { .. })
                && view["history"] != "unsafe"
            {
                attach_live(
                    &mut view,
                    live::read(paths, a, &binding.session.session_id, Some(chat)),
                );
            }
        }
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
                    && keep_pi_live
                    && !a.contained
                    && n.as_ref().is_some_and(|node| node.worker_exit.is_none())
                    && chat.is_none_or(|c| {
                        matches!(c.phase, Phase::Busy { .. } | Phase::Stopping { .. })
                    })
                {
                    attach_live(&mut view, live::read(paths, a, &identity.session_id, chat));
                }
            } else {
                view["history"] = json!("unsafe");
            }
        }
        _ => view["history"] = json!("unsafe"),
    }
    Ok((view, terminal))
}

fn attach_live(view: &mut Value, live: Option<Value>) {
    let Some(mut live) = live else { return };
    // Final rows win during the interval before the next display refresh.
    let entries = view["entries"].as_array();
    if let Some(tools) = live["tools"].as_object_mut() {
        tools.retain(|call, _| {
            !entries.is_some_and(|items| {
                items
                    .iter()
                    .any(|e| e["tool_call_id"] == *call || e["id"] == *call)
            })
        });
    }
    if let Some(id) = live["assistant"]["native_id"].as_str() {
        if entries.is_some_and(|items| items.iter().any(|e| e["id"] == id)) {
            live["assistant"] = Value::Null;
        }
    }
    view["cursor"]["live_seq"] = live["seq"].clone();
    view["live"] = live;
}

fn codex_window(
    paths: &RunPaths,
    manifest: &taskfleet_core::Manifest,
    a: &taskfleet_core::structured::StructuredAttempt,
    binding: &taskfleet_core::conversation::NativeBinding,
    cwd: &str,
    view: &mut Value,
) -> Result<(), CliError> {
    use crate::run::structured_owner::{ensure_private_file, writer_fence};
    use crate::run::transcripts::codex_history::{filename, valid};
    use taskfleet_core::structured::{AttemptChange, AttemptTransition, ATTEMPT_TRANSITION};
    const MAX_EPOCHS: usize = 8;
    let events = taskfleet_core::read_all_events(&paths.events()).map_err(from_core)?;
    let dir = writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
    let mut bounded = events.into_iter().rev().filter(|e| e.seq <= manifest.applied_seq && e.kind == ATTEMPT_TRANSITION && e.node_id.as_ref() == Some(&a.epoch.node_id))
        .filter_map(|e| serde_json::from_value::<AttemptTransition>(e.data).ok())
        .filter(|t| t.epoch.run_id == paths.run_id && t.epoch.state_home_digest == a.epoch.state_home_digest && t.epoch.node_id == a.epoch.node_id
            && matches!(&t.change, AttemptChange::SessionBound { session, .. } if session == &binding.session))
        .map(|t| t.epoch);
    let mut entries = VecDeque::new();
    let mut seen = BTreeSet::new();
    let (mut bytes, mut gap, mut truncated) = (0, false, false);
    let mut found = false;
    for epoch in bounded.by_ref().take(MAX_EPOCHS) {
        let file = (|| {
            let f = writer_fence::open_at(
                &dir,
                &filename(&epoch),
                libc::O_RDONLY | libc::O_NONBLOCK,
                0,
            )
            .ok()?;
            ensure_private_file(&f).ok()?;
            if !valid(f.try_clone().ok()?, &epoch, &binding.session, cwd) {
                return None;
            }
            Some(f)
        })();
        let Some(mut file) = file else {
            view["history"] = json!("unsafe");
            return Ok(());
        };
        found = true;
        let len = file.metadata().map_err(error)?.len();
        let start = len.saturating_sub(MAX_TAIL);
        truncated |= start > 0;
        let mut tail = Vec::new();
        file.seek(SeekFrom::Start(start)).map_err(error)?;
        file.take(MAX_TAIL).read_to_end(&mut tail).map_err(error)?;
        let Some(end) = tail.iter().rposition(|b| *b == b'\n') else {
            gap = true;
            continue;
        };
        gap |= end + 1 != tail.len();
        bytes += start + end as u64 + 1;
        let mut rows = tail[..end].split(|b| *b == b'\n');
        // A sliced first line may be a suffix; the header is already verified.
        rows.next();
        for row in rows.rev() {
            let Ok(value) = serde_json::from_slice::<Value>(row) else {
                gap = true;
                continue;
            };
            match value["kind"].as_str() {
                Some("truncated") => truncated = true,
                Some("end") => (),
                Some("entry") => {
                    let item = &value["entry"];
                    let (Some(id), Some(text), Some(parent), Some(role), Some(timestamp)) = (
                        label(&item["id"]),
                        item["text"].as_str(),
                        label(&item["parent_id"]),
                        item["role"].as_str(),
                        item["timestamp"].as_str(),
                    ) else {
                        gap = true;
                        continue;
                    };
                    if !matches!(role, "user" | "assistant" | "tool") {
                        gap = true;
                        continue;
                    }
                    if seen.insert(id.to_owned()) {
                        if entries.len() == MAX_ENTRIES {
                            truncated = true;
                            continue;
                        }
                        let omitted = text.len() > MAX_TEXT || item["truncated"] == true;
                        truncated |= omitted;
                        entries.push_front(json!({"id":id,"parent_id":parent,"role":role,"timestamp":timestamp,"text":limit(text),"truncated":omitted}));
                    }
                }
                _ => gap = true,
            }
        }
    }
    truncated |= bounded.next().is_some();
    if found {
        view["entries"] = json!(entries);
        view["history"] = json!(if gap {
            "gap"
        } else if truncated {
            "truncated"
        } else {
            "available"
        });
        view["session_id"] = json!(binding.session.session_id);
        view["cursor"]["native_bytes"] = json!(bytes);
    }
    Ok(())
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
