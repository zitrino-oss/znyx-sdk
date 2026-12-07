//! Anonymous install telemetry for the ZNYX Rust SDK.
//!
//! Sends a single fire-and-forget ping when a client is first constructed, then
//! at most one "heartbeat" ping per 24h. Non-sensitive metadata only:
//! install_id (random UUID, persisted to `~/.znyx/sdk-state-rust.json`), SDK
//! version, source (`"rust-sdk"`), OS / arch / crate version, run_count (processes
//! that created a client: counted once per process, even when no ping is due), and
//! eval_delta: how many evaluate calls succeeded since the previous ping (a number
//! only, never content). Calls not yet reported are kept in the state file and
//! sent with the next ping. Rust has no process-exit hook, so this process's
//! count is saved when a client is dropped and at most once a minute while
//! evaluating. The state file is per language, so this SDK's ping schedule is
//! independent of any other ZNYX SDK installed on the same machine.
//!
//! No PII, no request content, no tenant data. Opt out with `ZNYX_TELEMETRY=false`
//! (on by default). Disclosed once to stderr on the first run. Every operation is
//! best-effort — telemetry must never slow down, block, or break the calling
//! application. See TELEMETRY.md.

use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const HEARTBEAT_INTERVAL_SECONDS: u64 = 86_400; // 24h
// How often an evaluating process saves its count to the state file, so a process
// that exits without dropping its client loses at most this much.
const FLUSH_INTERVAL: Duration = Duration::from_secs(60);

/// In-process eval counting. Also serializes every state-file read-modify-write.
struct Counter {
    /// Evaluations counted in this process and not yet written to the state file.
    pending: u64,
    /// When the next heartbeat is due; None until the first check.
    next_ping_due: Option<Instant>,
    last_flush: Option<Instant>,
}

static COUNTER: Mutex<Counter> = Mutex::new(Counter {
    pending: 0,
    next_ping_due: None,
    last_flush: None,
});
// True once this process has telemetry on (set by maybe_send_install_ping).
static ACTIVE: AtomicBool = AtomicBool::new(false);

fn counter() -> MutexGuard<'static, Counter> {
    // A panic elsewhere while holding the lock must not disable telemetry forever.
    COUNTER.lock().unwrap_or_else(|e| e.into_inner())
}

fn read_count(state: &Value, key: &str) -> u64 {
    state.get(key).and_then(|v| v.as_u64()).unwrap_or(0)
}
// pub(crate) so the client can send the same identifier as an X-Znyx-Sdk
// request header without a second literal to keep in step.
pub(crate) const SOURCE: &str = "rust-sdk";

const DISCLOSURE: &str = "[znyx-sdk] Anonymous usage telemetry is on (install id, SDK version, OS - \
no PII, no request content). Opt out with ZNYX_TELEMETRY=false.";

// Only attempt once per process, no matter how many clients are constructed.
static ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// Telemetry endpoint. Defaults to the ZNYX production receiver so anonymous
/// install telemetry is on out of the box (opt-out, fully transparent). Override
/// with `ZNYX_TELEMETRY_URL` (or `ZNYX_HEARTBEAT_URL`), or opt out with
/// `ZNYX_TELEMETRY=false`.
fn endpoint() -> String {
    // Defaults to the ZNYX receiver. ZNYX_TELEMETRY_URL (or ZNYX_HEARTBEAT_URL) overrides it.
    // An EMPTY value removes the destination, which is distinct from leaving it unset: with
    // no destination nothing is sent even though this SDK is opt-out, giving an air-gapped
    // deployment a verifiable guarantee. Note the absence of a `.filter(|s| !s.is_empty())`
    // here — that would collapse "" back into the default and defeat the point.
    for name in ["ZNYX_TELEMETRY_URL", "ZNYX_HEARTBEAT_URL"] {
        if let Ok(value) = env::var(name) {
            return value.trim().to_string();
        }
    }
    "https://cp.znyx.ai/v1/install-telemetry".to_string()
}

fn enabled() -> bool {
    let val = env::var("ZNYX_TELEMETRY")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("GUARDRAILS_TELEMETRY").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "true".to_string())
        .to_lowercase();
    val != "false" && val != "0" && val != "no"
}

fn state_file() -> Option<PathBuf> {
    // Resolve the home directory without pulling in an extra crate.
    let home = env::var("HOME")
        .ok()
        .or_else(|| env::var("USERPROFILE").ok())?;
    Some(PathBuf::from(home).join(".znyx").join("sdk-state-rust.json"))
}

fn load_state(path: &PathBuf) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}))
}

fn save_state(path: &PathBuf, state: &Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(s) = serde_json::to_string_pretty(state) {
        let _ = std::fs::write(path, s);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Format seconds-since-epoch as a minimal ISO-8601 UTC timestamp.
fn iso8601(secs: u64) -> String {
    // Days since epoch → civil date via the algorithm from Howard Hinnant's
    // chrono paper (avoids a chrono/time dependency).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y, m, d, h, mi, s
    )
}

fn parse_iso8601_secs(ts: &str) -> Option<u64> {
    // Expect "YYYY-MM-DDTHH:MM:SS[.fff]Z" (or "+00:00"). Parse the fields we need.
    let bytes = ts.as_bytes();
    if ts.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let num = |a: usize, b: usize| ts.get(a..b)?.parse::<i64>().ok();
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, min, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);

    // Civil date → days since epoch (inverse of the algorithm above).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    let total = days * 86_400 + hour * 3600 + min * 60 + sec;
    u64::try_from(total).ok()
}

fn sdk_version() -> String {
    option_env!("CARGO_PKG_VERSION")
        .unwrap_or("unknown")
        .to_string()
}

/// Best-effort OS release string, for parity with the other SDKs. Rust has no
/// portable stdlib API for this, so shell out to `uname -r` on unix; elsewhere
/// (e.g. Windows) return None, which serializes to JSON null.
fn os_version() -> Option<String> {
    if cfg!(unix) {
        std::process::Command::new("uname")
            .arg("-r")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    }
}

/// Send an anonymous install ping, throttled to once per 24h. Fire-and-forget.
pub(crate) fn maybe_send_install_ping() {
    if ATTEMPTED.swap(true, Ordering::SeqCst) {
        return;
    }

    // Everything is wrapped so telemetry can never panic into client construction.
    let result = std::panic::catch_unwind(|| {
        if !enabled() || endpoint().is_empty() {
            return;
        }
        let path = match state_file() {
            Some(p) => p,
            None => return,
        };
        ACTIVE.store(true, Ordering::SeqCst);

        let mut c = counter();
        record_run(&path);
        ping_if_due(&path, &mut c);
    });
    let _ = result;
}

/// Count one successful evaluate call. Cheap: an in-memory increment, plus a
/// heartbeat when one is due, so a long-running process still reports daily.
pub(crate) fn record_evaluation() {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        let path = match state_file() {
            Some(p) => p,
            None => return,
        };
        let mut c = counter();
        c.pending += 1;
        let now = Instant::now();
        if c.next_ping_due.map_or(false, |due| now >= due) {
            ping_if_due(&path, &mut c);
        } else if c.last_flush.map_or(true, |t| now.duration_since(t) >= FLUSH_INTERVAL) {
            flush(&path, &mut c);
        }
    });
}

/// Save this process's unreported evaluations so the next ping includes them.
/// Called when a client is dropped; safe to call any number of times.
pub(crate) fn flush_pending() {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        if let Some(path) = state_file() {
            flush(&path, &mut counter());
        }
    });
}

// Caller holds the counter lock.
fn flush(path: &PathBuf, c: &mut Counter) {
    c.last_flush = Some(Instant::now());
    let n = std::mem::take(&mut c.pending);
    add_to_saved_pending(path, n);
}

// Caller holds the counter lock.
fn add_to_saved_pending(path: &PathBuf, count: u64) {
    if count == 0 {
        return;
    }
    let mut state = load_state(path);
    let total = read_count(&state, "pending_eval_count") + count;
    if let Value::Object(map) = &mut state {
        map.insert("pending_eval_count".into(), json!(total));
    }
    save_state(path, &state);
}

/// Count this process as one run, whether or not a ping goes out now. Runs used
/// to be counted only when a ping was sent (at most once a day), so the reported
/// run_count undercounted every install that ran more often.
/// Caller holds the counter lock.
fn record_run(path: &PathBuf) {
    let mut state = load_state(path);
    let runs = read_count(&state, "run_count") + 1;
    if let Value::Object(map) = &mut state {
        map.insert("run_count".into(), json!(runs));
    }
    save_state(path, &state);
}

// Caller holds the counter lock.
fn ping_if_due(path: &PathBuf, c: &mut Counter) {
    let endpoint = endpoint();
    if endpoint.is_empty() {
        return;
    }
    let mut state = load_state(path);
    let now = now_secs();

    let event_type = match state.get("last_ping_at").and_then(|v| v.as_str()) {
        None => "first_run",
        Some(last) => {
            let elapsed = match parse_iso8601_secs(last) {
                Some(then) => now.saturating_sub(then),
                None => HEARTBEAT_INTERVAL_SECONDS, // unparseable -> treat as due
            };
            if elapsed < HEARTBEAT_INTERVAL_SECONDS {
                c.next_ping_due = Some(
                    Instant::now() + Duration::from_secs(HEARTBEAT_INTERVAL_SECONDS - elapsed),
                );
                return; // throttled
            }
            "heartbeat"
        }
    };

    // Everything not yet reported: earlier processes' (from the state file) plus
    // this process's. Cleared now; the send thread puts it back if it fails.
    let eval_delta = read_count(&state, "pending_eval_count") + std::mem::take(&mut c.pending);
    c.next_ping_due = Some(Instant::now() + Duration::from_secs(HEARTBEAT_INTERVAL_SECONDS));

    let install_id = state
        .get("install_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let run_count = read_count(&state, "run_count"); // counted by record_run()
    let now_iso = iso8601(now);

    if let Value::Object(map) = &mut state {
        map.insert("install_id".into(), json!(install_id));
        map.entry("first_seen_at")
            .or_insert_with(|| json!(now_iso));
        map.insert("last_ping_at".into(), json!(now_iso));
        map.insert("pending_eval_count".into(), json!(0));
    }
    save_state(path, &state);

    if event_type == "first_run" {
        eprintln!("{}", DISCLOSURE);
    }

    let payload = json!({
        "install_id": install_id,
        "version": sdk_version(),
        "event_type": event_type,
        "source": SOURCE,
        "os": std::env::consts::OS,
        "os_version": os_version(),
        "arch": std::env::consts::ARCH,
        "run_count": run_count,
        // eval_delta is added to the receiver's lifetime total. eval_count carries
        // the same number for receivers that predate eval_delta.
        "eval_delta": eval_delta,
        "eval_count": eval_delta,
        "timestamp": now_iso,
    });

    // Fire-and-forget on a detached thread with a blocking client, so we do
    // not depend on an ambient async runtime and never block the caller.
    let thread_path = path.clone();
    let spawned = std::thread::Builder::new()
        .name("znyx-telemetry".into())
        .spawn(move || {
            if !post(&endpoint, &payload) {
                // Not counted by the receiver: keep them for the next ping.
                let _c = counter();
                add_to_saved_pending(&thread_path, eval_delta);
            }
        });
    if spawned.is_err() {
        add_to_saved_pending(path, eval_delta); // never sent: keep them
    }
}

/// True when the receiver accepted the ping.
fn post(endpoint: &str, payload: &Value) -> bool {
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    // Telemetry must never fail the app: any error is just "not accepted".
    match client.post(endpoint).json(payload).send() {
        Ok(resp) => resp.status().as_u16() < 400,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_matches_known_utc_instants() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(iso8601(1_752_192_000), "2025-07-11T00:00:00Z");
    }

    #[test]
    fn parse_inverts_format_exactly() {
        for &s in &[0u64, 1, 59, 86_400, 1_700_000_000, 1_752_192_000] {
            assert_eq!(parse_iso8601_secs(&iso8601(s)), Some(s), "round-trip {s}");
        }
    }

    #[test]
    fn parse_accepts_both_offset_and_z_and_fractions() {
        // Stay lenient: state files written by older releases may carry either style.
        assert_eq!(parse_iso8601_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_secs("1970-01-01T00:00:00+00:00"), Some(0));
        assert_eq!(
            parse_iso8601_secs("2023-11-14T22:13:20.123456+00:00"),
            Some(1_700_000_000)
        );
    }

    #[test]
    fn parse_rejects_garbage() {
        assert_eq!(parse_iso8601_secs("not-a-timestamp"), None);
        assert_eq!(parse_iso8601_secs(""), None);
    }

    // ── eval / run counting ─────────────────────────────────────────────────
    //
    // These call the path-taking helpers directly with a private state file under
    // target/, so they never touch the real ~/.znyx. They share the COUNTER and
    // ZNYX_TELEMETRY_URL, so they run one at a time.

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    static SERIAL: Mutex<()> = Mutex::new(());

    fn temp_state(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("telemetry-tests")
            .join(format!("{}-{}", name, uuid::Uuid::new_v4()));
        dir.join(".znyx").join("sdk-state-rust.json")
    }

    /// A one-shot receiver: answers the next request with `status` and hands its
    /// JSON body back.
    fn receiver(status: u16) -> (String, mpsc::Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/install-telemetry", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = sock.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text[..split]
                        .lines()
                        .find_map(|l| {
                            let l = l.to_ascii_lowercase();
                            l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if buf.len() >= split + 4 + len {
                        let body = &text[split + 4..split + 4 + len];
                        let _ = tx.send(serde_json::from_str(body).unwrap());
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let reply = format!("HTTP/1.1 {} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", status);
            let _ = sock.write_all(reply.as_bytes());
        });
        (url, rx)
    }

    fn wait_until(cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "condition not met in time");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn run_count_and_saved_pending_accumulate() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let path = temp_state("accumulate");
        record_run(&path);
        record_run(&path);
        add_to_saved_pending(&path, 5);
        add_to_saved_pending(&path, 3);
        add_to_saved_pending(&path, 0);
        let state = load_state(&path);
        assert_eq!(read_count(&state, "run_count"), 2);
        assert_eq!(read_count(&state, "pending_eval_count"), 8);
    }

    #[test]
    fn heartbeat_sends_saved_and_in_process_evals_then_clears_them() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let path = temp_state("heartbeat");
        record_run(&path);
        add_to_saved_pending(&path, 5); // from earlier processes
        let mut state = load_state(&path);
        state["last_ping_at"] = json!("2020-01-01T00:00:00Z"); // over a day ago
        save_state(&path, &state);

        let (url, pings) = receiver(200);
        env::set_var("ZNYX_TELEMETRY_URL", &url);
        {
            let mut c = counter();
            c.pending = 2; // this process
            ping_if_due(&path, &mut c);
            assert_eq!(c.pending, 0);
        }
        let ping = pings.recv_timeout(Duration::from_secs(5)).expect("ping sent");
        env::remove_var("ZNYX_TELEMETRY_URL");

        assert_eq!(ping["event_type"], "heartbeat");
        assert_eq!(ping["eval_delta"], 7);
        assert_eq!(ping["eval_count"], 7);
        assert_eq!(ping["run_count"], 1);
        assert_eq!(read_count(&load_state(&path), "pending_eval_count"), 0);
    }

    #[test]
    fn failed_ping_puts_the_count_back() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let path = temp_state("failed");
        add_to_saved_pending(&path, 4);

        let (url, pings) = receiver(500);
        env::set_var("ZNYX_TELEMETRY_URL", &url);
        {
            let mut c = counter();
            c.pending = 0;
            ping_if_due(&path, &mut c); // no last_ping_at: a first_run ping
        }
        let ping = pings.recv_timeout(Duration::from_secs(5)).expect("ping sent");
        env::remove_var("ZNYX_TELEMETRY_URL");

        assert_eq!(ping["event_type"], "first_run");
        assert_eq!(ping["eval_delta"], 4);
        wait_until(|| read_count(&load_state(&path), "pending_eval_count") == 4);
    }

    #[test]
    fn throttled_ping_sends_nothing_and_keeps_the_count() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let path = temp_state("throttled");
        let mut state = json!({ "last_ping_at": iso8601(now_secs()) });
        state["pending_eval_count"] = json!(6);
        save_state(&path, &state);

        let mut c = counter();
        c.pending = 1;
        c.next_ping_due = None;
        ping_if_due(&path, &mut c);
        assert_eq!(c.pending, 1, "nothing sent, so nothing taken");
        assert!(c.next_ping_due.is_some(), "learns when the next ping is due");
        assert_eq!(read_count(&load_state(&path), "pending_eval_count"), 6);
        c.pending = 0;
    }
}
