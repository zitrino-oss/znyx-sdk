import { SDK_SOURCE, SDK_VERSION } from './version';
/**
 * Anonymous install telemetry for the ZNYX TypeScript SDK.
 *
 * Sends a single fire-and-forget ping when a client is first constructed, then
 * at most one "heartbeat" ping per 24h. Non-sensitive metadata only:
 *
 *   install_id (random UUID, persisted to ~/.znyx/sdk-state-node.json),
 *   SDK version, source ("node-sdk"), platform / arch / OS release,
 *   run_count (processes that created a client: counted once per process, even
 *   when no ping is due),
 *   and eval_delta: how many evaluate calls succeeded since the previous ping
 *   (a number only, never content). Calls not yet reported are kept in the
 *   state file across process exits and sent with the next ping.
 *
 * No PII, no request content. Mirrors the runtime heartbeat so SDK installs
 * land in the same anonymous_installs table, tagged with source.
 *
 * Node-only: in a browser/Deno (no filesystem) this is a complete no-op — we
 * never phone home from a browser. Opt out with ZNYX_TELEMETRY=false (on by
 * default). Disclosed once to stderr on the first run. Every step is
 * best-effort and must never block, slow, or break the calling application.
 */

const DEFAULT_ENDPOINT = 'https://cp.znyx.ai/v1/install-telemetry';

/**
 * Where install pings go.
 *
 * Defaults to the ZNYX receiver. ZNYX_TELEMETRY_URL (or ZNYX_HEARTBEAT_URL) overrides it.
 * Setting either to an EMPTY string removes the destination, which is a distinct outcome
 * from leaving it unset: with no destination nothing is sent even though this SDK is
 * opt-out, giving an air-gapped deployment a verifiable guarantee. A `||` chain cannot
 * express that, because '' and undefined are both falsy.
 *
 * NOTE: this SDK is opt-OUT, while the runtime heartbeat is opt-IN. See TELEMETRY.md.
 */
function resolveEndpoint(): string {
  if (typeof process !== 'undefined' && process.env) {
    for (const name of ['ZNYX_TELEMETRY_URL', 'ZNYX_HEARTBEAT_URL'] as const) {
      const value = process.env[name];
      if (value !== undefined) return value.trim();
    }
  }
  return DEFAULT_ENDPOINT;
}

const ENDPOINT = resolveEndpoint();
const HEARTBEAT_INTERVAL_MS = 86_400_000; // 24h
const SOURCE = SDK_SOURCE;

// Version/source now live in ./version so the client's request headers and this
// ping report the same values from one place.
const VERSION = SDK_VERSION;

const DISCLOSURE =
  '[@znyx/sdk] Anonymous usage telemetry is on (install id, SDK version, OS - ' +
  'no PII, no request content). Opt out with ZNYX_TELEMETRY=false.\n';

// Only attempt once per process, no matter how many clients are constructed.
let attempted = false;

// Evaluations counted in this process and not yet written to the state file.
let pendingEvals = 0;
// Date.now() at which the next heartbeat is due; null until the first check.
// Lets recordEvaluation() decide "is a ping due?" without touching the filesystem.
let nextPingDue: number | null = null;

// Node builtins, loaded once by maybeSendInstallPing(). The exit hook runs
// synchronously, so it cannot await a dynamic import of its own.
type NodeMods = {
  fs: typeof import('node:fs');
  os: typeof import('node:os');
  path: typeof import('node:path');
  randomUUID: () => string;
  stateFile: string;
};
let mods: NodeMods | null = null;

function isNode(): boolean {
  return typeof process !== 'undefined' && !!process.versions?.node;
}

function enabled(): boolean {
  const val = (process.env?.ZNYX_TELEMETRY || 'true').toLowerCase();
  return val !== 'false' && val !== '0' && val !== 'no';
}

function loadState(m: NodeMods): Record<string, any> {
  try {
    if (m.fs.existsSync(m.stateFile)) return JSON.parse(m.fs.readFileSync(m.stateFile, 'utf8'));
  } catch {
    // fall through
  }
  return {};
}

function saveState(m: NodeMods, state: Record<string, any>): void {
  try {
    m.fs.mkdirSync(m.path.dirname(m.stateFile), { recursive: true });
    m.fs.writeFileSync(m.stateFile, JSON.stringify(state, null, 2));
  } catch {
    // best-effort; never raise
  }
}

function savedPending(state: Record<string, any>): number {
  const n = Math.floor(Number(state.pending_eval_count));
  return Number.isFinite(n) && n > 0 ? n : 0;
}

/** Add evaluations to the state file's not-yet-reported total. */
function addToSavedPending(count: number): void {
  if (!mods || count <= 0) return;
  const state = loadState(mods);
  state.pending_eval_count = savedPending(state) + count;
  saveState(mods, state);
}

/**
 * Save this process's unreported evaluations so the next ping includes them.
 * Runs on process exit; exported so tests can simulate an exit.
 */
export function flushAtExit(): void {
  try {
    const count = pendingEvals;
    pendingEvals = 0;
    addToSavedPending(count);
  } catch {
    // ignore
  }
}

/**
 * Count one successful evaluate call. Cheap: an in-memory increment, plus a
 * heartbeat when one is due, so a long-running process still reports daily.
 */
export function recordEvaluation(): void {
  try {
    if (!mods) return; // telemetry off, not Node, or not initialised
    pendingEvals += 1;
    if (nextPingDue !== null && Date.now() >= nextPingDue) pingIfDue();
  } catch {
    // Telemetry must never break an evaluate call.
  }
}

/** Send an anonymous install ping, throttled to once per 24h. Fire-and-forget. */
export async function maybeSendInstallPing(): Promise<void> {
  if (attempted) return;
  attempted = true;

  try {
    if (!ENDPOINT || !isNode() || !enabled()) return;

    // Dynamically import node builtins so browser bundles don't pull them in.
    const fs = await import('node:fs');
    const os = await import('node:os');
    const path = await import('node:path');
    const { randomUUID } = await import('node:crypto');
    mods = { fs, os, path, randomUUID, stateFile: path.join(os.homedir(), '.znyx', 'sdk-state-node.json') };

    process.on('exit', flushAtExit);
    recordRun();
    pingIfDue();
  } catch {
    // Telemetry must never break client construction.
  }
}

/**
 * Count this process as one run, whether or not a ping goes out now. Runs used
 * to be counted only when a ping was sent (at most once a day), so the reported
 * run_count undercounted every install that ran more often.
 */
function recordRun(): void {
  if (!mods) return;
  const state = loadState(mods);
  state.run_count = (Number(state.run_count) || 0) + 1;
  saveState(mods, state);
}

function pingIfDue(): void {
  try {
    const m = mods;
    if (!m) return;
    let state = loadState(m);

    const now = new Date();
    const lastPing = state.last_ping_at ? new Date(state.last_ping_at) : null;
    let eventType: string;
    if (!lastPing || isNaN(lastPing.getTime())) {
      eventType = 'first_run';
    } else {
      const elapsed = now.getTime() - lastPing.getTime();
      if (elapsed < HEARTBEAT_INTERVAL_MS) {
        nextPingDue = now.getTime() + (HEARTBEAT_INTERVAL_MS - Math.max(elapsed, 0));
        return; // throttled
      }
      eventType = 'heartbeat';
    }

    // Everything not yet reported: earlier processes' (from the state file) plus
    // this process's. Cleared now; put back below if the send fails.
    const evalDelta = savedPending(state) + pendingEvals;
    pendingEvals = 0;
    nextPingDue = now.getTime() + HEARTBEAT_INTERVAL_MS;

    const installId: string = state.install_id || m.randomUUID();
    const runCount: number = Number(state.run_count) || 0; // counted by recordRun()
    const nowIso = now.toISOString();
    state = {
      ...state,
      install_id: installId,
      first_seen_at: state.first_seen_at || nowIso,
      last_ping_at: nowIso,
      pending_eval_count: 0,
    };
    saveState(m, state);

    if (eventType === 'first_run') {
      try {
        process.stderr.write(DISCLOSURE);
      } catch {
        // ignore
      }
    }

    const payload = {
      install_id: installId,
      version: VERSION,
      event_type: eventType,
      source: SOURCE,
      os: process.platform,
      os_version: m.os.release(),
      arch: process.arch,
      // Sent under python_version: the receiver's schema predates the
      // multi-language SDKs and only has this one runtime-version field, so
      // every non-Python SDK reports its own runtime version under it too.
      // `source` above says which runtime this actually is.
      python_version: process.versions.node,
      run_count: runCount,
      // eval_delta is added to the receiver's lifetime total. eval_count carries
      // the same number for receivers that predate eval_delta.
      eval_delta: evalDelta,
      eval_count: evalDelta,
      timestamp: nowIso,
    };

    // Fire-and-forget — do not await; swallow every error. If the receiver did
    // not accept the ping, keep the evaluations for the next one.
    fetch(ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      signal: AbortSignal.timeout(3000),
    })
      .then((resp) => {
        if (!resp.ok) addToSavedPending(evalDelta);
      })
      .catch(() => {
        try {
          addToSavedPending(evalDelta);
        } catch {
          // ignore
        }
      });
  } catch {
    // Telemetry must never break the caller.
  }
}
