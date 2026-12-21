#!/usr/bin/env python3
"""Opt-in native Antigravity ACP v1 smoke. Never logs in or sends a prompt."""

import argparse
import hashlib
import json
import os
import signal
import subprocess
import tempfile
from pathlib import Path


PIN = "ac7c7ffdd49aad6a38cf7c71177782c29d2e8d6d7c7508951ba8674cca3dfb16"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--opt-in", type=Path, required=True, metavar="PINNED_AGY")
    parser.add_argument("--taskfleet", type=Path, help="also verify the built CLI profile preview")
    args = parser.parse_args()
    binary = args.opt_in.resolve(strict=True)
    with binary.open("rb") as f:
        assert hashlib.file_digest(f, "sha256").hexdigest() == PIN, "not the pinned Linux x64 CLI"
    with tempfile.TemporaryDirectory(prefix="agy-unsigned-") as temp:
        root = Path(temp)
        home = root / "home"
        home.mkdir(mode=0o700)
        cwd = root / "work"
        cwd.mkdir(mode=0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(home),
               "DBUS_SESSION_BUS_ADDRESS": "unix:path=/dev/null"}

        def run(argv, input_bytes=b""):
            with subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                  start_new_session=True) as peer:
                try:
                    stdout, stderr = peer.communicate(input_bytes, timeout=8)
                    return peer.returncode, stdout, stderr
                finally:
                    try:
                        os.killpg(peer.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass

        code, stdout, _ = run([binary, "--version"])
        assert code == 0 and stdout.strip() == b"1.5.28"
        code, _, stderr = run([binary, "login", "--status"])
        assert code == 1 and b"Error: not signed in;" in stderr

        def rpc(method, params):
            lines = [{"jsonrpc": "2.0", "id": 1, "method": "initialize",
                      "params": {"protocolVersion": 1, "clientCapabilities": {}}},
                     {"jsonrpc": "2.0", "id": 2, "method": method, "params": params}]
            req = b"".join(json.dumps(row).encode() + b"\n" for row in lines)
            code, out, _ = run([binary, "acp"], req)
            assert code == 0 and len(out) < 65536, "native ACP transport failed"
            rows = {r["id"]: r for r in map(json.loads, out.splitlines()) if "id" in r}
            assert rows[1]["result"]["protocolVersion"] == 1
            assert rows[1]["result"]["agentCapabilities"]["loadSession"] is True
            assert rows[1]["result"]["agentInfo"]["version"] == "1.5.28"
            assert "result" not in rows[2], "unsigned session unexpectedly opened"
            return rows[2]["error"]

        params = {"cwd": str(cwd), "mcpServers": []}
        err = rpc("session/load", {**params, "sessionId": "missing-unsigned-fixture"})
        assert isinstance(err["code"], int)
        err = rpc("session/new", params)
        assert err["code"] == -32000 and err["message"] == "Authentication required"
        if args.taskfleet:
            env["TASKFLEET_HOME"] = str(root)
            (root / "config.toml").write_text(f'''
[profiles.chat]
description = "Unsigned Antigravity fixture"
capability = "fast"
residency = "local"
transport = "structured"
[[profiles.chat.agents]]
harness = "agy"
command = [{json.dumps(str(binary))}]
[conversation.chat]
manual_model = "native-default"
agy_home = {json.dumps(str(home))}
private_owner_only = true
''')
            code, out, _ = run([args.taskfleet.resolve(strict=True), "run", "capabilities", "--profile", "chat", "--json"])
            assert code == 0, "profile preview failed"
            data = json.loads(out)["data"]
            assert data["harness"] == "acp" and data["native_sign_in"] == "required"
            store = home.stat()
            assert data["native_sign_in_probe"] == {"qualification": "qualified", "native_store": {
                "kind": "agy_home", "owner_uid": os.geteuid(), "relative_path": ".",
                "id": f"fs-v1:{store.st_dev}:{store.st_ino}",
            }}
            assert all(data[k] is False for k in ("interactive", "worker", "automated_input"))
        print("Antigravity 1.5.28 ACP v1: load advertised, missing unsigned load unavailable, sign-in required, no prompt sent")


if __name__ == "__main__":
    main()
