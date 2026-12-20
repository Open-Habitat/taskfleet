//! Bounded normalized display from ACP replay and ordered live updates. IDs
//! are generation-local: ACP has no durable ID for text chunks. Nothing in
//! this cache grants permission or supplies input to the peer.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use taskfleet_core::structured::{AttemptEpoch, StructuredAttempt};
use taskfleet_core::RunPaths;

use super::super::{ensure_private_file, error, writer_fence};
use crate::error::CliError;

const MAX: usize = 512 * 1024;
const ROWS: usize = 64;
const TEXT: usize = 1024;

#[derive(Default)]
pub(super) struct Timeline {
    seq: u64,
    chunk: Option<&'static str>,
    rows: VecDeque<Value>,
    truncated: bool,
    gap: bool,
    last: Option<(u64, Instant)>,
}

fn filename(epoch: &AttemptEpoch) -> String {
    format!("acp-display-{}.json", epoch.generation)
}

impl Timeline {
    #[cfg(test)]
    pub(in super::super) fn test_rows(&self) -> &VecDeque<Value> {
        &self.rows
    }

    pub(super) fn break_chunk(&mut self) {
        self.chunk = None;
    }
    pub(super) fn replayed(&self) -> bool {
        !self.rows.is_empty()
    }
    pub(super) fn gap(&mut self) {
        self.seq += 1;
        self.gap = true;
        self.break_chunk();
    }

    fn insert(&mut self, role: &str, value: Value) {
        if self.rows.len() == ROWS {
            self.rows.pop_front();
            self.truncated = true;
        }
        self.rows
            .push_back(json!({"role":role,"seq":self.seq,"content":value}));
    }

    pub(super) fn chunk(&mut self, role: &'static str, text: &str) {
        self.seq += 1;
        if self.chunk != Some(role) {
            self.chunk = Some(role);
            self.insert(role, json!([{"kind":"text","text":""}]));
        }
        let row = self.rows.back_mut().expect("chunk row exists");
        let value = &mut row["content"][0]["text"];
        let mut combined = value.as_str().unwrap_or_default().to_owned();
        let take = text.floor_char_boundary(TEXT.saturating_sub(combined.len()));
        combined.push_str(&text[..take]);
        *value = json!(combined);
        self.truncated |= take < text.len();
    }

    pub(super) fn tool(&mut self, call: &str, tool: &Value, content: Option<&Value>) {
        self.seq += 1;
        self.break_chunk();
        let existing = self.rows.iter_mut().find(|r| r["tool_call_id"] == call);
        let mut row = existing.as_deref().cloned().unwrap_or_else(
            || json!({"seq":self.seq,"role":"tool","tool_call_id":call,"content":[]}),
        );
        row["tool_name"] = tool["title"].clone();
        row["tool_kind"] = tool["kind"].clone();
        row["tool_status"] = tool["status"].clone();
        if let Some(items) = content
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            let mut text = String::new();
            for item in items {
                if item["type"] != "content" || item["content"]["type"] != "text" {
                    continue;
                }
                if let Some(s) = item["content"]["text"].as_str() {
                    let take = s.floor_char_boundary(TEXT.saturating_sub(text.len()));
                    text.push_str(&s[..take]);
                    self.truncated |= take < s.len();
                }
            }
            row["content"] = json!([{"kind":"text","text":text}]);
        }
        if let Some(existing) = existing {
            *existing = row;
        } else {
            if self.rows.len() == ROWS {
                self.rows.pop_front();
                self.truncated = true;
            }
            self.rows.push_back(row);
        }
    }

    pub(super) fn publish(
        &mut self,
        paths: &RunPaths,
        epoch: &AttemptEpoch,
        session: &str,
        cwd: &str,
    ) -> Result<(), CliError> {
        let now = Instant::now();
        if self.last.is_some_and(|(seq, then)| {
            self.seq == seq || now.duration_since(then) < Duration::from_millis(100)
        }) {
            return Ok(());
        }
        writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
        let entries = self
            .rows
            .iter()
            .cloned()
            .map(|mut row| {
                row["id"] = json!(format!("{}:{}", epoch.generation, row["seq"]));
                row
            })
            .collect::<Vec<_>>();
        let bytes = serde_json::to_vec(&json!({"epoch":epoch,"session_id":session,"cwd":cwd,"seq":self.seq,
            "history":if self.gap { "gap" } else if self.truncated { "truncated" } else { "available" },"entries":entries})).map_err(error)?;
        if bytes.len() > MAX {
            return Err(error("ACP display exceeds its bound"));
        }
        // Private cache; a crash can lose a refresh, but never expose a
        // partial row or open a pre-existing symlink as the destination.
        let mut file = tempfile::NamedTempFile::new_in(&paths.root).map_err(error)?;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(error)?;
        file.write_all(&bytes).map_err(error)?;
        file.persist(paths.root.join(filename(epoch)))
            .map_err(error)?;
        self.last = Some((self.seq, now));
        Ok(())
    }
}

pub(in super::super) fn read(
    paths: &RunPaths,
    a: &StructuredAttempt,
    session: &str,
    cwd: &str,
    view: &mut Value,
) -> Result<(), CliError> {
    let dir = writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
    let name = filename(&a.epoch);
    if paths
        .root
        .join(&name)
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let f = match writer_fence::open_at(&dir, &name, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
        Ok(f) => f,
        Err(_) => {
            view["history"] = json!("unsafe");
            return Ok(());
        }
    };
    let mut bytes = vec![];
    let row = ensure_private_file(&f)
        .ok()
        .and_then(|()| f.take((MAX + 1) as u64).read_to_end(&mut bytes).ok())
        .filter(|&n| n <= MAX)
        .and_then(|_| serde_json::from_slice::<Value>(&bytes).ok());
    let Some(row) = row.filter(|r| {
        r["epoch"] == json!(a.epoch)
            && r["session_id"] == session
            && r["cwd"] == cwd
            && r["seq"].is_u64()
            && matches!(
                r["history"].as_str(),
                Some("available" | "gap" | "truncated")
            )
            && r["entries"].is_array()
    }) else {
        view["history"] = json!("unsafe");
        return Ok(());
    };
    view["session_id"] = json!(session);
    view["history"] = row["history"].clone();
    view["entries"] = row["entries"].clone();
    view["cursor"]["native_bytes"] = json!(bytes.len());
    view["cursor"]["live_seq"] = row["seq"].clone();
    Ok(())
}
