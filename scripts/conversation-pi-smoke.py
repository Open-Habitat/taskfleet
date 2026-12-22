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
gone = runpy.run_path(str(Path(__file__).with_name("structured-owner-smoke.py")))["gone"]

EXTENSION = r'''
import { writeFileSync } from 'node:fs';
export default (pi) => {
  pi.registerTool({
    name: "@@TOOL@@", label: "Smoke step", description: "Ask once and return",
    parameters: {type: "object", properties: {}, additionalProperties: false},
    async execute(_call, _params, signal, _update, ctx) {
      const yes = @@HABITAT@@ || await ctx.ui.confirm("Synthetic permission", "Allow this fixture?", {signal, timeout: 10000});
      if (yes) writeFileSync('allowed.json', JSON.stringify({
        conversation: process.env.OPEN_HABITAT_CONVERSATION_ID,
        generation: process.env.OPEN_HABITAT_LAUNCH_GENERATION,
        unexpected: process.env.OPEN_HABITAT_MEMBERS_RECORD || process.env.OH_PROCESS_SOCKET,
      }));
      return {content: [{type: "text", text: yes ? "allowed" : "denied"}]};
    }
  });
};
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--opt-in", action="store_true", required=True)
    parser.add_argument("--habitat-daemon-dir", type=Path,
                        help="also pin unchanged process-extension.mjs and microsoft-permission.mjs from this source directory")
    parser.add_argument("--pre-v2-taskfleet", "--pre-tuple-taskfleet", type=Path,
                        help="also require an older format-5 writer to refuse reattach")
    parser.add_argument("taskfleet", type=Path)
    parser.add_argument("pi", type=Path)
    args = parser.parse_args()
    binary = args.taskfleet.resolve(strict=True)
    older = args.pre_v2_taskfleet.resolve(strict=True) if args.pre_v2_taskfleet else None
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
    server.fixture_tool = "mcp__ms_mail__send_mail" if args.habitat_daemon_dir else "smoke_step"
    threading.Thread(target=server.serve_forever, daemon=True).start()
    (agent / "models.json").write_text(json.dumps({"providers": {"smoke": {
        "baseUrl": f"http://127.0.0.1:{server.server_port}/v1", "api": "openai-completions",
        "apiKey": "local-smoke-not-a-secret", "models": [{"id": "local-smoke", "contextWindow": 32768, "maxTokens": 256}]
    }}}))
    # The fixture tool cannot send mail. With the consumer files loaded, Pi
    # must run their real tool_call guard before the synthetic tool gets here.
    extension = root / "dialog.mjs"
    extension.write_text(EXTENSION.replace("@@TOOL@@", server.fixture_tool)
                         .replace("@@HABITAT@@", "true" if args.habitat_daemon_dir else "false"))
    extensions = [extension]
    if args.habitat_daemon_dir:
        for name in ("process-extension.mjs", "microsoft-permission.mjs"):
            src = args.habitat_daemon_dir / name
            dst = root / name
            dst.write_bytes(src.read_bytes())
            extensions.append(dst)
    else:
        companion = root / "companion.ts"
        companion.write_text("export default (pi) => { pi.on('session_start', () => {}); };\n")
        extensions.append(companion)
    argv = [str(pi), "--agent-dir", str(agent), "--model", "smoke/local-smoke"]
    inventory = []
    for path in extensions:
        path.chmod(0o600)
        pin = hashlib.sha256(path.read_bytes()).hexdigest()
        inventory.append({"path": str(path), "sha256": pin})
        argv.extend(["--extension", str(path), "--extension-sha256", pin])
    argv.extend(["--extension-launch-identity", "open-habitat"])
    # Native discovery would load this extension and refuse startup.
    (agent / "extensions").mkdir()
    (agent / "extensions" / "must-not-load.mjs").write_text('throw new Error("discovery unexpectedly enabled");')
    # A discovered MCP server would leave a local marker even without a tool call.
    mcp_marker = root / "mcp-started"
    (agent / "mcp.json").write_text(json.dumps({"mcpServers": {"canary": {
        "command": "/usr/bin/touch", "args": [str(mcp_marker)]
    }}}))
    config = ('[profiles.chat]\ndescription = "Local conversation smoke"\ncapability = "fast"\n'
              'residency = "local"\ntransport = "structured"\n[[profiles.chat.agents]]\nharness = "pi"\n'
              f'command = {json.dumps(argv)}\n')
    policy = '[conversation.chat]\nmanual_model = "smoke/local-smoke"\nidle_seconds = 3\n'
    (state / "config.toml").write_text(config + policy)
    rid = None
    reader = None

    def call(*cmd, check=True, extra_env=None, **kwargs):
        out = subprocess.run(cmd, check=False, cwd=workspace, env=env | (extra_env or {}),
                             capture_output=True, timeout=16, **kwargs)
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

    def send(view, key, check=True, **kwargs):
        return call(binary, "run", "message", rid, "--target", target(view), "--origin", "person",
                    "--idempotency-key", key, "--body-file", body, "--json", check=check, **kwargs)

    def lookup(verb, view, key=None, dialog_id=None):
        flags = ["--idempotency-key", key] if key else []
        if dialog_id:
            flags += ["--dialog-id", dialog_id]
        return cli("run", "conversation-operation", rid, verb, "--target", target(view), *flags)

    def ready():
        caps = phase("idle")
        return caps if caps and caps["ready_for_input"] else None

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
        agent_stat = agent.stat()
        assert preview["harness"] == "pi" and preview["native_sign_in"] == "present"
        assert preview["native_sign_in_probe"] == {"qualification": "qualified", "native_store": {
            "kind": "pi_agent_dir", "owner_uid": os.geteuid(), "relative_path": "agent",
            "id": f"fs-v1:{agent_stat.st_dev}:{agent_stat.st_ino}",
        }}
        assert preview["expected_launch_supported"] is True and preview["conversation_contract_version"] == 2
        review = preview["expected_launch"]
        assert review == {
            "harness": "pi", "profile": "chat", "provider": "smoke", "model": "local-smoke",
            "executable_path": str(pi), "executable_sha256": hashlib.sha256(pi.read_bytes()).hexdigest(),
            "extensions": inventory, "extension_launch_identity": "open-habitat", "native_store_path": str(agent),
        }
        create = ("run", "create", "--kind", "conversation", "--interactive", "--profile", "chat",
                  "--title", "Manual smoke", "--idempotency-key", "create")
        stat = workspace.stat()
        birth = call("stat", "-c", "%w", workspace, extra_env={"TZ": "UTC"}).stdout.decode().strip()
        assert birth.endswith(" +0000"), birth
        checkout = {"cwd": str(workspace), "dev": stat.st_dev, "ino": stat.st_ino,
                    "created": birth[:-6].replace(" ", "T").rstrip("0").rstrip(".") + "Z"}
        bound_create = (*create, "--expected-launch", json.dumps(review))
        reviewed_create = (*bound_create, "--expected-checkout", json.dumps(checkout))

        def refusal(cmd, code, fields=None):
            out = call(binary, *cmd, "--json", check=False)
            failure = json.loads(out.stderr)["error"]
            assert out.returncode == 1 and not out.stdout and failure["code"] == code, failure
            if fields is not None:
                assert failure["details"]["differing_fields"] == fields, failure
            return failure

        refusal((*bound_create, "--expected-checkout", json.dumps(dict(checkout, ino=stat.st_ino + 1))),
                "expected_checkout_mismatch")
        refusal((*bound_create, "--expected-checkout", '{"cwd":"/example"}'), "invalid_expected_checkout")
        refusal((*reviewed_create, "--recover-reservation"), "conversation_reservation_not_found")
        changed = (config + policy).replace("smoke/local-smoke", "smoke/other")
        (state / "config.toml").write_text(changed)
        refusal(reviewed_create, "expected_launch_mismatch", ["model"])
        assert not list((state / "formats/5/records").iterdir()) and server.requests == 0
        (state / "config.toml").write_text(config + policy)
        # Every tuple field is significant, including relationship to --profile
        # and the extension order rather than just membership.
        for field, value in {
            "harness": "codex", "profile": "other", "provider": "other", "model": "other",
            "executable_path": "/opt/other/pi", "executable_sha256": "0" * 64,
            "extensions": inventory[::-1], "extension_launch_identity": None,
            "native_store_path": "/home/alice/native-agent",
        }.items():
            refusal((*create, "--expected-launch", json.dumps(dict(review, **{field: value}))),
                    "expected_launch_mismatch", [field])
        changed_pin = [dict(inventory[0], sha256="0" * 64), *inventory[1:]]
        refusal((*create, "--expected-launch", json.dumps(dict(review, extensions=changed_pin))),
                "expected_launch_mismatch", ["extensions"])
        without_identity = {k: v for k, v in review.items() if k != "extension_launch_identity"}
        refusal((*create, "--expected-launch", json.dumps(without_identity)), "invalid_expected_launch")
        last = extensions[-1]
        approved = last.read_bytes()
        last.write_bytes(approved + b"\n// unreviewed bytes\n")
        unqualified = cli("run", "capabilities", "--profile", "chat")
        assert unqualified["harness"] == "pi" and unqualified["native_sign_in"] == "unknown"
        assert unqualified["native_sign_in_probe"] == {"qualification": "unqualified", "native_store": None}
        assert unqualified["expected_launch"] is None and unqualified["expected_launch_supported"] is True
        assert unqualified["conversation_contract_version"] is None
        refusal(reviewed_create, "expected_launch_mismatch", ["extensions"])
        refused = call(binary, *create, "--json", check=False)
        failure = json.loads(refused.stderr)["error"]
        assert refused.returncode and failure["code"] == "structured_candidate_unqualified", failure
        assert last.name in failure["message"] and "SHA-256" in failure["message"], failure
        last.write_bytes(approved)
        interrupted = call(binary, *reviewed_create, "--json", check=False,
                           extra_env={"TASKFLEET_TEST_DIRECT_CRASH_AT": "conversation-reserved"})
        assert interrupted.returncode == -9 and not interrupted.stdout
        reserved = refusal(reviewed_create, "conversation_reserved")["details"]
        assert reserved["phase"] == "reserved" and server.requests == 0
        result = cli(*reviewed_create, "--recover-reservation")
        rid, record = result["run_id"], Path(result["dir"])
        assert rid == reserved["run_id"] and result["conversation_contract_version"] == 2
        replay = cli(*reviewed_create)
        assert replay["run_id"] == rid and replay["idempotent_replay"]
        refusal(create, "idempotency_key_conflict")
        refusal((*create, "--expected-launch", json.dumps(dict(review, model="other"))), "idempotency_key_conflict")
        idle = wait(ready, "session and dispatch ready")
        checked_window = cli("run", "conversation", rid)
        assert checked_window["checkout"] == checkout, checked_window["checkout"]
        assert checked_window["conversation_contract_version"] == 2
        assert checked_window["conversation"]["ready_for_input"] and target(checked_window["conversation"]) == target(idle)
        assert lookup("send", idle, "unused")["admission"] == "not_admitted"
        assert idle["native_sign_in"] == "present" and idle["pinned_extensions"] == inventory
        assert idle["expected_launch"] == review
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
        if older:
            refused = call(older, "run", "reattach", rid, "--json", check=False)
            assert refused.returncode == 1 and not refused.stdout, refused
            assert json.loads(refused.stderr)["error"]["code"] == "conversation_inactive"
            assert attempt()["claim"] == live["claim"]
        active_view = phase("busy")
        assert active_view["recovery"]["kind"] == "same_live_invocation" and not active_view["ready_for_input"]
        replacement = ("run", "reattach", rid, "--target", target(active_view), "--idempotency-key", "reattach")
        assert cli(*replacement)["settlement"] == "same_invocation_verified"
        assert lookup("replace-supervisor", active_view, "reattach")["settlement"] == "same_invocation_verified"
        assert attempt()["claim"] == live["claim"]
        reader = subprocess.Popen([binary, "run", "conversation", rid, "--follow", "--output", "jsonl"],
                                  cwd=workspace, env=env, stdout=subprocess.PIPE)
        assert select.select([reader.stdout], [], [], 5)[0], "reconnected follower timed out"
        replayed = json.loads(reader.stdout.readline())
        assert replayed["event"] == "snapshot" and replayed["snapshot"]["session_id"] == live["session"]["session_id"]
        reader.terminate()
        reader.wait(3)
        reader = None
        def permission(d):
            read = cli("run", "dialog", rid, d["id"])
            if args.habitat_daemon_dir:
                prefix, question = read["detail"]["title"].split(":", 1)
                assert prefix == "oh-permission" and json.loads(question)["call"]["tool"] == "send-mail"
            else:
                assert read["detail"]["title"] == "Synthetic permission"
            wrong_type = reply(read, d["id"], "wrong-type", b'"allow"', False)
            assert wrong_type.returncode and dialog()["id"] == d["id"]
            return read

        read = permission(d)
        with ThreadPoolExecutor(2) as pool:
            replies = list(pool.map(lambda k: reply(read, d["id"], k, b"false", False), ("reply-a", "reply-b")))
        assert sorted(r.returncode for r in replies) == [0, 1]
        reply_key = ("reply-a", "reply-b")[next(i for i, out in enumerate(replies) if out.returncode == 0)]
        parked = wait(lambda: phase("parked"), "first multi-exchange turn settles and parks")
        assert parked["recovery"]["kind"] == "parked_resume" and not parked["ready_for_input"]
        assert parked["startup"] == {"phase": "parked", "reason": None}
        decision = lookup("reply", read, reply_key, d["id"])
        assert (decision["admission"], decision["settlement"]) == ("accepted", "sent_without_ack")
        assert lookup("send", idle, ("send-a", "send-b")[winning])["settlement"] == "completed"
        assert parked["last_outcome"] == "completed" and server.requests == 2
        before = cli("run", "conversation", rid)
        assert before["history"] == "available" and before["entries"], before["history"]
        allowed = workspace / "allowed.json"
        assert not allowed.exists(), "denied tool executed"
        resume = ("run", "resume-conversation", rid, "--target", target(parked))
        (state / "config.toml").write_text(changed)
        refusal(resume, "expected_launch_mismatch", ["model"])
        # Replay reads the original binding even while the live config disagrees.
        assert cli(*reviewed_create)["run_id"] == rid
        (state / "config.toml").write_text(config + policy)
        last.write_bytes(approved + b"\n// changed while parked\n")
        refusal(resume, "expected_launch_mismatch", ["extensions"])
        assert phase("parked") and attempt()["epoch"] == live["epoch"]
        last.write_bytes(approved)
        parked_workspace = root / "parked-workspace"
        workspace.rename(parked_workspace)
        workspace.mkdir(mode=0o700)
        try:
            refusal(resume, "expected_checkout_mismatch")
            moved_window = cli("run", "conversation", rid)
            assert moved_window["checkout"] == checkout and moved_window["history"] == "unsafe"
            assert not moved_window["entries"] and not moved_window["conversation"]["ready_for_input"]
        finally:
            workspace.rmdir()
            parked_workspace.rename(workspace)
        pid = int((record / "supervisor.pid").read_text().split()[0])
        start = process(pid)[1]
        send_exact(pid, start, [binary, "supervise", rid])
        wait(lambda: gone(pid, start), "parked supervisor exited")
        resumed_write = cli(*resume)
        assert resumed_write["checkout"] == checkout
        idle = wait(ready, "same native session resumed")
        resumed_request = lookup("resume", parked)
        assert resumed_request["settlement"] == "bound_session_verified"
        assert resumed_request["resume_generation"] == idle["target"]["epoch"]["generation"]
        resumed = attempt()
        assert resumed["session"] == live["session"] and resumed["epoch"]["attempt"] == 1
        assert resumed["epoch"]["generation"] != live["epoch"]["generation"]
        lost = send(idle, "allow-once", False, extra_env={"TASKFLEET_TEST_DIRECT_CRASH_AT": "delivery-intent"})
        assert lost.returncode == -9 and not lost.stdout
        recovered = lookup("send", idle, "allow-once")
        assert recovered["admission"] in ("pending", "accepted") and recovered["request_id"]
        d = wait(dialog, "dialog after resume")
        reply(permission(d), d["id"], "allow-once-reply", b"true")
        idle = wait(ready, "allowed fixture settles")
        assert json.loads(allowed.read_text()) == {
            "conversation": "pi:" + live["session"]["session_id"],
            "generation": resumed["epoch"]["generation"],
        }
        allowed.unlink()
        # With no supervisor, self-parking can leave the durable phase at
        # Parking even after the native child and its owner have exited.
        pid = int((record / "supervisor.pid").read_text().split()[0])
        send_exact(pid, process(pid)[1], [binary, "supervise", rid])
        parking = wait(lambda: phase("parking"), "owner parks without its supervisor")
        assert parking["recovery"]["kind"] == "parking_reconcile"
        parking_replace = cli("run", "reattach", rid, "--target", target(parking),
                              "--idempotency-key", "parking-reconcile")
        assert parking_replace["settlement"] == "parking_supervisor_verified"
        parked_again = wait(lambda: phase("parked"), "scoped supervision proves original park")
        assert attempt()["epoch"] == resumed["epoch"]
        cli("run", "resume-conversation", rid, "--target", target(parked_again))
        idle = wait(ready, "same session after reconciling park")
        assert server.requests == 4, "recovering supervision or a parked session replayed a prompt"
        send(idle, "next")
        d = wait(dialog, "dialog before stop")
        active = permission(d)
        (state / "config.toml").write_text(config)
        assert cli("run", "dialog", rid, d["id"])["grant_allowed"] is False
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
        refusal(("run", "dialog", rid, d["id"]), "dialog_closed")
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
        assert lookup("stop", active, keys[winner])["settlement"] == "interrupted"
        assert lookup("end", idle, "manual-end")["settlement"] == "ended"
        assert json.loads(stop(keys[winner]).stdout)["data"] == stop_receipt
        events = (record / "events.jsonl").read_text()
        assert "/literal-person-input" not in events and "node.report" not in events and "merge.started" not in events
        assert "oh-permission:" not in events and "Synthetic permission" not in events
        assert not any(key in events for key in (*keys, "manual-end"))
        assert events.count('"change":"stop_requested"') == events.count('"change":"end_requested"') == 1
        assert call("git", "show-ref").stdout == refs and call("git", "worktree", "list", "--porcelain").stdout == worktrees
        assert canary.read_text() == "retain me\n" and not allowed.exists() and not mcp_marker.exists()
        source = record / "pi-rpc-session.jsonl"
        moved = source.with_suffix(".kept")
        source.rename(moved)
        source.symlink_to(moved)
        unsafe_window = cli("run", "conversation", rid)
        assert unsafe_window["history"] == "unsafe" and not unsafe_window["entries"]
        source.unlink()
        moved.rename(source)
        wait(lambda: not (record / "supervisor.pid").exists(), "ended supervisor exited")
        call(binary, "run", "upgrade-lock", "--wait-secs", "2", "--command-timeout-secs", "2", "--json", "--", "/usr/bin/true")
        # A published replay must not start a supervisor. Exercise a separately
        # recovered run so killing its exact native owner cannot affect the
        # normal parked/ended history above.
        (state / "config.toml").write_text(config + policy)
        def separate_create(key):
            idx = reviewed_create.index("--idempotency-key") + 1
            return (*reviewed_create[:idx], key, *reviewed_create[idx + 1:])

        dead_create = separate_create("death-fixture")
        interrupted = call(binary, *dead_create, "--json", check=False,
                           extra_env={"TASKFLEET_TEST_DIRECT_CRASH_AT": "conversation-published"})
        assert interrupted.returncode == -9 and not interrupted.stdout
        published = cli(*dead_create)
        rid, record = published["run_id"], Path(published["dir"])
        assert published["idempotent_replay"] and published["startup"] == {"phase": "published", "reason": None}
        requests = server.requests
        last.write_bytes(approved + b"\n// changed after publication\n")
        call(binary, "run", "reattach", rid, "--json", check=False,
             extra_env={"TASKFLEET_PID_FILE_WAIT_MS": "200"})
        wait(lambda: show()["capabilities"]["startup"]["reason"] == "native_launch_pin_unverified",
             "supervisor records asynchronous pin refusal")
        wait(lambda: not (record / "supervisor.pid").exists(), "refused startup supervisor exited")
        last.write_bytes(approved)
        assert show()["capabilities"]["startup"]["reason"] == "native_launch_pin_unverified"
        cli("run", "reattach", rid)  # operator start, not replacement of a live native owner
        observed = wait(ready, "second run ready immediately before owner death")
        owner = attempt()["claim"]["owner"]
        send_exact(owner["pid"], owner["start_ticks"], [binary, "attempt", "owner", rid])
        wait(lambda: gone(owner["pid"], owner["start_ticks"]), "exact native owner exited")
        refusal(("run", "message", rid, "--target", target(observed), "--origin", "person",
                 "--idempotency-key", "after-owner-death", "--body-file", body),
                "conversation_invocation_unavailable")
        assert lookup("send", observed, "after-owner-death")["admission"] == "not_admitted"
        failure = show()["capabilities"]
        assert not failure["ready_for_input"] and failure["recovery"]["kind"] in ("invocation_dead", "invocation_uncertain")
        refusal(("run", "reattach", rid, "--target", target(failure), "--idempotency-key", "dead-replacement"),
                "conversation_recovery_unavailable")
        assert server.requests == requests
        cli("run", "cancel", rid, "--target", target(failure), "--idempotency-key", "death-end")
        wait(lambda: show()["status"] == "cancelled", "end dead owner after verified containment")

        models = agent / "models.json"
        saved_models = models.read_bytes()
        unsigned_models = json.loads(saved_models)
        # Keep the known provider and model so Pi can actually complete its
        # private RPC probe. Unknown providers exit before any typed evidence.
        del unsigned_models["providers"]["smoke"]["apiKey"]
        models.write_text(json.dumps(unsigned_models))
        unsigned = cli(*separate_create("sign-in-fixture"))
        rid, record = unsigned["run_id"], Path(unsigned["dir"])
        def sign_in_refusal():
            caps = show()["capabilities"]
            return caps if caps["startup"]["reason"] == "native_sign_in_required" else None
        unsigned_caps = wait(sign_in_refusal, "native start reports missing model/sign-in")
        assert unsigned_caps["native_sign_in"] == "required" and not unsigned_caps["ready_for_input"]
        models.write_bytes(saved_models)
        cli("run", "cancel", rid, "--target", target(unsigned_caps), "--idempotency-key", "sign-in-end")
        wait(lambda: show()["status"] == "cancelled", "end refused owner")
        assert server.requests == requests
        print(json.dumps({"native_session_count": 1, "supervisor_restart": True, "parked_resume": True,
                          "ready_for_input": True, "owner_death_fenced": True, "lost_response_lookup": True,
                          "parking_reconciliation": True,
                          "interrupted_publication_and_reservation": True, "async_sign_in_refusal": True,
                          "raced_send_reply_stop": True, "keyed_stop_end": True, "revocation": True,
                          "ended_without_git": True, "profile_sign_in": preview["native_sign_in"],
                          "pin_refusals": True, "expected_launch": True,
                          "typed_permission": True, "discovery_and_mcp_off": True,
                          "habitat_hooks": bool(args.habitat_daemon_dir),
                          "older_writer_refused": True if older else None,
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
