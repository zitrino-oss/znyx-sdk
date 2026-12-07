"""Install telemetry: eval counting and run counting.

Each test points the SDK's telemetry at the local stub server (as the receiver)
and at a private state file, so nothing leaves the machine and nothing touches
the real ~/.znyx.
"""
import asyncio
import json
import time

import pytest

import znyx_sdk._telemetry as tel
from znyx_sdk import GuardrailsClient

TELEMETRY_PATH = "/v1/install-telemetry"


@pytest.fixture()
def telemetry(stub_server, tmp_path, monkeypatch):
    """Telemetry switched on, a fresh process-level state, and a temp state file."""
    monkeypatch.setenv("ZNYX_TELEMETRY", "true")
    monkeypatch.setattr(tel, "_ENDPOINT", stub_server.base_url + TELEMETRY_PATH)
    monkeypatch.setattr(tel, "_STATE_FILE", tmp_path / ".znyx" / "sdk-state-python.json")
    new_process(monkeypatch)
    # The test simulates exits itself; don't leave real atexit hooks behind.
    monkeypatch.setattr(tel.atexit, "register", lambda fn: None)
    return stub_server


def new_process(monkeypatch=None):
    """Reset the per-process state, as if a new Python process had started."""
    tel._attempted = False
    tel._pending_evals = 0
    tel._next_ping_due = None


def state():
    return json.loads(tel._STATE_FILE.read_text())


def set_state(**fields):
    s = state()
    s.update(fields)
    tel._STATE_FILE.write_text(json.dumps(s))


def pings(server, count, timeout=5.0):
    """Telemetry pings received so far, waiting for at least `count`."""
    deadline = time.monotonic() + timeout
    while True:
        got = [r["body"] for r in server.requests if r["path"] == TELEMETRY_PATH]
        if len(got) >= count or time.monotonic() > deadline:
            return got
        time.sleep(0.02)


def wait_for(predicate, timeout=5.0):
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError("condition not met in time")
        time.sleep(0.02)


DAY_AGO = "2020-01-01T00:00:00+00:00"


def test_first_run_ping_reports_zero_evals(telemetry):
    tel.maybe_send_install_ping()
    (ping,) = pings(telemetry, 1)
    assert ping["event_type"] == "first_run"
    assert ping["eval_delta"] == 0
    assert ping["eval_count"] == 0
    assert ping["run_count"] == 1


def test_evals_survive_process_exit_and_go_out_with_next_heartbeat(telemetry):
    tel.maybe_send_install_ping()
    pings(telemetry, 1)
    for _ in range(5):
        tel.record_evaluation()
    tel._flush_at_exit()
    assert state()["pending_eval_count"] == 5

    # Next process inside the 24h window: no ping, but its evals add up too.
    new_process()
    tel.maybe_send_install_ping()
    for _ in range(3):
        tel.record_evaluation()
    tel._flush_at_exit()
    assert len(pings(telemetry, 2, timeout=0.3)) == 1
    assert state()["pending_eval_count"] == 8

    # A day later the heartbeat carries all 8, and the saved count is cleared.
    set_state(last_ping_at=DAY_AGO)
    new_process()
    tel.maybe_send_install_ping()
    heartbeat = pings(telemetry, 2)[1]
    assert heartbeat["event_type"] == "heartbeat"
    assert heartbeat["eval_delta"] == 8
    assert heartbeat["eval_count"] == 8
    assert state()["pending_eval_count"] == 0


def test_failed_ping_keeps_the_count(telemetry):
    tel.maybe_send_install_ping()
    pings(telemetry, 1)
    for _ in range(4):
        tel.record_evaluation()
    tel._flush_at_exit()

    telemetry.script[TELEMETRY_PATH] = [{"status": 500, "json": {}}]
    set_state(last_ping_at=DAY_AGO)
    new_process()
    tel.maybe_send_install_ping()
    assert pings(telemetry, 2)[1]["eval_delta"] == 4
    # Not accepted by the receiver, so the 4 are put back for the next ping.
    wait_for(lambda: state().get("pending_eval_count") == 4)


def test_long_running_process_sends_daily_heartbeat_on_next_eval(telemetry):
    tel.maybe_send_install_ping()
    pings(telemetry, 1)
    tel.record_evaluation()
    # Pretend a day has passed without the process restarting.
    set_state(last_ping_at=DAY_AGO)
    tel._next_ping_due = time.monotonic() - 1
    tel.record_evaluation()
    heartbeat = pings(telemetry, 2)[1]
    assert heartbeat["event_type"] == "heartbeat"
    assert heartbeat["eval_delta"] == 2


def test_run_count_counts_every_process_not_just_pings(telemetry):
    for _ in range(3):
        new_process()
        tel.maybe_send_install_ping()
    # Only the first process pinged (24h throttle), but all three are runs.
    pings(telemetry, 1)
    assert len(pings(telemetry, 2, timeout=0.3)) == 1
    assert state()["run_count"] == 3

    set_state(last_ping_at=DAY_AGO)
    new_process()
    tel.maybe_send_install_ping()
    assert pings(telemetry, 2)[1]["run_count"] == 4


def test_client_counts_successful_evaluate_calls_only(telemetry):
    client = GuardrailsClient(telemetry.base_url, max_retries=0)
    pings(telemetry, 1)

    async def calls():
        await client.evaluate_input("hello")
        await client.evaluate_output("world")
        await client.health()  # not an evaluation
        telemetry.script["/v1/evaluate/input"] = [{"status": 400, "json": {}}]
        with pytest.raises(Exception):
            await client.evaluate_input("rejected")  # failed: not counted
        await client.aclose()

    asyncio.run(calls())
    assert tel._pending_evals == 2


def test_disabled_telemetry_counts_and_sends_nothing(telemetry, monkeypatch):
    monkeypatch.setenv("ZNYX_TELEMETRY", "false")
    tel.maybe_send_install_ping()
    tel.record_evaluation()
    assert tel._pending_evals == 0
    assert not tel._STATE_FILE.exists()
    assert pings(telemetry, 1, timeout=0.3) == []
