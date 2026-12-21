#!/usr/bin/env python3
"""Opt-in Codex dialect smoke. No Taskfleet activation, native login or provider spend."""

import argparse
import contextlib
import hashlib
import http.server
import json
import os
import queue
import signal
import subprocess
import tempfile
import threading
from pathlib import Path


PIN = "0b2e9301d6100dddda3b9d5c80ebaeaa3a2f1962388f2f36f6b96a9f08b1f33f"
MODEL = "fixture-model"


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_error(404)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        if self.path != "/v1/responses" or not 0 < length < 2_000_000:
            self.send_error(400)
            return
        self.rfile.read(length)
        n = len(self.server.requests)
        self.server.requests.append(n)
        if n >= 2:
            self.send_error(400)
            return
        text = f"loopback reply {n + 1}"
        response = dict(id=f"response-{n}", status="completed", output=[])
        item = dict(id=f"message-{n}", type="message", role="assistant", status="in_progress", content=[])
        part = dict(type="output_text", text="", annotations=[])
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for kind, fields in [
            ("response.created", dict(response={**response, "status": "in_progress"})),
            ("response.output_item.added", dict(output_index=0, item=item)),
            ("response.content_part.added", dict(item_id=item["id"], output_index=0, content_index=0, part=part)),
            ("response.output_text.delta", dict(item_id=item["id"], output_index=0, content_index=0, delta=text)),
            ("response.output_item.done", dict(output_index=0, item={**item, "status": "completed", "content": [{**part, "text": text}]})),
            ("response.completed", dict(response=response)),
        ]:
            data = json.dumps({"type": kind, **fields})
            self.wfile.write(f"event: {kind}\ndata: {data}\n\n".encode())


@contextlib.contextmanager
def rpc(binary, workspace, env):
    p = subprocess.Popen([binary, "app-server", "--listen", "stdio://"], cwd=workspace,
                         env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.DEVNULL, text=True, start_new_session=True)
    frames = queue.Queue(maxsize=256)

    def load():
        for row in p.stdout:
            frames.put(json.loads(row), timeout=5)
        frames.put(None, timeout=5)

    threading.Thread(target=load, daemon=True).start()
    count = 0

    def send(method, params=None, notify=False):
        nonlocal count
        count += 1
        row = dict(method=method)
        if params is not None:
            row["params"] = params
        if not notify:
            row["id"] = count
        p.stdin.write(json.dumps(row) + "\n")
        p.stdin.flush()
        return count

    def find(predicate):
        for _ in range(256):
            row = frames.get(timeout=8)
            assert row is not None, "native pipe closed before expected evidence"
            if predicate(row):
                return row
        raise AssertionError("frame budget exceeded")

    def call(method, params, *, expected_error=None):
        key = send(method, params)
        row = find(lambda r: r.get("id") == key and "method" not in r)
        if expected_error is not None:
            assert row.get("error", {}).get("code") == expected_error and "result" not in row
            return None
        assert "result" in row, (method, row.get("error", {}).get("code"))
        return row["result"]

    try:
        init = call("initialize", {"clientInfo": {"name": "taskfleet", "version": "smoke"},
                                   "capabilities": {"experimentalApi": True}})
        assert init["codexHome"] == env["CODEX_HOME"]
        assert init["userAgent"].split()[0] == "taskfleet/0.156.1"
        send("initialized", notify=True)
        yield call, find
        p.stdin.close()
        assert p.wait(timeout=5) == 0
    finally:
        if p.poll() is None:
            os.killpg(p.pid, signal.SIGKILL)
            p.wait(timeout=3)


def smoke(binary, root, taskfleet):
    home, workspace = root / "native", root / "workspace"
    home.mkdir(mode=0o700)
    workspace.mkdir(mode=0o700)
    if taskfleet:
        (root / "config.toml").write_text(f'''
[profiles.chat]
description = "Unsigned Codex fixture"
capability = "fast"
residency = "local"
transport = "structured"
[[profiles.chat.agents]]
harness = "codex"
command = [{json.dumps(str(binary))}]
[conversation.chat]
manual_model = "{MODEL}"
codex_home = {json.dumps(str(home))}
''')
        output = subprocess.run([taskfleet, "run", "capabilities", "--profile", "chat", "--json"],
                                cwd=workspace, capture_output=True, check=True, timeout=5,
                                env={"PATH": "/usr/bin:/bin", "HOME": str(workspace), "TASKFLEET_HOME": str(root)})
        data = json.loads(output.stdout)["data"]
        assert data["harness"] == "codex" and data["native_sign_in"] == "required"
        store = home.stat()
        assert data["native_sign_in_probe"] == {"qualification": "qualified", "native_store": {
            "kind": "codex_home", "owner_uid": os.geteuid(), "relative_path": None,
            "id": f"fs-v1:{store.st_dev}:{store.st_ino}",
        }}
        assert all(data[k] is False for k in ("interactive", "worker", "automated_input"))
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as model:
        model.requests = []
        threading.Thread(target=model.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{model.server_port}/v1"
        env = dict(PATH="/usr/bin:/bin", HOME=str(home), CODEX_HOME=str(home), OPENAI_BASE_URL=url)
        assert subprocess.check_output([binary, "--version"], env=env, timeout=2).strip() == b"codex-cli 0.156.1"
        subprocess.run(["git", "init", "-q", workspace], env=env, check=True, timeout=3)
        (home / "config.toml").write_text(f'''
web_search = "disabled"
[analytics]
enabled = false
[model_providers.fixture]
name = "Taskfleet loopback"
base_url = "{url}"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
''')
        settings = dict(cwd=str(workspace), runtimeWorkspaceRoots=[str(workspace)],
                        model=MODEL, modelProvider="fixture", sandbox="read-only",
                        approvalPolicy="on-request", approvalsReviewer="user")

        def bind(call, method, **extra):
            result = call(method, {**settings, **extra})
            thread = result["thread"]
            assert thread["id"] == thread["sessionId"]
            assert thread["status"]["type"] == "idle" and thread["ephemeral"] is False
            assert thread["cwd"] == settings["cwd"] and result["runtimeWorkspaceRoots"] == settings["runtimeWorkspaceRoots"]
            assert result["sandbox"] == dict(type="readOnly", networkAccess=False)
            for k in ("model", "modelProvider", "approvalPolicy", "approvalsReviewer"):
                assert result[k] == settings[k]
            return thread["id"]

        def prompt(call, find, thread, number):
            text = f"Taskfleet input (literal text follows):\n\n/fixture {number}"
            turn = call("turn/start", {"threadId": thread, "input": [{"type": "text", "text": text, "text_elements": []}]})["turn"]
            result = find(lambda r: r.get("method") == "turn/completed")["params"]
            assert result["threadId"] == thread and result["turn"]["id"] == turn["id"]
            assert result["turn"]["status"] == "completed", result["turn"]["status"]

        with rpc(binary, workspace, env) as (call, find):
            auth = call("account/read", dict(refreshToken=False))
            assert auth["account"] is None and auth["requiresOpenaiAuth"] is True
            thread = bind(call, "thread/start")
            prompt(call, find, thread, 1)
            # The pinned native store will not give a second server a writer
            # for this thread while the original is alive, even between turns.
            with rpc(binary, workspace, env) as (another, _):
                another("thread/resume", {**settings, "threadId": thread, "excludeTurns": True},
                        expected_error=-32600)
        with rpc(binary, workspace, env) as (call, find):
            assert bind(call, "thread/resume", threadId=thread, excludeTurns=True) == thread
            prompt(call, find, thread, 2)
            rows = call("thread/items/list", dict(threadId=thread, limit=20))["data"]
            prompts = [r["item"]["content"][0]["text"] for r in rows if r["item"]["type"] == "userMessage"]
            assert [text.split("\n")[-1] for text in prompts] == ["/fixture 1", "/fixture 2"], prompts
            text = [r["item"]["text"] for r in rows if r["item"]["type"] == "agentMessage"]
            assert text == ["loopback reply 1", "loopback reply 2"], text
        assert model.requests == [0, 1]
        model.shutdown()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--opt-in", action="store_true", required=True)
    parser.add_argument("--taskfleet", type=Path, help="also verify the built CLI profile preview")
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with binary.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != PIN:
            parser.error("wrong executable pin")

    def deadline(*_):
        raise TimeoutError("Codex smoke exceeded its wall-clock cap")

    signal.signal(signal.SIGALRM, deadline)
    signal.alarm(45)
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="codex-smoke-") as temp:
        smoke(binary, Path(temp).resolve(), args.taskfleet.resolve(strict=True) if args.taskfleet else None)
    print("Codex 0.156.1: sign-in required, read-only policy, second writer refused, "
          "two settled loopback turns, fresh-process exact resume")


if __name__ == "__main__":
    main()
