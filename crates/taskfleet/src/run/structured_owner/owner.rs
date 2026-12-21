//! Sole byte-stream owner. The held-exec shim is the same process that will
//! become the fixture; it cannot enter the checkout on EOF. No run lock spans
//! a pipe, socket, manager, or process operation.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use super::conversation;
use serde_json::json;
use taskfleet_core::conversation::{Change as ChatChange, Phase as Chat};
use taskfleet_core::structured::delivery::{Dialog, Fact as Delivery, Phase, Target};
use taskfleet_core::structured::{
    AttemptChange, AttemptClaim, AttemptEpoch, AttemptSession, FixtureActivity, OwnerObservation,
    StructuredAttempt, StructuredExit,
};
use taskfleet_core::RunPaths;
use uuid::Uuid;

use super::{
    acp, append, claude, codex, digest, duplex, error, locked, manager, outbox, pi, request,
    transition, uid, writer_fence, Dispatch, Fact,
};
use crate::error::CliError;
use crate::run::transcripts::codex_history::History;

#[cfg(test)]
#[path = "claude_tests.rs"]
mod claude_tests;
#[cfg(test)]
#[path = "codex_tests.rs"]
mod codex_tests;
#[cfg(test)]
#[path = "delivery_tests.rs"]
mod delivery_tests;
#[cfg(test)]
#[path = "pi_tests.rs"]
mod pi_tests;
#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;

const EXEC: u8 = b'X';
const TICK: Duration = Duration::from_millis(20);
const HANDSHAKE: Duration = Duration::from_millis(300);
const HELLO_SIZE: usize = 40;

fn attempt_lock(dir: &Path, private: usize, name: &str) -> Result<File, CliError> {
    let fd = writer_fence::open_directory(dir, private, false).map_err(error)?;
    let file = writer_fence::open_at(
        &fd,
        name,
        libc::O_RDWR | libc::O_CREAT | libc::O_NONBLOCK,
        0o600,
    )?;
    super::ensure_private_file(&file)?;
    fs4::FileExt::try_lock(&file).map_err(error)?;
    Ok(file)
}

fn socket_path(generation: Uuid) -> Result<PathBuf, CliError> {
    let dir = crate::linux_lifetime::private_dir()?;
    writer_fence::open_directory(&dir, 2, false).map_err(error)?;
    let path = dir.join(format!("a-{}.sock", generation.simple()));
    if path.as_os_str().as_bytes().len() >= 108 {
        return Err(error(
            "structured socket path exceeds Linux Unix socket limit",
        ));
    }
    Ok(path)
}

struct Listener {
    socket: UnixListener,
    path: PathBuf,
}

impl Listener {
    fn bind(generation: Uuid) -> Result<Self, CliError> {
        let path = socket_path(generation)?;
        let socket = UnixListener::bind(&path).map_err(error)?;
        let own = Self { socket, path };
        std::fs::set_permissions(&own.path, std::fs::Permissions::from_mode(0o600))
            .map_err(error)?;
        own.socket.set_nonblocking(true).map_err(error)?;
        Ok(own)
    }

    fn answer(&self, a: &StructuredAttempt) -> Result<(), CliError> {
        let claim = a
            .claim
            .as_ref()
            .ok_or_else(|| error("owner claim disappeared"))?;
        // Bound each pass even if the socket is busy. This Endpoint is an
        // attestation only: it accepts no request payload and grants no input.
        for _ in 0..4 {
            match self.socket.accept() {
                Ok((mut peer, _)) => {
                    peer.set_nonblocking(true).map_err(error)?;
                    if credentials(&peer).is_ok_and(|(_, peer_uid)| peer_uid == uid()) {
                        let mut bytes = [0; HELLO_SIZE];
                        bytes[..16].copy_from_slice(a.epoch.generation.as_bytes());
                        bytes[16..32].copy_from_slice(claim.invocation_id.as_bytes());
                        bytes[32..].copy_from_slice(&a.owner_seq.to_be_bytes());
                        let _ = peer.write_all(&bytes);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(error(e)),
            }
        }
        Ok(())
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn credentials(stream: &UnixStream) -> io::Result<(u32, u32)> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = libc::socklen_t::try_from(std::mem::size_of_val(&cred)).unwrap();
    // SAFETY: the kernel fills an aligned ucred of the given length.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let pid = u32::try_from(cred.pid).map_err(io::Error::other)?;
    Ok((pid, cred.uid))
}

fn nonblocking_connect(path: &Path) -> io::Result<UnixStream> {
    // SAFETY: zero is valid for Linux sockaddr_un and socket returns an owned fd.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    addr.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).unwrap();
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::other("invalid socket path"));
    }
    for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = libc::c_char::from_ne_bytes([*src]);
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    // Linux local stream connect fails with EAGAIN for a full queue instead of
    // blocking this supervisor behind a wedged owner.
    let rc = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const addr).cast(),
            libc::socklen_t::try_from(len).unwrap(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixStream::from(fd))
}

pub(super) fn reconnect(a: &StructuredAttempt) -> Result<u64, CliError> {
    let claim = a.claim.as_ref().ok_or_else(|| error("unclaimed attempt"))?;
    read_hello(
        &socket_path(a.epoch.generation)?,
        a.epoch.generation,
        claim,
        a.owner_seq,
    )
}

fn read_hello(
    path: &Path,
    generation: Uuid,
    claim: &AttemptClaim,
    floor: u64,
) -> Result<u64, CliError> {
    let metadata = std::fs::symlink_metadata(path).map_err(error)?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != uid()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(error("unsafe attempt socket"));
    }
    let mut socket = nonblocking_connect(path).map_err(error)?;
    if credentials(&socket).map_err(error)? != (claim.owner.pid, claim.uid)
        || claim.uid != uid()
        || manager::boot_id()? != claim.boot_id
        || manager::birth(claim.owner.pid)? != claim.owner
    {
        return Err(error("foreign socket peer"));
    }
    let end = Instant::now() + HANDSHAKE;
    let mut buf = [0; HELLO_SIZE];
    let mut offset = 0;
    while offset < buf.len() {
        if Instant::now() >= end {
            return Err(error("attempt reconnect handshake timed out"));
        }
        match socket.read(&mut buf[offset..]) {
            Ok(0) => return Err(error("truncated attempt handshake")),
            Ok(n) => offset += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(TICK),
            Err(e) => return Err(error(e)),
        }
    }
    let seq = u64::from_be_bytes(buf[32..].try_into().unwrap());
    if &buf[..16] != generation.as_bytes()
        || &buf[16..32] != claim.invocation_id.as_bytes()
        || seq < floor
    {
        return Err(error("attempt handshake does not match the durable cursor"));
    }
    Ok(seq)
}

fn current(s: &super::State, epoch: &AttemptEpoch, claim: &AttemptClaim) -> Result<(), CliError> {
    let a = s.attempt()?;
    if &a.epoch != epoch || a.claim.as_ref() != Some(claim) || a.contained {
        return Err(error("owner no longer has the current claim"));
    }
    Ok(())
}

fn observe(a: &StructuredAttempt) -> Result<OwnerObservation, CliError> {
    Ok(OwnerObservation {
        invocation_id: a
            .claim
            .as_ref()
            .ok_or_else(|| error("unclaimed attempt"))?
            .invocation_id,
        seq: a
            .owner_seq
            .checked_add(1)
            .ok_or_else(|| error("owner observation sequence exhausted"))?,
    })
}

pub(super) fn run(paths: &RunPaths, generation: Uuid) -> Result<(), CliError> {
    let _writer = attempt_lock(&paths.root, 3, "structured-n-0001.lock")?;
    let (epoch, checkout, pi_candidate, is_codex, is_claude) = locked(paths, |_, _, s| {
        let a = s.attempt()?;
        if a.epoch.generation != generation || a.claim.is_some() || a.contained {
            return Err(error("generation cannot be claimed"));
        }
        Ok((
            a.epoch.clone(),
            s.cwd()
                .map(str::to_owned)
                .ok_or_else(|| error("no prepared workspace"))?,
            (pi::qualified(&a.candidate) || pi::native(&a.candidate)).then(|| a.candidate.clone()),
            codex::qualified(&a.candidate) || codex::conversation(&a.candidate),
            claude::qualified(&a.candidate),
        ))
    })?;
    let unit = manager::unit(&epoch);
    let (claim, cgroup) = manager::claim(&unit)?;
    locked(paths, |paths, w, s| {
        let a = s.attempt()?;
        if a.epoch != epoch || a.unit.as_ref() != Some(&unit) || a.contained || a.claim.is_some() {
            return Err(error("launch intent changed before owner claim"));
        }
        // Even when cancelled, claim+scope let the supervisor prove this unit
        // is gone. The child/release gates below still refuse cancellation.
        transition(
            paths,
            w,
            &epoch,
            AttemptChange::Claimed {
                unit,
                claim: claim.clone(),
            },
        )?;
        let mut s = s;
        s.node.structured_attempt.as_deref_mut().unwrap().claim = Some(claim.clone());
        s.control(paths, w, Fact::Scope { cgroup })?;
        if s.cancelled || s.chat_closing() {
            return Err(error("cancelled before child creation"));
        }
        if s.chat().is_some() {
            conversation::policy(&s.manifest, &s.attempt()?.candidate)?;
        }
        Ok(())
    })?;
    let listener = Listener::bind(generation)?;
    let home = crate::home::root_dir()?;
    let session_dir = crate::linux_lifetime::private_dir()?;
    let session_identity = if pi_candidate.is_some() {
        pi::session_path(paths)
    } else if is_codex {
        // A per-run lease; the durable conversation binding independently
        // claims the exact native thread, not all threads in a profile.
        paths.root.clone()
    } else {
        PathBuf::from(&checkout)
    };
    let session_key = format!("session-{}.lock", super::home_digest(&session_identity));
    let _session = attempt_lock(&session_dir, 2, &session_key)?;
    let pi_session = pi_candidate
        .map(|candidate| {
            Ok((
                if epoch.attempt > 0
                    && (pi::conversation(&candidate)
                        || (pi::released(&candidate)
                            && super::check_transport(paths)?.resident.is_some()))
                {
                    pi::verify_session(paths, &checkout)?
                } else {
                    pi::prepare(paths, &checkout)?
                },
                candidate.model.clone(),
                pi::native(&candidate),
            ))
        })
        .transpose()?;
    if is_codex && super::check_transport(paths)?.conversation.is_none() {
        codex::prepare(paths)?;
    }
    let child = crate::self_exec::command()
        .map_err(error)?
        .args([
            "attempt",
            "held-exec",
            paths.run_id.as_str(),
            &generation.to_string(),
        ])
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(error)?;
    let mut child = HeldChild(child);
    let birth = manager::birth(child.0.id())?;
    locked(paths, |paths, w, s| {
        current(&s, &epoch, &claim)?;
        transition(
            paths,
            w,
            &epoch,
            AttemptChange::ChildRegistered {
                observation: observe(s.attempt()?)?,
                child: birth,
            },
        )
    })?;
    let mut pipes = Pipes::take(&mut child.0);
    pipes.pi_session = pi_session;
    pipes.codex = is_codex;
    pipes.claude = is_claude;
    let exit = if let Ok(exit) =
        pipes.operate(paths, &listener, &epoch, &claim, &checkout, &mut child.0)
    {
        Some(exit)
    } else {
        // No frame text or stderr is emitted by the owner. The durable
        // transport-loss fact is distinct from a reaped child's status.
        let cancelled = locked(paths, |paths, w, s| {
            current(&s, &epoch, &claim)?;
            let finishing = s.finishing();
            if !s.lost && !s.cancelled && !s.auth_required && !finishing && !s.chat_closing() {
                s.control(paths, w, Fact::TransportLost)?;
            }
            Ok(s.cancelled || finishing || s.chat_closing())
        })
        .unwrap_or(false);
        if cancelled {
            pipes.drain_cancelled(&mut child.0).or_else(|| child.stop())
        } else {
            child.stop()
        }
    };
    if let Some(exit) = exit {
        locked(paths, |paths, w, s| {
            current(&s, &epoch, &claim)?;
            let structured_exit = StructuredExit {
                epoch: epoch.clone(),
                observation: observe(s.attempt()?)?,
            };
            let mut data = json!({"attempt": epoch.attempt, "structured_exit": structured_exit});
            if let Some(signal) = exit.signal() {
                data["signal"] = json!(signal);
            } else {
                data["exit_code"] = json!(exit.code().unwrap_or(-1));
            }
            append(paths, w, "worker.exited", data)
        })?;
    }
    let _ = super::maintain_outbox(paths);
    // Close all pipes and exit the main service. Any descendants, including
    // those holding inherited pipe ends, are the manager's containment job.
    Ok(())
}

#[derive(Default)]
struct ChatProgress {
    idle: Option<(u64, Instant)>,
    stop: Option<(u64, Instant)>,
    stop_sent: bool,
}

impl ChatProgress {
    // Returns true when conversation control consumed this dispatch pass.
    fn advance_pi(
        &mut self,
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        pi: &mut pi::Adapter,
        writer: &mut duplex::Writer,
    ) -> Result<bool, CliError> {
        let c = s.chat().expect("conversation caller");
        let epoch = &s.attempt()?.epoch;
        let dialog = s
            .ledger
            .dialogs
            .values()
            .find(|d| d.epoch == *epoch && s.ledger.active_dialog(d));
        match &c.phase {
            Chat::Stopping { .. } => {
                self.idle = None;
                if self.stop.is_none_or(|(rev, _)| rev != c.revision) {
                    self.stop = Some((c.revision, Instant::now()));
                    self.stop_sent = false;
                }
                if self
                    .stop
                    .is_some_and(|(_, since)| since.elapsed() >= Duration::from_secs(8))
                {
                    return Err(error(
                        "Pi stop did not drain; preserving the conversation for recovery",
                    ));
                }
                if writer.writing() {
                    return Ok(true);
                }
                if !self.stop_sent && pi.can_abort() && !pi.is_settled(dialog.is_some()) {
                    pi.interrupt(writer)?;
                    self.stop_sent = true;
                } else if let Some(d) = dialog {
                    // A neutral cancellation is never a user approval, and
                    // first closes the authority for any queued reply.
                    if let Some(id) = d
                        .reply
                        .filter(|id| s.ledger.receipts[id].phase == Phase::Unsent)
                    {
                        s.delivery(paths, w, Delivery::Withdraw { id })?;
                    }
                    s.delivery(paths, w, Delivery::DismissDialog { id: d.dialog.id })?;
                    let bytes = pi::frame(
                        &json!({"type":"extension_ui_response","id":d.dialog.native,"cancelled":true}),
                    )?;
                    writer.install_frame(
                        Uuid::nil(),
                        d.dialog.native,
                        bytes,
                        Instant::now(),
                        false,
                    );
                } else if pi.is_settled(false) {
                    conversation::state_change(
                        paths,
                        w,
                        s,
                        ChatChange::Finished {
                            outcome: pi.outcome(),
                        },
                    )?;
                }
                Ok(true)
            }
            Chat::Busy { dialog: None, .. }
                if pi.is_settled(dialog.is_some())
                    && !conversation::outstanding(s, Phase::Sending) =>
            {
                self.idle = None;
                conversation::state_change(
                    paths,
                    w,
                    s,
                    ChatChange::Finished {
                        outcome: pi.outcome(),
                    },
                )?;
                Ok(true)
            }
            _ => self.park(paths, w, s, writer),
        }
    }

    fn advance_codex(
        &mut self,
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        codex: &mut codex::Adapter,
        writer: &mut duplex::Writer,
    ) -> Result<bool, CliError> {
        let c = s.chat().expect("conversation caller");
        let stopping = matches!(c.phase, Chat::Stopping { .. });
        if matches!(
            c.phase,
            Chat::Busy { dialog: None, .. } | Chat::Stopping { .. }
        ) && !writer.writing()
            && !conversation::outstanding(s, Phase::Sending)
        {
            if let Some(outcome) = codex.outcome() {
                self.stop = None;
                self.stop_sent = false;
                self.idle = None;
                conversation::state_change(paths, w, s, ChatChange::Finished { outcome })?;
                return Ok(true);
            }
        }
        if stopping {
            let (_, since) = self
                .stop
                .get_or_insert_with(|| (c.revision, Instant::now()));
            if since.elapsed() >= Duration::from_secs(8) {
                return Err(error(
                    "Codex stop did not drain; preserving the conversation for recovery",
                ));
            }
            // Wait for the observed turn ID even if Stop arrived before its
            // start receipt. Do not splice a frame into an existing write.
            if !self.stop_sent && !writer.writing() {
                let id = Uuid::new_v4();
                if let Some(frame) = codex.interrupt(id)? {
                    writer.install(id, id, frame, Instant::now());
                    self.stop_sent = true;
                }
            }
            return Ok(true);
        }
        self.stop = None;
        self.stop_sent = false;
        if codex.can_park() {
            self.park(paths, w, s, writer)
        } else {
            self.idle = None;
            Ok(false)
        }
    }

    fn advance_acp(
        &mut self,
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        adapter: &mut acp::Adapter,
        writer: &mut duplex::Writer,
    ) -> Result<bool, CliError> {
        let c = s
            .chat()
            .ok_or_else(|| error("ACP requires conversation authority"))?;
        let stopping = matches!(c.phase, Chat::Stopping { .. });
        if stopping {
            let (_, since) = self
                .stop
                .get_or_insert_with(|| (c.revision, Instant::now()));
            if since.elapsed() >= Duration::from_secs(8) {
                return Err(error(
                    "ACP Stop did not drain; preserving uncertain delivery",
                ));
            }
            if !writer.writing() {
                if let Some(frame) = adapter.take_cancelled() {
                    writer.install_frame(Uuid::nil(), Uuid::nil(), frame, Instant::now(), false);
                    return Ok(true);
                }
            }
        }
        if matches!(
            c.phase,
            Chat::Busy { dialog: None, .. } | Chat::Stopping { .. }
        ) && !writer.writing()
            && !conversation::outstanding(s, Phase::Sending)
        {
            if let Some(outcome) = adapter.outcome() {
                self.stop = None;
                self.stop_sent = false;
                self.idle = None;
                conversation::state_change(paths, w, s, ChatChange::Finished { outcome })?;
                return Ok(true);
            }
        }
        if stopping {
            if !self.stop_sent && !writer.writing() {
                if let Some(d) = s.ledger.dialogs.values().find(|d| {
                    d.epoch == s.attempt().expect("ACP attempt").epoch && s.ledger.active_dialog(d)
                }) {
                    if let Some(id) = d
                        .reply
                        .filter(|id| s.ledger.receipts[id].phase == Phase::Unsent)
                    {
                        s.delivery(paths, w, Delivery::Withdraw { id })?;
                    }
                    s.delivery(paths, w, Delivery::DismissDialog { id: d.dialog.id })?;
                }
                writer.install_frame(
                    Uuid::nil(),
                    Uuid::nil(),
                    adapter.interrupt()?,
                    Instant::now(),
                    false,
                );
                self.stop_sent = true;
            }
            return Ok(true);
        }
        if adapter.can_park() {
            self.park(paths, w, s, writer)
        } else {
            self.idle = None;
            Ok(false)
        }
    }

    fn park(
        &mut self,
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        writer: &duplex::Writer,
    ) -> Result<bool, CliError> {
        let c = s.chat().expect("conversation caller");
        match &c.phase {
            Chat::Idle
                if s.can_deliver()
                    && !writer.writing()
                    && !conversation::outstanding(s, Phase::Unsent)
                    && !conversation::outstanding(s, Phase::Sending) =>
            {
                let (rev, since) = self
                    .idle
                    .get_or_insert_with(|| (c.revision, Instant::now()));
                if *rev != c.revision {
                    (*rev, *since) = (c.revision, Instant::now());
                }
                if conversation::policy(&s.manifest, &s.attempt()?.candidate)
                    .is_ok_and(|interval| since.elapsed() >= interval)
                {
                    conversation::state_change(paths, w, s, ChatChange::ParkRequested)?;
                    return Ok(true);
                }
                Ok(false)
            }
            _ => {
                self.idle = None;
                Ok(false)
            }
        }
    }
}

struct HeldChild(Child);

impl HeldChild {
    fn stop(&mut self) -> Option<ExitStatus> {
        let _ = self.0.kill();
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            if let Ok(Some(exit)) = self.0.try_wait() {
                return Some(exit);
            }
            std::thread::sleep(TICK);
        }
        None
    }
}

impl Drop for HeldChild {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|s| s.is_none()) {
            let _ = self.stop();
        }
    }
}

pub(super) fn held_exec(paths: &RunPaths, generation: Uuid) -> Result<(), CliError> {
    let mut gate = [0];
    // Read exactly one byte without std::io::Stdin's read-ahead. Subsequent
    // bytes are the harness's stdin after exec, not the shim's buffer.
    let count = unsafe { libc::read(libc::STDIN_FILENO, gate.as_mut_ptr().cast(), 1) };
    if count != 1 || gate[0] != EXEC {
        return Err(error("held child did not receive an exec release"));
    }
    let mine = manager::birth(std::process::id())?;
    let (candidate, checkout, attempt, chat) = locked(paths, |_, _, s| {
        let a = s.attempt()?;
        if s.cancelled
            || s.chat_closing()
            || a.contained
            || a.epoch.generation != generation
            || a.child.as_ref() != Some(&mine)
        {
            return Err(error("held child has no current birth registration"));
        }
        if s.chat().is_some() {
            conversation::policy(&s.manifest, &a.candidate)?;
        }
        Ok((
            a.candidate.clone(),
            s.cwd()
                .map(str::to_owned)
                .ok_or_else(|| error("no prepared workspace"))?,
            a.epoch.attempt,
            s.chat().cloned(),
        ))
    })?;
    // A resumed resident is still the original registered checkout. Verify
    // against its preparation, not the current attempt's generation.
    let prepared = if pi::released(&candidate) { 0 } else { attempt };
    if let Some(chat) = &chat {
        chat.workspace.verify().map_err(super::from_core)?;
    } else {
        super::direct::verify_structured(
            &paths.root,
            paths.run_id.as_str(),
            prepared,
            &checkout,
            attempt == 0 || !pi::released(&candidate),
        )?;
    }
    let path = Path::new(&candidate.executable);
    let verify_executable = || {
        if path.canonicalize().map_err(error)? != path
            || digest(&mut File::open(path).map_err(error)?)? != candidate.executable_digest
        {
            return Err(error("fixture executable differs from its recorded pin"));
        }
        Ok(())
    };
    // A reviewed Pi launch uses the stronger pin check below, with the
    // same field-level refusal as create and resume.
    if !pi::expected(&candidate) {
        verify_executable()?;
    }
    let mut cmd = Command::new(path);
    cmd.env_clear().env("PATH", "/usr/bin:/bin");
    if chat.is_none() {
        cmd.current_dir(&checkout);
    }
    if pi::qualified(&candidate) || pi::native(&candidate) {
        // This is the single-threaded held-exec shim, not the owner process.
        unsafe { libc::umask(0o077) };
        let expected = pi::verify_session(paths, &checkout)?;
        cmd.env("HOME", &paths.root);
        if pi::native(&candidate) {
            // The standalone release bytes are the identity; that build's
            // embedded --version can report 0.0.0.
            pi::verify_release(&candidate)?;
        } else {
            let mut probe = Command::new(path);
            probe
                .current_dir(&paths.root)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &paths.root)
                .arg("--version");
            pi::check_version(probe)?;
            verify_executable()?;
        }
        if pi::released(&candidate) {
            let root = super::outbox::root(paths);
            let bin = crate::run::spawn::bound_cli_dir(
                root,
                &crate::self_exec::executable().map_err(error)?,
            )?;
            let path =
                std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                    .map_err(error)?;
            cmd.env("PATH", path)
                .env("TASKFLEET_HOME", crate::home::logical_root()?)
                .env(
                    "TASKFLEET_STRUCTURED_WORKER",
                    format!("{}:{generation}", paths.run_id),
                );
        }
        pi::configure(&mut cmd, paths, &expected, &candidate);
        pi::configure_extension_identity(&mut cmd, &candidate, &expected, generation);
    } else if codex::qualified(&candidate) || codex::conversation(&candidate) {
        unsafe { libc::umask(0o077) };
        let native_home = if codex::conversation(&candidate) {
            codex::verify_conversation(&candidate)?;
            codex::native_home(&candidate)?.to_owned()
        } else {
            let home = codex::home(paths);
            super::writer_fence::open_directory(&home, 4, false).map_err(error)?;
            home
        };
        let mut probe = Command::new(path);
        probe
            .current_dir(&paths.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &native_home)
            .env("CODEX_HOME", &native_home)
            .arg("--version");
        codex::check_version(probe)?;
        verify_executable()?;
        codex::configure(&mut cmd, &native_home);
    } else if acp::recorded(&candidate) {
        unsafe { libc::umask(0o077) };
        acp::verify_release(&candidate)?;
        let chat = chat
            .as_ref()
            .ok_or_else(|| error("ACP cannot launch for a worker"))?;
        acp_session(paths, &candidate, chat, attempt)?;
        acp::configure(&mut cmd, acp::native_home(&candidate)?);
        cmd.arg("acp");
    } else if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }
    if let Some(chat) = &chat {
        conversation::checked_cwd(chat)?;
    }
    Err(error(cmd.exec()))
}

fn acp_session<'a>(
    paths: &RunPaths,
    candidate: &'a taskfleet_core::structured::AttemptCandidate,
    chat: &'a taskfleet_core::conversation::Conversation,
    attempt: u32,
) -> Result<Option<&'a str>, CliError> {
    let imported = acp::import_session(candidate);
    let session = if let Some(binding) = &chat.binding {
        let session = binding.session.session_id.as_str();
        if imported.is_some_and(|id| id != session) || *binding != acp::binding(candidate, session)?
        {
            return Err(error("ACP binding changed"));
        }
        Some(session)
    } else if attempt == 0 {
        imported
    } else {
        return Err(error("ACP resume has no native binding"));
    };
    if let Some(session) = session {
        let binding = acp::binding(candidate, session)?;
        taskfleet_core::conversation::verify_binding(paths, &binding).map_err(super::from_core)?;
    }
    Ok(session)
}

fn nonblock<T: AsRawFd>(fd: &T) -> Result<(), CliError> {
    // SAFETY: F_GETFL/F_SETFL apply only to this owned endpoint.
    let raw = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(error(io::Error::last_os_error()));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drain {
    Progress,
    Idle,
    Eof,
}

struct Pipes {
    input: ChildStdin,
    output: ChildStdout,
    stderr: ChildStderr,
    frame: duplex::Frames,
    stderr_tail: duplex::StderrTail,
    pi_session: Option<(AttemptSession, String, bool)>,
    codex: bool,
    claude: bool,
}

enum Native {
    Pi(Box<pi::Adapter>),
    Codex(Box<codex::Adapter>),
    Claude(claude::Adapter),
    Acp(Box<acp::Adapter>),
}

impl Native {
    fn can_encode(&self, target: Target) -> bool {
        match self {
            Self::Pi(p) => p.can_encode(target),
            Self::Codex(c) => c.can_encode(target),
            Self::Claude(c) => c.can_encode(target),
            Self::Acp(a) => a.can_encode(target),
        }
    }
}

impl Pipes {
    fn take(child: &mut Child) -> Self {
        Self {
            input: child.stdin.take().unwrap(),
            output: child.stdout.take().unwrap(),
            stderr: child.stderr.take().unwrap(),
            frame: duplex::Frames::default(),
            stderr_tail: duplex::StderrTail::default(),
            pi_session: None,
            codex: false,
            claude: false,
        }
    }

    fn operate(
        &mut self,
        paths: &RunPaths,
        listener: &Listener,
        epoch: &AttemptEpoch,
        claim: &AttemptClaim,
        checkout: &str,
        child: &mut Child,
    ) -> Result<ExitStatus, CliError> {
        nonblock(&self.input)?;
        nonblock(&self.output)?;
        nonblock(&self.stderr)?;
        let snapshot = || {
            locked(paths, |_, _, s| {
                current(&s, epoch, claim)?;
                Ok(s)
            })
        };
        let before_exec = snapshot()?;
        if before_exec.cancelled || before_exec.chat_closing() {
            return Err(error("cancelled before exec"));
        }
        let a = before_exec.attempt()?;
        let acp = if acp::recorded(&a.candidate) {
            let chat = before_exec
                .chat()
                .ok_or_else(|| error("ACP cannot launch for a worker"))?;
            Some(acp_session(paths, &a.candidate, chat, a.epoch.attempt)?)
        } else {
            None
        };
        self.input.write_all(&[EXEC]).map_err(error)?;
        // ACP readiness includes bounded native history replay, not just
        // a handshake. Loss during startup still never launches a replacement.
        let startup = Instant::now() + Duration::from_secs(if acp.is_some() { 30 } else { 8 });
        let mut closing_since = None;
        let mut last_progress = Instant::now();
        let mut writer = duplex::Writer::default();
        let mut native = if let Some((session, model, require_available)) = self.pi_session.take() {
            Some(Native::Pi(Box::new(pi::Adapter::start_with_model(
                session,
                &mut writer,
                model,
                require_available,
            )?)))
        } else if self.codex {
            let a = before_exec.attempt()?;
            let (home, binding, role) = if let Some(c) = before_exec.chat() {
                let home = codex::native_home(&a.candidate)?;
                let binding = c.binding.as_ref();
                if let Some(b) = binding {
                    conversation::verify_codex_binding(&a.candidate, b)?;
                    taskfleet_core::conversation::verify_binding(paths, b)
                        .map_err(super::from_core)?;
                }
                (
                    home.to_owned(),
                    binding.map(|b| &b.session),
                    codex::Role::Conversation(&a.candidate.model),
                )
            } else {
                (codex::home(paths), None, codex::Role::Worker)
            };
            Some(Native::Codex(Box::new(codex::Adapter::start(
                checkout,
                &home,
                binding,
                &mut writer,
                role,
            )?)))
        } else if let Some(session) = acp {
            Some(Native::Acp(Box::new(acp::Adapter::start(
                checkout,
                session,
                &mut writer,
            )?)))
        } else if self.claude {
            Some(Native::Claude(claude::Adapter::start(
                checkout,
                None,
                &mut writer,
            )?))
        } else {
            None
        };
        let mut history = None;
        let mut next_maintenance = Instant::now();
        let mut reported_at = None;
        let mut chat_progress = ChatProgress::default();
        let mut live = conversation::Live::default();
        let result = (|| loop {
            let s = snapshot()?;
            if s.cancelled || s.chat_closing() {
                return Err(error("attempt fenced"));
            }
            let a = s.attempt()?;
            if s.finishing()
                && reported_at.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(1)
            {
                return Err(error("worker reported"));
            }
            if s.v2() && Instant::now() >= next_maintenance {
                let _ = super::maintain_outbox(paths);
                next_maintenance = Instant::now() + Duration::from_secs(1);
            }
            // An exhausted or failing control endpoint cannot revoke a
            // working byte stream. The supervisor separately grades reconnect.
            let _ = listener.answer(a);
            if a.session.is_none() && Instant::now() >= startup {
                return Err(error("fixture did not become ready"));
            }
            if !s.v2() && a.session.is_some() && s.dispatch == Dispatch::Authorized {
                let bytes = request(paths)?;
                let send = locked(paths, |paths, w, s| {
                    current(&s, epoch, claim)?;
                    if s.cancelled
                        || s.lost
                        || s.dispatch != Dispatch::Authorized
                        || s.attempt()?.session.is_none()
                    {
                        return Ok(false);
                    }
                    s.control(paths, w, Fact::Sending)?;
                    Ok(true)
                })?;
                if send {
                    // Cancellation and this one-use claim are ordered under
                    // the lock. A later cancel may interrupt the in-flight
                    // write, but transfer of this claim is never permitted.
                    if snapshot()?.cancelled {
                        return Err(error("cancelled before write"));
                    }
                    self.input.write_all(&bytes).map_err(error)?;
                }
            }
            let drain = self.drain_frames(|bytes| {
                locked(paths, |paths, w, s| {
                    current(&s, epoch, claim)?;
                    if s.cancelled || s.chat_closing() {
                        return Err(error("attempt fenced while observing"));
                    }
                    let a = s.attempt()?;
                    match native.as_mut() {
                        Some(Native::Pi(pi)) => {
                            let record = pi::decode(bytes)?;
                            Self::incoming_pi(paths, w, &s, &mut writer, pi, &record, checkout)?;
                            if pi::native(&a.candidate) {
                                live.observe(&record);
                            }
                            return Ok(());
                        }
                        Some(Native::Codex(codex)) => {
                            let record = serde_json::from_slice(bytes)
                                .map_err(|_| error("malformed Codex frame"))?;
                            Self::incoming_codex(
                                paths,
                                w,
                                &s,
                                &mut writer,
                                codex,
                                &record,
                                &mut history,
                            )?;
                            if let Some(chat) = s.chat().filter(|_| codex.is_live_frame(&record)) {
                                live.observe_codex(&record, chat);
                            }
                            return Ok(());
                        }
                        Some(Native::Acp(adapter)) => {
                            let row = serde_json::from_slice(bytes)
                                .map_err(|_| error("malformed ACP frame"))?;
                            return Self::incoming_acp(paths, w, &s, &mut writer, adapter, &row);
                        }
                        Some(Native::Claude(claude)) => {
                            return Self::incoming_claude(
                                paths,
                                w,
                                &s,
                                &mut writer,
                                claude.receive(bytes)?,
                            )
                        }
                        None => (),
                    }
                    if s.v2() && bytes.starts_with(b"{") {
                        return Self::incoming(paths, w, &s, &mut writer, bytes);
                    }
                    let observation = observe(a)?;
                    let change = match bytes {
                        b"READY" if a.session.is_none() => AttemptChange::SessionBound {
                            observation,
                            session: AttemptSession {
                                session_id: checkout.into(),
                                resume_handle: checkout.into(),
                            },
                        },
                        b"TOOL_STARTED" | b"TOOL_FINISHED"
                            if s.dispatch == Dispatch::Claimed || s.ledger.began(epoch) =>
                        {
                            AttemptChange::Observed {
                                observation,
                                activity: if bytes == b"TOOL_STARTED" {
                                    FixtureActivity::ToolStarted
                                } else {
                                    FixtureActivity::ToolFinished
                                },
                            }
                        }
                        _ => return Err(error("unknown or out-of-order fixture frame")),
                    };
                    transition(paths, w, epoch, change)
                })
            })?;
            let mut discard = [0; 4096];
            for _ in 0..4 {
                match self.stderr.read(&mut discard) {
                    Ok(0) => break,
                    Ok(n) => self.stderr_tail.push(&discard[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(error(e)),
                }
            }
            let exit = child.try_wait().map_err(error)?;
            if let Some(status) = exit.filter(|_| drain == Drain::Eof) {
                self.frame.finish()?;
                if s.v2() {
                    // Frames drained above may have closed a claim; read fresh.
                    let s = snapshot()?;
                    if s.ledger
                        .receipts
                        .values()
                        .any(|r| r.epoch == *epoch && r.phase == Phase::Sending)
                        || s.ledger
                            .dialogs
                            .values()
                            .any(|d| d.epoch == *epoch && s.ledger.active_dialog(d))
                    {
                        return Err(error("fixture exited with unresolved delivery"));
                    }
                }
                match native.as_mut() {
                    Some(Native::Pi(pi)) => locked(paths, |paths, w, s| {
                        current(&s, epoch, claim)?;
                        Self::publish_pi(paths, w, &s, pi, true)
                    })?,
                    Some(Native::Codex(codex)) => locked(paths, |paths, w, s| {
                        current(&s, epoch, claim)?;
                        if let Some(history) = history.as_mut() {
                            history.close(paths, w, !status.success() || !codex.drained())?;
                        }
                        Ok(())
                    })?,
                    Some(Native::Claude(c)) if !c.drained() => {
                        return Err(error("Claude helper exited without settlement"))
                    }
                    Some(Native::Acp(adapter)) => locked(paths, |paths, _, s| {
                        current(&s, epoch, claim)?;
                        adapter.publish(paths, epoch)
                    })?,
                    Some(Native::Claude(_)) | None => (),
                }
                return Ok(status);
            }
            // Waitpid and EOF are independently observable. Do not spend the
            // idle grace sleeping with a pipe full of complete observations.
            // An overall bound still fences a descendant that keeps writing
            // on an inherited pipe after our direct child exits.
            let now = Instant::now();
            if drain == Drain::Progress {
                last_progress = now;
            }
            if drain == Drain::Eof || exit.is_some() {
                let since = *closing_since.get_or_insert(now);
                if now.duration_since(last_progress.max(since)) >= Duration::from_millis(300)
                    || now.duration_since(since) >= Duration::from_secs(5)
                {
                    return Err(error("fixture exit and pipe close disagree"));
                }
            }
            if s.v2() && exit.is_none() && drain != Drain::Eof {
                // Keep stdout, stderr and the handshake moving even while a
                // slow child holds the only serialized writer in WouldBlock.
                let progress = locked(paths, |paths, w, s| {
                    current(&s, epoch, claim)?;
                    if let Some(Native::Pi(pi)) = native.as_mut() {
                        Self::publish_pi(paths, w, &s, pi, false)?;
                        let _ = live.publish(paths, &s, Instant::now());
                        if s.chat().is_some()
                            && chat_progress.advance_pi(paths, w, &s, pi, &mut writer)?
                        {
                            return Ok(());
                        }
                    }
                    if let (Some(Native::Codex(codex)), Some(_)) = (native.as_mut(), s.chat()) {
                        let _ = live.publish(paths, &s, Instant::now());
                        if chat_progress.advance_codex(paths, w, &s, codex, &mut writer)? {
                            return Ok(());
                        }
                    }
                    if let Some(Native::Acp(adapter)) = native.as_mut() {
                        adapter.publish(paths, epoch)?;
                        if chat_progress.advance_acp(paths, w, &s, adapter, &mut writer)? {
                            return Ok(());
                        }
                        // Process any remaining complete observations before
                        // claiming consent on a just-observed action.
                        if drain == Drain::Progress {
                            return Ok(());
                        }
                    }
                    if s.finishing() {
                        Ok(())
                    } else {
                        Self::next_write(paths, w, &s, &mut writer, native.as_mut())
                    }
                });
                progress?;
                let was_writing = writer.writing();
                let write_only = writer.tick(&mut self.input, Instant::now())?;
                if was_writing && !writer.writing() {
                    super::direct::crash_at("delivery-written");
                }
                if let Some(id) = write_only.filter(|id| !id.is_nil()) {
                    if let Some(Native::Acp(adapter)) = native.as_mut() {
                        adapter.reply_written();
                    }
                    locked(paths, |paths, w, s| {
                        current(&s, epoch, claim)?;
                        if s.fenced() {
                            return Err(error("reply write raced with the fence"));
                        }
                        s.delivery(paths, w, Delivery::SentUnconfirmed { id })?;
                        if let Target::ConversationReply { dialog, .. } =
                            s.ledger.receipts[&id].target
                        {
                            if matches!(s.chat().map(|c| &c.phase), Some(Chat::Busy { .. })) {
                                conversation::state_change(
                                    paths,
                                    w,
                                    &s,
                                    ChatChange::CloseDialog {
                                        request: dialog.to_string(),
                                    },
                                )?;
                            }
                        }
                        Ok(())
                    })?;
                }
            }
            if drain != Drain::Progress {
                std::thread::sleep(TICK);
            }
        })();
        // Cancellation can first be seen by the frame or dispatch lock, not
        // only at the top of a poll. All of these exits get the same bounded
        // native control attempt before manager containment. Never splice a
        // control into a partial write or race pending prompt preflight.
        if result.is_err() {
            if let Some(history) = history.as_mut() {
                let _ = locked(paths, |paths, w, s| {
                    current(&s, epoch, claim)?;
                    let settled_close = matches!(
                        s.chat().map(|c| &c.phase),
                        Some(Chat::Parking | Chat::Ending)
                    ) && matches!(&native, Some(Native::Codex(codex)) if codex.drained());
                    history.close(paths, w, !settled_close)
                });
            }
            if !writer.writing()
                && snapshot().is_ok_and(|s| s.cancelled || s.finishing() || s.chat_closing())
            {
                match native.as_mut() {
                    Some(Native::Pi(pi)) if pi.can_abort() => self.abort_pi(),
                    Some(Native::Codex(codex)) => {
                        self.abort_harness(codex.interrupt(Uuid::new_v4()));
                    }
                    Some(Native::Claude(claude)) => self.abort_harness(claude.interrupt()),
                    Some(Native::Acp(adapter)) if adapter.turn_id().is_some() => {
                        self.abort_harness(adapter.interrupt().map(Some));
                    }
                    _ => (),
                }
            }
        }
        result
    }

    fn next_write(
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        writer: &mut duplex::Writer,
        adapter: Option<&mut Native>,
    ) -> Result<(), CliError> {
        let a = s.attempt()?;
        if s.fenced() {
            return Err(error("delivery fenced"));
        }
        let now = jiff::Timestamp::now();
        if let Some(d) =
            s.ledger.dialogs.values().find(|d| {
                d.epoch == a.epoch && s.ledger.active_dialog(d) && now >= d.dialog.deadline
            })
        {
            s.delivery(paths, w, Delivery::ExpireDialog { id: d.dialog.id })?;
            return Err(error(
                "dialog expired; stopping the attempt without assuming approval",
            ));
        }
        if matches!(&adapter, Some(Native::Pi(pi)) if pi.queue_stranded() && !pi.has_pending_command())
        {
            // Pi can accept a steer after the observed turn settles. Its
            // receipt stays accepted, but no later prompt can consume it.
            return Err(error("Pi retained native input after settlement"));
        }
        if !s.can_deliver() || writer.writing() {
            return Ok(());
        }
        let queued = || {
            s.ledger.queued(&a.epoch).filter(|r| {
                s.ledger.can_claim(r, now)
                    && adapter.as_ref().is_none_or(|p| p.can_encode(r.target))
            })
        };
        // Control has its own queue quota and is selected before ordinary
        // input, even while the initial prompt is awaiting its receipt.
        let Some(r) = queued()
            .find(|r| r.target.dialog().is_some())
            .or_else(|| queued().next())
        else {
            return Ok(());
        };
        let native = Uuid::new_v4();
        let dialog = r
            .target
            .dialog()
            .map(|id| s.ledger.dialogs[&id].dialog.native);
        let body = outbox::payload(paths, r)?;
        if s.chat().is_some() && conversation::queue_gate(paths, s, r.target, &body).is_err() {
            return s.delivery(paths, w, Delivery::Withdraw { id: r.id });
        }
        let acknowledged = adapter.is_none() || dialog.is_none();
        let acp_result = matches!(&adapter, Some(Native::Acp(_)))
            && matches!(r.target, Target::ConversationPrompt { .. });
        let bytes = if let Some(adapter) = adapter {
            let detail = match r.target.dialog() {
                Some(dialog) => {
                    let pending = &s.ledger.dialogs[&dialog].dialog;
                    Some((
                        pending.native,
                        pending.answer,
                        outbox::dialog_detail(paths, dialog)?,
                    ))
                }
                _ => None,
            };
            match adapter {
                Native::Pi(pi) => pi.encode(native, r.target, detail, &body)?,
                Native::Codex(codex) => codex.encode(native, r.target, detail, &body)?,
                Native::Claude(claude) => claude.encode(native, r.target, detail, &body)?,
                Native::Acp(adapter) => adapter.encode(native, r.target, detail, &body)?,
            }
        } else {
            duplex::encode(native, r.target, dialog, &body)?
        };
        s.delivery(paths, w, Delivery::Claim { id: r.id, native })?;
        if matches!(r.target, Target::ConversationPrompt { .. }) {
            conversation::state_change(paths, w, s, ChatChange::Begin { instruction: r.id })?;
        }
        super::direct::crash_at("delivery-claimed");
        if acp_result {
            writer.install_turn_result(r.id, native, bytes, Instant::now());
        } else {
            writer.install_frame(r.id, native, bytes, Instant::now(), acknowledged);
        }
        Ok(())
    }

    fn incoming(
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        writer: &mut duplex::Writer,
        bytes: &[u8],
    ) -> Result<(), CliError> {
        // Serde diagnostics can contain raw peer data; never propagate them.
        let frame =
            serde_json::from_slice(bytes).map_err(|_| error("malformed structured frame"))?;
        match frame {
            duplex::Incoming::Ack {
                id: native,
                accepted,
            } => {
                let phase = if accepted {
                    Phase::Accepted
                } else {
                    Phase::Rejected
                };
                let epoch = &s.attempt()?.epoch;
                if s.ledger
                    .receipts
                    .values()
                    .any(|r| &r.epoch == epoch && r.native == Some(native) && r.phase == phase)
                {
                    return Ok(()); // exact duplicate, not a second decision
                }
                let id = writer
                    .ack(native, Instant::now())
                    .ok_or_else(|| error("uncorrelated or late structured acknowledgement"))?;
                super::direct::crash_at("delivery-ack-received");
                s.delivery(
                    paths,
                    w,
                    Delivery::Ack {
                        id,
                        native,
                        accepted,
                    },
                )?;
                super::direct::crash_at("delivery-ack-committed");
                if !accepted && s.ledger.receipts[&id].target != Target::Message {
                    return Err(error(
                        "initial input or dialog reply was definitively refused",
                    ));
                }
                Ok(())
            }
            duplex::Incoming::Dialog {
                id: native,
                answer,
                timeout_ms,
                detail,
            } => {
                if !(100..=300_000).contains(&timeout_ms) {
                    return Err(error("invalid fixture dialog deadline"));
                }
                let deadline = jiff::Timestamp::now()
                    .checked_add(Duration::from_millis(u64::from(timeout_ms)))
                    .map_err(error)?;
                let dialog = Dialog {
                    id: Uuid::new_v4(),
                    native,
                    answer,
                    deadline,
                };
                outbox::pending_dialog(paths, w, s, dialog, detail.as_bytes())
            }
        }
    }

    fn incoming_pi(
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        writer: &mut duplex::Writer,
        pi: &mut pi::Adapter,
        record: &serde_json::Value,
        checkout: &str,
    ) -> Result<(), CliError> {
        let a = s.attempt()?;
        if record["type"] == "response" {
            let id = record["id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok());
            // A duplicate may not add authority, even after the writer's
            // acknowledgement slot has been reclaimed.
            if id.is_some()
                && s.ledger.receipts.values().any(|r| {
                    r.epoch == a.epoch
                        && r.native == id
                        && match r.phase {
                            Phase::Accepted => record["success"] == true,
                            Phase::Rejected => record["success"] == false,
                            _ => false,
                        }
                })
            {
                return Ok(());
            }
        }
        let incoming = pi.receive(record, writer, s.ledger.began(&a.epoch))?;
        if record["type"] == "turn_start"
            && matches!(
                s.chat().map(|c| &c.phase),
                Some(Chat::Busy { dialog: None, .. })
            )
        {
            conversation::state_change(
                paths,
                w,
                s,
                ChatChange::Turn {
                    turn: Uuid::new_v4().to_string(),
                },
            )?;
        }
        match incoming {
            pi::Incoming::None => (),
            pi::Incoming::SignInRequired => {
                append(
                    paths,
                    w,
                    "node.structured_auth_required",
                    json!({"generation":a.epoch.generation}),
                )?;
                return Err(error("native Pi model requires sign-in or configuration"));
            }
            pi::Incoming::Bound(session) => {
                if session != pi::verify_session(paths, checkout)? {
                    return Err(error("Pi session changed during readiness"));
                }
                transition(
                    paths,
                    w,
                    &a.epoch,
                    AttemptChange::SessionBound {
                        observation: observe(a)?,
                        session,
                    },
                )?;
            }
            pi::Incoming::Ack {
                id: native,
                accepted,
                clear_error,
            } => {
                let id = writer
                    .ack(native, Instant::now())
                    .ok_or_else(|| error("uncorrelated or late Pi acknowledgement"))?;
                super::direct::crash_at("delivery-ack-received");
                s.delivery(
                    paths,
                    w,
                    Delivery::Ack {
                        id,
                        native,
                        accepted,
                    },
                )?;
                super::direct::crash_at("delivery-ack-committed");
                if !accepted && s.ledger.receipts[&id].target == Target::Initial {
                    return Err(error("Pi refused initial input"));
                }
                if !accepted
                    && matches!(s.chat().map(|c| &c.phase), Some(Chat::Busy { instruction, dialog: None, turn: None } | Chat::Stopping { instruction }) if *instruction == id)
                {
                    conversation::state_change(
                        paths,
                        w,
                        s,
                        ChatChange::Finished {
                            outcome: taskfleet_core::conversation::TurnOutcome::Rejected,
                        },
                    )?;
                }
                if clear_error {
                    Self::observe_activity(paths, w, a, FixtureActivity::PiErrorCleared)?;
                }
            }
            pi::Incoming::Dialog { dialog, detail } => {
                if s.ledger
                    .dialogs
                    .values()
                    .any(|d| d.epoch == a.epoch && d.dialog.native == dialog.native)
                {
                    return Err(error("duplicate Pi dialog identity"));
                }
                if let Some(c) = s.chat() {
                    if !pi::complete_dialog(record, dialog.answer) {
                        return Err(error(
                            "incomplete Pi dialog details; no decision authorized",
                        ));
                    }
                    if matches!(c.phase, Chat::Stopping { .. }) {
                        return Err(error("Pi requested another dialog during stop"));
                    }
                    if !matches!(c.phase, Chat::Busy { dialog: None, .. }) {
                        return Err(error("Pi dialog is outside the active instruction"));
                    }
                    if matches!(c.phase, Chat::Busy { turn: None, .. }) {
                        conversation::state_change(
                            paths,
                            w,
                            s,
                            ChatChange::Turn {
                                turn: Uuid::new_v4().to_string(),
                            },
                        )?;
                    }
                    let current = super::read_state(paths, super::outbox::root(paths), false)?;
                    conversation::state_change(
                        paths,
                        w,
                        &current,
                        ChatChange::Dialog {
                            dialog: taskfleet_core::conversation::Dialog {
                                request: dialog.id.to_string(),
                                expires_at: dialog.deadline,
                            },
                        },
                    )?;
                }
                outbox::pending_dialog(paths, w, s, dialog, &detail)?;
            }
        }
        Ok(())
    }

    fn incoming_acp(
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        writer: &mut duplex::Writer,
        adapter: &mut acp::Adapter,
        row: &serde_json::Value,
    ) -> Result<(), CliError> {
        let a = s.attempt()?;
        let chat = s
            .chat()
            .ok_or_else(|| error("ACP requires conversation authority"))?;
        match adapter.receive(row, writer)? {
            acp::Incoming::None => Ok(()),
            acp::Incoming::SignInRequired => {
                append(
                    paths,
                    w,
                    "node.structured_auth_required",
                    json!({"generation":a.epoch.generation}),
                )?;
                Err(error(
                    "native Antigravity profile requires sign-in in Settings",
                ))
            }
            acp::Incoming::Bound(session) => {
                adapter.publish(paths, &a.epoch)?;
                transition(
                    paths,
                    w,
                    &a.epoch,
                    AttemptChange::SessionBound {
                        observation: observe(a)?,
                        session,
                    },
                )
            }
            acp::Incoming::Ack {
                id: native,
                accepted,
            } => {
                let id = writer
                    .ack(native, Instant::now())
                    .ok_or_else(|| error("late ACP prompt result"))?;
                if !matches!(chat.phase, Chat::Busy { instruction, dialog: None, .. } | Chat::Stopping { instruction } if instruction == id)
                {
                    return Err(error("ACP result did not match the active instruction"));
                }
                super::direct::crash_at("delivery-ack-received");
                s.delivery(
                    paths,
                    w,
                    Delivery::Ack {
                        id,
                        native,
                        accepted,
                    },
                )?;
                super::direct::crash_at("delivery-ack-committed");
                Ok(())
            }
            acp::Incoming::Dialog(dialog, detail) => {
                if matches!(chat.phase, Chat::Stopping { .. }) {
                    return Ok(());
                }
                let Some(turn) = adapter.turn_id().map(|id| id.to_string()) else {
                    return Err(error("ACP permission without a live prompt"));
                };
                match &chat.phase {
                    Chat::Busy {
                        turn: None,
                        dialog: None,
                        ..
                    } => {
                        conversation::state_change(paths, w, s, ChatChange::Turn { turn })?;
                    }
                    Chat::Busy {
                        turn: Some(current),
                        dialog: None,
                        ..
                    } if current == &turn => (),
                    _ => return Err(error("ACP permission outside the active instruction")),
                }
                let current = super::read_state(paths, super::outbox::root(paths), false)?;
                conversation::state_change(
                    paths,
                    w,
                    &current,
                    ChatChange::Dialog {
                        dialog: taskfleet_core::conversation::Dialog {
                            request: dialog.id.to_string(),
                            expires_at: dialog.deadline,
                        },
                    },
                )?;
                outbox::pending_dialog(paths, w, s, dialog, &detail)
            }
        }
    }

    fn incoming_codex(
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        writer: &mut duplex::Writer,
        codex: &mut codex::Adapter,
        record: &serde_json::Value,
        history: &mut Option<History>,
    ) -> Result<(), CliError> {
        let a = s.attempt()?;
        if record.get("method").is_none() {
            let id = record["id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok());
            if id.is_some()
                && s.ledger.receipts.values().any(|r| {
                    r.epoch == a.epoch
                        && r.native == id
                        && match r.phase {
                            Phase::Accepted => {
                                record["result"].is_object() && record.get("error").is_none()
                            }
                            Phase::Rejected => {
                                record["error"]["code"].is_i64() && record.get("result").is_none()
                            }
                            _ => false,
                        }
                })
            {
                return Ok(());
            }
        }
        let incoming = codex.receive(record, writer, s.ledger.began(&a.epoch))?;
        if let (Some(chat), Some(turn)) = (s.chat(), codex.turn_id()) {
            if matches!(
                chat.phase,
                Chat::Busy {
                    turn: None,
                    dialog: None,
                    ..
                }
            ) {
                conversation::state_change(paths, w, s, ChatChange::Turn { turn: turn.into() })?;
            }
        }
        match incoming {
            codex::Incoming::None => (),
            codex::Incoming::SignInRequired => {
                append(
                    paths,
                    w,
                    "node.structured_auth_required",
                    json!({"generation":a.epoch.generation}),
                )?;
                return Err(error("native Codex profile requires sign-in in Settings"));
            }
            codex::Incoming::Bound(session) => {
                let checkout = s.cwd().ok_or_else(|| error("no Codex workspace"))?;
                *history = Some(History::create(paths, w, &a.epoch, &session, checkout)?);
                transition(
                    paths,
                    w,
                    &a.epoch,
                    AttemptChange::SessionBound {
                        observation: observe(a)?,
                        session,
                    },
                )?;
            }
            codex::Incoming::Ack {
                id: native,
                accepted,
            } => {
                let id = writer
                    .ack(native, Instant::now())
                    .ok_or_else(|| error("uncorrelated or late Codex acknowledgement"))?;
                super::direct::crash_at("delivery-ack-received");
                s.delivery(
                    paths,
                    w,
                    Delivery::Ack {
                        id,
                        native,
                        accepted,
                    },
                )?;
                super::direct::crash_at("delivery-ack-committed");
                if !accepted && s.ledger.receipts[&id].target == Target::Initial {
                    return Err(error("Codex refused initial input"));
                }
                if !accepted
                    && matches!(s.chat().map(|c| &c.phase), Some(Chat::Busy { instruction, dialog: None, turn: None } | Chat::Stopping { instruction }) if *instruction == id)
                {
                    conversation::state_change(
                        paths,
                        w,
                        s,
                        ChatChange::Finished {
                            outcome: taskfleet_core::conversation::TurnOutcome::Rejected,
                        },
                    )?;
                }
            }
            codex::Incoming::Dialog { dialog, detail } => {
                if s.chat().is_some() {
                    let current = super::read_state(paths, super::outbox::root(paths), false)?;
                    match current.chat().map(|c| &c.phase) {
                        Some(Chat::Busy {
                            turn: Some(turn),
                            dialog: None,
                            ..
                        }) if Some(turn.as_str()) == codex.turn_id() => {
                            conversation::state_change(
                                paths,
                                w,
                                &current,
                                ChatChange::Dialog {
                                    dialog: taskfleet_core::conversation::Dialog {
                                        request: dialog.id.to_string(),
                                        expires_at: dialog.deadline,
                                    },
                                },
                            )?;
                        }
                        // A request raced Stop: keep it in the adapter's drain
                        // set but do not publish or grant any decision.
                        Some(Chat::Stopping { .. }) => return Ok(()),
                        _ => return Err(error("Codex dialog is outside the active instruction")),
                    }
                }
                outbox::pending_dialog(paths, w, s, dialog, &detail)?;
            }
            codex::Incoming::Resolved(native) => {
                if let Some(d) = s.ledger.dialogs.values().find(|d| {
                    d.epoch == a.epoch && d.dialog.native == native && s.ledger.active_dialog(d)
                }) {
                    if matches!(s.chat().map(|c| &c.phase), Some(Chat::Stopping { .. })) {
                        if let Some(id) = d
                            .reply
                            .filter(|id| s.ledger.receipts[id].phase == Phase::Unsent)
                        {
                            s.delivery(paths, w, Delivery::Withdraw { id })?;
                        }
                        return s.delivery(paths, w, Delivery::DismissDialog { id: d.dialog.id });
                    }
                    // The peer resolved the request without a complete reply
                    // from this writer. Do not send queued consent or guess
                    // which native decision released the callback.
                    return Err(error("Codex closed an unanswered dialog"));
                }
            }
            codex::Incoming::Entry(entry) => history
                .as_mut()
                .ok_or_else(|| error("Codex history is not bound"))?
                .entry(paths, w, entry)?,
        }
        if s.chat().is_some() {
            return Ok(());
        }
        for activity in [codex.error_change(), codex.usage_change()]
            .into_iter()
            .flatten()
        {
            Self::observe_activity(paths, w, a, activity)?;
        }
        Ok(())
    }

    fn incoming_claude(
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        writer: &mut duplex::Writer,
        incoming: claude::Incoming,
    ) -> Result<(), CliError> {
        let a = s.attempt()?;
        match incoming {
            claude::Incoming::Bound(session) => {
                let request = Uuid::parse_str(&session.session_id).map_err(error)?;
                writer
                    .ack(request, Instant::now())
                    .ok_or_else(|| error("uncorrelated Claude startup"))?;
                transition(
                    paths,
                    w,
                    &a.epoch,
                    AttemptChange::SessionBound {
                        observation: observe(a)?,
                        session,
                    },
                )
            }
            claude::Incoming::Ack(native) => {
                let id = writer
                    .ack(native, Instant::now())
                    .ok_or_else(|| error("uncorrelated Claude prompt"))?;
                s.delivery(
                    paths,
                    w,
                    Delivery::Ack {
                        id,
                        native,
                        accepted: true,
                    },
                )
            }
            claude::Incoming::Dialog(dialog, detail) => {
                outbox::pending_dialog(paths, w, s, dialog, &detail)
            }
            claude::Incoming::Resolved(native) => {
                if s.ledger.dialogs.values().any(|d| {
                    d.epoch == a.epoch && d.dialog.native == native && s.ledger.active_dialog(d)
                }) {
                    return Err(error("Claude closed an unanswered dialog"));
                }
                Ok(())
            }
            claude::Incoming::Activity(activity) => Self::observe_activity(paths, w, a, activity),
            claude::Incoming::Settled => Ok(()), // a native result is not a Taskfleet report
        }
    }

    fn observe_activity(
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        a: &StructuredAttempt,
        activity: FixtureActivity,
    ) -> Result<(), CliError> {
        // Multiple observations from a single drain may share the same State
        // snapshot. Mint each sequence from the latest projection under lock.
        let node = taskfleet_core::read_node(paths, &a.epoch.node_id).map_err(error)?;
        let a = node
            .structured_attempt
            .as_deref()
            .filter(|current| current.epoch == a.epoch)
            .ok_or_else(|| error("structured observation epoch changed"))?;
        transition(
            paths,
            w,
            &a.epoch,
            AttemptChange::Observed {
                observation: observe(a)?,
                activity,
            },
        )
    }

    fn publish_pi(
        paths: &RunPaths,
        w: &taskfleet_core::LockedRun<'_>,
        s: &super::State,
        pi: &mut pi::Adapter,
        shutdown: bool,
    ) -> Result<(), CliError> {
        let a = s.attempt()?;
        if s.fenced() || a.session.is_none() || s.chat().is_some() {
            return Ok(());
        }
        let dialog_open = s
            .ledger
            .dialogs
            .values()
            .any(|d| d.epoch == a.epoch && s.ledger.active_dialog(d));
        for activity in [pi.error_change(dialog_open), pi.usage_change(dialog_open)]
            .into_iter()
            .flatten()
        {
            Self::observe_activity(paths, w, a, activity)?;
        }
        if let Some((state, active_tool_count)) = pi.sample(Instant::now(), dialog_open, shutdown) {
            use taskfleet_core::telemetry::{self, TelemetryUpdate};
            let update = TelemetryUpdate {
                schema_version: telemetry::TELEMETRY_SCHEMA_VERSION,
                protocol_version: telemetry::TELEMETRY_PROTOCOL_VERSION,
                run_id: a.epoch.run_id.clone(),
                node_id: a.epoch.node_id.clone(),
                attempt: a.epoch.attempt,
                state,
                active_tool_count,
                tool_name: None,
            };
            // Advisory telemetry failure must not close a productive pipe.
            let _ = telemetry::update_structured_telemetry(
                paths,
                &update,
                w,
                &a.epoch,
                observe(a)?.invocation_id,
            );
        }
        Ok(())
    }

    fn abort_harness(&mut self, frame: Result<Option<Vec<u8>>, CliError>) {
        // The committed cancellation fence, not this best-effort write,
        // withdraws input. The manager still proves descendant containment.
        let Ok(Some(bytes)) = frame else {
            return;
        };
        let id = Uuid::new_v4();
        let mut writer = duplex::Writer::default();
        writer.install(id, id, bytes, Instant::now());
        let end = Instant::now() + Duration::from_millis(750);
        let mut discard = [0; 4096];
        while Instant::now() < end {
            if writer.writing() && writer.tick(&mut self.input, Instant::now()).is_err() {
                return;
            }
            // Give the server time to observe the interrupt before SIGTERM.
            // Discard native traffic after the durable cancellation fence;
            // even an interrupt ack does not prove that tools have stopped.
            let drained = self.output.read(&mut discard);
            let _ = self.stderr.read(&mut discard);
            match drained {
                Ok(0) => return,
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(TICK),
                Err(_) => return,
            }
        }
    }

    fn abort_pi(&mut self) {
        // The cancellation event has already fenced all user input. Do not
        // send abort unless the same pipe confirmed clearing the native queue;
        // Pi may otherwise continue queued work. Neither ack proves tool exit.
        let end = Instant::now() + Duration::from_millis(750);
        let mut writer = duplex::Writer::default();
        for command in ["clear_queue", "abort"] {
            let id = Uuid::new_v4();
            let Ok(bytes) = pi::frame(&json!({"type":command,"id":id})) else {
                return;
            };
            writer.install(id, id, bytes, Instant::now());
            let mut ack = false;
            while Instant::now() < end && !ack {
                if writer.tick(&mut self.input, Instant::now()).is_err() {
                    return;
                }
                let drain = self.drain_frames(|bytes| {
                    // A read interrupted by the cancel fence may have dropped
                    // old stdout. Only this fresh control ID is authoritative.
                    let Ok(record) = pi::decode(bytes) else {
                        return Ok(());
                    };
                    if record["type"] == "response"
                        && record["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) == Some(id)
                    {
                        if record["command"] != command
                            || record["success"] != true
                            || writer.ack(id, Instant::now()) != Some(id)
                        {
                            return Err(error("Pi did not confirm cancellation control"));
                        }
                        ack = true;
                    }
                    Ok(())
                });
                match drain {
                    Ok(Drain::Progress) => (),
                    Ok(Drain::Idle) => std::thread::sleep(TICK),
                    _ => return,
                }
            }
            if !ack {
                return;
            }
        }
    }

    fn drain_cancelled(&mut self, child: &mut Child) -> Option<ExitStatus> {
        if let Ok(Some(exit)) = child.try_wait() {
            return Some(exit);
        }
        // This is the owner's own unreaped child, so its PID cannot have been
        // recycled. The fixture has no native interrupt; real adapters add
        // their typed control before invoking bounded process containment.
        if let Ok(pid) = i32::try_from(child.id()) {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        if nonblock(&self.output).is_err() || nonblock(&self.stderr).is_err() {
            return None;
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        let mut discard = [0; 4096];
        while Instant::now() < deadline {
            let _ = self.output.read(&mut discard);
            let _ = self.stderr.read(&mut discard);
            if let Ok(Some(exit)) = child.try_wait() {
                return Some(exit);
            }
            std::thread::sleep(TICK);
        }
        None
    }

    fn drain_frames(
        &mut self,
        mut observe: impl FnMut(&[u8]) -> Result<(), CliError>,
    ) -> Result<Drain, CliError> {
        let mut buf = [0; 1024];
        match self.output.read(&mut buf) {
            Ok(0) => Ok(Drain::Eof),
            Ok(n) => {
                self.frame.receive(&buf[..n], &mut observe)?;
                Ok(Drain::Progress)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Drain::Idle),
            Err(e) => Err(error(e)),
        }
    }
}
