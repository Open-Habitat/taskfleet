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

For a checked launch, Taskfleet gives the resolver and the harness the same
launch-time values of `ANTHROPIC_BASE_URL` and `CLAUDE_CONFIG_DIR`. An unset
input stays unset even when the tmux server has a value. Create, child create,
and resident resume capture these inputs from the invoking process; automatic
retry captures them from its supervisor. Taskfleet does not change the shared
tmux environment or add these values to the resolver JSON or public run state.
The worker does not start if it cannot apply the private handoff. This binds
these inputs, not credentials or the contents of settings files.

For Pi, a caller may already export `PI_CODING_AGENT_DIR` as the exact
absolute default, `$HOME/.pi/agent`, as a running Pi worker can. When `$HOME`
also matches the effective Unix account's home, Taskfleet presents that
spelling as an unset override to the resolver and pins the same absolute
directory in the private pane handoff. A different directory or an alternate
`$HOME` does not qualify: a resolver may derive the home from the account
rather than the caller's environment. If a separately recorded trust directory
would override the checked default at launch, Taskfleet stops instead of
launching against a different directory.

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

A terminal Pi resident's `run message --round-model provider/model` instead checks
explicit argv (`resume_session: null`). The transcript would identify the
previous model, not the one requested. Taskfleet removes the prior Pi model
selectors and sends `--provider provider --model provider/model`. An approval
must return the same `model` pair and both exact Pi selectors, with no competing
model flags. Taskfleet still reopens the original transcript on launch. After
accepting an override, unflagged rounds check the usual recorded candidate
without the transcript and require a pinned reply. Pi can keep the temporary
model in the transcript even after a later round starts on the usual model, if
that round produces no reply. If the recorded candidate never pinned a model,
the resolver selects from its usual defaults; it does not recover the
pre-override model from the transcript.

Exit zero and emit one of these JSON objects on stdout:

```json
{"model":"example/approved","args":["--model","example/approved"]}
```

```json
{"code":"model_unavailable","message":"Choose a different model.","detail":{"provider":"example","model":"original","alternatives":["example/approved"]}}
```

A selection replaces the candidate's **entire** argument vector (not its
executable or harness). Preserve the arguments unrelated to model selection and
include the explicit harness options that pin the concrete model, rather than
allowing the harness to select a default again. `model` is that model's display
identifier, not a second source of launch arguments. Taskfleet adds its own
session and prompt arguments as usual. A refusal code is 1–128 lowercase ASCII
letters, digits, or underscores; `model_resolver_failed` is reserved for
Taskfleet. The message is nonblank, single-line text up to 4096 bytes. `detail`
may be omitted; when present it must be a JSON object no larger than 16 KiB
in either the reply or its compact retained form, with at most 32 nested object
or array levels including the enclosing `detail` object. Its keys and values
are opaque to Taskfleet. Use it for facts the resolver owns, such as a model's
provider, selection source, or eligible alternatives. Do not include secrets:
Taskfleet retains and returns the object to run readers. Invalid detail in an
otherwise valid reply is dropped with a warning in the Taskfleet log; the
refusal still holds.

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

`run show --json` exposes optional `data.manifest.model` (last launched model).
For an explicit one-round choice, `data.resident.round_model` identifies that
choice separately from the recorded selection. A refused resident message
may be retried with the same `--idempotency-key` because it was not accepted
for launch. Once accepted, replay of the key returns the recorded resume (or
its failed/unknown outcome) without launching again. If a launch was accepted
but the command ended without publishing a resume or failure, Taskfleet
cannot tell whether Pi started. A new key cannot clear that uncertainty.
There is no automatic resumption of that resident; verify no process is still
using the transcript before landing preserved work or cancelling the run.
Refusals appear in `data.manifest.model_refusal` on `run show --json` and in
`data.runs[].model_refusal` on `run list --json` and `run wait --json`. A new
policy refusal contains:

```json
{
  "code": "model_unavailable",
  "message": "Choose a different model.",
  "detail": {"alternatives": ["example/approved"]},
  "selection": {
    "harness": "pi",
    "profile": "review",
    "profile_source": "user-default",
    "model_args": ["--model", "example/original"]
  },
  "launch": {"kind": "resume", "round": 2},
  "at": "2026-01-01T00:00:00Z"
}
```

`selection` describes the refused request. On `retry` and `resume`, Taskfleet
passes the last launched argv, which can include a different model than the
profile originally supplied. `profile_source` identifies the configuration
layer that selected the profile, not the source of the model flags. `model_args`
retains explicit model flags (`--model`, `--provider`, `--models` for Pi;
`--model`, `--fallback-model` for Claude) in argument order, but not the rest
of argv. It can be empty if the resolver was asked to choose a default.
`launch.kind` is `create`, `child`, `retry` (with one-based `attempt`), or
`resume` (with one-based resident `round`). A resident's initial `create`
also carries `round: 1`. `at` is the event timestamp. Older records and records
of resolver execution or protocol failures can omit these fields. The error
envelope and its exit codes are unchanged.

A live resident whose next launch was refused has `resident.round_state:
"refused"`; `resident.last_round` still describes the preceding round. A
successful next launch clears `model_refusal`, but `model_refusal_history`
keeps the most recent policy refusal for each of the last eight refused resume
rounds, oldest first, at the same locations on show/list/wait. The field is
omitted when empty. Repeated refusals of the same round replace that round's
entry; the event log retains every recorded refusal.
