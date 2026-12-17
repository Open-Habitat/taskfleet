//! Sole byte-stream owner. The held-exec shim is the same process that will
//! become the fixture; it cannot enter the checkout on EOF. No run lock spans
//! a pipe, socket, manager, or process operation.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use taskfleet_core::structured::{
    AttemptChange, AttemptClaim, AttemptEpoch, AttemptSession, FixtureActivity, OwnerObservation,
    StructuredAttempt, StructuredExit,
};
use taskfleet_core::RunPaths;
use uuid::Uuid;

use super::{
    append, digest, error, locked, manager, request, transition, uid, writer_fence, Dispatch, Fact,
};
use crate::error::CliError;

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
    let (epoch, checkout) = locked(paths, |_, _, s| {
        let a = s.attempt()?;
        if a.epoch.generation != generation || a.claim.is_some() || a.contained {
            return Err(error("generation cannot be claimed"));
        }
        Ok((
            a.epoch.clone(),
            s.node
                .worktree_path
                .ok_or_else(|| error("no prepared checkout"))?,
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
        if s.cancelled {
            return Err(error("cancelled before child creation"));
        }
        Ok(())
    })?;
    let listener = Listener::bind(generation)?;
    let home = crate::home::root_dir()?;
    let session_dir = crate::linux_lifetime::private_dir()?;
    // Fixture sessions are bound to physical checkout identity, not to the
    // run or node label. Adapters later supply their canonical native key.
    let session_key = format!("session-{}.lock", super::home_digest(Path::new(&checkout)));
    let _session = attempt_lock(&session_dir, 2, &session_key)?;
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
    let exit = if let Ok(exit) =
        pipes.operate(paths, &listener, &epoch, &claim, &checkout, &mut child.0)
    {
        Some(exit)
    } else {
        // No frame text or stderr is emitted by the owner. The durable
        // transport-loss fact is distinct from a reaped child's status.
        let cancelled = locked(paths, |paths, w, s| {
            current(&s, &epoch, &claim)?;
            if !s.lost && !s.cancelled {
                s.control(paths, w, Fact::TransportLost)?;
            }
            Ok(s.cancelled)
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
    // Close all pipes and exit the main service. Any descendants, including
    // those holding inherited pipe ends, are the manager's containment job.
    Ok(())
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
    let (executable, expected_digest, checkout, attempt) = locked(paths, |_, _, s| {
        let a = s.attempt()?;
        if s.cancelled
            || a.contained
            || a.epoch.generation != generation
            || a.child.as_ref() != Some(&mine)
        {
            return Err(error("held child has no current birth registration"));
        }
        Ok((
            a.candidate.executable.clone(),
            a.candidate.executable_digest.clone(),
            s.node
                .worktree_path
                .clone()
                .ok_or_else(|| error("no prepared checkout"))?,
            a.epoch.attempt,
        ))
    })?;
    super::direct::verify_structured(&paths.root, paths.run_id.as_str(), attempt, &checkout)?;
    let path = Path::new(&executable);
    if path.canonicalize().map_err(error)? != path
        || digest(&mut File::open(path).map_err(error)?)? != expected_digest
    {
        return Err(error("fixture executable differs from its recorded pin"));
    }
    let mut cmd = Command::new(path);
    cmd.current_dir(checkout)
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }
    Err(error(cmd.exec()))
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
    frame: Vec<u8>,
}

impl Pipes {
    fn take(child: &mut Child) -> Self {
        Self {
            input: child.stdin.take().unwrap(),
            output: child.stdout.take().unwrap(),
            stderr: child.stderr.take().unwrap(),
            frame: Vec::new(),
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
        if snapshot()?.cancelled {
            return Err(error("cancelled before exec"));
        }
        self.input.write_all(&[EXEC]).map_err(error)?;
        let startup = Instant::now() + Duration::from_secs(8);
        let mut closing_since = None;
        let mut last_progress = Instant::now();
        loop {
            let s = snapshot()?;
            if s.cancelled {
                return Err(error("cancelled"));
            }
            let a = s.attempt()?;
            // An exhausted or failing control endpoint cannot revoke a
            // working byte stream. The supervisor separately grades reconnect.
            let _ = listener.answer(a);
            if a.session.is_none() && Instant::now() >= startup {
                return Err(error("fixture did not become ready"));
            }
            if a.session.is_some() && s.dispatch == Dispatch::Authorized {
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
                    if s.cancelled {
                        return Err(error("cancelled while observing fixture"));
                    }
                    let a = s.attempt()?;
                    let observation = observe(a)?;
                    let change = match bytes {
                        b"READY" if a.session.is_none() => AttemptChange::SessionBound {
                            observation,
                            session: AttemptSession {
                                session_id: checkout.into(),
                                resume_handle: checkout.into(),
                            },
                        },
                        b"TOOL_STARTED" | b"TOOL_FINISHED" if s.dispatch == Dispatch::Claimed => {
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
            // Only drain, never mirror untrusted stderr to the journal. Raw
            // retention and full bounded duplex transport belong to step 3.
            let mut discard = [0; 4096];
            for _ in 0..4 {
                match self.stderr.read(&mut discard) {
                    Ok(0) => break,
                    Ok(_) => (),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(error(e)),
                }
            }
            let exit = child.try_wait().map_err(error)?;
            if let Some(status) = exit.filter(|_| drain == Drain::Eof) {
                if !self.frame.is_empty() {
                    return Err(error("fixture exited mid-frame"));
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
            if drain != Drain::Progress {
                std::thread::sleep(TICK);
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
                for &byte in &buf[..n] {
                    if byte == b'\n' {
                        observe(&self.frame)?;
                        self.frame.clear();
                    } else if self.frame.len() < 64 {
                        self.frame.push(byte);
                    } else {
                        return Err(error("fixture frame exceeds its bound"));
                    }
                }
                Ok(Drain::Progress)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Drain::Idle),
            Err(e) => Err(error(e)),
        }
    }
}
