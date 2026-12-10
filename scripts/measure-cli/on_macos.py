"""The macOS side of measure.py: how one process is measured, captured and looked for afterwards.

  memory   peak RSS and peak memory footprint (what Activity Monitor shows as "Memory"), from
           /usr/bin/time -l; average RSS from sampling `ps`
  CPU      CPU seconds (user + system) from /usr/bin/time -l
  hosts    a packet capture filtered to the process (tcpdump on pktap; needs root, as on CI's
           macOS runners)
"""

import os
import platform
import re
import subprocess
import time

BINARY_NAME = "nasiko"
LEFT_RUNNING_KEYS = ("processes", "launchd_jobs", "network_sockets")
HOSTS_METHOD = "packet capture filtered to the process (tcpdump on pktap)"
MEMORY_NOTE = "Peak memory is the peak resident set size; footprint is what Activity Monitor shows as Memory."


def fresh_home(root, name):
    """A new, empty HOME for one run: the CLI keeps all its state under $HOME."""
    return os.path.join(root, name)


def leave_home_clean(root):
    pass  # every HOME was under root, which the caller removes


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

    def close(self):
        pass


def measure_process(binary, args, home, scratch, name, sample_s):
    """Runs the binary to its end. Returns its exit code, output, wall and CPU seconds, peak memory, and the
    (time, RSS bytes, CPU seconds) samples taken while it ran."""
    env = {"HOME": home, "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LANG": "en_US.UTF-8", "TERM": "dumb"}
    timing = os.path.join(home, f"time-{name}.txt")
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
        time.sleep(sample_s)
    output = proc.stdout.read().decode(errors="replace")
    if proc.returncode != 0:
        return {"returncode": proc.returncode, "output": output}
    t = parse_time_l(timing)
    return {
        "returncode": 0,
        "output": output,
        "wall_s": t["real"],
        "cpu_s": t["user"] + t["sys"],
        "rss_peak_bytes": t["maximum resident set size"],
        "footprint_peak_bytes": t.get("peak memory footprint", 0),
        "samples": samples,
    }


def left_running(binary):
    """The measured binary's processes still alive, any launchd job, and their network sockets."""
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


def machine():
    sw = subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip()
    sysctl = lambda k: subprocess.run(["sysctl", "-n", k], capture_output=True, text=True).stdout.strip()
    return {"os": f"macOS {sw}", "arch": platform.machine(), "model": sysctl("hw.model"),
            "cpus": int(sysctl("hw.ncpu")), "memory_gb": round(int(sysctl("hw.memsize")) / 2**30)}
