#!/usr/bin/env python3
"""Compare the two sides of a scripts/bench/pairs.sh folder, cell by cell.

    python3 scripts/bench/compare.py DIR [--metric overhead_ms|gateway_ms]
                                         [--pct 5] [--floor-ms 0]

Reads DIR/base-*.jsonl and DIR/head-*.jsonl and prints a Markdown table: for
each mode/strategy and format, the p99 median over the runs of each side with
its interquartile range, the change, and whether head is no more than the bar
slower than base. The bar is one-sided (head may be any amount faster): the
larger of --pct percent of base's median and --floor-ms milliseconds. The bar
in force is the 5a plan's Acceptance line; pass the numbers it states.

Exit 0 when every cell passes, 2 when one does not, 1 on bad input.
Stdlib only.
"""

import argparse
import glob
import json
import os
import statistics
import sys

MODES = ("durable", "ephemeral")
STRATEGIES = ("strict", "loose")
FORMATS = ("messages", "chat")


def load(directory, metric):
    cells, failures = {}, 0
    for side in ("base", "head"):
        files = sorted(glob.glob(os.path.join(directory, f"{side}-*.jsonl")))
        if not files:
            raise ValueError(f"no {side}-*.jsonl in {directory}")
        for path in files:
            with open(path, encoding="utf-8") as lines:
                for line in lines:
                    if not line.strip():
                        continue
                    row = json.loads(line)
                    cell = cells.setdefault((row["label"], row["format"]), {"base": [], "head": []})
                    cell[side].append(float(row[metric]["p99"]))
                    failures += int(row.get("failures", 0))
    if not cells:
        raise ValueError(f"no result lines in {directory}")
    return cells, failures


def summary(values):
    if len(values) < 2:
        return statistics.median(values), values[0], values[0]
    low, _, high = statistics.quantiles(values, n=4, method="inclusive")
    return statistics.median(values), low, high


def cell_order(cells):
    known = [(f"{m}/{s}", f) for m in MODES for s in STRATEGIES for f in FORMATS]
    return [k for k in known if k in cells] + sorted(k for k in cells if k not in known)


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("directory")
    parser.add_argument("--metric", default="overhead_ms", choices=("overhead_ms", "gateway_ms"))
    parser.add_argument("--pct", type=float, default=5.0, help="percent of base's median [5]")
    parser.add_argument("--floor-ms", type=float, default=0.0, help="the bar's floor in ms [0]")
    args = parser.parse_args(argv)
    if args.pct < 0 or args.floor_ms < 0:
        parser.error("--pct and --floor-ms are never negative")
    try:
        cells, failures = load(args.directory, args.metric)
    except (OSError, ValueError, KeyError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1

    bar = f"no more than {args.pct:g}% slower"
    if args.floor_ms:
        bar += f" or {args.floor_ms:g} ms, whichever is larger"
    print(f"{args.metric} p99 in ms, medians over runs, interquartile range in brackets; bar: {bar}")
    print()
    print("| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |")
    print("|---|---|---|---|---|---|---|")
    all_pass = True
    for label, fmt in cell_order(cells):
        cell = cells[(label, fmt)]
        if not cell["base"] or not cell["head"]:
            print(f"| {label} | {fmt} | {len(cell['base'])}/{len(cell['head'])} | | | | **no runs on one side** |")
            all_pass = False
            continue
        base, head = summary(cell["base"]), summary(cell["head"])
        delta = head[0] - base[0]
        allowed = max(abs(base[0]) * args.pct / 100, args.floor_ms)
        passed = delta <= allowed
        all_pass &= passed
        change = f"{delta / base[0] * 100:+.1f}%" if base[0] else f"{delta:+.2f} ms"
        print(
            f"| {label} | {fmt} | {len(cell['base'])}/{len(cell['head'])}"
            f" | {base[0]:.2f} ({base[1]:.2f}–{base[2]:.2f})"
            f" | {head[0]:.2f} ({head[1]:.2f}–{head[2]:.2f})"
            f" | {change} | {'yes' if passed else '**no**'} |"
        )
    print()
    print(f"failed requests: {failures}")
    return 0 if all_pass else 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
