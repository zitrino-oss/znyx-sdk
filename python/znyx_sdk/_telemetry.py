"""Anonymous install telemetry for the ZNYX Python SDK.

Sends a single fire-and-forget ping when a client is first constructed, then at
most one "heartbeat" ping per 24h. Non-sensitive metadata only:

    install_id (random UUID, persisted to ~/.znyx/sdk-state-python.json),
    SDK version, source ("python-sdk"), OS / arch / Python version,
    run_count (processes that created a client: counted once per process, even
    when no ping is due),
    and eval_delta: how many evaluate calls succeeded since the previous ping (a
    number only, never content). Calls not yet reported are kept in the state file
    across process exits and sent with the next ping.

No PII, no request content, no tenant data. Mirrors the runtime heartbeat
(app/runtime/heartbeat.py) so SDK installs land in the same anonymous_installs
table, tagged with source so they're distinguishable from runtime installs.

Opt-out: set ZNYX_TELEMETRY=false (on by default). Disclosed once to stderr on
the first run. Every operation here is best-effort — telemetry must never slow
down, block, or break the calling application.
"""
import atexit
import json
import os
import platform
import sys
import threading
import time
import uuid
from datetime import datetime, timezone
from pathlib import Path

_DEFAULT_ENDPOINT = "https://cp.znyx.ai/v1/install-telemetry"


def _resolve_endpoint() -> str:
    """Where install pings go.

    Defaults to the ZNYX receiver. ZNYX_TELEMETRY_URL (or ZNYX_HEARTBEAT_URL) overrides it.
    Setting either to an EMPTY string removes the destination, which is a distinct outcome
    from leaving it unset: with no destination nothing is sent even though this SDK is
    opt-out, giving an air-gapped deployment a verifiable guarantee. A plain
    ``getenv(...) or default`` cannot express that, because "" and unset are both falsy.

    NOTE: this SDK is opt-OUT, while the runtime heartbeat is opt-IN. See TELEMETRY.md.
    """
    for name in ("ZNYX_TELEMETRY_URL", "ZNYX_HEARTBEAT_URL"):
        value = os.getenv(name)
        if value is not None:
            return value.strip()
    return _DEFAULT_ENDPOINT


_ENDPOINT = _resolve_endpoint()
_STATE_FILE = Path.home() / ".znyx" / "sdk-state-python.json"
_HEARTBEAT_INTERVAL = 86400  # seconds (24h) — don't ping more often than this
_SOURCE = "python-sdk"

# Only attempt once per process, no matter how many clients are constructed.
_attempted = False

# Evaluations counted in this process and not yet written to the state file.
# Guarded by _lock because the sync wrapper and user threads can evaluate concurrently.
_lock = threading.Lock()
_pending_evals = 0
# time.monotonic() at which the next heartbeat is due; None until the first check.
# Lets record_evaluation() decide "is a ping due?" without reading the state file.
_next_ping_due = None

_DISCLOSURE = (
    "[znyx-sdk] Anonymous usage telemetry is on (install id, SDK version, OS - "
    "no PII, no request content). Opt out with ZNYX_TELEMETRY=false.\n"
)


def _enabled() -> bool:
    """Telemetry is on unless explicitly disabled.

    This is opt-OUT and deliberately does NOT mirror the runtime, whose heartbeat is
    opt-IN (ZNYX_TELEMETRY defaults to false there). The docstring used to claim parity
    with the runtime, which was the opposite of the truth. See TELEMETRY.md.
    """
    val = (os.getenv("ZNYX_TELEMETRY") or os.getenv("GUARDRAILS_TELEMETRY") or "true").lower()
    return val not in ("false", "0", "no")


def _now() -> datetime:
    return datetime.now(timezone.utc)


def _load_state() -> dict:
    try:
        if _STATE_FILE.exists():
            return json.loads(_STATE_FILE.read_text())
    except (OSError, json.JSONDecodeError):
        pass
    return {}


def _save_state(state: dict) -> None:
    try:
        _STATE_FILE.parent.mkdir(parents=True, exist_ok=True)
        _STATE_FILE.write_text(json.dumps(state, indent=2))
    except OSError:
        pass  # best-effort; never raise


def _sdk_version() -> str:
    # Lazy import to avoid a circular import at package load time.
    try:
        from znyx_sdk import __version__
        return __version__
    except Exception:
        return "unknown"


def _add_to_saved_pending(count: int) -> None:
    """Add evaluations to the state file's not-yet-reported total."""
    if count <= 0:
        return
    with _lock:
        state = _load_state()
        state["pending_eval_count"] = _saved_pending(state) + count
        _save_state(state)


def _saved_pending(state: dict) -> int:
    try:
        return max(0, int(state.get("pending_eval_count", 0)))
    except (TypeError, ValueError):
        return 0


def _post(payload: dict) -> None:
    ok = False
    try:
        import httpx
        resp = httpx.post(_ENDPOINT, json=payload, timeout=3.0)
        ok = resp.status_code < 400
    except Exception:
        pass  # never fail the app because of telemetry
    if not ok:
        # Not counted by the receiver: keep them for the next ping.
        try:
            _add_to_saved_pending(int(payload.get("eval_delta") or 0))
        except Exception:
            pass


def _flush_at_exit() -> None:
    """Save this process's unreported evaluations so the next ping includes them."""
    global _pending_evals
    try:
        with _lock:
            count, _pending_evals = _pending_evals, 0
        _add_to_saved_pending(count)
    except Exception:
        pass


def record_evaluation() -> None:
    """Count one successful evaluate call. Cheap: an in-memory increment, plus a
    heartbeat when one is due, so a long-running process still reports daily."""
    global _pending_evals
    try:
        if not _ENDPOINT or not _enabled():
            return
        with _lock:
            _pending_evals += 1
            due = _next_ping_due is not None and time.monotonic() >= _next_ping_due
        if due:
            _ping_if_due()
    except Exception:
        pass  # telemetry must never break an evaluate call


def maybe_send_install_ping() -> None:
    """Send an anonymous install ping, throttled to once per 24h. Fire-and-forget."""
    global _attempted
    if _attempted:
        return
    _attempted = True

    try:
        if not _ENDPOINT or not _enabled():
            return
        atexit.register(_flush_at_exit)
        _record_run()
        _ping_if_due()
    except Exception:
        pass  # telemetry must never break client construction


def _record_run() -> None:
    """Count this process as one run, whether or not a ping goes out now. Runs
    used to be counted only when a ping was sent (at most once a day), so the
    reported run_count undercounted every install that ran more often."""
    with _lock:
        state = _load_state()
        try:
            runs = int(state.get("run_count", 0))
        except (TypeError, ValueError):
            runs = 0
        state["run_count"] = runs + 1
        _save_state(state)


def _ping_if_due() -> None:
    global _pending_evals, _next_ping_due
    try:
        with _lock:
            state = _load_state()
            last_ping = state.get("last_ping_at")

            if not last_ping:
                event_type = "first_run"
            else:
                try:
                    elapsed = (_now() - datetime.fromisoformat(last_ping)).total_seconds()
                except (ValueError, TypeError):
                    elapsed = _HEARTBEAT_INTERVAL  # unparseable -> treat as due
                if elapsed < _HEARTBEAT_INTERVAL:
                    _next_ping_due = time.monotonic() + (_HEARTBEAT_INTERVAL - max(elapsed, 0))
                    return  # throttled
                event_type = "heartbeat"

            # Everything not yet reported: earlier processes' (from the state file)
            # plus this process's. Cleared now; _post puts it back if the send fails.
            eval_delta = _saved_pending(state) + _pending_evals
            _pending_evals = 0
            _next_ping_due = time.monotonic() + _HEARTBEAT_INTERVAL

            install_id = state.get("install_id") or str(uuid.uuid4())
            try:
                run_count = int(state.get("run_count", 0))  # counted by _record_run()
            except (TypeError, ValueError):
                run_count = 0
            now_iso = _now().isoformat()
            state.update({
                "install_id": install_id,
                "first_seen_at": state.get("first_seen_at", now_iso),
                "last_ping_at": now_iso,
                "pending_eval_count": 0,
            })
            _save_state(state)

        if event_type == "first_run":
            try:
                sys.stderr.write(_DISCLOSURE)
            except Exception:
                pass

        payload = {
            "install_id": install_id,
            "version": _sdk_version(),
            "event_type": event_type,
            "source": _SOURCE,
            "os": platform.system(),
            "os_version": platform.release(),
            "arch": platform.machine(),
            "python_version": platform.python_version(),
            "run_count": run_count,
            # eval_delta is added to the receiver's lifetime total. eval_count carries
            # the same number for receivers that predate eval_delta.
            "eval_delta": eval_delta,
            "eval_count": eval_delta,
            "timestamp": now_iso,
        }
        threading.Thread(target=_post, args=(payload,), daemon=True).start()
    except Exception:
        pass  # telemetry must never break the caller
