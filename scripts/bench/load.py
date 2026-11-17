#!/usr/bin/env python3
"""The benchmark's load client and report: stdlib only.

    load.py measure --stub URL --gateway URL --format messages|chat \
        --key-file F [--requests 2000] [--concurrency 4] [--warmup 200] \
        [--rounds 3] [--label TEXT]
    load.py report RESULTS.jsonl

`measure` sends the same fixed request straight to the stub and through the
gateway, in alternating rounds (direct, gateway, direct, ...), so drift in
the machine's load hits both sides alike. Each side gets `requests` timed
requests in all, from `concurrency` threads, each on one keep-alive
connection, after `warmup` untimed ones. A request's latency runs from
sending it to reading the last byte of the response. It prints one JSON
line: the label, both sides' p50, p90 and p99 in ms, and the overhead (the
gateway's percentile minus the stub's), and how many timed requests failed
(any status but 200; they are left out of the percentiles, and the report
marks the run as missing its target). A warmup in which every request
failed (a wrong key or URL, not load) stops the run.

`report` reads those lines and prints a Markdown table against the PRD's
targets (loose under 10 ms p99 overhead, strict under 50 ms; 5 and 20 ms
until 2026-11-17).

The key is read from a file, never from argv, and never printed.
"""

import argparse
import http.client
import json
import sys
import threading
import time
import urllib.parse

# PRD: added latency, p99, excluding the provider's time.
TARGET_P99_MS = {"loose": 10.0, "strict": 50.0}
PERCENTILES = (50, 90, 99)
NS_PER_MS = 1_000_000
TIMEOUT_SECONDS = 30

PROMPT = "Benchmark request: reply with a short greeting."
BODIES = {
    "messages": {
        "path": "/v1/messages",
        "body": {
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": PROMPT}],
        },
    },
    "chat": {
        "path": "/v1/chat/completions",
        "body": {
            "model": "gpt-6-astra",
            "max_completion_tokens": 64,
            "messages": [{"role": "user", "content": PROMPT}],
        },
    },
}


def headers_for(fmt, key):
    headers = {"content-type": "application/json"}
    if fmt == "messages":
        headers["anthropic-version"] = "2023-06-01"
        headers["x-api-key"] = key
    else:
        headers["authorization"] = f"Bearer {key}"
    return headers


def percentile(sorted_values, pct):
    """Nearest-rank percentile of an ascending list."""
    if not sorted_values:
        return float("nan")
    rank = max(1, -(-pct * len(sorted_values) // 100))  # ceil without floats
    return sorted_values[min(rank, len(sorted_values)) - 1]


class Target:
    def __init__(self, base_url, path):
        parsed = urllib.parse.urlsplit(base_url)
        if parsed.scheme != "http" or not parsed.hostname:
            raise ValueError("only http://host:port URLs are supported")
        self.host = parsed.hostname
        self.port = parsed.port or 80
        self.path = parsed.path.rstrip("/") + path


def run_side(target, payload, headers, count, concurrency):
    """Sends `count` requests from `concurrency` threads; returns the
    latencies in ns and the number of failures."""
    remaining = [count]
    lock = threading.Lock()
    latencies = []
    failures = [0]

    def take():
        with lock:
            if remaining[0] <= 0:
                return False
            remaining[0] -= 1
            return True

    def worker():
        connection = http.client.HTTPConnection(target.host, target.port, timeout=TIMEOUT_SECONDS)
        mine = []
        failed = 0
        while take():
            started = time.perf_counter_ns()
            try:
                connection.request("POST", target.path, body=payload, headers=headers)
                response = connection.getresponse()
                response.read()
                ok = response.status == 200
            except (OSError, http.client.HTTPException):
                ok = False
                connection.close()
                connection = http.client.HTTPConnection(
                    target.host, target.port, timeout=TIMEOUT_SECONDS
                )
            elapsed = time.perf_counter_ns() - started
            if ok:
                mine.append(elapsed)
            else:
                failed += 1
        connection.close()
        with lock:
            latencies.extend(mine)
            failures[0] += failed

    threads = [threading.Thread(target=worker) for _ in range(concurrency)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    return latencies, failures[0]


def summary(latencies_ns):
    ordered = sorted(latencies_ns)
    return {f"p{p}": percentile(ordered, p) / NS_PER_MS for p in PERCENTILES}


def measure(args):
    with open(args.key_file, encoding="utf-8") as handle:
        key = handle.read().strip()
    spec = BODIES[args.format]
    payload = json.dumps(spec["body"]).encode()
    sides = {
        "direct": (Target(args.stub, spec["path"]), {"content-type": "application/json"}),
        "gateway": (Target(args.gateway, spec["path"]), headers_for(args.format, key)),
    }
    for name, (target, headers) in sides.items():
        _, failed = run_side(target, payload, headers, args.warmup, args.concurrency)
        if args.warmup and failed == args.warmup:
            # A wrong key, URL or config, not load: stop.
            sys.stderr.write(f"load.py: every {name} warmup request failed\n")
            return 1
        if failed:
            sys.stderr.write(f"load.py: {failed} of {args.warmup} {name} warmup requests failed\n")

    per_round = max(1, args.requests // args.rounds)
    collected = {name: [] for name in sides}
    failures = 0
    started = time.monotonic()
    for _ in range(args.rounds):
        for name, (target, headers) in sides.items():
            latencies, failed = run_side(target, payload, headers, per_round, args.concurrency)
            collected[name].extend(latencies)
            failures += failed
    wall = time.monotonic() - started

    direct = summary(collected["direct"])
    gateway = summary(collected["gateway"])
    result = {
        "label": args.label,
        "format": args.format,
        "requests_per_side": per_round * args.rounds,
        "concurrency": args.concurrency,
        "rounds": args.rounds,
        "failures": failures,
        "wall_seconds": round(wall, 2),
        "direct_ms": {k: round(v, 3) for k, v in direct.items()},
        "gateway_ms": {k: round(v, 3) for k, v in gateway.items()},
        "overhead_ms": {k: round(gateway[k] - direct[k], 3) for k in direct},
    }
    print(json.dumps(result), flush=True)
    if failures:
        sys.stderr.write(f"load.py: {failures} timed requests failed (see the report)\n")
    return 0


def strategy_of(label):
    for strategy in TARGET_P99_MS:
        if strategy in label.split("/"):
            return strategy
    return None


def report(args):
    with open(args.results, encoding="utf-8") as handle:
        rows = [json.loads(line) for line in handle if line.strip()]
    print(
        "| run | format | stub p50 / p99 | gateway p50 / p99 | overhead p50 / p99 | "
        "failed | target p99 | met |"
    )
    print("|---|---|---|---|---|---|---|---|")
    all_met = True
    for row in rows:
        strategy = strategy_of(row["label"])
        target = TARGET_P99_MS.get(strategy)
        overhead = row["overhead_ms"]
        met = target is not None and overhead["p99"] < target and row["failures"] == 0
        all_met = all_met and met
        print(
            f"| {row['label']} | {row['format']} "
            f"| {row['direct_ms']['p50']:.2f} / {row['direct_ms']['p99']:.2f} "
            f"| {row['gateway_ms']['p50']:.2f} / {row['gateway_ms']['p99']:.2f} "
            f"| {overhead['p50']:.2f} / {overhead['p99']:.2f} "
            f"| {row['failures']} "
            f"| {'< %.0f' % target if target is not None else '-'} "
            f"| {'yes' if met else 'NO'} |"
        )
    return 0 if all_met else 2


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    m = commands.add_parser("measure")
    m.add_argument("--stub", required=True)
    m.add_argument("--gateway", required=True)
    m.add_argument("--format", choices=sorted(BODIES), required=True)
    m.add_argument("--key-file", required=True)
    m.add_argument("--requests", type=int, default=2000)
    m.add_argument("--concurrency", type=int, default=4)
    m.add_argument("--warmup", type=int, default=200)
    m.add_argument("--rounds", type=int, default=3)
    m.add_argument("--label", default="")
    r = commands.add_parser("report")
    r.add_argument("results")
    args = parser.parse_args(argv)
    if args.command == "measure":
        for name in ("requests", "concurrency", "rounds"):
            if getattr(args, name) < 1:
                parser.error(f"--{name} must be at least 1")
        if args.warmup < 0:
            parser.error("--warmup must not be negative")
    return args


def main(argv):
    args = parse_args(argv)
    return measure(args) if args.command == "measure" else report(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
