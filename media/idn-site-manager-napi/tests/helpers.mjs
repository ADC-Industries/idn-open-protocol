// Shared by the node:test files: temporary folders, free ports, the fake machine
// (idn-fake-machine, sidecar §SC.9) as a child process, and a collector that
// reads an event stream in the background so tests can wait for a message.

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
export const idn = require('../index.js');

const here = path.dirname(fileURLToPath(import.meta.url));
const pkg = path.resolve(here, '..');

/**
 * The fake machine program: IDN_FAKE_MACHINE, else the package's bin/, else the workspace's
 * build, the newer of its release and debug ones (an old build left in one of them speaks
 * an older protocol and fails tests in ways that look like bugs).
 */
export function fakeMachinePath() {
  const name = 'idn-fake-machine';
  const built = ['release', 'debug']
    .map((kind) => path.resolve(pkg, '../../target', kind, name))
    .filter((p) => fs.existsSync(p))
    .sort((a, b) => fs.statSync(b).mtimeMs - fs.statSync(a).mtimeMs);
  const candidates = [
    process.env.IDN_FAKE_MACHINE,
    path.join(pkg, 'bin', idn.platformTag(), name),
    ...built,
  ].filter(Boolean);
  const found = candidates.find((p) => fs.existsSync(p));
  if (!found) {
    throw new Error(`no ${name} (looked in ${candidates.join(', ')} and target/); set IDN_FAKE_MACHINE`);
  }
  return found;
}

/** A folder of the test's own, removed once the test is over (tests close what they started). */
export function tempDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'idn-napi-'));
  t.after(() => {
    try {
      fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
    } catch {}
  });
  return dir;
}

/** A TCP port free on loopback now. */
export function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.on('error', reject);
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address();
      s.close(() => resolve(port));
    });
  });
}

/** Polls `f` until it gives something truthy; fails naming `what` after `ms`. */
export async function waitUntil(what, f, ms = 15000) {
  const until = Date.now() + ms;
  for (;;) {
    const v = await f();
    if (v) return v;
    if (Date.now() > until) throw new Error(`timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 50));
  }
}

/** Something that gathers messages and lets a test wait for one matching a test. */
export class Gathered {
  constructor() {
    this.messages = [];
    this.waiters = new Set();
  }
  push(m) {
    this.messages.push(m);
    for (const w of [...this.waiters]) {
      if (w.pred(m)) {
        this.waiters.delete(w);
        clearTimeout(w.timer);
        w.resolve(m);
      }
    }
  }
  /** The first message (seen already or to come) that `pred` matches. */
  waitFor(pred, ms = 20000, what = 'a message') {
    const seen = this.messages.find(pred);
    if (seen) return Promise.resolve(seen);
    return new Promise((resolve, reject) => {
      const w = { pred, resolve };
      w.timer = setTimeout(() => {
        this.waiters.delete(w);
        reject(new Error(`timed out waiting for ${what}; had ${JSON.stringify(this.messages.slice(-10))}`));
      }, ms);
      this.waiters.add(w);
    });
  }
}

/** Reads `stream` in the background; `.stream`, `.messages`, `.waitFor(pred)`, `.ended`. */
export function collect(stream) {
  const g = new Gathered();
  g.stream = stream;
  g.ended = (async () => {
    for await (const m of stream) g.push(m);
  })();
  return g;
}

/** The fake machine: `write(obj)` a line in, `waitFor(pred)` a line out. */
export class FakeMachine extends Gathered {
  static start(t, { state, token, name = 'fake-machine', echo = false }) {
    const args = ['--state', state, '--name', name];
    if (token) args.push('--token', token);
    if (echo) args.push('--echo');
    const m = new FakeMachine();
    m.child = spawn(fakeMachinePath(), args, { stdio: ['pipe', 'pipe', 'pipe'] });
    m.stderr = '';
    m.child.stderr.on('data', (d) => {
      m.stderr += d.toString();
    });
    readline.createInterface({ input: m.child.stdout }).on('line', (line) => {
      try {
        m.push(JSON.parse(line));
      } catch {
        m.push({ event: 'unparsed', line });
      }
    });
    m.exited = new Promise((r) => m.child.on('exit', r));
    t.after(() => m.stop());
    return m;
  }
  write(obj) {
    this.child.stdin.write(`${JSON.stringify(obj)}\n`);
  }
  /** The next `sent` after writing `obj` (each line gives one answer, in order). */
  async send(obj) {
    const before = this.messages.filter((e) => e.event === 'sent' || e.event === 'error').length;
    this.write(obj);
    const reply = await waitUntil('the fake machine to answer', () => {
      const answers = this.messages.filter((e) => e.event === 'sent' || e.event === 'error');
      return answers.length > before ? answers[before] : null;
    });
    if (reply.event === 'error') throw new Error(`fake machine: ${reply.error}`);
    return reply;
  }
  async stop() {
    if (this.child.exitCode !== null || this.child.signalCode !== null) return;
    try {
      this.write({ stop: true });
      this.child.stdin.end();
    } catch {}
    const t = setTimeout(() => this.child.kill('SIGKILL'), 3000);
    await this.exited;
    clearTimeout(t);
  }
}

/** An endpoint on its own folder and port, revocations applied (links open). */
export async function startEndpoint(t, dir, { port, publicPort, snapshotDirs } = {}) {
  port = port ?? (await freePort());
  const ep = await idn.Endpoint.open({
    dataDir: path.join(dir, 'site'),
    publicUrls: [`ws://127.0.0.1:${publicPort ?? port}/idn/link`],
    link: `127.0.0.1:${port}`,
    snapshotDirs,
  });
  t.after(() => ep.close());
  await ep.applyRevocations([]);
  return { ep, port };
}

/** A machine enrolled with `ep` and linked (its `joined` and `online` seen on `s`). */
export async function enrolMachine(t, ep, dir, name, tags = {}) {
  const { token } = await ep.mintToken({ name, tags });
  const m = FakeMachine.start(t, { state: path.join(dir, name), token, name });
  await m.waitFor((e) => e.event === 'ready' || e.event === 'error', 20000, `${name} ready`);
  const ready = m.messages.find((e) => e.event === 'ready');
  if (!ready) throw new Error(`${name}: ${JSON.stringify(m.messages)} ${m.stderr}`);
  const machine = await waitUntil(`${name} online`, async () =>
    (await ep.machines()).find((x) => x.name === name && x.online),
  );
  return { m, fingerprint: machine.fingerprint };
}
