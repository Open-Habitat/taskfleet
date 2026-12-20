# Terminal-free Pi workers on Linux

Select a user-owned profile with `transport = "structured"` to run a Taskfleet-owned autonomous Pi worker without tmux or Workmux. Other profiles and existing runs keep their recorded transport. Ordinary interactive spinoffs still use terminal profiles; this is not a conversation or an isolation/sandbox setting.

## Configure and launch

Use a compatible format-5 writer and a private state home (see [upgrade admission](UPGRADE-ADMISSION.md)). The Linux user manager and its client must both support systemd 254 or newer. The first supported tuple is the standalone Pi **1.10.0 Linux x86-64** release executable, whose SHA-256 is `751cbf0ae60a3783a90c9490798cfdd79fa2e49fda1125ea8a87658af6a1b4f2`. Extract the release archive and point at the actual executable; a shell shim, a PATH name, or an executable reporting the same version is not a substitute.

In the Taskfleet home's `config.toml`:

```toml
[profiles.pi-rpc]
description = "Pi workers without a terminal"
capability = "capable"
residency = "remote"
transport = "structured"

[[profiles.pi-rpc.agents]]
harness = "pi"
telemetry = "worker-v1"
command = ["/opt/pi-1.10.0/pi", "--agent-dir", "/home/alice/.pi/agent", "--model", "provider/model"]
```

Use a real native Pi provider/model and a private, canonical native agent directory (0700). Select a route authorized for automated workers. Taskfleet never copies or reads credentials; Pi accesses its own native store. If the configured model is not available in the startup handshake, the worker reports `sign-in-required` and submits no brief. Where Open Habitat manages sign-in, sign in through its Settings rather than relaying credentials through Taskfleet.

Every candidate must qualify, even a candidate that would never be selected. Project trust is denied, and discovered extensions and MCP are disabled. An operator may explicitly approve one standalone, private `.ts` extension by appending `"--extension", "/absolute/private/extension.ts", "--extension-sha256", "<sha256>"` to argv. Only approve self-contained extensions without competing delivery or telemetry hooks. Its digest and the executable pin are checked again on launch. Native user settings and a trusted repository's direct checkout setup are not sandboxes. Use `--no-hooks` to skip Taskfleet's checkout setup hooks.

```sh
taskfleet doctor --json
taskfleet run create --kind spinoff --title 'Check the fixtures' \
  --profile pi-rpc --headless --no-hooks --idempotency-key fixture-check \
  --prompt-file ./worker-brief.md --json
```

`--headless` is optional and means no display here. Explicit tmux placement, Workmux layouts, blanket Pi approval and model overrides are rejected. A create response names the published run and initial request, not proof Pi received the brief. Inspect `run show`, `run wait`, and `run receipt`. If the creator loses its reply, retry the same create key to look up the run. `run reattach` repairs supervisor loss; it does not replace the RPC owner or resend claimed input. If preparation fails after recording its checkout intent, inspect the staging evidence rather than trying another key blindly. An unconfirmed manager start blocks settlement until the recorded invocation can be checked; it is not permission to start a second owner.

## Finish or resume

There is no terminal attachment. Use `run dialog` to read a pending native dialog and `run reply` with a stable key and typed JSON on stdin. The native dialog is separate from questions the agent explicitly asks with `node ask`.

- `run merge` is the worker's terminal Git settlement. A report without a merge does not authorize removal. Cancellation preserves the work; after fencing a live attempt, `run cancel` can return before the supervisor has verified shutdown.
- A resident ends its current round with `node round-report`. `run interrupt` records an interrupted round before stopping it. Wait for verified containment before `run land` or the next `run message`. Retry a timed-out `run message` with its original `--idempotency-key`; a new key is another operation. The next round rebases onto the recorded source and opens the same native Pi session. Only a landed, clean resident checkout can expire; history and the branch remain.
- To roll back for new runs, select a profile with no `transport` field (or `transport = "terminal"`). Drain existing structured attempts with a compatible writer. Upgrade admission refuses unsettled structured runs (including waiting residents), ambiguous starts and unfinished teardown. Do not downgrade against their store or move its evidence.

For qualification on a disposable Linux host, run `scripts/structured-pi-smoke.py --opt-in <built-taskfleet> <pinned-pi>`. It uses real Pi, Git and user-manager services with a bounded loopback model endpoint, no real credentials or provider spend, and no tmux. A passing harness smoke is not a claim about a particular provider account.
