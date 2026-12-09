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

The folder must be whole: DIR/order.txt names the pairs, and each side has
exactly one run with result lines per pair. A folder with more runs than
order.txt names (a second set run into it), or with a run missing on either
side (one that exited 1 leaves no lines), is refused rather than judged, as
is a cell without exactly one value per run on each side (a run that stopped
after its first cells, or a line written twice).

Exit 0 when every cell passes and no request failed, 2 when a cell misses or
any request failed (the side is named: a side that drops requests can show a
better p99), 1 on bad input. Stdlib only.
"""

import argparse
import glob
import json
import os
import re
import statistics
import sys

MODES = ("durable", "ephemeral")
STRATEGIES = ("strict", "loose")
FORMATS = ("messages", "chat")


def pair_count(directory):
    """The pairs order.txt names: its "pairs: N" line (pairs.sh), else the
    distinct pair numbers its "== pair NN" lines start (folders from before
    pairs.sh wrote the count)."""
    with open(os.path.join(directory, "order.txt"), encoding="utf-8") as order:
        text = order.read()
    stated = re.search(r"^pairs: (\d+),", text, re.MULTILINE)
    if stated:
        return int(stated.group(1))
    started = set(re.findall(r"^== pair (\d+) ", text, re.MULTILINE))
    if not started:
        raise ValueError("order.txt names no pairs")
    return len(started)


def load(directory, metric):
    pairs = pair_count(directory)
    cells, failures, runs = {}, {"base": 0, "head": 0}, {"base": 0, "head": 0}
    for side in ("base", "head"):
        files = sorted(glob.glob(os.path.join(directory, f"{side}-*.jsonl")))
        for path in files:
            lines_read = 0
            with open(path, encoding="utf-8") as lines:
                for line in lines:
                    if not line.strip():
                        continue
                    row = json.loads(line)
                    cell = cells.setdefault((row["label"], row["format"]), {"base": [], "head": []})
                    cell[side].append(float(row[metric]["p99"]))
                    failures[side] += int(row.get("failures", 0))
                    lines_read += 1
            runs[side] += 1 if lines_read else 0
    for side in ("base", "head"):
        if runs[side] != pairs:
            noun = "pair" if pairs == 1 else "pairs"
            raise ValueError(
                f"order.txt names {pairs} {noun}, but {side} has {runs[side]} runs with result lines"
                f" (base {runs['base']}, head {runs['head']}): a run missing, or a second set in this folder"
            )
    if not cells:
        raise ValueError(f"no result lines in {directory}")
    for (label, fmt), cell in cells.items():
        for side in ("base", "head"):
            if len(cell[side]) != pairs:
                raise ValueError(
                    f"{label} {fmt}: {side} has {len(cell[side])} of {pairs} values, one per run:"
                    " a run that stopped partway, or a line written twice"
                )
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
        change = f"{delta / abs(base[0]) * 100:+.1f}%" if base[0] else f"{delta:+.2f} ms"
        print(
            f"| {label} | {fmt} | {len(cell['base'])}/{len(cell['head'])}"
            f" | {base[0]:.2f} ({base[1]:.2f}–{base[2]:.2f})"
            f" | {head[0]:.2f} ({head[1]:.2f}–{head[2]:.2f})"
            f" | {change} | {'yes' if passed else '**no**'} |"
        )
    print()
    total = failures["base"] + failures["head"]
    print(f"failed requests: {total} (base: {failures['base']}, head: {failures['head']})")
    if total:
        sides = " and ".join(side for side in ("base", "head") if failures[side])
        print(f"FAIL: requests failed on {sides}; the comparison does not pass", file=sys.stderr)
        return 2
    return 0 if all_pass else 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
