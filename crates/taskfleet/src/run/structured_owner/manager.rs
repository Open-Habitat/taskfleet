//! The unit name locates evidence, never authorizes a signal. Cancellation of
//! an unresponsive owner uses a pidfd after verifying the invocation and birth;
//! systemd then stops its non-delegated cgroup on main-process exit.

use std::collections::BTreeMap;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Component, Path};
use std::process::Command;
use std::time::Duration;

use taskfleet_core::structured::{AttemptClaim, AttemptEpoch, ProcessBirth};
use uuid::Uuid;

use super::{error, uid};
use crate::error::CliError;
use crate::proc::{run_with_timeout, TimedOutcome};

pub(super) fn unit(e: &AttemptEpoch) -> String {
    format!(
        "taskfleet-attempt-{}-{}-{}-{}-{}.service",
        e.state_home_digest,
        e.run_id.as_str(),
        e.node_id.as_str(),
        e.attempt,
        e.generation.simple()
    )
}

fn manager_env(cmd: &mut Command) -> Result<(), CliError> {
    let rt = crate::linux_lifetime::runtime_dir()?;
    cmd.env("XDG_RUNTIME_DIR", &rt).env(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}/bus", rt.display()),
    );
    Ok(())
}

fn systemd_run() -> Command {
    Command::new(std::env::var_os("SYSTEMD_RUN_BIN").unwrap_or_else(|| "systemd-run".into()))
}

fn query(cmd: Command) -> Result<String, CliError> {
    match run_with_timeout(cmd, Duration::from_secs(2), 4096) {
        TimedOutcome::Exited { status, stdout, .. } if status.success() => {
            String::from_utf8(stdout.bytes).map_err(error)
        }
        _ => Err(error("cannot query the Linux user manager or client")),
    }
}

pub(super) fn preflight() -> Result<(), CliError> {
    let mut client = systemd_run();
    manager_env(&mut client)?;
    client.args(["--user", "--expand-environment=no", "--version"]);
    let client = query(client)?;
    // A fake may exercise this non-authoritative preflight, but claim,
    // reconciliation and signalling always query the real user manager.
    let mut server = Command::new(
        std::env::var_os("TASKFLEET_TEST_SYSTEMCTL_BIN")
            .unwrap_or_else(|| "/usr/bin/systemctl".into()),
    );
    manager_env(&mut server)?;
    server.args(["--user", "show", "--property=Version", "--value"]);
    let server = query(server)?;
    let supported = |version: &str| {
        version
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|major| major.parse::<u32>().ok())
            .is_some_and(|major| major >= 254)
    };
    if !client.strip_prefix("systemd ").is_some_and(supported) || !supported(&server) {
        return Err(error(
            "structured fixture ownership requires systemd client and user manager 254 or newer",
        ));
    }
    Ok(())
}

pub(super) fn start(root: &Path, unit: &str, e: &AttemptEpoch) -> Result<(), CliError> {
    let exe = crate::self_exec::executable().map_err(error)?;
    let mut cmd = systemd_run();
    manager_env(&mut cmd)?;
    cmd.args([
        "--user",
        "--quiet",
        "--collect",
        "--service-type=exec",
        "--expand-environment=no",
        "--property=Restart=no",
        "--property=KillMode=control-group",
        "--property=Delegate=no",
        "--property=SendSIGKILL=yes",
        "--property=TimeoutStopSec=3s",
        "--property=TimeoutStartSec=5s",
        "--property=StandardInput=null",
        "--property=StandardOutput=null",
        "--property=StandardError=null",
        "--property=UMask=0077",
        "--property=UnsetEnvironment=TASKFLEET_CREATOR_SESSION TASKFLEET_PI_TRUST_DEFAULT",
    ]);
    cmd.arg(format!("--unit={unit}"))
        .arg(format!("--working-directory={}", root.display()))
        .arg(format!(
            "--setenv=TASKFLEET_HOME={}",
            crate::home::logical_root()?.display()
        ))
        .arg(format!(
            "--setenv=XDG_RUNTIME_DIR={}",
            crate::linux_lifetime::runtime_dir()?.display()
        ));
    // No ambient launcher environment is imported into the shared manager or
    // copied into ExecStart. The owner resolves only the pinned fixture from
    // private state, with no request contents in service metadata.
    cmd.arg("--").arg(exe).args([
        "attempt",
        "owner",
        e.run_id.as_str(),
        &e.generation.to_string(),
    ]);
    match run_with_timeout(cmd, Duration::from_secs(8), 4096) {
        TimedOutcome::Exited { status, .. } if status.success() => Ok(()),
        _ => Err(error(format!("run {}: attempt start unconfirmed; retain launch intent and reattach without starting a second unit", e.run_id.as_str()))),
    }
}

struct Unit(BTreeMap<String, String>);

impl Unit {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn invocation(&self) -> Option<Uuid> {
        self.get("InvocationID")
            .and_then(|raw| Uuid::parse_str(raw).ok())
    }

    fn managed(&self) -> bool {
        [
            ("LoadState", "loaded"),
            ("Transient", "yes"),
            ("Type", "exec"),
            ("KillMode", "control-group"),
            ("Delegate", "no"),
            ("SendSIGKILL", "yes"),
            ("Restart", "no"),
        ]
        .iter()
        .all(|&(key, expected)| self.get(key) == Some(expected))
    }

    fn owns(&self, claim: &AttemptClaim, cgroup: &str) -> bool {
        self.managed()
            && self.invocation() == Some(claim.invocation_id)
            && self.get("MainPID").and_then(|id| id.parse().ok()) == Some(claim.owner.pid)
            && self.get("ControlGroup") == Some(cgroup)
    }

    fn stopped(&self, claim: &AttemptClaim) -> bool {
        matches!(self.get("ActiveState"), Some("inactive" | "failed"))
            && self.get("MainPID") == Some("0")
            && match self.get("LoadState") {
                Some("not-found") => {
                    self.get("InvocationID") == Some("") && self.get("ControlGroup") == Some("")
                }
                Some("loaded") => self.managed() && self.invocation() == Some(claim.invocation_id),
                _ => false,
            }
    }
}

fn show(unit: &str) -> Result<Unit, CliError> {
    let mut cmd = Command::new("/usr/bin/systemctl");
    manager_env(&mut cmd)?;
    cmd.args(["--user", "show", "--property=Id,LoadState,ActiveState,MainPID,InvocationID,ControlGroup,KillMode,Delegate,SendSIGKILL,Restart,Type,Transient", "--", unit]);
    parse_show(unit, query(cmd)?.as_bytes())
}

fn parse_show(unit: &str, bytes: &[u8]) -> Result<Unit, CliError> {
    let output = std::str::from_utf8(bytes).map_err(error)?;
    let mut props = BTreeMap::new();
    for line in output.lines() {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| error("invalid manager property"))?;
        if props.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err(error("ambiguous manager property"));
        }
    }
    let result = Unit(props);
    if result.get("Id") != Some(unit) {
        return Err(error("user manager did not resolve the exact unit"));
    }
    Ok(result)
}

pub(super) fn boot_id() -> Result<Uuid, CliError> {
    Uuid::parse_str(
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(error)?
            .trim(),
    )
    .map_err(error)
}

fn stat_birth(pid: u32) -> std::io::Result<(bool, ProcessBirth)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let invalid = || std::io::Error::other("invalid process stat");
    // comm can contain spaces and closing parentheses; fields after it cannot.
    let tail = stat.rsplit_once(") ").ok_or_else(invalid)?.1;
    let zombie = tail.starts_with("Z ") || tail.starts_with("X ");
    let start_ticks = tail
        .split_ascii_whitespace()
        .nth(19)
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    Ok((zombie, ProcessBirth { pid, start_ticks }))
}

pub(super) fn birth(pid: u32) -> Result<ProcessBirth, CliError> {
    match stat_birth(pid).map_err(error)? {
        (false, birth) => Ok(birth),
        (true, _) => Err(error("process already exited")),
    }
}

fn cgroup_of(pid: u32) -> Result<String, CliError> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(error)?;
    let mut lines = text.lines().filter_map(|line| line.strip_prefix("0::"));
    let group = lines.next().ok_or_else(|| error("cgroup v2 is required"))?;
    if lines.next().is_some() {
        return Err(error("ambiguous process cgroup"));
    }
    Ok(group.into())
}

fn group_path(unit: &str, cgroup: &str) -> Result<std::path::PathBuf, CliError> {
    let relative = Path::new(
        cgroup
            .strip_prefix('/')
            .ok_or_else(|| error("invalid scope"))?,
    );
    if relative.file_name().and_then(|n| n.to_str()) != Some(unit)
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        || !cgroup.contains(&format!("/user@{}.service/", uid()))
    {
        return Err(error("not the dedicated user service cgroup"));
    }
    Ok(Path::new("/sys/fs/cgroup").join(relative))
}

pub(super) fn claim(unit: &str) -> Result<(AttemptClaim, String), CliError> {
    let invocation = std::env::var("INVOCATION_ID").map_err(error)?;
    let claim = AttemptClaim {
        invocation_id: Uuid::parse_str(&invocation).map_err(error)?,
        boot_id: boot_id()?,
        uid: uid(),
        owner: birth(std::process::id())?,
    };
    let cgroup = cgroup_of(claim.owner.pid)?;
    group_path(unit, &cgroup)?;
    if !show(unit)?.owns(&claim, &cgroup) {
        return Err(error("owner is not the exact manager invocation"));
    }
    Ok((claim, cgroup))
}

fn process_gone(expected: &ProcessBirth) -> bool {
    match stat_birth(expected.pid) {
        Ok((zombie, birth)) => zombie || &birth != expected,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

pub(super) fn contained(
    unit: &str,
    claim: &AttemptClaim,
    child: Option<&ProcessBirth>,
    cgroup: &str,
) -> bool {
    if claim.uid != uid() {
        return false;
    }
    let Ok(group) = group_path(unit, cgroup) else {
        return false;
    };
    if !show(unit).is_ok_and(|unit| unit.stopped(claim)) {
        return false;
    }
    let Ok(boot) = boot_id() else {
        return false;
    };
    if boot == claim.boot_id
        && (!process_gone(&claim.owner) || child.is_some_and(|birth| !process_gone(birth)))
    {
        return false;
    }
    // A unit's inactive state alone is not proof of no descendants.
    match fs::read_to_string(group.join("cgroup.events")) {
        Ok(text) => text.lines().any(|line| line == "populated 0"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::metadata("/sys/fs/cgroup/cgroup.controllers").is_ok()
                && group
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        }
        Err(_) => false,
    }
}

pub(super) fn stop_owner(unit: &str, claim: &AttemptClaim, cgroup: &str) -> Result<(), CliError> {
    if claim.uid != uid() || claim.boot_id != boot_id()? {
        return Err(error("owner boot/UID changed"));
    }
    group_path(unit, cgroup)?;
    // SAFETY: Linux pidfd_open takes the PID and flags, returning a fresh fd.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, claim.owner.pid, 0) };
    if raw < 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    // SAFETY: the successful syscall returned an owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(i32::try_from(raw).map_err(error)?) };
    if birth(claim.owner.pid)? != claim.owner
        || cgroup_of(claim.owner.pid)? != cgroup
        || !show(unit)?.owns(claim, cgroup)
    {
        return Err(error("cannot stop an unverified invocation"));
    }
    // SAFETY: the pidfd pins the verified birth, not the reusable numeric PID.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(error(err));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_foreign_and_ambiguous_units() {
        let claim = AttemptClaim {
            invocation_id: Uuid::new_v4(),
            boot_id: Uuid::new_v4(),
            uid: uid(),
            owner: ProcessBirth {
                pid: 123,
                start_ticks: 2,
            },
        };
        let unit = "fixture.service";
        let group = format!("/user.slice/user@{}.service/app.slice/{unit}", uid());
        let props = format!("Id={unit}\nLoadState=loaded\nTransient=yes\nType=exec\nKillMode=control-group\nDelegate=no\nSendSIGKILL=yes\nRestart=no\nMainPID=123\nControlGroup={group}\nInvocationID={}\nActiveState=active\n", claim.invocation_id.simple());
        let found = parse_show(unit, props.as_bytes()).unwrap();
        assert!(found.owns(&claim, &group));
        assert!(!found.stopped(&claim));
        let mut foreign = claim.clone();
        foreign.invocation_id = Uuid::new_v4();
        assert!(!found.owns(&foreign, &group));
        assert!(!found.owns(&claim, "/foreign"));
        assert!(parse_show("other.service", props.as_bytes()).is_err());
        assert!(parse_show(unit, format!("{props}MainPID=123\n").as_bytes()).is_err());
        assert!(group_path(unit, &format!("{group}/../{unit}")).is_err());
    }
}
