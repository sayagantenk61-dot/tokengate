#!/usr/bin/env python3
"""Production-topology test for tokengate.

Topology mirrors the real Hermes tree:

    python3 (stand-in for the agent process, pid 47)
      └─ /bin/sh -c "sleep 120"      <- the "terminal command" Hermes is running
    tokengate (detached, reparented to init)  <- the watcher daemon

The daemon is started detached and its launcher exits immediately, so the
daemon's ancestor chain is [tokengate, 1] — it does NOT include the terminal
shell. That is exactly the production case, where the watcher runs outside any
terminal command.
"""
import os
import pathlib
import signal
import subprocess
import sys
import time

BIN = os.path.expanduser("~/.cargo/bin/tokengate")
DB = "/tmp/tg_prod_test.db"
LOG = "/tmp/tg_prod_test.log"


def proc_state(pid):
    try:
        s = pathlib.Path(f"/proc/{pid}/stat").read_text()
        return s[s.rfind(")") + 2]
    except OSError:
        return "?"


def main():
    subprocess.run(["cp", os.path.expanduser("~/.hermes/state.db"), DB], check=True)

    # The "terminal command" the agent is running.
    term = subprocess.Popen(
        ["/bin/sh", "-c", "sleep 120"], start_new_session=True
    )
    time.sleep(0.5)
    print(f"terminal cmd pid={term.pid} pgid={os.getpgid(term.pid)} state={proc_state(term.pid)}")
    print(f"terminal cmd ancestry: {' -> '.join(os.path.basename(r) for r in [])or''}", end="")
    print(f"(ppid={os.getppid()})")

    # Detached watcher: setsid + own session, launcher exits at once.
    with open(LOG, "w") as lf:
        subprocess.Popen(
            [
                BIN, "watch", "--once",
                "--db", DB,
                "--threshold", "1",
                "--hold-ms", "1500",
                "--agent-pid", str(os.getpid()),
                "--log", LOG,
            ],
            stdout=lf, stderr=lf,
            start_new_session=True,
            close_fds=True,
        )
    # The daemon keeps running; we do NOT wait for it here.

    time.sleep(1.2)
    state_paused = proc_state(term.pid)
    print(f"terminal state 1.2s in (expect T): {state_paused}")

    time.sleep(1.5)
    state_resumed = proc_state(term.pid)
    print(f"terminal state 2.7s in (expect S): {state_resumed}")
    print(f"terminal alive (not killed): {term.poll() is None}")

    counters = subprocess.run(
        ["sqlite3", DB,
         "SELECT input_tokens || '/' || output_tokens FROM sessions "
         "WHERE id='20261208_045901_876f10'"],
        capture_output=True, text=True,
    ).stdout.strip()
    print(f"db counters after reset (expect 0/0): {counters}")

    log = pathlib.Path(LOG).read_text()
    print("\n--- daemon log ---")
    print(log.strip())

    ok_pause = state_paused == "T"
    ok_resume = state_resumed != "T"
    ok_alive = term.poll() is None
    ok_reset = counters == "0/0"
    ok_log = "PAUSE" in log and "RESET" in log and "RESUME" in log

    print("\n=== RESULT ===")
    for name, ok in [
        ("pause -> state T", ok_pause),
        ("resume -> not T", ok_resume),
        ("process not killed", ok_alive),
        ("counters reset to 0", ok_reset),
        ("log has PAUSE/RESET/RESUME", ok_log),
    ]:
        print(f"  {'PASS' if ok else 'FAIL'}  {name}")

    if term.poll() is None:
        term.kill()
    sys.exit(0 if all([ok_pause, ok_resume, ok_alive, ok_reset, ok_log]) else 1)


if __name__ == "__main__":
    main()
