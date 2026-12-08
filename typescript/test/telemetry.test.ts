/**
 * Install telemetry: eval counting and run counting.
 *
 * Each test loads a fresh copy of the telemetry module (a "new process") with
 * the stub server as the receiver and a temp HOME for the state file, so nothing
 * leaves the machine and nothing touches the real ~/.znyx.
 */
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { StubServer, jsonResponder } from './stub-server';

type Telemetry = typeof import('../src/telemetry');

const TELEMETRY_PATH = '/v1/install-telemetry';
const DAY_AGO = '2020-01-01T00:00:00.000Z';

let stub: StubServer;
let home: string;
let saved: Record<string, string | undefined>;

beforeEach(async () => {
  stub = new StubServer();
  await stub.start();
  home = fs.mkdtempSync(path.join(os.tmpdir(), 'znyx-tel-'));
  saved = {
    ZNYX_TELEMETRY: process.env.ZNYX_TELEMETRY,
    ZNYX_TELEMETRY_URL: process.env.ZNYX_TELEMETRY_URL,
  };
  process.env.ZNYX_TELEMETRY = 'true';
  process.env.ZNYX_TELEMETRY_URL = stub.baseUrl + TELEMETRY_PATH;
  // Stub the home directory itself. Setting HOME/USERPROFILE is NOT enough: Jest
  // gives tests a copy of process.env, so os.homedir() would still return the
  // real home and the tests would write the developer's real state file.
  // Spy on the real module object: the `import * as os` namespace is read-only.
  jest.spyOn(require('os') as typeof os, 'homedir').mockReturnValue(home);
  jest.spyOn(process.stderr, 'write').mockImplementation(() => true);
});

afterEach(async () => {
  for (const [k, v] of Object.entries(saved)) {
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }
  jest.restoreAllMocks();
  await stub.stop();
  fs.rmSync(home, { recursive: true, force: true });
});

/** A fresh telemetry module, as if a new Node process had started. */
function newProcess(): Telemetry {
  let mod!: Telemetry;
  jest.isolateModules(() => {
    mod = require('../src/telemetry');
  });
  return mod;
}

const stateFile = () => path.join(home, '.znyx', 'sdk-state-node.json');
const state = () => JSON.parse(fs.readFileSync(stateFile(), 'utf8'));
function setState(fields: Record<string, unknown>) {
  fs.writeFileSync(stateFile(), JSON.stringify({ ...state(), ...fields }));
}

const pingBodies = () => stub.requests.filter((r) => r.path === TELEMETRY_PATH).map((r) => r.body);

async function waitFor(predicate: () => boolean, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) throw new Error('condition not met in time');
    await new Promise((r) => setTimeout(r, 20));
  }
}
const pings = async (n: number) => {
  await waitFor(() => pingBodies().length >= n);
  return pingBodies();
};
const settle = () => new Promise((r) => setTimeout(r, 300));

test('first-run ping reports zero evaluations and one run', async () => {
  await newProcess().maybeSendInstallPing();
  const [ping] = await pings(1);
  // Guard against ever touching the real home again.
  expect(fs.existsSync(stateFile())).toBe(true);
  expect(ping.event_type).toBe('first_run');
  expect(ping.eval_delta).toBe(0);
  expect(ping.eval_count).toBe(0);
  expect(ping.run_count).toBe(1);
});

test('evaluations survive process exit and go out with the next heartbeat', async () => {
  let t = newProcess();
  await t.maybeSendInstallPing();
  await pings(1);
  for (let i = 0; i < 5; i++) t.recordEvaluation();
  t.flushAtExit();
  expect(state().pending_eval_count).toBe(5);

  // Next process inside the 24h window: no ping, but its evaluations add up.
  t = newProcess();
  await t.maybeSendInstallPing();
  for (let i = 0; i < 3; i++) t.recordEvaluation();
  t.flushAtExit();
  await settle();
  expect(pingBodies()).toHaveLength(1);
  expect(state().pending_eval_count).toBe(8);

  // A day later the heartbeat carries all 8, and the saved count is cleared.
  setState({ last_ping_at: DAY_AGO });
  await newProcess().maybeSendInstallPing();
  const heartbeat = (await pings(2))[1];
  expect(heartbeat.event_type).toBe('heartbeat');
  expect(heartbeat.eval_delta).toBe(8);
  expect(heartbeat.eval_count).toBe(8);
  expect(state().pending_eval_count).toBe(0);
});

test('a failed ping keeps the count for the next one', async () => {
  let t = newProcess();
  await t.maybeSendInstallPing();
  await pings(1);
  for (let i = 0; i < 4; i++) t.recordEvaluation();
  t.flushAtExit();

  stub.script.set(TELEMETRY_PATH, [jsonResponder(500, {})]);
  setState({ last_ping_at: DAY_AGO });
  t = newProcess();
  await t.maybeSendInstallPing();
  expect((await pings(2))[1].eval_delta).toBe(4);
  await waitFor(() => state().pending_eval_count === 4);
});

test('run_count counts every process, not just the ones that pinged', async () => {
  for (let i = 0; i < 3; i++) await newProcess().maybeSendInstallPing();
  await pings(1);
  await settle();
  expect(pingBodies()).toHaveLength(1); // 24h throttle
  expect(state().run_count).toBe(3);

  setState({ last_ping_at: DAY_AGO });
  await newProcess().maybeSendInstallPing();
  expect((await pings(2))[1].run_count).toBe(4);
});

test('the client counts successful evaluate calls only', async () => {
  // The client imports telemetry itself, so load both in one fresh registry.
  let t!: Telemetry;
  let Client!: typeof import('../src/index').GuardrailsClient;
  jest.isolateModules(() => {
    t = require('../src/telemetry');
    Client = require('../src/index').GuardrailsClient;
  });
  const client = new Client(stub.baseUrl);
  await pings(1); // construction sent the first-run ping

  await client.evaluateInput({ text: 'hello' });
  await client.evaluateOutput({ text: 'world' });
  stub.script.set('/v1/evaluate/input', [jsonResponder(400, {})]);
  await expect(client.evaluateInput({ text: 'rejected' })).rejects.toThrow();

  t.flushAtExit();
  expect(state().pending_eval_count).toBe(2);
});

test('disabled telemetry counts nothing and sends nothing', async () => {
  process.env.ZNYX_TELEMETRY = 'false';
  const t = newProcess();
  await t.maybeSendInstallPing();
  t.recordEvaluation();
  t.flushAtExit();
  await settle();
  expect(fs.existsSync(stateFile())).toBe(false);
  expect(pingBodies()).toHaveLength(0);
});
