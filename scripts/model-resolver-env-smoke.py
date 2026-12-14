#!/usr/bin/env python3
"""Linux smoke: python3 scripts/model-resolver-env-smoke.py <taskfleet binary>.

Uses real tmux, workmux and Git on a disposable socket and repository. Only
systemd and the Claude executable are stubs; no account or provider is used.
"""

import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time


KEYS = ("ANTHROPIC_BASE_URL", "CLAUDE_CONFIG_DIR")
STALE = ("https://stale.example.invalid", "/stale config")


def wait(probe):
    until = time.monotonic() + 30
    while time.monotonic() < until:
        value = probe()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError("fixture did not reach expected state")


def smoke(root, binary, tmux, workmux):
    home, state, repo, runtime = (root / name for name in ("home", "state", "repo", "rt"))
    for directory in (home, state, repo, runtime, runtime / "taskfleet"):
        directory.mkdir(mode=0o700)
    key = hashlib.sha256(os.fsencode(state)).hexdigest()[:20]
    socket = runtime / "taskfleet" / f"tmux-{key}.sock"
    manager = root / "systemd-run"
    shutil.copyfile(Path(__file__).resolve().parents[1] /
                    "crates/taskfleet/tests/common/systemd-run-stub.py", manager)
    manager.chmod(0o700)
    env = {
        "HOME": str(home), "USER": "fixture", "PATH": "/usr/bin:/bin", "SHELL": "/bin/sh",
        "TASKFLEET_HOME": str(state), "XDG_RUNTIME_DIR": str(runtime),
        "TMUX_BIN": tmux, "WORKMUX_BIN": workmux, "SYSTEMD_RUN_BIN": str(manager),
        "TASKFLEET_DEATH_GRACE_SECS": "0", "TASKFLEET_AGENT_RETRY_BACKOFF_SECS": "0",
    }

    def run(*args, environment=env, check=True):
        result = subprocess.run(args, cwd=repo, env=environment, capture_output=True,
                                text=True, timeout=40)
        if check:
            assert result.returncode == 0, (args, result.stderr, result.stdout)
        return result

    def pane(*args, **kwargs):
        return run(tmux, "-S", socket, *args, **kwargs)

    def cli(*args, route=None, resolver=False):
        caller = env.copy()
        if route is not None:
            caller.update((k, v) for k, v in zip(KEYS, route) if v is not None)
        if resolver:
            caller["TASKFLEET_MODEL_RESOLVER"] = str(home / "resolve")
        return json.loads(run(binary, *args, "--json", environment=caller).stdout)["data"]

    def create(*args, route, resolver=True):
        id = cli("run", "create", "--kind", "spinoff", "--headless", "--no-hooks",
                 "--source-branch", "main", "--task", "synthetic route fixture", *args,
                 route=route, resolver=resolver)["run_id"]
        ids.append(id)
        return id

    def node(id):
        return json.loads((state / "runs" / id / "nodes" / "n-0001.json").read_text())

    def check_route(model, route):
        for side in ("checked", "started"):
            record = home / f"{side}-{model}"
            wait(record.is_file)
            assert json.loads(record.read_text()) == list(route), record.name

    def reply(model):
        (home / "model").write_text(model)

    def stop_round(id, model):
        cli("node", "round-report", id, "--summary", "fixture round complete")
        (home / f"stop-{model}").touch()
        wait(lambda: node(id).get("worker_exit"))

    shared = f'''#!/usr/bin/python3
import json, os, signal, sys, time
from pathlib import Path
home = Path(__file__).parent
route = [os.environ.get(k) for k in {KEYS!r}]
def observe(side, model):
    target = home / f"{{side}}-{{model}}"
    temporary = target.with_suffix(".tmp")
    temporary.write_text(json.dumps(route))
    temporary.replace(target)
'''
    (home / "resolve").write_text(shared + f'''
request = json.load(sys.stdin)
assert request["harness"] == "claude"
assert Path(request["launch_dir"]).samefile(Path.cwd())
model = (home / "model").read_text()
assert not any(v == stale for v, stale in zip(route, {STALE!r}))
observe("checked", model)
print(json.dumps({{"model": model, "args": ["--model", model]}}))
''')
    (home / "worker").write_text(shared + '''
model = sys.argv[sys.argv.index("--model") + 1]
observe("started", model)
for _ in range(2400):
    if (home / f"stop-{model}").exists():
        sys.exit(0)
    if (home / f"crash-{model}").exists():
        parent = os.getppid()
        assert b"run-worker" in Path(f"/proc/{parent}/cmdline").read_bytes().split(b"\\0")
        os.kill(parent, signal.SIGKILL)
        sys.exit(17)
    time.sleep(0.05)
''')
    for name in ("resolve", "worker"):
        (home / name).chmod(0o700)
    (state / "config.toml").write_text(
        '[profiles.fixture]\ndescription="route smoke"\ncapability="fast"\n'
        'residency="local"\nagents=[{harness="claude",command=['
        + json.dumps(str(home / "worker")) + ']}]\n[profile]\ndefault="fixture"\n')
    run("git", "init", "-qb", "main")
    run("git", "config", "user.name", "Route fixture")
    run("git", "config", "user.email", "fixture@example.invalid")
    run("git", "commit", "--allow-empty", "-qm", "base")
    (repo / ".git/info/exclude").write_text("history/\n")
    ids = []
    try:
        pane("-f", "/dev/null", "new-session", "-d", "-s", "route-fixture",
             "/bin/sleep", "240", environment={**env, **dict(zip(KEYS, STALE))})
        pane("set-option", "-gw", "remain-on-exit", "on")

        reply("create")
        first = ("https://approved.example.invalid", None)
        parent = create("--title", "route parent", route=first)
        check_route("create", first)

        reply("child")
        child = (None, "/approved config")
        create("--title", "route child", "--parent-run-id", parent, "--parent-node-id", "n-0001",
               route=child, resolver=False)
        check_route("child", child)

        reply("retry")
        (home / "crash-create").touch()
        check_route("retry", first)
        wait(lambda: node(parent)["retry_attempts"] == 1)

        reply("first-round")
        resident = create("--title", "route resident", "--resident", "--name", "route-checker",
                          route=first)
        check_route("first-round", first)
        stop_round(resident, "first-round")
        original = node(resident)["tmux_identity"]["pane_id"]

        reply("reused-pane")
        cli("run", "message", resident, "second round", route=child)
        check_route("reused-pane", child)
        assert node(resident)["tmux_identity"]["pane_id"] == original
        stop_round(resident, "reused-pane")
        pane("kill-pane", "-t", original)

        reply("new-window")
        cli("run", "message", resident, "third round", route=(None, None))
        check_route("new-window", (None, None))
        assert node(resident)["tmux_identity"]["pane_id"] != original

        for key, value in zip(KEYS, STALE):
            assert pane("show-environment", "-g", key).stdout.strip() == f"{key}={value}"
        assert not list((state / ".route-env").iterdir())
        for path in (state / "runs").rglob("*"):
            if path.is_file() and not path.is_symlink():
                assert not any(v.encode() in path.read_bytes() for v in (first[0], child[1])), path.name
        print("real tmux: create, child, retry, resident pane reuse and new window honored set/unset route inputs")
    finally:
        for run_id in reversed(ids):
            run(binary, "run", "cancel", run_id, "--json", check=False)
        pane("kill-server", check=False)


if __name__ == "__main__":
    if sys.platform != "linux" or len(sys.argv) != 2:
        sys.exit(__doc__)
    tmux, workmux = map(shutil.which, ("tmux", "workmux"))
    if not tmux or not workmux:
        sys.exit("tmux and workmux are required")
    with tempfile.TemporaryDirectory(prefix="rt-") as temp:
        smoke(Path(temp).resolve(), Path(sys.argv[1]).resolve(), tmux, workmux)
