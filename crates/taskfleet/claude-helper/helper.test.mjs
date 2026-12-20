import test from 'node:test';
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { connect, CLAUDE, REVISION } from './protocol.mjs';

const tick = () => new Promise(resolve => setImmediate(resolve));
function mailbox() {
  const values = [];
  let notify;
  return {
    push(value) { values.push(value); notify?.(); },
    async *[Symbol.asyncIterator]() {
      while (true) {
        if (!values.length) await new Promise(resolve => { notify = resolve; });
        const value = values.shift();
        if (value === null) return;
        yield value;
      }
    },
  };
}
function rig({ proof = {}, resume = false, foreign = false, role = 'worker', subscription = true } = {}) {
  const session = randomUUID(), id = randomUUID(), cwd = '/workspace', frames = [], events = mailbox();
  const seen = { close: 0, interrupt: 0 };
  let options, input;
  const sdk = {
    async getSessionInfo(s) { return { sessionId: s, cwd: foreign ? '/different' : cwd }; },
    query(args) {
      ({ options, prompt: input } = args);
      return {
        async initializationResult() {
          return { claude_code_version: CLAUDE, current_permission_mode: 'default',
            hooks_applied: true, hook_on_failure_supported: true, session_state: 'idle',
            account: { subscriptionType: 'subscription', apiProvider: 'firstParty' }, ...proof };
        },
        async interrupt() { ++seen.interrupt; },
        close() { ++seen.close; events.push(null); },
        [Symbol.asyncIterator]: events[Symbol.asyncIterator],
      };
    },
  };
  const start = () => connect({ sdk, launch: { cwd },
    start: { session, role, resume, subscription, model: 'test-model' },
    emit: m => frames.push(m), stop: () => { seen.lost = true; } });
  const native = { session_id: session, cwd, permission_mode: 'default' };
  const begin = async (c, text = '/not-a-command') => {
    c.command({ type: 'prompt', id, session, text });
    const { value: m } = await input.next();
    assert.equal(m.uuid, id);
    assert.equal(m.session_id, session);
    assert.notEqual(m.message.content, text);
    assert.equal(m.client_composed, true);
    const hook = options.hooks.UserPromptSubmit[0].hooks[0];
    const payload = { ...native, prompt: m.message.content, source: 'sdk' };
    assert.equal((await hook(payload)).continue, false);
    events.push({ type: 'command_lifecycle', state: 'started', command_uuid: id, session_id: session });
    await tick();
    assert.deepEqual(await hook(payload), {});
  };
  const hook = async (tool, args, toolId, overrides = {}) =>
    options.hooks.PreToolUse[0].hooks[0]({ ...native, tool_name: tool, tool_input: args, tool_use_id: toolId, ...overrides });
  const callback = async (tool, args, toolId, signal = new AbortController().signal) =>
    options.canUseTool(tool, args, { toolUseID: toolId, signal });
  const respond = (c, d, answer, turn = id) => c.command({ type: 'reply', session, id: randomUUID(),
    turn, dialog: d.dialog, answer });
  const event = data => events.push({ session_id: session, ...data });
  const result = () => event({ type: 'result', subtype: 'success', is_error: false });
  const complete = () => event({ type: 'command_lifecycle', state: 'completed', command_uuid: id });
  return { start, begin, hook, callback, respond, event, result, complete, frames, seen, session, id,
    options: () => options };
}

test('no input on bypass, missing hook proof, disallowed route or wrong workspace', async () => {
  for (const settings of [
    { proof: { current_permission_mode: 'bypassPermissions' } },
    { proof: { hooks_applied: false } },
    { proof: { hook_on_failure_supported: undefined } },
    { proof: { account: { apiProvider: 'bedrock' } } },
    { subscription: false },
    { resume: true, foreign: true },
  ]) {
    const r = rig(settings);
    await assert.rejects(r.start());
    assert.deepEqual(r.frames, []);
  }
});

test('both roles use one contract; resume keeps the native session and forced callback', async () => {
  for (const [role, resume] of [['worker', false], ['interactive', true]]) {
    const r = rig({ role, resume });
    const c = await r.start();
    assert.deepEqual(r.frames, [{ type: 'ready', revision: REVISION, session: r.session }]);
    assert.equal(r.options().allowDangerouslySkipPermissions, false);
    assert.deepEqual(r.options().settingSources, []);
    assert.equal(r.options().strictMcpConfig, true);
    assert.equal(r.options()[resume ? 'resume' : 'sessionId'], r.session);
    await r.begin(c);
    const input = { path: 'example.txt' };
    assert.equal((await r.hook('Read', input, 'changed')).hookSpecificOutput.permissionDecision, 'ask');
    assert.equal((await r.callback('Read', { path: 'other.txt' }, 'changed')).behavior, 'deny');
    assert.equal((await r.hook('Read', input, 'wrong-mode', { permission_mode: 'bypassPermissions' }))
      .hookSpecificOutput.permissionDecision, 'deny');
    await r.hook('mcp__test__read', input, 'tool');
    const allowed = r.callback('mcp__test__read', input, 'tool');
    const dialog = r.frames.at(-1);
    assert.deepEqual(dialog.detail.input, input);
    assert.throws(() => r.respond(c, dialog, { allow: true }, randomUUID()));
    r.respond(c, dialog, { deny: true });
    assert.equal((await allowed).behavior, 'deny');
    assert.throws(() => r.respond(c, dialog, { allow: true }));
    r.result();
    await tick();
    assert.equal(r.frames.some(f => f.type === 'settled'), false);
    r.complete();
    await tick();
    assert.equal(r.frames.at(-1).outcome, 'success');
    c.close();
  }
});

test('answers contain only offered choices and ordinary consent changes no input', async () => {
  const r = rig();
  const c = await r.start();
  await r.begin(c);
  const input = { questions: [{ question: 'Choose', multiSelect: true,
    options: [{ label: 'Red' }, { label: 'Blue' }] }] };
  for (const [selected, expected] of [[['other'], 'deny'], [['Red', 'Blue'], 'allow']]) {
    await r.hook('AskUserQuestion', input, 'question');
    const response = r.callback('AskUserQuestion', input, 'question');
    r.respond(c, r.frames.at(-1), { answers: { Choose: selected } });
    const answer = await response;
    assert.equal(answer.behavior, expected);
    if (expected === 'allow') assert.deepEqual(answer.updatedInput, { ...input, answers: { Choose: 'Red, Blue' } });
  }
  await r.hook('Edit', { file: 'sample' }, 'edit');
  const response = r.callback('Edit', { file: 'sample' }, 'edit');
  r.respond(c, r.frames.at(-1), { allow: true });
  assert.deepEqual(await response, { behavior: 'allow', updatedInput: { file: 'sample' } });
  c.close();
});

test('task bookends and empty level after a result do not prove queue drain', async () => {
  const r = rig();
  const c = await r.start();
  await r.begin(c);
  r.event({ type: 'system', subtype: 'background_tasks_changed', tasks: [{ task_id: 'sym' }] });
  r.event({ type: 'system', subtype: 'task_started', task_id: 'sym' });
  r.result();
  r.complete();
  await tick();
  assert.equal(r.frames.some(f => f.type === 'settled'), false);
  r.event({ type: 'system', subtype: 'task_notification', task_id: 'sym' });
  r.event({ type: 'system', subtype: 'background_tasks_changed', tasks: [] });
  r.result(); // The native follow-on has no reliable link to a queued operation.
  await tick();
  assert.equal(r.frames.some(f => f.type === 'settled'), false);
  assert.throws(() => c.command({ type: 'prompt', session: r.session, id: randomUUID(), text: 'next' }));
  c.close();
});

test('unexpected native work after settlement prevents the next prompt', async () => {
  const r = rig();
  const c = await r.start();
  await r.begin(c);
  r.result();
  r.complete();
  await tick();
  assert.equal(r.frames.at(-1).type, 'settled');
  r.event({ type: 'system', subtype: 'background_tasks_changed', tasks: [{ task_id: 'late' }] });
  await tick();
  assert.equal(r.seen.lost, true);
  assert.throws(() => c.command({ type: 'prompt', id: randomUUID(), session: r.session, text: 'next' }));
});

test('parallel tool requests stay within the journal bound and close at result', async () => {
  const r = rig();
  const c = await r.start();
  await r.begin(c);
  const input = { path: 'example.txt', content: '"'.repeat(11_000) };
  const approvals = [];
  for (let i = 0; i < 9; i++) {
    await r.hook('Write', input, `tool-${i}`);
    approvals.push(r.callback('Write', input, `tool-${i}`));
  }
  assert.equal(r.frames.filter(f => f.type === 'dialog').length, 8);
  assert.equal((await approvals.pop()).behavior, 'deny');
  const d = r.frames.at(-1);
  r.result();
  await tick();
  assert.ok((await Promise.all(approvals)).every(answer => answer.behavior === 'deny'));
  assert.throws(() => r.respond(c, d, { allow: true }));
  c.close();
});

test('native mode drift denies a displayed action and closes the session', async () => {
  const r = rig();
  const c = await r.start();
  await r.begin(c);
  await r.hook('Read', { path: 'example.txt' }, 'tool');
  const response = r.callback('Read', { path: 'example.txt' }, 'tool');
  const d = r.frames.at(-1);
  r.event({ type: 'system', subtype: 'status', permissionMode: 'bypassPermissions' });
  await tick();
  assert.equal((await response).behavior, 'deny');
  assert.throws(() => r.respond(c, d, { allow: true }));
  assert.equal(r.seen.lost, true);
});

test('interrupt fences pending approvals; the control ack is not settlement', async () => {
  const r = rig();
  const c = await r.start();
  await r.begin(c);
  await r.hook('Bash', { command: 'true' }, 'tool');
  const response = r.callback('Bash', { command: 'true' }, 'tool');
  const d = r.frames.at(-1);
  c.command({ type: 'interrupt', id: randomUUID(), session: r.session, turn: r.id });
  assert.equal(r.seen.interrupt, 1);
  assert.equal((await response).behavior, 'deny');
  assert.throws(() => r.respond(c, d, { allow: true }));
  assert.equal(r.frames.some(f => f.type === 'settled'), false);
  r.result();
  r.complete();
  await tick();
  assert.equal(r.frames.at(-1).outcome, 'interrupted');
  c.close();
});
