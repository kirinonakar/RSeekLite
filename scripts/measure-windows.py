"""Measure real tray and Slint processes against an isolated NTFS fixture on Windows."""
import argparse
import ctypes as ct
from ctypes import wintypes as wt
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

args = argparse.ArgumentParser()
args.add_argument("--exe", type=Path, default=Path("target/x86_64-pc-windows-msvc/release/RSeekLite.exe"))
args.add_argument("--out", type=Path, default=Path("benchmarks/windows.jsonl"))
args.add_argument("--idle", type=int, default=60)
args = args.parse_args()
exe = str(args.exe.resolve())
k32 = ct.WinDLL("kernel32", use_last_error=True)
psapi = ct.WinDLL("psapi", use_last_error=True)
class Counters(ct.Structure):
    _fields_ = [("cb", wt.DWORD), ("faults", wt.DWORD)] + [
        (name, ct.c_size_t) for name in
        ("peak_ws", "working_set", "peak_paged", "paged", "peak_nonpaged", "nonpaged",
         "pagefile", "peak_pagefile", "private_bytes", "private_working_set")
    ] + [("shared_commit", ct.c_uint64)]
psapi.GetProcessMemoryInfo.argtypes = [wt.HANDLE, ct.c_void_p, wt.DWORD]
def sample(process):
    c = Counters()
    if not psapi.GetProcessMemoryInfo(int(process._handle), ct.byref(c), ct.sizeof(c)):
        raise ct.WinError(ct.get_last_error())
    times = [ct.c_uint64() for _ in range(4)]
    k32.GetProcessTimes.argtypes = [wt.HANDLE] + [ct.c_void_p] * 4
    k32.GetProcessTimes(int(process._handle), *[ct.byref(t) for t in times])
    return {**{name: getattr(c, name) for name in ("private_bytes", "private_working_set", "working_set")},
            "cpu_seconds": (times[2].value + times[3].value) / 1e7}
def wait_for(fn, timeout=20):
    deadline = time.perf_counter() + timeout
    while time.perf_counter() < deadline:
        if fn():
            return
        time.sleep(.01)
    raise TimeoutError(f"Timed out waiting for {fn}")
with tempfile.TemporaryDirectory(prefix="rseek-measure-") as temp, args.out.open("w", encoding="utf8") as out:
    def record(**row):
        print(json.dumps(row, ensure_ascii=False), file=out, flush=True)
    base = Path(temp)
    root = base / "corpus"
    root.mkdir()
    for d in range(16):
        folder = root / f"Directory-{d}"
        folder.mkdir()
        for n in range(64):
            (folder / f"보고서-report-{n}.txt").touch()
    env = dict(os.environ, RSEEKLITE_HOME=str(base / "data"))
    def cli(*cmd, timeout=30):
        result = subprocess.run([exe, *map(str, cmd)], env=env, timeout=timeout, stdout=subprocess.PIPE)
        if cmd[0] != "--search" or result.returncode != 1:
            result.check_returncode()
        return result.stdout
    before = time.perf_counter()
    result = json.loads(cli("--reindex", "--root", root))
    record(stage="real_index", files=result["indexed"], ms=(time.perf_counter()-before)*1000)
    settings = Path(env["RSEEKLITE_HOME"]) / "settings.json"
    for renderer in ("software", "femtovg"):
        cfg = json.loads(settings.read_text(encoding="utf8"))
        cfg["renderer"] = renderer
        settings.write_text(json.dumps(cfg), encoding="utf8")
        for mode in ("hide", "recreate", "exit"):
            before = time.perf_counter()
            raw = cli("--benchmark-ui", mode, timeout=35)
            for line in raw.splitlines():
                record(renderer=renderer, mode=mode, **json.loads(line))
            record(renderer=renderer, mode=mode, stage="process_lifetime", ms=(time.perf_counter()-before)*1000)
    cfg["renderer"] = "software"
    settings.write_text(json.dumps(cfg), encoding="utf8")
    trace = base / "frames.jsonl"
    env["RSEEKLITE_BENCH_TRACE"] = str(trace)
    host = subprocess.Popen([exe, "--tray"], env=env)
    try:
        state = settings.with_name("engine.txt")
        wait_for(lambda: settings.with_name("tray.lock").exists())
        time.sleep(.5)
        record(stage="tray_initial", **sample(host))
        for repeat in range(4):
            trace.unlink(missing_ok=True)
            before = time.perf_counter()
            cli("--ui")
            wait_for(lambda: trace.exists() and "window_frame" in trace.read_text(encoding="utf8"))
            record(stage="tray_to_empty_window_observed", repeat=repeat, ms=(time.perf_counter()-before)*1000)
            cli("--hide")
            time.sleep(.35)
            record(stage="tray_after_close", repeat=repeat, **sample(host))
        before = time.perf_counter()
        (root/"change-latency.txt").touch()
        wait_for(lambda: bool(json.loads(cli("--search", "change-latency", "--json"))))
        record(stage="change_visible", ms=(time.perf_counter()-before)*1000)
        last = 0
        for seconds in sorted(set([0, min(10, args.idle), args.idle])):
            time.sleep(seconds - last)
            record(stage="tray_idle", seconds=seconds, **sample(host))
            last = seconds
    finally:
        cli("--quit")
        host.wait(timeout=20)

