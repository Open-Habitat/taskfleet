//! Versioned Codex read source. This pathname names Taskfleet's normalized
//! history, never a native rollout, RPC frame dump or authority to resume.

use std::io::{BufRead, BufReader, Read};

use serde_json::{json, Value};
use taskfleet_core::structured::{AttemptEpoch, AttemptSession};

pub(super) const FORMAT: &str = "codex-conversation-v1";
const MAX_BYTES: u64 = 16 * 1024 * 1024;

pub(in crate::run) fn filename(epoch: &AttemptEpoch) -> String {
    format!(
        "codex-{}-{}-conversation.jsonl",
        epoch.node_id, epoch.attempt
    )
}

fn header(epoch: &AttemptEpoch, session: &AttemptSession, cwd: &str) -> Value {
    json!({"kind":"header","version":1,"run_id":epoch.run_id,"node_id":epoch.node_id,
        "attempt":epoch.attempt,"generation":epoch.generation,"session_id":session.session_id,"cwd":cwd})
}

pub(in crate::run) fn valid(
    file: std::fs::File,
    epoch: &AttemptEpoch,
    session: &AttemptSession,
    cwd: &str,
) -> bool {
    if !file.metadata().is_ok_and(|m| m.len() <= MAX_BYTES) {
        return false;
    }
    let mut line = Vec::new();
    BufReader::new(file.take(8192))
        .read_until(b'\n', &mut line)
        .is_ok()
        && line.last() == Some(&b'\n')
        && serde_json::from_slice::<Value>(&line).is_ok_and(|v| v == header(epoch, session, cwd))
}

#[cfg(target_os = "linux")]
pub(in crate::run) use writer::{Entry, History};

#[cfg(target_os = "linux")]
mod writer {
    use std::collections::BTreeSet;
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    use super::{filename, header, AttemptEpoch, AttemptSession, Value, MAX_BYTES};
    use crate::error::CliError;
    use crate::run::writer_fence;
    use jiff::Timestamp;
    use serde::Serialize;
    use serde_json::json;
    use taskfleet_core::{LockedRun, RunPaths};

    const TEXT_BYTES: usize = 16 * 1024;
    const MAX_ENTRIES: usize = 32_768;
    const FOOTER: u64 = 128;

    fn error() -> CliError {
        CliError::system(
            "codex_history_unavailable",
            "could not write the private Codex conversation",
        )
    }

    #[derive(Serialize)]
    pub(in crate::run) struct Entry {
        id: String,
        parent_id: String,
        timestamp: Timestamp,
        role: &'static str,
        text: String,
        truncated: bool,
    }

    impl Entry {
        pub(in crate::run) fn from_item(
            turn: &str,
            id: &str,
            item: &Value,
            time: Option<i64>,
            tool: Option<&str>,
        ) -> Option<Self> {
            let mut truncated = false;
            let mut text = String::new();
            let mut push = |value: &str| {
                let size = TEXT_BYTES - text.len();
                let keep = value.floor_char_boundary(size);
                text.push_str(&value[..keep]);
                truncated |= keep < value.len();
            };
            let role = if let Some(tool) = tool {
                push(tool);
                if let Some(status @ ("completed" | "failed" | "declined" | "interrupted")) =
                    item["status"].as_str()
                {
                    push(": ");
                    push(status);
                }
                "tool"
            } else {
                match item["type"].as_str()? {
                    "userMessage" => {
                        for part in item["content"].as_array()? {
                            if part["type"] == "text" {
                                push(part["text"].as_str()?);
                            } else {
                                push("[non-text input]");
                            }
                        }
                        "user"
                    }
                    "agentMessage" => {
                        push(item["text"].as_str()?);
                        "assistant"
                    }
                    _ => return None,
                }
            };
            Some(Self {
                id: id.into(),
                parent_id: turn.into(),
                timestamp: time
                    .and_then(|ms| Timestamp::from_millisecond(ms).ok())
                    .unwrap_or_else(Timestamp::now),
                role,
                text,
                truncated,
            })
        }
    }

    pub(in crate::run) struct History {
        file: File,
        epoch: AttemptEpoch,
        session: AttemptSession,
        bytes: u64,
        entries: BTreeSet<String>,
        closed: bool,
        limit: u64,
    }

    impl History {
        pub(in crate::run) fn create(
            paths: &RunPaths,
            w: &LockedRun<'_>,
            epoch: &AttemptEpoch,
            session: &AttemptSession,
            cwd: &str,
        ) -> Result<Self, CliError> {
            let node = authorize(paths, w, epoch)?;
            let m = taskfleet_core::read_manifest(paths).map_err(|_| error())?;
            if let Some(chat) = m.conversation.as_deref() {
                if chat.workspace.cwd().to_str() != Some(cwd)
                    || chat.workspace.verify().is_err()
                    || chat.binding.as_ref().is_some_and(|b| b.session != *session)
                {
                    return Err(error());
                }
            } else if node.worktree_path.as_deref() != Some(cwd) {
                return Err(error());
            }
            let dir = writer_fence::open_directory(&paths.root, 3, false).map_err(|_| error())?;
            // Never reopen an old attempt's file for writing, even if its
            // private header appears valid. A replacement needs a new epoch.
            let file = writer_fence::open_at(
                &dir,
                &filename(epoch),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NONBLOCK,
                0o600,
            )
            .map_err(|_| error())?;
            if !file.metadata().is_ok_and(|m| {
                m.is_file()
                    && m.uid() == unsafe { libc::geteuid() }
                    && m.mode() & 0o7777 == 0o600
                    && m.nlink() == 1
            }) {
                return Err(error());
            }
            let mut history = Self {
                file,
                epoch: epoch.clone(),
                session: session.clone(),
                bytes: 0,
                entries: BTreeSet::new(),
                closed: false,
                limit: MAX_BYTES,
            };
            history.line(&header(epoch, session, cwd))?;
            dir.sync_all().map_err(|_| error())?;
            Ok(history)
        }

        pub(in crate::run) fn entry(
            &mut self,
            paths: &RunPaths,
            w: &LockedRun<'_>,
            entry: Entry,
        ) -> Result<(), CliError> {
            let node = authorize(paths, w, &self.epoch)?;
            if node
                .structured_attempt
                .as_deref()
                .and_then(|a| a.session.as_ref())
                != Some(&self.session)
            {
                return Err(error());
            }
            if self.closed || self.entries.contains(&entry.id) {
                return Ok(());
            }
            let line = json!({"kind":"entry","entry":entry});
            let bytes = serde_json::to_vec(&line).map_err(|_| error())?;
            if self.bytes + bytes.len() as u64 + 1 > self.limit - FOOTER
                || self.entries.len() >= MAX_ENTRIES
            {
                self.line(&json!({"kind":"truncated"}))?;
                self.closed = true;
                return Ok(());
            }
            self.write(bytes)?;
            self.entries.insert(entry.id);
            Ok(())
        }

        pub(in crate::run) fn close(
            &mut self,
            paths: &RunPaths,
            w: &LockedRun<'_>,
            gap: bool,
        ) -> Result<(), CliError> {
            authorize(paths, w, &self.epoch)?;
            if !self.closed {
                self.line(&json!({"kind":if gap {"gap"} else {"end"}}))?;
                self.closed = true;
            }
            Ok(())
        }

        fn line(&mut self, value: &Value) -> Result<(), CliError> {
            self.write(serde_json::to_vec(value).map_err(|_| error())?)
        }

        fn write(&mut self, mut bytes: Vec<u8>) -> Result<(), CliError> {
            bytes.push(b'\n');
            if self
                .file
                .write_all(&bytes)
                .and_then(|()| self.file.sync_data())
                .is_err()
            {
                // The failed write may have left a partial line. Appending a
                // footer there would hide it inside a malformed record.
                self.closed = true;
                return Err(error());
            }
            self.bytes += bytes.len() as u64;
            Ok(())
        }
    }

    fn authorize(
        paths: &RunPaths,
        _w: &LockedRun<'_>,
        epoch: &AttemptEpoch,
    ) -> Result<taskfleet_core::Node, CliError> {
        if paths.run_id != epoch.run_id {
            return Err(error());
        }
        let node = taskfleet_core::read_node(paths, &epoch.node_id).map_err(|_| error())?;
        if node.worker_exit.is_some()
            || !node.structured_attempt.as_deref().is_some_and(|a| {
                a.epoch == *epoch
                    && !a.contained
                    && a.claim.is_some()
                    && a.candidate.adapter_revision
                        == taskfleet_core::structured::delivery::CODEX_RPC
            })
        {
            return Err(error());
        }
        Ok(node)
    }
}
