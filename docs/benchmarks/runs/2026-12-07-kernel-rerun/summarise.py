import json, glob, statistics, sys
d = sys.argv[1]; METRIC = sys.argv[2] if len(sys.argv) > 2 else "overhead_ms"
cells = {}
for side in ("base", "head"):
    for f in sorted(glob.glob(f"{d}/{side}-*.jsonl")):
        for line in open(f):
            r = json.loads(line)
            k = (r["label"], r["format"])
            cells.setdefault(k, {"base": [], "head": [], "fail": 0})
            cells[k][side].append(r[METRIC]["p99"])
            cells[k]["fail"] += r["failures"]
def q(xs):
    qs = statistics.quantiles(xs, n=4, method="inclusive")
    return statistics.median(xs), qs[0], qs[2]
order = [(m+"/"+s, f) for m in ("durable","ephemeral") for s in ("strict","loose") for f in ("messages","chat")]
print("| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within 5% |")
print("|---|---|---|---|---|---|---|")
for k in order:
    c = cells[k]; b = q(c["base"]); h = q(c["head"]); ch = (h[0]-b[0])/b[0]*100
    print(f"| {k[0]} | {k[1]} | {len(c['base'])}/{len(c['head'])} | {b[0]:.2f} ({b[1]:.2f}–{b[2]:.2f}) | {h[0]:.2f} ({h[1]:.2f}–{h[2]:.2f}) | {ch:+.1f}% | {'yes' if ch <= 5 else 'NO'} |")
print("failed requests:", sum(c["fail"] for c in cells.values()))
