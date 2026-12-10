#!/usr/bin/env python3
"""Restart mujina when it is running but its boards have stopped hashing.

systemd already restarts mujina when the process dies. This covers the case
it cannot see: the process is alive but nothing is being hashed (a hang like
the startup deadlock fixed in the scheduler, a wedged USB board, a board
that never came back). Run every 2 minutes by mujina-watchdog.timer.

It restarts mujina.service when, for longer than MUJINA_WATCHDOG_STALL_MIN
minutes (default 10):
  - the API does not answer, or
  - a board's nonce count stops increasing, or
  - fewer than MUJINA_WATCHDOG_BOARDS boards are present (0 = don't check).

It does nothing while mujina is stopped, has been up for less than the stall
window, mining is paused, no mining source has work (no source set up yet, a
node syncing or restarting, a pool unreachable: mujina reconnects on its
own), or a board has latched off after an overheat (that latch is meant to
hold until someone looks).
"""
import json
import os
import subprocess
import sys
import time
import urllib.request

SERVICE = "mujina.service"
STATE = os.path.join(os.environ.get("STATE_DIRECTORY", "/var/lib/mujina-watchdog"), "state.json")
API = os.environ.get("MUJINA_API_LISTEN", "127.0.0.1:7785").replace("0.0.0.0", "127.0.0.1")
STALL_S = 60 * int(os.environ.get("MUJINA_WATCHDOG_STALL_MIN", "10") or 10)
BOARDS = int(os.environ.get("MUJINA_WATCHDOG_BOARDS", "0") or 0)


def log(msg):
    print(msg, flush=True)


def systemctl(*args):
    return subprocess.run(["systemctl", *args], capture_output=True, text=True)


def active_since_s():
    """Seconds mujina.service has been active, or None if it is not."""
    if systemctl("is-active", "--quiet", SERVICE).returncode != 0:
        return None
    out = systemctl("show", "-p", "ActiveEnterTimestampMonotonic", "--value", SERVICE).stdout
    try:
        entered_us = int(out.strip())
    except ValueError:
        return None
    return time.clock_gettime(time.CLOCK_MONOTONIC) - entered_us / 1e6


def overheat_latched(state, up, now):
    """Whether a board latched off after an overheat in this run of the
    service. Only errors are searched (journald indexes the priority), and
    only since the last check: searching the whole run's journal every two
    minutes cost about 11 s of CPU with debug logging on. Once seen, the
    latch is remembered until the service restarts."""
    if state.get("overheat"):
        return True
    since = state.get("overheat_checked")
    window = int(min(up, now - since if since else up)) + 60
    out = subprocess.run(
        ["journalctl", "-u", SERVICE, "-p", "err", "--since", f"-{window}s", "-q", "--no-pager",
         "-g", "OVERHEATED"],
        capture_output=True, text=True,
    ).stdout
    state["overheat_checked"] = now
    if out.strip():
        state["overheat"] = True
    return bool(out.strip())


def get(path):
    with urllib.request.urlopen(f"http://{API}/api/v0/{path}", timeout=5) as r:
        return json.load(r)


def load_state():
    try:
        with open(STATE) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def save_state(state):
    os.makedirs(os.path.dirname(STATE), exist_ok=True)
    tmp = STATE + ".tmp"
    with open(tmp, "w") as f:
        json.dump(state, f)
    os.replace(tmp, STATE)


def restart(reason):
    log(f"restarting {SERVICE}: {reason}")
    r = systemctl("restart", SERVICE)
    if r.returncode != 0:
        log(f"restart failed: {r.stderr.strip()}")
    save_state({})


def main():
    now = time.time()
    up = active_since_s()
    if up is None:
        save_state({})
        return 0  # stopped on purpose, or systemd is already restarting it
    state = load_state()
    if state.get("service_up_since") is None or abs(state["service_up_since"] - (now - up)) > 30:
        state = {"service_up_since": now - up}  # a new run of the service
    if up < STALL_S:
        save_state(state)
        return 0

    # API liveness.
    try:
        miner = get("miner")
        boards = get("boards")
        state.pop("api_down_since", None)
    except Exception as e:  # noqa: BLE001 - any failure means "not answering"
        since = state.setdefault("api_down_since", now)
        save_state(state)
        if now - since >= STALL_S:
            restart(f"API not answering for {int(now - since)} s ({e})")
        return 0

    if miner.get("paused"):
        save_state(state)
        return 0
    # No source with work (nothing set up yet, a node syncing or restarting,
    # a pool down): Mujina waits and reconnects on its own; a restart would
    # only add outages.
    sources = miner.get("sources") or []
    if not any(s.get("has_work") for s in sources):
        log("no mining source has work; leaving mujina to wait for it")
        state["boards"] = {}  # don't count the wait as a stall
        save_state(state)
        return 0
    if overheat_latched(state, up, now):
        log("a board latched off after an overheat; not restarting (check it, then restart mujina)")
        save_state(state)
        return 0

    # Per-board progress.
    seen = state.setdefault("boards", {})
    stalled = []
    present = 0
    for b in boards:
        threads = b.get("threads") or []
        if not threads:
            continue
        present += 1
        count = sum((t.get("nonces") or 0) + (t.get("hw_errors") or 0) for t in threads)
        prev = seen.get(b["name"])
        if prev is None or count != prev["count"]:
            seen[b["name"]] = {"count": count, "changed": now}
        elif now - prev["changed"] >= STALL_S:
            stalled.append(f"{b['name']} (no nonces for {int(now - prev['changed'])} s)")

    if BOARDS and present < BOARDS:
        since = state.setdefault("missing_since", now)
        if now - since >= STALL_S:
            stalled.append(f"{present} of {BOARDS} boards present for {int(now - since)} s")
    else:
        state.pop("missing_since", None)

    save_state(state)
    if stalled:
        restart("; ".join(stalled))
    return 0


if __name__ == "__main__":
    sys.exit(main())
