# Pre-launch model resolver

Set `TASKFLEET_MODEL_RESOLVER` to the absolute path of a trusted executable in the
launching environment. Taskfleet runs it directly, as the same user, in the
worker's launch directory. Neither repository configuration nor profiles can
name the resolver. With no resolver, Taskfleet does not check or pin a model.

The check runs before every Taskfleet-owned harness launch: initial create
(including fan-out children), automatic retry, and the next resident round.
Dry-run, caller-owned runs, in-place messages, and reattaching a supervisor do
not launch a harness. An explicit child inherits its parent's recorded resolver;
a run keeps its resolver for retries and rounds even if the caller's environment
changes. A run that has no recorded resolver can adopt one from the environment
on its next launch. Keep the executable and any configuration it needs available
to the detached supervisor as well as to the initial caller.

## Wire contract (version 1)

The executable takes no command-line arguments and should treat the checkout as
read-only. Taskfleet writes a single JSON object to stdin, terminated by a newline:

```json
{
  "schema_version": 1,
  "harness": "pi",
  "profile": "review",
  "executable": "/home/alice/bin/pi",
  "args": ["--model", "example/original"],
  "launch_dir": "/home/alice/worktrees/review",
  "interaction": "autonomous",
  "resume_session": null
}
```

`args` is the candidate argument vector after profile and workspace fallback
selection, or the last launched argument vector on retry and resident resume.
It does not include Taskfleet's session, prompt, or telemetry arguments. A
resident resume names its exact session in `resume_session`: Pi supplies
`{"harness":"pi","session_id":"…","path":"/absolute/session.jsonl"}`;
Claude supplies `{"harness":"claude","session_id":"…"}`. The check runs before
the resident's rebase, so a refused round cannot leave a conflicted rebase in
its predecessor's checkout.

Exit zero and emit one of these JSON objects on stdout:

```json
{"model":"example/approved","args":["--model","example/approved"]}
```

```json
{"code":"model_interactive_only","message":"This model is for chat only."}
```

A selection replaces the candidate's **entire** argument vector (not its
executable or harness). Preserve the arguments unrelated to model selection and
include the explicit harness options that pin the concrete model, rather than
allowing the harness to select a default again. `model` is that model's display
identifier, not a second source of launch arguments. Taskfleet adds its own
session and prompt arguments as usual. A refusal code is 1–128 lowercase ASCII
letters, digits, or underscores; `model_resolver_failed` is reserved for
Taskfleet. The message is nonblank, single-line text up to 4096 bytes.

A missing executable, timeout (10 seconds), nonzero exit, reply over 64 KiB,
or invalid reply fails closed. Taskfleet does not interpret resolver stderr or
fall back to another candidate on rejection. Resolver selection is a trusted
same-user integration, not a sandbox against the worker account.

## Read and error envelopes

A resolver refusal returns its `code` and `message` verbatim in the normal
Taskfleet error envelope (exit 1). Resolver execution and protocol failures
return `model_resolver_failed` (exit 2). Both include `error.details.run_id`.
A refused create retains a failed run with no node or supervisor, no live child
edge, and the same policy refusal on replay with the same idempotency key. If
the resolver could not complete its check, the failed run remains readable but
the caller can use the same key to try again. A refused automatic retry does not
launch a replacement. A refused resident round leaves its predecessor's report,
native session, and landing authority intact.

`run show --json` exposes optional `data.manifest.model` (last launched model)
and `data.manifest.model_refusal` (`{code,message}`); `run list --json` exposes
the same fields on each `data.runs[]` row. A live resident whose next launch was
refused has `resident.round_state: "refused"`; the optional `resident.last_round`
still describes the preceding round. A successful new launch clears the
current refusal; the event log retains it.
