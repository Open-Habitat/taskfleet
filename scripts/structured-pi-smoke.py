#!/usr/bin/env python3
"""Opt-in release smoke: real pinned Pi, real systemd user services and Git.

The sole model endpoint is a bounded local scripted SSE peer. No real account,
credentials, or provider spend. An explicitly digest-pinned smoke extension
runs deterministic Git and Taskfleet commands as a native Pi tool.
"""

import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import runpy
import shutil
import signal
import subprocess
import sys
import tempfile
import threading


helpers = runpy.run_path(str(Path(__file__).with_name("structured-owner-smoke.py")))
wait, process, send_exact = (helpers[k] for k in ("wait", "process", "send_exact"))

EXTENSION = r'''
import { writeFileSync, existsSync } from "node:fs";
export default (pi) => {
  let request = "";
  pi.on("before_agent_start", (event) => { request = event.prompt; });
  pi.registerTool({
    name: "smoke_step", label: "Smoke step", description: "Perform one synthetic smoke step",
    parameters: {type: "object", properties: {}, additionalProperties: false},
    async execute(_call, _params, signal, _update, ctx) {
      const checked = async (cmd, ...args) => {
        const result = await pi.exec(cmd, args, {cwd: ctx.cwd, signal, timeout: 12000});
        if (result.code !== 0) throw new Error(`local smoke command ${cmd} failed (${result.code}): ${result.stderr.slice(0, 512)}`);
        return result.stdout.trim();
      };
      const rid = process.env.TASKFLEET_STRUCTURED_WORKER.split(":")[0];
      if (request.includes("smoke-cancel") || request.includes("smoke-interrupt")) {
        writeFileSync("smoke-dirty", "preserve this synthetic edit\n");
        await checked("/usr/bin/sleep", "10");
      } else if (request.includes("smoke-round-one")) {
        writeFileSync("smoke-started", "1\n");
        // Reattach must finish while we are still in this tool call.
        for (let i = 0; i < 160 && !existsSync("smoke-release"); i++) {
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        if (!await ctx.ui.confirm("Synthetic confirmation", "Allow the local fixture write?", {timeout: 10000})) {
          throw new Error("confirmation not granted");
        }
        writeFileSync("round-one.txt", "one\n");
        await checked("git", "add", "round-one.txt");
        await checked("git", "commit", "-qm", "First round");
        await checked("taskfleet", "node", "round-report", rid, "--node", "n-0001", "--summary", "first round complete");
      } else if (request.includes("smoke-round-two")) {
        if (!existsSync("source-advanced.txt")) throw new Error("source rebase missing");
        writeFileSync("round-two.txt", "two\n");
        await checked("git", "add", "round-two.txt");
        await checked("git", "commit", "-qm", "Second round");
        await checked("taskfleet", "run", "merge", rid, "--json");
      } else if (request.includes("smoke-resume-dormant")) {
        await checked("taskfleet", "node", "round-report", rid, "--summary", "revived the same session");
      } else if (request.includes("smoke-report-only")) {
        writeFileSync("smoke-dirty", "report-only edit\n");
        writeFileSync("smoke-report.json", JSON.stringify({success: true, summary: "report only"}));
        await checked("taskfleet", "node", "report", rid, "n-0001", "--from-file", "smoke-report.json");
      } else {
        throw new Error("unexpected smoke scenario");
      }
      return {content: [{type: "text", text: "synthetic step complete"}]};
    }
  });
};
'''


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        size = int(self.headers.get("Content-Length", 0))
        if not (0 < size <= 512 * 1024) or self.server.requests >= 12:
            self.send_error(429)
            return
        self.server.requests += 1
        request = json.loads(self.rfile.read(size))
        tool = getattr(self.server, "fixture_tool", "smoke_step")
        if not any(t.get("function", {}).get("name") == tool
                   for t in request.get("tools", [])):
            self.send_error(400)
            return
        after_tool = request["messages"][-1].get("role") == "tool"
        delta = {"content": "OK"} if after_tool else {"tool_calls": [
            {"index": 0, "id": "call_smoke", "type": "function",
             "function": {"name": tool, "arguments": "{}"}}]}
        chunk = {"id": "chatcmpl-smoke", "object": "chat.completion.chunk",
                 "created": 1, "model": "local-smoke"}
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for choice in ({"index": 0, "delta": {"role": "assistant", **delta}, "finish_reason": None},
                       {"index": 0, "delta": {}, "finish_reason": "stop" if after_tool else "tool_calls"}):
            self.wfile.write(b"data: " + json.dumps({**chunk, "choices": [choice]}).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--opt-in", action="store_true", required=True)
    parser.add_argument("taskfleet", type=Path)
    parser.add_argument("pi", type=Path)
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("Linux user manager required")
    binary = args.taskfleet.resolve(strict=True)
    pi = args.pi.resolve(strict=True)
    scratch = Path(os.environ.get("TMPDIR", "/var/tmp")).resolve(strict=True)
    root = Path(tempfile.mkdtemp(prefix="tf-pi-", dir=scratch))
    state, repo, config = (root / name for name in ("state", "repo", "pi-config"))
    for directory in (state, repo, config):
        directory.mkdir(mode=0o700)
    env = {"HOME": str(root), "TASKFLEET_HOME": str(state), "PATH": "/usr/bin:/bin",
           "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1",
           "TMUX_BIN": "/nonexistent/tmux", "WORKMUX_BIN": "/nonexistent/workmux"}
    if rt := os.environ.get("XDG_RUNTIME_DIR"):
        env["XDG_RUNTIME_DIR"] = rt
    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.requests = 0
    threading.Thread(target=server.serve_forever, daemon=True).start()
    model = {"providers": {"smoke": {"baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
             "apiKey": "local-smoke-not-a-secret", "api": "openai-completions",
             "models": [{"id": "local-smoke", "contextWindow": 32768, "maxTokens": 256}]}}}
    (config / "models.json").write_text(json.dumps(model))
    extension = root / "smoke.ts"
    extension.write_text(EXTENSION)
    extension.chmod(0o600)
    pin = hashlib.sha256(extension.read_bytes()).hexdigest()
    argv = [str(pi), "--agent-dir", str(config), "--model", "smoke/local-smoke",
            "--extension", str(extension), "--extension-sha256", pin]
    (state / "config.toml").write_text('[profiles.rpc]\n'
        'description = "Synthetic local release check"\ncapability = "fast"\nresidency = "local"\n'
        'transport = "structured"\n[[profiles.rpc.agents]]\nharness = "pi"\ntelemetry = "worker-v1"\n'
        f'command = {json.dumps(argv)}\n')
    runs = {}

    def call(*cmd, check=True, extra_env=None, **kwargs):
        return subprocess.run(cmd, check=check, cwd=repo, env={**env, **(extra_env or {})}, capture_output=True,
                              timeout=18, **kwargs)

    def git(*cmd):
        return call("git", *cmd).stdout

    def cli(*cmd, **kwargs):
        return json.loads(call(binary, *cmd, "--json", **kwargs).stdout)["data"]

    def create(text, *flags):
        data = cli("run", "create", "--kind", "spinoff", "--title", "Pi release smoke",
                   "--profile", "rpc", "--headless", "--no-hooks",
                   "--task", text, "--idempotency-key", text, *flags)
        runs[data["run_id"]] = Path(data["dir"])
        assert data["transport"] == "structured" and not data["attach"]["command"]
        return data["run_id"], Path(data["worktree_path"])

    def read(rid, file):
        return json.loads((runs[rid] / file).read_text())

    def attempt(rid):
        return read(rid, "nodes/n-0001.json")["structured_attempt"]

    def busy_dialog(rid):
        return cli("run", "show", rid).get("pending_dialog")

    try:
        git("init", "-q", "--initial-branch=main")
        git("config", "user.name", "Smoke Test")
        git("config", "user.email", "smoke@example.org")
        git("commit", "-qm", "Initial commit", "--allow-empty")
        cli("run", "init-isolated")
        probe = (binary, "run", "create", "--kind", "spinoff", "--title", "Expected refusal",
                 "--profile", "rpc", "--task", "synthetic refusal probe", "--json")
        denied = call(*probe, check=False, extra_env={"SYSTEMD_RUN_BIN": "/nonexistent/systemd-run"})
        assert denied.returncode and json.loads(denied.stderr)["error"]["code"] == "structured_owner_unverified"
        denied = call(*probe, "--tmux-session", "not-used", check=False)
        assert denied.returncode and json.loads(denied.stderr)["error"]["code"] == "structured_placement_unsupported"
        before = git("worktree", "list", "--porcelain")
        denied = call(*probe, "--source-branch", "missing-source", "--no-hooks", check=False)
        assert denied.returncode and git("worktree", "list", "--porcelain") == before
        print(json.dumps({"manager_absent": "refused", "tmux_placement": "refused",
                          "invalid_preparation": "no checkout or worker"}), flush=True)
        rid, wt = create("smoke-round-one", "--resident", "--name", "smoke-pi")
        wait(lambda: (wt / "smoke-started").exists(), "native tool after creator exited")
        a = attempt(rid)
        for pid in (a["claim"]["owner"]["pid"], a["child"]["pid"]):
            for field in ("environ", "cmdline"):
                assert b"smoke-round-one" not in Path(f"/proc/{pid}/{field}").read_bytes()
        assert b"smoke-round-one" not in (runs[rid] / "events.jsonl").read_bytes()
        replay, _ = create("smoke-round-one", "--resident", "--name", "smoke-pi")
        assert replay == rid
        pid_file = runs[rid] / "supervisor.pid"
        pid = int(pid_file.read_text().split()[0])
        send_exact(pid, process(pid)[1], [binary, "supervise", rid])
        (wt / "smoke-release").touch()
        dialog = wait(lambda: busy_dialog(rid), "dialog while supervisor absent")
        cli("run", "reattach", rid)
        assert attempt(rid)["claim"] == a["claim"]
        cli("run", "reply", rid, dialog["id"], "--idempotency-key", "allow-once", input=b"true\n")
        wait(lambda: attempt(rid)["contained"], "first round contained")
        session = attempt(rid)["session"]
        (wt / "smoke-started").unlink()
        (wt / "smoke-release").unlink()
        assert cli("run", "land", rid)["landed"]
        assert git("show", "main:round-one.txt") == b"one\n"
        (repo / "source-advanced.txt").write_text("source moved\n")
        git("add", "source-advanced.txt")
        git("commit", "-qm", "Source advanced")
        receipt = cli("run", "message", rid, "smoke-round-two", "--idempotency-key", "second")
        again = cli("run", "message", rid, "smoke-round-two", "--idempotency-key", "second")
        assert again["request_id"] == receipt["request_id"]
        wait(lambda: read(rid, "manifest.json")["status"] == "done", "terminal merge")
        assert attempt(rid)["session"] == session and attempt(rid)["epoch"]["attempt"] == 1
        assert git("show", "main:round-two.txt") == b"two\n"
        wait(lambda: not wt.exists(), "verified clean merge cleanup")
        print(json.dumps({"resident": "passed", "reattached_same_invocation": True,
                          "dialog": "accepted", "rounds": 2, "session_continuity": True,
                          "git_landed": True, "tmux": False}), flush=True)

        rid, wt = create("smoke-cancel")
        wait(lambda: (wt / "smoke-dirty").exists(), "dirty tool underway")
        cli("run", "cancel", rid)
        wait(lambda: read(rid, "manifest.json")["status"] == "cancelled", "cancel contained")
        assert attempt(rid)["contained"] and (wt / "smoke-dirty").read_bytes() == b"preserve this synthetic edit\n"
        print(json.dumps({"cancellation": "passed", "dirty_edit_preserved": True}), flush=True)

        rid, wt = create("smoke-interrupt", "--resident", "--name", "smoke-idle", "--idle-expiry", "5s")
        wait(lambda: (wt / "smoke-dirty").exists(), "interruptible tool underway")
        assert cli("run", "interrupt", rid)["outcome"] == "interrupt-recorded"
        wait(lambda: attempt(rid)["contained"], "interrupt contained")
        assert cli("run", "show", rid)["resident"]["last_round"]["interrupted"]
        session = attempt(rid)["session"]
        (wt / "smoke-dirty").unlink()
        wait(lambda: cli("run", "show", rid)["resident"]["round_state"] == "dormant", "clean idle expiry")
        assert not wt.exists()
        cli("run", "message", rid, "smoke-resume-dormant", "--idempotency-key", "revive")
        wait(lambda: attempt(rid)["epoch"]["attempt"] == 1 and attempt(rid)["contained"], "revived round completed")
        assert attempt(rid)["session"] == session
        cli("run", "cancel", rid)
        print(json.dumps({"interrupt": "passed", "expiry": "passed", "dormant_resume": "passed"}), flush=True)

        rid, wt = create("smoke-report-only")
        wait(lambda: read(rid, "manifest.json")["status"] == "done", "report-only settlement")
        assert (wt / "smoke-dirty").read_bytes() == b"report-only edit\n"
        print(json.dumps({"report_only": "preserved", "model_requests": server.requests,
                          "provider_spend": 0}), flush=True)
    except BaseException as err:
        if isinstance(err, subprocess.CalledProcessError):
            sys.stderr.buffer.write(err.stderr)
        print(f"local smoke evidence retained at {root}", file=sys.stderr)
        raise
    else:
        for rid in runs:
            wait(lambda: not (runs[rid] / "supervisor.pid").exists(), "supervisor stopped")
        shutil.rmtree(root)
    finally:
        for rid in runs:
            if root.exists():
                call(binary, "run", "cancel", rid, check=False)
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    main()
