#!/usr/bin/env python3
"""Opt-in conversation boundary test with pinned native Pi and a loopback model.

Uses a real Linux user manager, a disposable workspace and no credentials.
All clients are short-lived except one deliberately disconnected JSONL reader.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import runpy
import select
import shutil
import subprocess
import tempfile
import threading


worker = runpy.run_path(str(Path(__file__).with_name("structured-pi-smoke.py")))
wait, process, send_exact, Model = (worker[k] for k in ("wait", "process", "send_exact", "Model"))

EXTENSION = r'''
export default (pi) => {
  pi.registerTool({
    name: "smoke_step", label: "Smoke step", description: "Ask once and return",
    parameters: {type: "object", properties: {}, additionalProperties: false},
    async execute(_call, _params, signal, _update, ctx) {
      const yes = await ctx.ui.confirm("Synthetic confirmation", "Allow this fixture?", {signal, timeout: 10000});
      return {content: [{type: "text", text: yes ? "allowed" : "denied"}]};
    }
  });
};
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--opt-in", action="store_true", required=True)
    parser.add_argument("taskfleet", type=Path)
    parser.add_argument("pi", type=Path)
    args = parser.parse_args()
    binary = args.taskfleet.resolve(strict=True)
    pi = args.pi.resolve(strict=True)
    root = Path(tempfile.mkdtemp(prefix="tf-chat-", dir=os.environ.get("TMPDIR", "/var/tmp")))
    state, workspace, agent = (root / n for n in ("state", "workspace", "agent"))
    for path in (state, workspace, agent):
        path.mkdir(mode=0o700)
    env = {"HOME": str(root), "TASKFLEET_HOME": str(state), "PATH": "/usr/bin:/bin",
           "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1",
           "TMUX_BIN": "/nonexistent/tmux", "WORKMUX_BIN": "/nonexistent/workmux"}
    if rt := os.environ.get("XDG_RUNTIME_DIR"):
        env["XDG_RUNTIME_DIR"] = rt
    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.requests = 0
    threading.Thread(target=server.serve_forever, daemon=True).start()
    (agent / "models.json").write_text(json.dumps({"providers": {"smoke": {
        "baseUrl": f"http://127.0.0.1:{server.server_port}/v1", "api": "openai-completions",
        "apiKey": "local-smoke-not-a-secret", "models": [{"id": "local-smoke", "contextWindow": 32768, "maxTokens": 256}]
    }}}))
    extension = root / "dialog.ts"
    extension.write_text(EXTENSION)
    extension.chmod(0o600)
    argv = [str(pi), "--agent-dir", str(agent), "--model", "smoke/local-smoke", "--extension", str(extension),
            "--extension-sha256", hashlib.sha256(extension.read_bytes()).hexdigest()]
    config = ('[profiles.chat]\ndescription = "Local conversation smoke"\ncapability = "fast"\n'
              'residency = "local"\ntransport = "structured"\n[[profiles.chat.agents]]\nharness = "pi"\n'
              f'command = {json.dumps(argv)}\n')
    policy = '[conversation.chat]\nmanual_model = "smoke/local-smoke"\nidle_seconds = 3\n'
    (state / "config.toml").write_text(config + policy)
    rid = None
    reader = None

    def call(*cmd, check=True, **kwargs):
        out = subprocess.run(cmd, check=False, cwd=workspace, env=env, capture_output=True, timeout=16, **kwargs)
        if check and out.returncode:
            raise AssertionError(out.stderr.decode(errors="replace"))
        return out

    def cli(*cmd, **kwargs):
        return json.loads(call(binary, *cmd, "--json", **kwargs).stdout)["data"]

    def show():
        return cli("run", "show", rid)

    def phase(name):
        view = show().get("capabilities", {})
        return view if view.get("state", {}).get("phase") == name else None

    def target(view):
        return json.dumps(view["target"])

    def send(view, key, check=True):
        return call(binary, "run", "message", rid, "--target", target(view), "--origin", "person",
                    "--idempotency-key", key, "--body-file", body, "--json", check=check)

    def attempt():
        return json.loads((record / "nodes/n-0001.json").read_bytes())["structured_attempt"]

    def reply(view, d, key, value, check=True):
        return call(binary, "run", "reply", rid, d, "--target", target(view), "--origin", "person",
                    "--idempotency-key", key, "--json", input=value, check=check)

    def dialog():
        return show().get("pending_dialog")

    try:
        call("git", "init", "-q", "--initial-branch=main")
        call("git", "-c", "user.name=Smoke", "-c", "user.email=smoke@example.org", "commit", "-qm", "Initial", "--allow-empty")
        refs = call("git", "show-ref").stdout
        worktrees = call("git", "worktree", "list", "--porcelain").stdout
        canary = workspace / "local.txt"
        canary.write_text("retain me\n")
        body = root / "input"
        body.write_text("/literal-person-input\n")
        body.chmod(0o600)
        cli("run", "init-isolated")
        preview = cli("run", "capabilities", "--profile", "chat")
        assert preview["interactive"] and not preview["automated_input"], preview
        create = ("run", "create", "--kind", "conversation", "--interactive", "--profile", "chat",
                  "--title", "Manual smoke", "--idempotency-key", "create")
        result = cli(*create)
        rid, record = result["run_id"], Path(result["dir"])
        assert cli(*create)["run_id"] == rid
        idle = wait(lambda: phase("idle"), "session ready")
        assert idle["native_sign_in"] == "present"
        reader = subprocess.Popen([binary, "run", "conversation", rid, "--follow", "--output", "jsonl"],
                                  cwd=workspace, env=env, stdout=subprocess.PIPE)
        assert select.select([reader.stdout], [], [], 5)[0], "initial follower snapshot timed out"
        assert json.loads(reader.stdout.readline())["event"] == "snapshot"
        with ThreadPoolExecutor(2) as pool:
            races = list(pool.map(lambda key: send(idle, key, check=False), ("send-a", "send-b")))
        assert sorted(r.returncode for r in races) == [0, 1]
        winning = next(i for i, r in enumerate(races) if r.returncode == 0)
        req = json.loads(races[winning].stdout)["data"]["request_id"]
        assert json.loads(send(idle, ("send-a", "send-b")[winning]).stdout)["data"]["request_id"] == req
        live = attempt()
        d = wait(dialog, "first dialog")
        assert select.select([reader.stdout], [], [], 5)[0], "follower replacement timed out"
        assert json.loads(reader.stdout.readline())["event"] == "replace"
        reader.terminate()
        reader.wait(3)
        reader = None
        pid = int((record / "supervisor.pid").read_text().split()[0])
        send_exact(pid, process(pid)[1], [binary, "supervise", rid])
        cli("run", "reattach", rid)
        assert attempt()["claim"] == live["claim"]
        reader = subprocess.Popen([binary, "run", "conversation", rid, "--follow", "--output", "jsonl"],
                                  cwd=workspace, env=env, stdout=subprocess.PIPE)
        assert select.select([reader.stdout], [], [], 5)[0], "reconnected follower timed out"
        replayed = json.loads(reader.stdout.readline())
        assert replayed["event"] == "snapshot" and replayed["snapshot"]["session_id"] == live["session"]["session_id"]
        reader.terminate()
        reader.wait(3)
        reader = None
        read = cli("run", "dialog", rid, d["id"])
        with ThreadPoolExecutor(2) as pool:
            replies = list(pool.map(lambda k: reply(read, d["id"], k, b"true", False), ("reply-a", "reply-b")))
        assert sorted(r.returncode for r in replies) == [0, 1]
        parked = wait(lambda: phase("parked"), "first multi-exchange turn settles and parks")
        assert parked["last_outcome"] == "completed" and server.requests == 2
        before = cli("run", "conversation", rid)
        assert before["history"] == "available" and before["entries"], before["history"]
        cli("run", "resume-conversation", rid, "--target", target(parked))
        idle = wait(lambda: phase("idle"), "same native session resumed")
        assert attempt()["session"] == live["session"] and attempt()["epoch"]["attempt"] == 1
        send(idle, "next")
        d = wait(dialog, "dialog after resume")
        active = cli("run", "dialog", rid, d["id"])
        (state / "config.toml").write_text(config)
        denied = reply(active, d["id"], "withdrawn-grant", b"true", False)
        assert denied.returncode and json.loads(denied.stderr)["error"]["code"] == "conversation_policy_denied"
        # Preview cannot commit Stop. Revocation does not disable real Stop.
        preview_stop = call(binary, "run", "interrupt", rid, "--target", target(active),
                            "--idempotency-key", "preview-stop", "--dry-run", "--json", check=False)
        assert preview_stop.returncode and dialog()["id"] == d["id"]

        def stop(key):
            return call(binary, "run", "interrupt", rid, "--target", target(active),
                        "--idempotency-key", key, "--json", check=False)

        keys = ("stop-a", "stop-b")
        with ThreadPoolExecutor(2) as pool:
            stopped = list(pool.map(stop, keys))
        assert sorted(r.returncode for r in stopped) == [0, 1]
        winner = next(i for i, out in enumerate(stopped) if out.returncode == 0)
        stop_receipt = json.loads(stopped[winner].stdout)["data"]
        assert stop_receipt["phase"] == "stopping" and stop_receipt["receipt_seq"] > 0
        idle = wait(lambda: phase("idle"), "native stop drained")
        assert idle["last_outcome"] == "interrupted", idle
        assert json.loads(stop(keys[winner]).stdout)["data"] == stop_receipt
        for command, view in [("interrupt", idle), ("cancel", active)]:
            conflict = call(binary, "run", command, rid, "--target", target(view),
                            "--idempotency-key", keys[winner], "--json", check=False)
            assert conflict.returncode and json.loads(conflict.stderr)["error"]["code"] == "delivery_key_conflict"
        conflict = send(idle, keys[winner], False)
        assert conflict.returncode and json.loads(conflict.stderr)["error"]["code"] == "delivery_key_conflict"
        assert send(idle, "revoked", False).returncode
        after = cli("run", "conversation", rid)
        assert after["session_id"] == before["session_id"] and len(after["entries"]) > len(before["entries"])
        assert [row["id"] for row in after["entries"][:len(before["entries"])]] == [row["id"] for row in before["entries"]]
        assert call(binary, "run", "merge", rid, "--json", check=False).returncode
        cross_action = call(binary, "run", "cancel", rid, "--target", target(idle),
                            "--idempotency-key", "next", "--json", check=False)
        assert cross_action.returncode and json.loads(cross_action.stderr)["error"]["code"] == "delivery_key_conflict"
        end = ("run", "cancel", rid, "--target", target(idle), "--idempotency-key", "manual-end")
        with ThreadPoolExecutor(2) as pool:
            end_receipt, other = pool.map(lambda _: cli(*end), range(2))
        assert end_receipt == other
        assert end_receipt["phase"] == "ending" and end_receipt["receipt_seq"] > stop_receipt["receipt_seq"]
        wait(lambda: show()["status"] == "cancelled", "end with verified containment")
        assert attempt()["contained"] and cli(*end) == end_receipt
        assert json.loads(stop(keys[winner]).stdout)["data"] == stop_receipt
        events = (record / "events.jsonl").read_text()
        assert "/literal-person-input" not in events and "node.report" not in events and "merge.started" not in events
        assert not any(key in events for key in (*keys, "manual-end"))
        assert events.count('"change":"stop_requested"') == events.count('"change":"end_requested"') == 1
        assert call("git", "show-ref").stdout == refs and call("git", "worktree", "list", "--porcelain").stdout == worktrees
        assert canary.read_text() == "retain me\n"
        source = record / "pi-rpc-session.jsonl"
        moved = source.with_suffix(".kept")
        source.rename(moved)
        source.symlink_to(moved)
        refusal = cli("run", "conversation", rid)
        assert refusal["history"] == "unsafe" and not refusal["entries"]
        source.unlink()
        moved.rename(source)
        wait(lambda: not (record / "supervisor.pid").exists(), "ended supervisor exited")
        call(binary, "run", "upgrade-lock", "--wait-secs", "2", "--command-timeout-secs", "2", "--json", "--", "/usr/bin/true")
        print(json.dumps({"native_session_count": 1, "supervisor_restart": True, "parked_resume": True,
                          "raced_send_reply_stop": True, "keyed_stop_end": True, "revocation": True,
                          "ended_without_git": True, "profile_sign_in": preview["native_sign_in"],
                          "loopback_model_requests": server.requests}))
    finally:
        if reader is not None and reader.poll() is None:
            reader.kill()
            reader.wait(3)
        if rid:
            current = show().get("capabilities", {})
            if current.get("state", {}).get("phase") not in ("ending", "ended"):
                call(binary, "run", "cancel", rid, "--target", target(current),
                     "--idempotency-key", "cleanup-end", "--json", check=False)
            if show()["status"] != "cancelled":
                wait(lambda: show()["status"] == "cancelled", "smoke cleanup")
        server.shutdown()
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
