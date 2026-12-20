// Internal protocol shared by conversation and worker owners. No SDK frame,
// credential, hook stderr or permission answer is forwarded as telemetry.
import { randomUUID } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';

export const REVISION = 'claude-agent-sdk-v1';
export const CLAUDE = '2.1.330';
const MAX_DIALOG = 24 * 1024;
// Match the owner's active-dialog journal limit.
const MAX_PENDING = 8;
const VERSION_MODE = 'default';
const TIMEOUT = 60_000;

export const uuid = value => typeof value === 'string' &&
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(value);
const identity = x => typeof x === 'string' && x.length > 0 && x.length <= 256;
const plain = x => x !== null && typeof x === 'object' && !Array.isArray(x);
const bounded = (x, n) => typeof x === 'string' && x.trim().length > 0 && x.length <= n;
const deny = () => ({ behavior: 'deny', message: 'Taskfleet did not authorize this action.' });
const hookDeny = () => ({ hookSpecificOutput: { hookEventName: 'PreToolUse', permissionDecision: 'deny' } });

export function questions(input) {
  const qs = input?.questions;
  if (!Array.isArray(qs) || qs.length < 1 || qs.length > 4) return null;
  const seen = new Set();
  for (const q of qs) {
    if (!plain(q) || !bounded(q.question, 512) || seen.has(q.question) ||
        typeof q.multiSelect !== 'boolean' || !Array.isArray(q.options) ||
        q.options.length < 2 || q.options.length > 4 ||
        q.options.some(o => !plain(o) || !bounded(o.label, 128)) ||
        new Set(q.options.map(o => o.label)).size !== q.options.length) return null;
    seen.add(q.question);
  }
  return qs.map(q => ({ question: q.question, multiple: q.multiSelect,
    options: q.options.map(o => o.label) }));
}

// Only exact offered choices; the native tool expects choices joined with ', '.
// Refuse ambiguous labels rather than silently changing the selected option.
function questionAnswer(input, offered, answer) {
  if (!plain(answer) || Object.keys(answer).length !== 1 || !plain(answer.answers) ||
      Object.keys(answer.answers).length !== offered.length) return deny();
  const pairs = [];
  for (const { question, multiple, options } of offered) {
    if (!Object.hasOwn(answer.answers, question)) return deny();
    const selected = answer.answers[question];
    if (!Array.isArray(selected) || selected.length < 1 || (!multiple && selected.length !== 1) ||
        new Set(selected).size !== selected.length ||
        selected.some(o => !options.includes(o) || o.includes(','))) return deny();
    pairs.push([question, selected.join(', ')]);
  }
  return { behavior: 'allow', updatedInput: { ...input, answers: Object.fromEntries(pairs) } };
}

export async function connect({ sdk, launch, start, emit, stop, mcpServers }) {
  const { session, resume, role, subscription, model } = start;
  if (!uuid(session) || typeof resume !== 'boolean' || typeof subscription !== 'boolean' ||
      !['interactive', 'worker'].includes(role) || !bounded(model, 128)) throw Error('start');
  const { cwd } = launch;
  if (resume) {
    const info = await sdk.getSessionInfo(session, { dir: cwd });
    if (info?.sessionId !== session || info.cwd !== cwd) throw Error('resume');
  }
  let ready = false, closed = false, turn = null, query, nextMessage, wake;
  const asks = new Map(), pending = new Map(), tools = new Set(), tasks = new Set();
  let background = new Set();
  const shutdown = () => {
    if (closed) return;
    closed = true;
    ready = false;
    for (const dialog of pending.values()) dialog.finish(deny());
    wake?.();
    query?.close();
  };
  const fail = () => { shutdown(); stop(); };
  const context = input => ready && !closed && turn && !turn.interrupted &&
    input.session_id === session && input.cwd === cwd && input.permission_mode === VERSION_MODE;
  const action = async (tool, input, options) => {
    const pre = asks.get(options.toolUseID);
    asks.delete(options.toolUseID);
    if (!ready || !turn?.ack || turn.interrupted || turn.result || !pre || pre.turn !== turn ||
        pre.tool !== tool || !isDeepStrictEqual(pre.input, input) || options.signal.aborted ||
        pending.size >= MAX_PENDING) return deny();
    const offered = tool === 'AskUserQuestion' ? questions(input) : null;
    if (tool === 'AskUserQuestion' && (!offered || offered.some(q => q.options.some(o => o.includes(','))))) return deny();
    const id = randomUUID();
    const detail = offered ? { kind: 'question', tool, input, offered } :
      { kind: 'permission', tool, input };
    if (Buffer.byteLength(JSON.stringify(detail)) > MAX_DIALOG) return deny();
    return new Promise(resolve => {
      const finish = result => {
        if (!pending.delete(id)) return;
        clearTimeout(timer);
        options.signal.removeEventListener('abort', abort);
        resolve(result);
      };
      const abort = () => {
        finish(deny());
        if (!closed) emit({ type: 'resolved', session, turn: pre.turn.id, dialog: id });
      };
      const timer = setTimeout(abort, TIMEOUT);
      pending.set(id, { turn, input: pre.input, offered, finish, signal: options.signal,
        deadline: performance.now() + TIMEOUT });
      options.signal.addEventListener('abort', abort, { once: true });
      emit({ type: 'dialog', session, turn: turn.id, dialog: id, timeout_ms: TIMEOUT, detail });
    });
  };
  const prompt = async input => {
    if (!context(input) || !turn.started || turn.ack || input.prompt !== turn.text ||
        (input.source && input.source !== 'sdk')) {
      return { continue: false, stopReason: 'Uncorrelated prompt' };
    }
    turn.ack = true;
    emit({ type: 'ack', session, id: turn.id });
    return {};
  };
  const beforeTool = async input => {
    if (!context(input) || !turn.ack || turn.result || !plain(input.tool_input) ||
        !identity(input.tool_name) || !identity(input.tool_use_id) ||
        asks.has(input.tool_use_id) || asks.size >= MAX_PENDING ||
        Buffer.byteLength(JSON.stringify(input.tool_input)) > MAX_DIALOG) return hookDeny();
    // Force a callback even for tools that native default mode would allow.
    // Retain a copy: changes between the hook and callback cannot be approved.
    asks.set(input.tool_use_id, { turn, tool: input.tool_name, input: structuredClone(input.tool_input) });
    return { hookSpecificOutput: { hookEventName: 'PreToolUse', permissionDecision: 'ask' } };
  };
  async function* prompts() {
    while (!closed) {
      if (!nextMessage) await new Promise(resolve => { wake = resolve; });
      if (closed) return;
      const message = nextMessage;
      nextMessage = wake = undefined;
      yield message;
    }
  }
  query = sdk.query({ prompt: prompts(), options: {
    ...launch, model, ...(resume ? { resume: session } : { sessionId: session }),
    permissionMode: VERSION_MODE, allowDangerouslySkipPermissions: false,
    settingSources: [], strictMcpConfig: true,
    ...(mcpServers ? { mcpServers, mcpServersDelivery: 'initialize' } : {}),
    canUseTool: action,
    hooks: {
      UserPromptSubmit: [{ onFailure: 'block', hooks: [prompt] }],
      PreToolUse: [{ onFailure: 'block', hooks: [beforeTool] }],
    },
  } });

  function settle() {
    if (!turn?.result || !turn.completed || tools.size || tasks.size || background.size || pending.size || turn.backgroundSeen) return;
    const outcome = turn.interrupted ? 'interrupted' : turn.result;
    emit({ type: 'settled', session, turn: turn.id, outcome });
    turn = null;
    asks.clear();
  }
  function add(set, id) {
    if (!identity(id) || set.has(id) || set.size >= 64) throw Error('work identity');
    set.add(id);
  }
  function closeDialogs() {
    for (const [dialog, request] of pending) {
      request.finish(deny());
      emit({ type: 'resolved', session, turn: request.turn.id, dialog });
    }
    asks.clear();
  }
  function observe(m) {
    const system = m.type === 'system' ? m.subtype : undefined;
    if ((system === 'init' && (m.permissionMode !== VERSION_MODE || m.session_id !== session)) ||
        (system === 'status' && m.permissionMode && m.permissionMode !== VERSION_MODE)) throw Error('policy drift');
    if (m.type === 'conversation_reset' || system === 'session_writes_lost') throw Error('session lost');
    if (m.session_id && m.session_id !== session) throw Error('session drift');
    if (!turn) {
      if (['command_lifecycle', 'assistant', 'result'].includes(m.type) || system === 'task_started' ||
          (system === 'background_tasks_changed' && m.tasks?.length)) throw Error('work while idle');
      return;
    }
    if (m.type === 'assistant' || m.type === 'user') {
      const blocks = m.message?.content;
      if (Array.isArray(blocks)) for (const block of blocks) {
        if (block.type === 'tool_use') {
          add(tools, block.id);
          emit({ type: 'activity', session, turn: turn.id, activity: 'tool-started' });
        } else if (block.type === 'tool_result' && tools.delete(block.tool_use_id)) {
          emit({ type: 'activity', session, turn: turn.id, activity: 'tool-finished' });
        }
      }
    } else if (m.type === 'command_lifecycle' && m.state === 'started') {
      if (m.command_uuid !== turn.id || m.session_id !== session || turn.started) throw Error('uncorrelated command start');
      turn.started = true;
    } else if (m.type === 'command_lifecycle' && m.state === 'completed') {
      if (m.command_uuid !== turn.id || m.session_id !== session || !turn.started || turn.completed) throw Error('uncorrelated command end');
      turn.completed = true;
    } else if (m.type === 'system' && m.subtype === 'task_started') {
      turn.backgroundSeen = true;
      add(tasks, m.task_id);
    } else if (m.type === 'system' && m.subtype === 'task_notification') {
      if (!tasks.delete(m.task_id)) throw Error('untracked task');
    } else if (m.type === 'system' && m.subtype === 'background_tasks_changed') {
      const next = new Set();
      for (const task of m.tasks) add(next, task.task_id);
      if (next.size) turn.backgroundSeen = true;
      background = next;
    } else if (m.type === 'result') {
      // The pinned CLI can start an untagged turn from a task notification
      // after both its result and an empty background set. Neither an empty
      // set nor that follow-on's result proves the native queue is drained.
      if (turn.result && turn.backgroundSeen) return;
      if (!turn.ack || turn.result || m.session_id !== session) throw Error('uncorrelated result');
      turn.result = m.subtype === 'success' && m.is_error === false ? 'success' : 'error';
      closeDialogs();
    }
    settle();
  }

  try {
    const proof = await query.initializationResult();
    if (proof.claude_code_version !== CLAUDE || proof.current_permission_mode !== VERSION_MODE ||
        proof.hooks_applied !== true || proof.hook_on_failure_supported !== true ||
        proof.session_state !== 'idle' || (mcpServers && proof.mcp_servers_applied !== true) ||
        !subscription || !proof.account?.subscriptionType || proof.account.apiProvider !== 'firstParty' ||
        proof.account.apiKeySource || proof.account.tokenSource) throw Error('no policy proof');
    ready = true;
    emit({ type: 'ready', revision: REVISION, session });
    void (async () => {
      try { for await (const msg of query) observe(msg); } catch { /* fail closed */ }
      if (!closed) fail();
    })();
  } catch (e) { shutdown(); throw e; }

  return {
    close: shutdown,
    command(cmd) {
      if (!ready || cmd.session !== session || !uuid(cmd.id)) throw Error('command context');
      if (cmd.type === 'prompt' && !turn && bounded(cmd.text, 32 * 1024)) {
        // Treat leading slash commands as literal text. The fixed prefix also
        // protects older native pins that do not honor client_composed.
        turn = { id: cmd.id, text: `Taskfleet instruction:\n\n${cmd.text}`, ack: false };
        const { id, text } = turn;
        nextMessage = { type: 'user', uuid: id, parent_tool_use_id: null, session_id: session,
          client_composed: true, message: { role: 'user', content: text } };
        wake?.();
      } else if (cmd.type === 'reply' && uuid(cmd.dialog)) {
        const d = pending.get(cmd.dialog);
        if (!d || d.turn !== turn || turn.interrupted || turn.result || cmd.turn !== turn.id) throw Error('stale reply');
        const answer = cmd.answer;
        let result = deny();
        if (!d.signal.aborted && performance.now() < d.deadline && plain(answer) && Object.keys(answer).length === 1) {
          if (d.offered) result = questionAnswer(d.input, d.offered, answer);
          else if (answer.allow === true) result = { behavior: 'allow', updatedInput: d.input };
        }
        d.finish(result);
        emit({ type: 'resolved', session, turn: turn.id, dialog: cmd.dialog });
      } else if (cmd.type === 'interrupt' && turn && cmd.turn === turn.id && !turn.interrupted) {
        turn.interrupted = true;
        closeDialogs();
        // An interrupt acknowledgment alone is not settlement.
        void query.interrupt().catch(fail);
      } else throw Error('unsupported or stale command');
    },
  };
}
