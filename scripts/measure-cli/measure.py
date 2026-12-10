#!/usr/bin/env python3
"""Measures the `nasiko` CLI's memory, CPU and network use on macOS or Windows (run by
oss/scripts/measure-cli.sh; on Windows, `python measure.py`).

Usage: measure.py <nasiko-binary> > resources.json

Cases (NAS-1835, NAS-2029):
  status          `nasiko status`
  agents-status   `nasiko agents status`
  chat            `nasiko chat --new "<question>"`, one turn
  import-small    `nasiko agents import-worker` over a small Claude Code history
  import-large    the same over a large one
  after-import    what is left running once the import has ended (it should be nothing)

`nasiko agents setup` starts the import as a detached `nasiko agents import-worker`; it is run
directly here (the same code, without the detaching) so its resources are its own.

Each command runs with none of the CLI's state from another run, against a stand-in server on
127.0.0.1 (stub_server.py) that answers as the real one does, so the numbers are the CLI's own and
repeatable: no other machine, account or network state is involved.

This file is the cases and the arithmetic. How a process is measured is the platform's, and each
platform's file says what its figures are: on_macos.py, on_windows.py.

  memory   peak and average resident memory, and the peak of what the system's own monitor shows
  CPU      CPU seconds; average % = CPU seconds / wall time (for runs of a second or more), peak %
           = the largest increase in CPU time between two samples (100 % = one core)
  network  requests and bytes sent and received at the HTTP level (request and response lines,
           headers and bodies), counted by the stand-in server. TLS to a real server adds a
           handshake per connection and about 1-2 % per request on top.
  hosts    every remote address the `nasiko` process connected to, recorded by the system and
           filtered to the process (needs root or an elevated shell, as CI's runners have).
           null when it could not be recorded.

Commands that finish in well under a second run REPEAT times; each figure is the median.
"""

import json
import os
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
import base64
import hashlib
import platform
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
SAMPLE_S = float(os.environ.get("SAMPLE_S", "0.2"))
REPEAT = int(os.environ.get("REPEAT", "5"))
SMALL = tuple(int(x) for x in os.environ.get("SMALL", "20 10").split())  # sessions, turns per session
LARGE = tuple(int(x) for x in os.environ.get("LARGE", "1000 40").split())
IDLE_WATCH_S = int(os.environ.get("IDLE_WATCH_S", "30"))
PRINCIPAL = "11111111-1111-1111-1111-111111111111"

if platform.system() == "Darwin":
    import on_macos as host
elif platform.system() == "Windows":
    import on_windows as host
else:
    raise SystemExit("measure-cli: this measures macOS and Windows")


def log(msg):
    print(f"measure-cli: {msg}", file=sys.stderr, flush=True)


def fake_token():
    claims = json.dumps({"sub": PRINCIPAL, "exp": 4102444800}).encode()
    return "h." + base64.urlsafe_b64encode(claims).decode().rstrip("=") + ".s"


def make_home(root, name, port):
    home = host.fresh_home(root, name)
    os.makedirs(os.path.join(home, ".nasiko", "integrations"), mode=0o700)
    url = f"http://127.0.0.1:{port}"
    with open(os.path.join(home, ".nasiko", "config.json"), "w") as f:
        json.dump({"active": "local", "clusters": {"local": {"url": url, "token": fake_token()}}}, f)
    # The import's state once `nasiko agents setup` has connected Claude Code; usage only (no chat
    # history), as the hosted service keeps by default.
    with open(os.path.join(home, ".nasiko", "integrations", "config.json"), "w") as f:
        json.dump({"agents": {"claude": {"agent_name": "claude-code", "capture_content": False, "hook_version": 4,
                                         "binding": {"cluster_name": "local", "cluster_url": url,
                                                     "principal_id": PRINCIPAL}}}}, f)
    return home


def run_once(binary, args, home, scratch, server_log, capture, name):
    with open(server_log) as f:
        before = sum(1 for _ in f)
    capture.start(name)
    m = host.measure_process(binary, args, home, scratch, name, SAMPLE_S)
    hosts = capture.stop()
    if m["returncode"] != 0:
        raise SystemExit(f"measure-cli: `nasiko {' '.join(args)}` exited {m['returncode']}:\n{m['output']}")
    with open(server_log) as f:
        exchanges = [json.loads(line) for line in f.readlines()[before:]]
    if hosts == [] and exchanges:
        # The stand-in server saw requests, so the record should have too: an empty one is a broken record.
        raise SystemExit(f"measure-cli: `nasiko {' '.join(args)}` made {len(exchanges)} requests, but no "
                         "connection of its was recorded")
    samples, cpu = m["samples"], m["cpu_s"]
    peaks = [(c2 - c1) / (t2 - t1) * 100 for (t1, _, c1), (t2, _, c2) in zip(samples, samples[1:]) if t2 > t1]
    by_endpoint = {}
    for e in exchanges:
        key = f"{e['method']} {e['path']}"
        by_endpoint[key] = by_endpoint.get(key, 0) + 1
    return {
        "wall_s": m["wall_s"],
        "cpu_s": round(cpu, 3),
        # Below a second, CPU and wall time are a few timer ticks each and their ratio is noise.
        "cpu_pct_avg": round(cpu / m["wall_s"] * 100, 1) if m["wall_s"] >= 1 else None,
        "cpu_pct_peak": round(max(peaks), 1) if peaks else None,
        "rss_mb_avg": round(statistics.mean(s[1] for s in samples) / 2**20, 1) if samples else None,
        "rss_mb_peak": round(m["rss_peak_bytes"] / 2**20, 1),
        "footprint_mb_peak": round(m["footprint_peak_bytes"] / 2**20, 1),
        "network": {
            "requests": len(exchanges),
            "bytes_sent": sum(e["sent"] for e in exchanges),
            "bytes_received": sum(e["received"] for e in exchanges),
            "by_endpoint": by_endpoint,
            "events_uploaded": sum(e.get("events", 0) for e in exchanges),
            "hosts": hosts,
        },
        "output": m["output"][-400:],
    }


def median_of(runs):
    """Each numeric figure's median across runs; the rest from the first run."""
    out = dict(runs[0])
    for key, value in runs[0].items():
        if isinstance(value, (int, float)) and all(r[key] is not None for r in runs):
            out[key] = round(statistics.median(r[key] for r in runs), 3)
    net = dict(runs[0]["network"])
    for key in ("requests", "bytes_sent", "bytes_received"):
        net[key] = int(statistics.median(r["network"][key] for r in runs))
    hosts = [h for r in runs if r["network"]["hosts"] is not None for h in r["network"]["hosts"]]
    net["hosts"] = sorted(set(hosts)) if runs[0]["network"]["hosts"] is not None else None
    out["network"] = net
    out["runs"] = len(runs)
    return out


def main():
    binary = os.path.abspath(sys.argv[1])
    if os.path.basename(binary) != host.BINARY_NAME:
        raise SystemExit(f"measure-cli: the binary must be named `{host.BINARY_NAME}` (its connections are found "
                         "by that name)")
    root = tempfile.mkdtemp(prefix="measure-cli-")
    server_log = os.path.join(root, "server.jsonl")
    port_file = os.path.join(root, "port")
    server = subprocess.Popen([sys.executable, os.path.join(HERE, "stub_server.py"), port_file, server_log])
    capture = None
    try:
        for _ in range(50):
            if os.path.exists(port_file) and open(port_file).read():
                break
            time.sleep(0.1)
        port = int(open(port_file).read())
        capture = host.Capture(root)
        log(f"stand-in server on 127.0.0.1:{port}; host capture {'on' if capture.ok else 'off (not root)'}")
        version = subprocess.run([binary, "--version"], capture_output=True, text=True).stdout.strip()
        cases = []

        commands = [
            ("status", "nasiko status", ["status"]),
            ("agents-status", "nasiko agents status", ["agents", "status"]),
            ("chat", "nasiko chat, one turn", ["chat", "--new", "what is running on my agents right now?"]),
        ]
        for case_id, title, args in commands:
            log(f"{case_id} x{REPEAT}")
            runs = []
            for n in range(REPEAT):
                home = make_home(root, f"{case_id}-{n}", port)
                runs.append(run_once(binary, args, home, root, server_log, capture, f"{case_id}-{n}"))
            cases.append({"id": case_id, "title": title, **median_of(runs)})

        for case_id, (sessions, turns) in (("import-small", SMALL), ("import-large", LARGE)):
            home = make_home(root, case_id, port)
            made = json.loads(subprocess.run([sys.executable, os.path.join(HERE, "make_history.py"), home,
                                              str(sessions), str(turns)], capture_output=True, text=True,
                                             check=True).stdout)
            log(f"{case_id}: {made['sessions']} sessions, {made['turns']} turns, {made['bytes'] / 2**20:.1f} MiB")
            result = run_once(binary, ["agents", "import-worker"], home, root, server_log, capture, case_id)
            result["runs"] = 1
            if result["network"]["events_uploaded"] != made["turns"]:
                raise SystemExit(f"measure-cli: {case_id} uploaded {result['network']['events_uploaded']} of "
                                 f"{made['turns']} turns; the measurement would not be of a whole import")
            cases.append({"id": case_id, "title": f"background import, {made['sessions']} sessions",
                          "input": {"agent": "claude-code", "sessions": made["sessions"], "turns": made["turns"],
                                    "history_bytes": made["bytes"]}, **result})
            log(f"{case_id}: {result['wall_s']} s, {result['network']['requests']} requests")

        log(f"after-import: watching {IDLE_WATCH_S} s")
        seen = {key: set() for key in host.LEFT_RUNNING_KEYS}
        deadline = time.monotonic() + IDLE_WATCH_S
        while time.monotonic() < deadline:
            for key, found in zip(host.LEFT_RUNNING_KEYS, host.left_running(binary)):
                seen[key].update(found)
            time.sleep(1)
        after = {k: sorted(v) for k, v in seen.items()}
        after["watched_s"] = IDLE_WATCH_S
        after["nothing_left"] = not any(seen.values())

        with open(binary, "rb") as f:
            digest = hashlib.sha256(f.read()).hexdigest()
        for case in cases:
            case.pop("output", None)
        json.dump({
            "cli_version": version.split()[-1] if version else None,
            "binary_sha256": digest,
            "measured_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "machine": host.machine(),
            "method": {"sample_s": SAMPLE_S, "repeat": REPEAT, "server": "stand-in on 127.0.0.1 (HTTP)",
                       "hosts_captured": capture.ok, "hosts_method": host.HOSTS_METHOD,
                       "notes": "CPU % is of one core. Network bytes are HTTP-level; TLS adds a handshake per "
                                "connection. The import uploads usage only (no chat history), the hosted default. "
                                + host.MEMORY_NOTE},
            "cases": cases,
            "after_import": after,
        }, sys.stdout, indent=2)
        print()
    finally:
        server.send_signal(signal.SIGTERM)
        server.wait()
        if capture:
            capture.close()
        host.leave_home_clean(root)
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
