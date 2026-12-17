#!/usr/bin/env python3
"""Opt-in structured fixture smoke against a real Linux user manager.

Pass the path to a built Taskfleet binary. Uses disposable state and Git, no
models or tmux. Signals only exact process births from this fixture's records.
A failed check retains the disposable directory for inspection.
"""

import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time


PAYLOAD = b"private synthetic release canary\n"
FIXTURE = r"""#!/usr/bin/python3
import json, os, select, subprocess, sys, time
scenario = %r
cap = time.monotonic() + 16
if scenario == 'cancel-held':
    with open('.pre-ready', 'w'): pass
    while time.monotonic() < cap: time.sleep(.025)
    raise SystemExit(4)
os.write(1, b'RE')
os.write(1, b'ADY\n')
assert select.select([0],[],[],9)[0]
initial = json.loads(sys.stdin.buffer.readline())
assert initial['kind'] == 'initial'
with open('.dirty', 'ab') as f: f.write(initial['text'].encode())
if scenario != 'owner-death':
    print(json.dumps({'kind': 'ack', 'id': initial['id'], 'accepted': True}), flush=True)
if scenario in ('owner-death', 'cancel-running', 'cancel-wedged'):
    tool = subprocess.Popen(['/bin/sleep', '30'])
    fields = open('/proc/%%d/stat' %% tool.pid).read().rsplit(') ', 1)[1].split()
    with open('.descendant', 'w') as f: f.write('%%d %%s\n' %% (tool.pid, fields[19]))
os.write(1, b'TOOL_STARTED\n')
if scenario == 'owner-death':
    os.write(1, b'TOOL_FI')
    with open('.partial', 'w'): pass
while not os.path.exists('.finish'):
    if time.monotonic() >= cap: raise SystemExit(5)
    if select.select([0],[],[],.04)[0]:
        received = os.read(0, 4096)
        if received:
            with open('.duplicate', 'wb') as f: f.write(received)
        raise SystemExit(6 if received else 8)
os.write(1, b'TOOL_FINISHED\n')
while not os.path.exists('.exit'):
    if time.monotonic() >= cap: raise SystemExit(7)
    time.sleep(.025)
"""


def wait(test, label, seconds=12):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        try:
            if value := test():
                return value
        except (FileNotFoundError, ProcessLookupError, json.JSONDecodeError):
            pass
        time.sleep(0.04)
    raise AssertionError(f"timeout: {label}")


def process(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
    return fields[0], int(fields[19])


def send_exact(pid, birth, command, sig=signal.SIGKILL):
    fd = os.pidfd_open(pid)
    try:
        assert process(pid)[1] == birth
        argv = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
        assert argv[:len(command)] == [os.fsencode(arg) for arg in command]
        signal.pidfd_send_signal(fd, sig)
    finally:
        os.close(fd)


def gone(pid, birth):
    try:
        lifecycle, current = process(pid)
        return birth != current or lifecycle in ("X", "Z")
    except FileNotFoundError:
        return True


def exercise(root, state, repo, binary, cli, scenario):
    fixture = root / scenario
    fixture.write_text(FIXTURE % scenario)
    fixture.chmod(0o700)
    rid = json.loads(cli("attempt", "create", "--repo", repo, "--source", "main",
                         "--fixture", fixture, "--key", scenario, "--no-hooks",
                         input=PAYLOAD))["run_id"]
    run = state / "runs" / rid
    nodefile = run / "nodes" / "n-0001.json"

    def node():
        return json.loads(nodefile.read_text())

    def attempt():
        return node()["structured_attempt"]

    def contained():
        return attempt()["contained"]

    def owner_signal(sig):
        birth = attempt()["claim"]["owner"]
        send_exact(birth["pid"], birth["start_ticks"], [binary, "attempt", "owner", rid], sig)

    checkout = Path(node()["worktree_path"])
    paused = False
    try:
        if scenario == "reconnect":
            wait(lambda: attempt()["owner_seq"] >= 3, "tool started")
            pid = int((run / "supervisor.pid").read_text().split()[0])
            for actor in (pid, attempt()["claim"]["owner"]["pid"], attempt()["child"]["pid"]):
                for name in ("cmdline", "environ"):
                    assert PAYLOAD.strip() not in Path(f"/proc/{actor}/{name}").read_bytes()
            send_exact(pid, process(pid)[1], [binary, "supervise", rid])
            (checkout / ".finish").touch()
            wait(lambda: attempt()["owner_seq"] >= 4, "observation without supervisor")
            cli("run", "reattach", rid, "--json")
            (checkout / ".exit").touch()
        elif scenario == "owner-death":
            wait(lambda: (checkout / ".partial").exists() and attempt()["owner_seq"] >= 3,
                 "partial frame mid-tool")
            owner_signal(signal.SIGKILL)
        elif scenario == "cancel-held":
            wait(lambda: (checkout / ".pre-ready").exists(), "held before readiness")
            cli("attempt", "cancel", rid)
        else:
            wait(lambda: attempt()["owner_seq"] >= 3, "tool started")
            if scenario == "cancel-wedged":
                owner_signal(signal.SIGSTOP)
                paused = True
            cli("attempt", "cancel", rid)
        wait(contained, "cgroup contained")
        log = (run / "events.jsonl").read_text()
        events = list(map(json.loads, log.splitlines()))
        controls = [e["data"]["fact"] for e in events if e["kind"] == "attempt.control"]
        delivery = [e["data"]["fact"] for e in events if e["kind"] == "attempt.delivery"]
        claims = [d for d in delivery if d["delivery"] == "claim"]
        request, = (d["request"]["id"] for d in delivery if d["delivery"] == "queue")
        receipt = json.loads(cli("attempt", "receipt", rid, request))
        facts = [c["fact"] for c in controls]
        scope, = (c["cgroup"] for c in controls if c["fact"] == "scope")
        cgroup = Path("/sys/fs/cgroup") / scope.lstrip("/")
        assert cgroup.name == attempt()["unit"]
        try:
            assert "populated 0" in (cgroup / "cgroup.events").read_text().splitlines()
        except FileNotFoundError:
            assert not cgroup.exists()
        assert node()["status"] == "pending" and not (checkout / ".duplicate").exists()
        assert PAYLOAD.decode().strip() not in log and log.count('"launch-requested"') == 1
        assert not any(e["kind"].startswith("telemetry.") for e in events)
        if scenario == "cancel-held":
            assert "authorize" not in facts and not claims
            assert not (checkout / ".dirty").exists()
            assert receipt["phase"] == "withdrawn" and not receipt["body_available"]
        else:
            assert len(claims) == 1 and (checkout / ".dirty").read_bytes() == PAYLOAD
            assert receipt["phase"] == ("uncertain" if scenario == "owner-death" else "accepted")
        if scenario == "reconnect":
            assert node()["worker_exit"]["code"] == 0 and "transport-lost" not in facts
        if scenario in ("owner-death", "cancel-wedged"):
            assert node()["worker_exit"] is None and "transport-lost" in facts
        if scenario == "cancel-wedged":
            assert "reconnect-unverified" in facts and "cancelled" in facts
        if scenario in ("owner-death", "cancel-running", "cancel-wedged"):
            pid, birth = map(int, (checkout / ".descendant").read_text().split())
            wait(lambda: gone(pid, birth), "tracked tool process gone")
        assert checkout.is_dir()
        wait(lambda: not (run / "supervisor.pid").exists(), "supervisor exited")
        print(json.dumps({"scenario": scenario, "contained": True, "facts": facts,
                          "worker_exit": node()["worker_exit"]}), flush=True)
    finally:
        if not contained():
            if paused:
                try:
                    owner_signal(signal.SIGCONT)
                except (ProcessLookupError, FileNotFoundError):
                    pass
            cli("attempt", "cancel", rid)
            try:
                cli("run", "reattach", rid, "--json")
            except subprocess.CalledProcessError as error:
                if b"supervisor_already_running" not in error.stderr:
                    raise
            wait(contained, "post-failure containment")


def main():
    if sys.platform != "linux" or len(sys.argv) != 2:
        sys.exit("usage (Linux only): structured-owner-smoke.py /path/to/built/taskfleet")
    binary = Path(sys.argv[1]).resolve(strict=True)
    scratch = Path(os.environ.get("TMPDIR", "/var/tmp")).resolve(strict=True)
    root = Path(tempfile.mkdtemp(prefix="taskfleet-owner-", dir=scratch))
    repo = root / "repo"
    repo.mkdir()
    state = root / "state"
    state.mkdir(mode=0o700)
    env = {"HOME": str(root), "PATH": os.environ["PATH"], "TASKFLEET_HOME": str(state),
           "TASKFLEET_TEST_STRUCTURED_HOME": str(state), "GIT_CONFIG_GLOBAL": "/dev/null",
           "GIT_CONFIG_NOSYSTEM": "1", "TMUX_BIN": "/nonexistent/tmux",
           "WORKMUX_BIN": "/nonexistent/workmux"}
    if "XDG_RUNTIME_DIR" in os.environ:
        env["XDG_RUNTIME_DIR"] = os.environ["XDG_RUNTIME_DIR"]

    def run(*args, **kwargs):
        return subprocess.run(args, env=env, check=True, capture_output=True, timeout=15,
                              **kwargs).stdout

    def cli(*args, **kwargs):
        return run(binary, *args, **kwargs)

    try:
        run("git", "-C", repo, "init", "-q", "--initial-branch=main")
        run("git", "-C", repo, "-c", "user.name=Alice", "-c", "user.email=alice@example.org",
            "commit", "-q", "--allow-empty", "-m", "fixture")
        for name in ("reconnect", "owner-death", "cancel-held", "cancel-running", "cancel-wedged"):
            exercise(root, state, repo, binary, cli, name)
    except BaseException:
        print(f"fixture evidence retained at {root}", file=sys.stderr)
        raise
    else:
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
