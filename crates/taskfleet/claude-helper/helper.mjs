// Started only by a verified launcher with a cleared environment. A profile
// selects the native auth route; credentials never become helper inputs.
import { createHash } from 'node:crypto';
import { createReadStream, realpathSync, writeSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { connect, REVISION } from './protocol.mjs';

// Linux x86_64 glibc trial tuple. A different artifact needs independent
// native qualification, not just a version that prints the same string.
const PIN = {
  node: '3517c2df0b2f8cd7f422b4b8450ef81c6889f08eb03e281d6de9079b15e6a327',
  sdk: 'bd73eccc325886831bfb367ccfa4bf06c16407f545dae88112edf089fce5d815',
  claude: 'f390eaa0814e6a1bff74cbb47acb74cb9c89d30ced809fe0af5af00c7bfe8ebb',
};
const MAX_FRAME = 6 * 32768 + 1024;
async function verify(path, expected) {
  if (!path || !path.startsWith('/') || path !== realpathSync(path)) throw Error('unverified path');
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  if (hash.digest('hex') !== expected) throw Error('unverified artifact');
}
function emit(frame) {
  const bytes = Buffer.from(JSON.stringify(frame) + '\n');
  if (bytes.length > MAX_FRAME) throw Error('frame too long');
  for (let cursor = 0; cursor < bytes.length;) cursor += writeSync(1, bytes, cursor);
}
async function* input() {
  let previous = Buffer.alloc(0);
  const decoder = new TextDecoder('utf-8', { fatal: true });
  for await (const chunk of process.stdin) {
    let from = 0;
    for (let to; (to = chunk.indexOf(10, from)) !== -1; from = to + 1) {
      if (previous.length + to - from >= MAX_FRAME) throw Error('frame too long');
      const frame = Buffer.concat([previous, chunk.subarray(from, to)]);
      previous = Buffer.alloc(0);
      yield JSON.parse(decoder.decode(frame));
    }
    if (previous.length + chunk.length - from >= MAX_FRAME) throw Error('frame too long');
    previous = Buffer.concat([previous, chunk.subarray(from)]);
  }
  if (previous.length) throw Error('partial frame');
}
function auth(native, env, subscription) {
  let raw;
  try {
    raw = execFileSync(native, ['auth', 'status', '--json'], {
      cwd: env.HOME, env, timeout: 5000, killSignal: 'SIGKILL', maxBuffer: 16_384,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
  } catch (e) {
    if (e.status !== 1 || !e.stdout) return 'unavailable';
    raw = e.stdout;
  }
  try {
    const data = JSON.parse(raw);
    if (data.loggedIn === false) return 'sign-in-required';
    if (data.loggedIn !== true) return 'unavailable';
    if (data.authMethod === 'claude.ai' && subscription) return 'present';
    return 'route-not-enabled';
  } catch { return 'unavailable'; }
}

let connection;
try {
  const [native, action, policy] = process.argv.slice(2);
  if (process.platform !== 'linux' || process.arch !== 'x64' || process.version !== 'v22.23.2' ||
      !process.env.HOME || process.env.HOME !== realpathSync(process.env.HOME)) throw Error('runtime');
  const sdkUrl = new URL('./node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs', import.meta.url);
  await verify(process.execPath, PIN.node);
  await verify(native, PIN.claude);
  const env = { HOME: process.env.HOME, PATH: '/usr/bin:/bin' };
  if (action === 'status' && ['subscription', 'disabled'].includes(policy) && process.argv.length === 5) {
    emit({ type: 'sign-in', revision: REVISION, state: auth(native, env, policy === 'subscription') });
  } else if (action === 'serve' && policy === 'subscription' && process.argv.length === 5) {
    await verify(fileURLToPath(sdkUrl), PIN.sdk);
    const sdk = await import(sdkUrl);
    for await (const cmd of input()) {
      if (!connection) {
        if (cmd.type !== 'start' || cmd.revision !== REVISION || cmd.subscription !== true ||
            cmd.cwd !== realpathSync(cmd.cwd)) throw Error('start');
        const state = auth(native, env, true);
        if (state !== 'present') {
          emit({ type: 'sign-in', revision: REVISION, state });
          process.exit(1);
        }
        connection = await connect({ sdk, launch: { cwd: cmd.cwd, env, pathToClaudeCodeExecutable: native },
          start: cmd, emit, stop: () => process.exit(1) });
      } else connection.command(cmd);
    }
    connection?.close();
  } else throw Error('action');
} catch {
  connection?.close();
  // Deliberately do not serialize native errors; they can contain credentials
  // and private frames (including subprocess argv/environment in exceptions).
  process.exitCode = 1;
}
