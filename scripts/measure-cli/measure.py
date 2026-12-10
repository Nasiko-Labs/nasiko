#!/usr/bin/env python3
"""Measures the `nasiko` CLI's memory, CPU and network use on macOS (run by oss/scripts/measure-cli.sh).

Usage: measure.py <nasiko-binary> > resources.json

Cases (NAS-1835):
  status          `nasiko status`
  agents-status   `nasiko agents status`
  chat            `nasiko chat --new "<question>"`, one turn
  import-small    `nasiko agents import-worker` over a small Claude Code history
  import-large    the same over a large one
  after-import    what is left running once the import has ended (it should be nothing)

`nasiko agents setup` starts the import as a detached `nasiko agents import-worker`; it is run
directly here (the same code, without the detaching) so its resources are its own.

Each command runs in a fresh, isolated HOME against a stand-in server on 127.0.0.1 (stub_server.py)
that answers as the real one does, so the numbers are the CLI's own and repeatable: no other
machine, account or network state is involved.

  memory   peak RSS and peak memory footprint (what Activity Monitor shows as "Memory"), from
           /usr/bin/time -l; average RSS from sampling `ps` every SAMPLE_S seconds
  CPU      CPU seconds (user + system) from /usr/bin/time -l; average % = CPU seconds / wall time
           (for runs of a second or more), peak % = the largest increase in CPU time between two
           samples (100 % = one core)
  network  requests and bytes sent and received at the HTTP level (request and response lines,
           headers and bodies), counted by the stand-in server. TLS to a real server adds a
           handshake per connection and about 1-2 % per request on top.
  hosts    every remote address the `nasiko` process exchanged packets with, from a packet capture
           filtered to the process (tcpdump on pktap; needs root, as on CI's macOS runners).
           null when it could not be captured.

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
import re
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
SAMPLE_S = float(os.environ.get("SAMPLE_S", "0.2"))
REPEAT = int(os.environ.get("REPEAT", "5"))
SMALL = tuple(int(x) for x in os.environ.get("SMALL", "20 10").split())  # sessions, turns per session
LARGE = tuple(int(x) for x in os.environ.get("LARGE", "1000 40").split())
IDLE_WATCH_S = int(os.environ.get("IDLE_WATCH_S", "30"))
PRINCIPAL = "11111111-1111-1111-1111-111111111111"


def log(msg):
    print(f"measure-cli: {msg}", file=sys.stderr, flush=True)


def fake_token():
    claims = json.dumps({"sub": PRINCIPAL, "exp": 4102444800}).encode()
    return "h." + base64.urlsafe_b64encode(claims).decode().rstrip("=") + ".s"


def make_home(root, name, port):
    home = os.path.join(root, name)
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


def cpu_seconds(ps_time):
    """`ps -o time=` on macOS: [[dd-]hh:]mm:ss.cc"""
    days, _, rest = ps_time.strip().rpartition("-")
    parts = [float(p) for p in rest.split(":")]
    seconds = sum(p * 60 ** i for i, p in enumerate(reversed(parts)))
    return seconds + (int(days) * 86400 if days else 0)


def parse_time_l(path):
    out = {}
    with open(path) as f:
        lines = f.read().splitlines()
    first = lines[0].split()
    out["real"], out["user"], out["sys"] = float(first[0]), float(first[2]), float(first[4])
    for line in lines[1:]:
        value, _, label = line.strip().partition("  ")
        out[label.strip()] = int(value)
    return out


class Capture:
    """A packet capture of everything the process named `nasiko` sends, when root is available."""

    def __init__(self, workdir):
        self.ok = subprocess.run(["sudo", "-n", "true"], capture_output=True).returncode == 0
        self.workdir = workdir
        self.proc = None

    def start(self, name):
        if not self.ok:
            return
        self.path = os.path.join(self.workdir, f"{name}.pcapng")
        self.proc = subprocess.Popen(["sudo", "-n", "tcpdump", "-i", "pktap,all", "-Q", "proc=nasiko and dir=out",
                                      "-U", "-w", self.path], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        time.sleep(1.5)  # tcpdump needs a moment before it captures

    def stop(self):
        if not self.proc:
            return None
        time.sleep(0.5)
        # self.proc is sudo, not tcpdump. A signal sent to sudo's pid alone is not always relayed: sudo
        # skips one from the command's own process group, and with use_pty the command sits under a
        # monitor process. Signal tcpdump itself, found by the capture file only it writes.
        # pkill takes a POSIX extended regex, so escape only what ERE treats as special (re.escape would add `\-`).
        path = re.sub(r"([.^$*+?()\[\]{}|\\])", r"\\\1", self.path)
        tcpdump = f"^tcpdump .*-w {path}$"
        subprocess.run(["sudo", "-n", "pkill", "-INT", "-f", tcpdump])
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            # A capture that has seen no packet can sit in a blocking read that SIGINT does not end until
            # the next packet arrives. -U wrote every packet as it came, so the file is complete up to here.
            subprocess.run(["sudo", "-n", "pkill", "-KILL", "-f", tcpdump])
            self.proc.wait(timeout=5)
        self.proc = None
        # -U flushes the file header with the first packet; killed before any packet, tcpdump leaves an
        # empty file. Empty therefore means the process sent nothing, which is a result, not a failure.
        if os.path.getsize(self.path) == 0:
            return []
        read = subprocess.run(["tcpdump", "-n", "-r", self.path], capture_output=True, text=True)
        if read.returncode != 0:
            read = subprocess.run(["sudo", "-n", "tcpdump", "-n", "-r", self.path], capture_output=True, text=True)
        hosts = set()
        for line in read.stdout.splitlines():
            # "12:00:00.000000 [metadata] IP 127.0.0.1.52344 > 127.0.0.1.8080: Flags ...": the
            # destination of every packet the process sent, wherever pktap's metadata puts it.
            match = re.search(r"\bIP6? \S+ > (\S+?)\.(\w+):", line)
            if match:
                hosts.add(f"{match.group(1)}:{match.group(2)}")
        if read.returncode != 0 or (not hosts and read.stdout.strip()):
            raise SystemExit(f"measure-cli: could not read the packet capture:\n{read.stderr}{read.stdout[:400]}")
        return sorted(hosts)


def run_once(binary, args, home, server_log, capture, name):
    env = {"HOME": home, "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LANG": "en_US.UTF-8", "TERM": "dumb"}
    with open(server_log) as f:
        before = sum(1 for _ in f)
    timing = os.path.join(home, f"time-{name}.txt")
    capture.start(name)
    proc = subprocess.Popen(["/usr/bin/time", "-l", "-o", timing, binary, *args], env=env, cwd=home,
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    pid, samples = None, []
    while proc.poll() is None:
        if pid is None:
            found = subprocess.run(["pgrep", "-P", str(proc.pid)], capture_output=True, text=True).stdout.split()
            pid = found[0] if found else None
        if pid:
            ps = subprocess.run(["ps", "-o", "rss=,time=", "-p", pid], capture_output=True, text=True).stdout.split()
            if len(ps) == 2:
                samples.append((time.monotonic(), int(ps[0]) * 1024, cpu_seconds(ps[1])))
        time.sleep(SAMPLE_S)
    output = proc.stdout.read().decode(errors="replace")
    hosts = capture.stop()
    if proc.returncode != 0:
        raise SystemExit(f"measure-cli: `nasiko {' '.join(args)}` exited {proc.returncode}:\n{output}")
    t = parse_time_l(timing)
    with open(server_log) as f:
        exchanges = [json.loads(line) for line in f.readlines()[before:]]
    if hosts == [] and exchanges:
        # The stand-in server saw requests, so the capture should have too: an empty one is a broken capture.
        raise SystemExit(f"measure-cli: `nasiko {' '.join(args)}` made {len(exchanges)} requests, but the packet "
                         "capture is empty")
    peaks = [(c2 - c1) / (t2 - t1) * 100 for (t1, _, c1), (t2, _, c2) in zip(samples, samples[1:]) if t2 > t1]
    cpu = t["user"] + t["sys"]
    by_endpoint = {}
    for e in exchanges:
        key = f"{e['method']} {e['path']}"
        by_endpoint[key] = by_endpoint.get(key, 0) + 1
    return {
        "wall_s": t["real"],
        "cpu_s": round(cpu, 3),
        # Below a second, CPU and wall time are a few timer ticks each and their ratio is noise.
        "cpu_pct_avg": round(cpu / t["real"] * 100, 1) if t["real"] >= 1 else None,
        "cpu_pct_peak": round(max(peaks), 1) if peaks else None,
        "rss_mb_avg": round(statistics.mean(s[1] for s in samples) / 2**20, 1) if samples else None,
        "rss_mb_peak": round(t["maximum resident set size"] / 2**20, 1),
        "footprint_mb_peak": round(t.get("peak memory footprint", 0) / 2**20, 1),
        "network": {
            "requests": len(exchanges),
            "bytes_sent": sum(e["sent"] for e in exchanges),
            "bytes_received": sum(e["received"] for e in exchanges),
            "by_endpoint": by_endpoint,
            "events_uploaded": sum(e.get("events", 0) for e in exchanges),
            "hosts": hosts,
        },
        "output": output[-400:],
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


def left_running(binary):
    """The measured binary's processes still alive, their network sockets, and any launchd job."""
    real = os.path.realpath(binary)
    procs = subprocess.run(["ps", "-axo", "pid=,comm="], capture_output=True, text=True).stdout.splitlines()
    alive = [line.strip() for line in procs
             if len(line.split(None, 1)) == 2 and os.path.realpath(line.split(None, 1)[1]) == real]
    jobs = [line for line in subprocess.run(["launchctl", "list"], capture_output=True, text=True).stdout.splitlines()
            if "nasiko" in line.lower()]
    sockets = []
    for pid in (line.split()[0] for line in alive):
        out = subprocess.run(["lsof", "-nP", "-a", "-p", pid, "-i"], capture_output=True, text=True).stdout
        sockets += out.splitlines()[1:]
    return alive, jobs, sockets


def main():
    binary = os.path.abspath(sys.argv[1])
    if os.path.basename(binary) != "nasiko":
        raise SystemExit("measure-cli: the binary must be named `nasiko` (the packet capture filters on the name)")
    if platform.system() != "Darwin":
        raise SystemExit("measure-cli: this measures macOS")
    root = tempfile.mkdtemp(prefix="measure-cli-")
    server_log = os.path.join(root, "server.jsonl")
    port_file = os.path.join(root, "port")
    server = subprocess.Popen([sys.executable, os.path.join(HERE, "stub_server.py"), port_file, server_log])
    try:
        for _ in range(50):
            if os.path.exists(port_file) and open(port_file).read():
                break
            time.sleep(0.1)
        port = int(open(port_file).read())
        capture = Capture(root)
        log(f"stand-in server on 127.0.0.1:{port}; host capture {'on' if capture.ok else 'off (no root)'}")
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
                runs.append(run_once(binary, args, home, server_log, capture, f"{case_id}-{n}"))
            cases.append({"id": case_id, "title": title, **median_of(runs)})

        for case_id, (sessions, turns) in (("import-small", SMALL), ("import-large", LARGE)):
            home = make_home(root, case_id, port)
            made = json.loads(subprocess.run([sys.executable, os.path.join(HERE, "make_history.py"), home,
                                              str(sessions), str(turns)], capture_output=True, text=True,
                                             check=True).stdout)
            log(f"{case_id}: {made['sessions']} sessions, {made['turns']} turns, {made['bytes'] / 2**20:.1f} MiB")
            result = run_once(binary, ["agents", "import-worker"], home, server_log, capture, case_id)
            result["runs"] = 1
            if result["network"]["events_uploaded"] != made["turns"]:
                raise SystemExit(f"measure-cli: {case_id} uploaded {result['network']['events_uploaded']} of "
                                 f"{made['turns']} turns; the measurement would not be of a whole import")
            cases.append({"id": case_id, "title": f"background import, {made['sessions']} sessions",
                          "input": {"agent": "claude-code", "sessions": made["sessions"], "turns": made["turns"],
                                    "history_bytes": made["bytes"]}, **result})
            log(f"{case_id}: {result['wall_s']} s, {result['network']['requests']} requests")

        log(f"after-import: watching {IDLE_WATCH_S} s")
        seen = {"processes": set(), "launchd_jobs": set(), "network_sockets": set()}
        deadline = time.monotonic() + IDLE_WATCH_S
        while time.monotonic() < deadline:
            alive, jobs, sockets = left_running(binary)
            seen["processes"].update(alive)
            seen["launchd_jobs"].update(jobs)
            seen["network_sockets"].update(sockets)
            time.sleep(1)
        after = {k: sorted(v) for k, v in seen.items()}
        after["watched_s"] = IDLE_WATCH_S
        after["nothing_left"] = not any(seen.values())

        with open(binary, "rb") as f:
            digest = hashlib.sha256(f.read()).hexdigest()
        sw = subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip()
        sysctl = lambda k: subprocess.run(["sysctl", "-n", k], capture_output=True, text=True).stdout.strip()
        for case in cases:
            case.pop("output", None)
        json.dump({
            "cli_version": version.split()[-1] if version else None,
            "binary_sha256": digest,
            "measured_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "machine": {"os": f"macOS {sw}", "arch": platform.machine(), "model": sysctl("hw.model"),
                        "cpus": int(sysctl("hw.ncpu")), "memory_gb": round(int(sysctl("hw.memsize")) / 2**30)},
            "method": {"sample_s": SAMPLE_S, "repeat": REPEAT, "server": "stand-in on 127.0.0.1 (HTTP)",
                       "hosts_captured": capture.ok,
                       "notes": "CPU % is of one core. Network bytes are HTTP-level; TLS adds a handshake per "
                                "connection. The import uploads usage only (no chat history), the hosted default."},
            "cases": cases,
            "after_import": after,
        }, sys.stdout, indent=2)
        print()
    finally:
        server.send_signal(signal.SIGTERM)
        server.wait()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
