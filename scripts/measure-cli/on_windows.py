"""The Windows side of measure.py: how one process is measured, captured and looked for afterwards.

  memory   peak working set (Task Manager's "Peak working set") and peak private bytes (its "Commit
           size"), read from the process itself when it has ended; average working set from sampling
  CPU      CPU seconds (kernel + user) and wall time (creation to exit), from the process's own times
  hosts    every connection Windows let the process make or blocked, from the Windows Filtering
           Platform's audit events (Security log, 5156 and 5157); needs an elevated shell, as CI's
           Windows runners have. Windows has no capture filtered to one process, and polling the
           process's sockets would miss a connection shorter than the poll.

The CLI finds its home through the user's profile folder, which no environment variable moves, so on
Windows the runs use the real one: this refuses to start unless MEASURE_CLI_USE_REAL_HOME=1 says the
machine is a throwaway, or if the profile already holds `.nasiko` or `.claude`.
"""

import ctypes
import json
import os
import platform
import shutil
import subprocess
import time
import xml.etree.ElementTree as ET
from ctypes import wintypes
from datetime import datetime, timezone

BINARY_NAME = "nasiko.exe"
LEFT_RUNNING_KEYS = ("processes", "startup_entries", "network_sockets")
HOSTS_METHOD = "Windows Filtering Platform connection audit (Security events 5156 and 5157) for the process"
MEMORY_NOTE = "Peak memory is the peak working set; footprint is the peak private bytes (Task Manager's Commit size)."
STATE_DIRS = (".nasiko", ".claude")
CONNECTION_AUDIT = "{0CCE9226-69AE-11D9-BED3-505054503030}"  # the "Filtering Platform Connection" subcategory
OUTBOUND = "%%14593"
RUN_KEYS = (r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run")


class FILETIME(ctypes.Structure):
    _fields_ = [("low", wintypes.DWORD), ("high", wintypes.DWORD)]

    def seconds(self):
        return ((self.high << 32) | self.low) / 1e7  # 100 ns units


class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD),
                ("PeakWorkingSetSize", ctypes.c_size_t), ("WorkingSetSize", ctypes.c_size_t),
                ("QuotaPeakPagedPoolUsage", ctypes.c_size_t), ("QuotaPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t), ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                ("PagefileUsage", ctypes.c_size_t), ("PeakPagefileUsage", ctypes.c_size_t)]


def _winapi():
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    times = ctypes.POINTER(FILETIME)
    kernel32.GetProcessTimes.argtypes = [wintypes.HANDLE, times, times, times, times]
    kernel32.GetProcessTimes.restype = wintypes.BOOL
    psapi.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESS_MEMORY_COUNTERS), wintypes.DWORD]
    psapi.GetProcessMemoryInfo.restype = wintypes.BOOL
    return kernel32, psapi


def process_times(kernel32, handle):
    """(creation, exit, CPU) in seconds; exit is 0 while the process runs."""
    creation, ended, kernel, user = FILETIME(), FILETIME(), FILETIME(), FILETIME()
    if not kernel32.GetProcessTimes(handle, ctypes.byref(creation), ctypes.byref(ended), ctypes.byref(kernel),
                                    ctypes.byref(user)):
        raise ctypes.WinError(ctypes.get_last_error())
    return creation.seconds(), ended.seconds(), kernel.seconds() + user.seconds()


def process_memory(psapi, handle):
    counters = PROCESS_MEMORY_COUNTERS()
    counters.cb = ctypes.sizeof(counters)
    if not psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
        raise ctypes.WinError(ctypes.get_last_error())
    return counters


def _remove(path):
    for attempt in range(20):  # a file the process only just closed can stay locked for a moment
        try:
            shutil.rmtree(path)
            return
        except FileNotFoundError:
            return
        except OSError:
            if attempt == 19:
                raise
            time.sleep(0.25)


def fresh_home(root, name):
    """The user's real profile with the CLI's state removed (see the module's note on why not a new one)."""
    home = os.path.expanduser("~")
    marker = os.path.join(root, "home-in-use")
    if not os.path.exists(marker):
        if os.environ.get("MEASURE_CLI_USE_REAL_HOME") != "1":
            raise SystemExit("measure-cli: on Windows the runs use this account's real profile and remove "
                             f"{' and '.join(STATE_DIRS)} from it. Set MEASURE_CLI_USE_REAL_HOME=1 on a throwaway "
                             "machine only.")
        kept = [d for d in STATE_DIRS if os.path.exists(os.path.join(home, d))]
        if kept:
            raise SystemExit(f"measure-cli: {home} already has {' and '.join(kept)}; refusing to remove them")
        open(marker, "w").close()
    for d in STATE_DIRS:
        _remove(os.path.join(home, d))
    return home


def leave_home_clean(root):
    if os.path.exists(os.path.join(root, "home-in-use")):
        for d in STATE_DIRS:
            _remove(os.path.join(os.path.expanduser("~"), d))


def hosts_from_events(xml):
    """`wevtutil qe /f:xml` output -> the address:port of every connection nasiko.exe opened or tried to."""
    hosts = set()
    for event in ET.fromstring(f"<Events>{xml}</Events>"):
        data = {d.get("Name"): (d.text or "") for d in event.iter() if d.tag.endswith("}Data") or d.tag == "Data"}
        application = data.get("Application", "").replace("/", "\\").rsplit("\\", 1)[-1].lower()
        if application == BINARY_NAME and data.get("Direction") == OUTBOUND:
            hosts.add(f"{data.get('DestAddress')}:{data.get('DestPort')}")
    return sorted(hosts)


class Capture:
    """Every connection the process named nasiko.exe opens, from the connection audit, when elevated."""

    def __init__(self, workdir):
        was = subprocess.run(["auditpol", "/get", f"/subcategory:{CONNECTION_AUDIT}", "/r"],
                             capture_output=True, text=True)
        self.was_off = was.returncode == 0 and "No Auditing" in was.stdout
        self.ok = self._audit("enable")
        self.since = None

    def _audit(self, state):
        return subprocess.run(["auditpol", "/set", f"/subcategory:{CONNECTION_AUDIT}", f"/success:{state}",
                               f"/failure:{state}"], capture_output=True).returncode == 0

    def start(self, name):
        if self.ok:
            self.since = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"

    def stop(self):
        if not self.ok:
            return None
        time.sleep(1.0)  # the Security log is written a moment after the connection
        query = f"*[System[(EventID=5156 or EventID=5157) and TimeCreated[@SystemTime>='{self.since}']]]"
        read = subprocess.run(["wevtutil", "qe", "Security", f"/q:{query}", "/f:xml"], capture_output=True)
        if read.returncode != 0:
            raise SystemExit("measure-cli: could not read the connection audit:\n"
                             f"{read.stderr.decode(errors='replace')}")
        return hosts_from_events(read.stdout.decode("utf-8", errors="replace"))

    def close(self):
        if self.ok and self.was_off:
            self._audit("disable")


def measure_process(binary, args, home, scratch, name, sample_s):
    """Runs the binary to its end. Returns its exit code, output, wall and CPU seconds, peak memory, and the
    (time, working set bytes, CPU seconds) samples taken while it ran."""
    kernel32, psapi = _winapi()
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith("NASIKO")}
    env["TERM"] = "dumb"
    log_path = os.path.join(scratch, f"output-{name}.txt")
    with open(log_path, "wb") as log:  # a file, not a pipe: nothing reads a pipe until the process has ended
        proc = subprocess.Popen([binary, *args], env=env, cwd=scratch, stdin=subprocess.DEVNULL, stdout=log,
                                stderr=subprocess.STDOUT)
        handle = wintypes.HANDLE(int(proc._handle))  # stays open, and readable, after the process ends
        samples = []
        while proc.poll() is None:
            _, _, cpu = process_times(kernel32, handle)
            samples.append((time.monotonic(), process_memory(psapi, handle).WorkingSetSize, cpu))
            time.sleep(sample_s)
        created, ended, cpu = process_times(kernel32, handle)
        memory = process_memory(psapi, handle)
    with open(log_path, "rb") as log:
        output = log.read().decode(errors="replace")
    os.remove(log_path)
    return {
        "returncode": proc.returncode,
        "output": output,
        "wall_s": round(ended - created, 3),
        "cpu_s": cpu,
        "rss_peak_bytes": memory.PeakWorkingSetSize,
        "footprint_peak_bytes": memory.PeakPagefileUsage,
        "samples": samples,
    }


def _lines(command):
    return subprocess.run(command, capture_output=True, text=True, errors="replace").stdout.splitlines()


def left_running(binary):
    """nasiko.exe processes still alive, anything that would start it again (a scheduled task, a Run key),
    and their network sockets."""
    alive = [line for line in _lines(["tasklist", "/FI", f"IMAGENAME eq {BINARY_NAME}", "/FO", "CSV", "/NH"])
             if line.lower().startswith(f'"{BINARY_NAME}"')]
    startup = [line.strip() for line in _lines(["schtasks", "/Query", "/FO", "CSV", "/NH"]) if "nasiko" in line.lower()]
    for key in RUN_KEYS:
        startup += [f"{key}: {line.strip()}" for line in _lines(["reg", "query", key]) if "nasiko" in line.lower()]
    sockets = []
    pids = {line.split('","')[1] for line in alive}
    if pids:
        sockets = [line.strip() for line in _lines(["netstat", "-ano"]) if line.split()[-1:] and line.split()[-1] in pids]
    return alive, startup, sockets


def machine():
    script = ("$o = Get-CimInstance Win32_OperatingSystem; $c = Get-CimInstance Win32_ComputerSystem; "
              "@{os = $o.Caption; version = $o.Version; model = $c.Model; memory = $c.TotalPhysicalMemory} | "
              "ConvertTo-Json")
    info = json.loads(subprocess.run(["powershell", "-NoProfile", "-Command", script], capture_output=True, text=True,
                                     check=True).stdout)
    return {"os": f"{info['os'].replace('Microsoft ', '').strip()} ({info['version']})", "arch": platform.machine(),
            "model": info["model"], "cpus": os.cpu_count(), "memory_gb": round(int(info["memory"]) / 2**30)}
