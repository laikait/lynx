"""Benchmarks raw Hyper, raw Axum and LYNX with oha, and writes a report.

    source scripts/env.sh && cargo build --release -p bench-raw-http
    python -I benchmarks/run.py

Needs oha (OHA, default E:/ClaudeTemp/lynx/tools/bin/oha.exe) and the release
binaries under CARGO_TARGET_DIR. The load generator runs on this machine, so
results are only comparable with each other, run on the same machine.
"""

import datetime
import json
import os
import pathlib
import platform
import socket
import statistics
import subprocess
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
TARGET = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", "E:/ClaudeTemp/lynx/target"))
OHA = os.environ.get("OHA", "E:/ClaudeTemp/lynx/tools/bin/oha.exe")
EXE = ".exe" if os.name == "nt" else ""

SERVERS = ["hyper", "axum", "lynx"]
PATHS = ["/plaintext", "/json", "/users/42"]
CONNECTIONS = 64
LIGHT = [1, 8]  # connections for the low-load latency table
SECONDS = 10
ROUNDS = 3
FIXED_RATE = 5000


def binary(server):
    name = f"{server}_server{EXE}"
    found = sorted(TARGET.glob(f"release/**/{name}"), key=lambda p: p.stat().st_mtime)
    if not found:
        raise SystemExit(f"{name} is not built")
    return found[-1]


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def load(url, seconds, rate=None, connections=CONNECTIONS):
    command = [OHA, "--no-tui", "--output-format", "json", "-c", str(connections), "-z", f"{seconds}s"]
    if rate:
        command += ["-q", str(rate), "--latency-correction"]
    result = json.loads(subprocess.run(command + [url], capture_output=True, check=True, text=True).stdout)
    statuses = result.get("statusCodeDistribution", {})
    errors = {k: v for k, v in result.get("errorDistribution", {}).items() if "deadline" not in k}
    percentiles = result["latencyPercentiles"]
    return {
        "rps": result["summary"]["requestsPerSec"],
        "p50": percentiles["p50"] * 1000,
        "p95": percentiles["p95"] * 1000,
        "p99": percentiles["p99"] * 1000,
        "max": result["summary"]["slowest"] * 1000,
        "errors": sum(errors.values()) + sum(v for k, v in statuses.items() if k != "200"),
    }


def start(server, path):
    port = free_port()
    process = subprocess.Popen([str(binary(server)), f"127.0.0.1:{port}"])
    url = f"http://127.0.0.1:{port}{path}"
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1).read()
            return process, url
        except OSError:
            time.sleep(0.1)
    process.kill()
    raise SystemExit(f"{server} did not start")


def measure(path):
    """The servers take turns, one run each, and the order moves on every round,
    so that a slow spell on the machine falls on all of them alike."""
    running = {}

    def turns(**options):
        runs = {server: [] for server in SERVERS}
        for n in range(ROUNDS):
            for i in range(len(SERVERS)):
                server = SERVERS[(n + i) % len(SERVERS)]
                runs[server].append(load(running[server][1], SECONDS, **options))
        return runs

    try:
        for server in SERVERS:
            running[server] = start(server, path)
            load(running[server][1], 3)  # warm up
        rounds = turns()
        fixed = turns(rate=FIXED_RATE)
        light = {c: turns(connections=c) for c in LIGHT}
    finally:
        for process, _ in running.values():
            process.kill()
            process.wait()
    return {s: (rounds[s], fixed[s], {c: light[c][s] for c in LIGHT}) for s in SERVERS}


def median(runs, *keys):
    return [statistics.median(r[key] for r in runs) for key in keys]


def machine():
    cpu, memory = platform.processor(), "unknown"
    if os.name == "nt":
        query = (
            "$c=(Get-CimInstance Win32_Processor).Name;"
            "$m=[math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory/1GB,1);"
            "\"$c|$m GB\""
        )
        out = subprocess.run(["powershell", "-NoProfile", "-Command", query], capture_output=True, text=True).stdout
        if "|" in out:
            cpu, memory = out.strip().split("|")
    rustc = subprocess.run(["rustc", "--version"], capture_output=True, text=True).stdout.strip()
    return [
        f"- CPU: {cpu}, {os.cpu_count()} logical processors",
        f"- Memory: {memory}",
        f"- OS: {platform.platform()}",
        f"- Toolchain: {rustc}; release profile, thin LTO, 1 codegen unit",
    ]


def main():
    results = {}
    for path in PATHS:
        print(path, flush=True)
        for server, result in measure(path).items():
            results[server, path] = result

    lines = [
        f"# Raw HTTP baseline, {datetime.date.today()}",
        "",
        "**Indicative only.** The load generator ran on the same machine as the server, over loopback.",
        "",
        *machine(),
        f"- Load: oha, keep-alive, {ROUNDS} rounds of {SECONDS}s after 3s warm-up; "
        "the servers take turns within each round",
        "- CPU and memory use were not recorded",
        "",
        "## Maximum throughput",
        "",
        f"Latency here is mostly waiting in line. With {CONNECTIONS} requests always in flight, each takes about "
        f"{CONNECTIONS} divided by the requests completed a second, on average. For how quickly a server answers "
        "when it is not saturated, see the low-load table.",
        "",
        "Median of the rounds; the range is the lowest and highest round. Latency is in milliseconds, from the median round.",
        "",
        "| Endpoint | Server | req/s | range | of Hyper | p50 | p95 | p99 | max | errors |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for path in PATHS:
        baseline = statistics.median(r["rps"] for r in results["hyper", path][0])
        for server in SERVERS:
            rounds = sorted(results[server, path][0], key=lambda r: r["rps"])
            middle = rounds[len(rounds) // 2]
            lines.append(
                f"| `{path}` | {server} | {middle['rps']:,.0f} | {rounds[0]['rps']:,.0f}–{rounds[-1]['rps']:,.0f} "
                f"| {middle['rps'] / baseline:.0%} | {middle['p50']:.2f} | {middle['p95']:.2f} | {middle['p99']:.2f} "
                f"| {middle['max']:.1f} | {sum(r['errors'] for r in rounds)} |"
            )
    lines += [
        "",
        f"## Latency at a fixed {FIXED_RATE:,} req/s",
        "",
        f"Over {CONNECTIONS} connections. Latency is counted from when a request was due to be sent, "
        "so it includes any lateness of the load generator. Medians of the rounds.",
        "",
        "| Endpoint | Server | achieved req/s | p50 | p95 | p99 | max | errors |",
        "|---|---|---:|---:|---:|---:|---:|---:|",
    ]
    for path in PATHS:
        for server in SERVERS:
            runs = results[server, path][1]
            rps, p50, p95, p99, slowest = median(runs, "rps", "p50", "p95", "p99", "max")
            lines.append(
                f"| `{path}` | {server} | {rps:,.0f} | {p50:.2f} | {p95:.2f} | {p99:.2f} "
                f"| {slowest:.1f} | {sum(r['errors'] for r in runs)} |"
            )

    lines += [
        "",
        "## Latency under low load",
        "",
        "Each connection sends its next request as soon as the last is answered. Medians of the rounds, "
        "latency in milliseconds.",
        "",
        "| Endpoint | Connections | Server | req/s | p50 | p99 | errors |",
        "|---|---:|---|---:|---:|---:|---:|",
    ]
    for path in PATHS:
        for connections in LIGHT:
            for server in SERVERS:
                rounds = results[server, path][2][connections]
                rps, p50, p99 = median(rounds, "rps", "p50", "p99")
                lines.append(
                    f"| `{path}` | {connections} | {server} | {rps:,.0f} | {p50:.3f} | {p99:.3f} "
                    f"| {sum(r['errors'] for r in rounds)} |"
                )

    report = ROOT / "benchmarks" / "reports" / f"{datetime.date.today()}-raw-http.md"
    report.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"wrote {report}")


if __name__ == "__main__":
    main()
