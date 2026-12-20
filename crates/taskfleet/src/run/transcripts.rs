//! Read-only native worker transcript discovery. Build under the run's shared
//! lock alongside manifest/nodes. File availability is only a point-in-time
//! observation: live-source removal follows the durable archive event and is
//! not locked. Neither a path nor availability grants writer/resume authority.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use serde::Serialize;
use taskfleet_core::{EvidenceStatus, Manifest, Node, RunPaths};

pub(super) mod codex_history;

pub(super) const STRUCTURED_PI_FILE: &str = "pi-rpc-session.jsonl";

#[derive(Debug, Serialize)]
pub struct TranscriptPath {
    pub anchor: &'static str,
    pub path: Option<String>,
    pub availability: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct NodeTranscript {
    pub node_id: String,
    pub harness: Option<String>,
    pub attempt: Option<u32>,
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<uuid::Uuid>,
    pub original_cwd: Option<String>,
    pub worktree_path: Option<String>,
    pub support: &'static str,
    pub capture_status: Option<EvidenceStatus>,
    pub live: TranscriptPath,
    pub original: TranscriptPath,
}

fn observe(
    base: &Path,
    path: Option<&str>,
    anchor: &'static str,
    absent: &'static str,
) -> TranscriptPath {
    let mut view = TranscriptPath {
        anchor,
        path: None,
        availability: absent,
        format: None,
    };
    let Some(path) = path else { return view };
    // Never expose a lexically escaping or absolute path as an anchored read hint.
    if path.is_empty()
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        view.availability = "unavailable";
        return view;
    }
    match std::fs::metadata(base.join(path)) {
        Ok(metadata) if metadata.is_file() => {
            view.path = Some(path.to_owned());
            view.availability = "available";
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => view.availability = "missing",
        Ok(_) | Err(_) => view.availability = "unavailable",
    }
    view
}

// Structured readers must use the recorded binding and an anchored original,
// never the adapter's opaque resume handle. Validate the opened fd, not a
// path followed by another open. The consumer must repeat this on its open.
fn observe_structured(
    base: &Path,
    path: Option<&str>,
    anchor: &'static str,
    format: Option<&'static str>,
    validate: impl FnOnce(std::fs::File) -> bool,
) -> TranscriptPath {
    let mut view = TranscriptPath {
        anchor,
        path: None,
        availability: "not-recorded",
        format,
    };
    let Some(path) = path else { return view };
    view.availability = "unavailable";
    let relative = Path::new(path);
    if path.is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return view;
    }
    let abs = base.join(relative);
    let Some((parent, name)) = abs
        .parent()
        .zip(abs.file_name().and_then(|n| n.to_str()))
        .filter(|(_, n)| !n.contains('\0'))
    else {
        return view;
    };
    let private_depth = if anchor == "state-root" { 1 } else { 3 };
    let Ok(dir) = super::writer_fence::open_directory(
        parent,
        private_depth + relative.components().count() - 1,
        false,
    ) else {
        if std::fs::symlink_metadata(&abs).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            view.availability = "missing";
        }
        return view;
    };
    let Ok(file) = super::writer_fence::open_at(&dir, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)
    else {
        if std::fs::symlink_metadata(&abs).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            view.availability = "missing";
        }
        return view;
    };
    let valid_file = file.metadata().is_ok_and(|m| {
        m.is_file()
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o7777 == 0o600
            && m.nlink() == 1
    });
    if valid_file && validate(file) {
        view.path = Some(path.to_owned());
        view.availability = "available";
    }
    view
}

fn valid_pi(file: std::fs::File, session: &str, cwd: &str) -> bool {
    let mut line = Vec::new();
    BufReader::new(file.take(4096))
        .read_until(b'\n', &mut line)
        .is_ok()
        && line.last() == Some(&b'\n')
        && serde_json::from_slice::<serde_json::Value>(&line).is_ok_and(|h| {
            h["type"] == "session" && h["version"] == 3 && h["id"] == session && h["cwd"] == cwd
        })
}

fn structured_pi(root: &Path, paths: &RunPaths, node: &Node) -> Option<NodeTranscript> {
    let a = node.structured_attempt.as_deref()?;
    if a.candidate.harness != "pi"
        || a.candidate.adapter_revision != taskfleet_core::structured::delivery::PI_RPC
    {
        return None;
    }
    let session = a.session.as_ref().map(|s| s.session_id.as_str());
    let evidence = node
        .evidence
        .as_ref()
        .filter(|e| e.attempt == a.epoch.attempt && session == Some(e.session_id.as_str()));
    let cwd = evidence
        .map(|e| e.original_cwd.as_str())
        .or(node.worktree_path.as_deref());
    let live_path = paths.root.strip_prefix(root).ok()?.join(STRUCTURED_PI_FILE);
    let bound = session.zip(cwd);
    Some(NodeTranscript {
        node_id: node.node_id.to_string(),
        harness: Some("pi".into()),
        attempt: Some(a.epoch.attempt),
        session_id: session.map(str::to_owned),
        generation: None,
        original_cwd: bound.map(|(_, cwd)| cwd.to_owned()),
        worktree_path: node.worktree_path.clone(),
        support: "supported",
        capture_status: evidence.map(|e| e.status),
        live: observe_structured(
            root,
            bound.and_then(|_| live_path.to_str()),
            "state-root",
            None,
            |file| valid_pi(file, session.unwrap_or_default(), cwd.unwrap_or_default()),
        ),
        original: observe_structured(
            &paths.root,
            evidence
                .and_then(|e| e.transcript_path.as_deref())
                .filter(|p| Some(*p) != evidence.and_then(|e| e.resume_path.as_deref())),
            "run-root",
            None,
            |file| valid_pi(file, session.unwrap_or_default(), cwd.unwrap_or_default()),
        ),
    })
}

fn structured_codex(paths: &RunPaths, node: &Node) -> Option<NodeTranscript> {
    let a = node.structured_attempt.as_deref()?;
    if a.candidate.harness != "codex"
        || a.candidate.adapter_revision != taskfleet_core::structured::delivery::CODEX_RPC
    {
        return None;
    }
    let bound = a.session.as_ref().zip(node.worktree_path.as_deref());
    let filename = codex_history::filename(&a.epoch);
    Some(NodeTranscript {
        node_id: node.node_id.to_string(),
        harness: Some("codex".into()),
        attempt: Some(a.epoch.attempt),
        session_id: a.session.as_ref().map(|s| s.session_id.clone()),
        generation: Some(a.epoch.generation),
        original_cwd: bound.map(|(_, cwd)| cwd.to_owned()),
        worktree_path: node.worktree_path.clone(),
        support: "supported",
        capture_status: None,
        // Codex exposes one run-root source both during and after the attempt.
        live: observe(&paths.root, None, "state-root", "not-recorded"),
        original: observe_structured(
            &paths.root,
            bound.map(|_| filename.as_str()),
            "run-root",
            Some(codex_history::FORMAT),
            |file| {
                bound.is_some_and(|(session, cwd)| {
                    codex_history::valid(file, &a.epoch, session, cwd)
                })
            },
        ),
    })
}

/// Resolve archive locators without asking a reader to guess the run's store.
pub(crate) fn run_root_locator(paths: &RunPaths) -> Option<String> {
    logical_relative(&paths.root)?.to_str().map(str::to_owned)
}

fn logical_relative(path: &Path) -> Option<&Path> {
    let stores = crate::store::active()?;
    path.strip_prefix(stores.root(crate::store::Owner::Legacy))
        .ok()
}

pub(crate) fn views(
    root: &Path,
    paths: &RunPaths,
    manifest: &Manifest,
    nodes: &[Node],
) -> Vec<NodeTranscript> {
    let mut views: Vec<_> = nodes
        .iter()
        .map(|node| {
            if let Some(view) = (!manifest.transport.is_terminal())
                .then(|| structured_pi(root, paths, node).or_else(|| structured_codex(paths, node)))
                .flatten()
            {
                return view;
            }
            let evidence = node.evidence.as_ref();
            // Evidence is an exact per-node Pi binding; never infer a session from
            // filenames, timestamps, the current profile, or caller-owned Pi state.
            let harness = if evidence.is_some() {
                Some("pi".to_owned())
            } else {
                manifest
                    .agent_selection
                    .as_ref()
                    .map(|s| s.selected.harness.clone())
                    .or_else(|| manifest.harness.clone())
            };
            let support = match harness.as_deref() {
                Some("pi") => "supported",
                Some(_) => "unsupported",
                None => "unknown",
            };
            let absent = if support == "unsupported" {
                "unsupported"
            } else {
                "not-recorded"
            };
            NodeTranscript {
                node_id: node.node_id.to_string(),
                harness,
                attempt: evidence.map(|e| e.attempt),
                session_id: evidence.map(|e| e.session_id.clone()),
                generation: None,
                original_cwd: evidence.map(|e| e.original_cwd.clone()),
                worktree_path: node.worktree_path.clone(),
                support,
                capture_status: evidence.map(|e| e.status),
                live: observe(
                    root,
                    evidence.map(|e| e.live_session_path.as_str()),
                    "state-root",
                    absent,
                ),
                original: observe(
                    &paths.root,
                    evidence.and_then(|e| e.transcript_path.as_deref()),
                    "run-root",
                    absent,
                ),
            }
        })
        .collect();
    // Validate against the physical store (its private-mode boundary), but
    // keep the public `state-root` anchor relative to TASKFLEET_HOME.
    if let Some(prefix) = logical_relative(root) {
        for view in &mut views {
            if let Some(path) = &mut view.live.path {
                prefix
                    .join(&*path)
                    .to_str()
                    .expect("store and recorded path are UTF-8")
                    .clone_into(path);
            }
        }
    }
    views.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    views
}
