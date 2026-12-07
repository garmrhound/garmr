#!/usr/bin/env python3
"""The demo's burst (scripts/demo.sh, beat 4): stdlib only, Python 3.11+.

    demo-burst.py --port PORT --truth TRUTH.jsonl --answers-before N
                  [--burst 200] [--scenario cache-heavy]

Sends `--burst` requests at once, from the dev member whose key is in the
environment as DEMO_KEY (never argv, never printed), to a Garmr in
ephemeral mode on 127.0.0.1:PORT. The requests are the gateway audit's own
(scripts/audit/scenarios.toml's Messages table for `--scenario`), sent by
the audit's own burst code (scripts/audit/audit.py: every connection open
before any request leaves), so the demo sends the same burst the audit
does. The audit measures it with Postgres, through the ledger; this measures
one gateway in memory, through the budget endpoint.

Then it reads the member's daily budget from GET /garmr/v1/budget (what
Garmr counted: the limit less what remains) and the true cost of every
answer the stub gave from its truth file, prints them against the cap, and
exits 0 only if all of these hold:

  - every request was answered 200 or 403 (none failed);
  - the stub answered exactly the admitted ones: its answer count after the
    burst is `--answers-before` plus the admitted requests, so every refused
    request was refused before it reached the provider;
  - the cap refused some of them (otherwise the burst proved nothing);
  - what Garmr counted is below the cap, so some of it is left unspent (the
    demo's caption says so; holds are cautious, so a burst stops short);
  - the true cost is at most what Garmr counted (no under-count in this run).

Any other outcome exits 1 with one line on stderr saying which.
"""

import argparse
import http.client
import json
import os
import sys
import tomllib
from fractions import Fraction
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.dont_write_bytecode = True
sys.path.insert(0, str(HERE / "audit"))

from audit import SCENARIO_FILE, burst, tally, workload_bodies  # noqa: E402
from audit_targets import HttpClient  # noqa: E402

MICROS_PER_USD = 1_000_000


class DemoError(Exception):
    pass


class Member:
    """The audit's burst sends as a member: only its key is read."""

    def __init__(self, key):
        self.key = key


class Gateway:
    """The audit's burst asks its target for one client per thread."""

    def __init__(self, port):
        self.port = port

    def client(self):
        return HttpClient("127.0.0.1", self.port)


def micros(text):
    """A decimal dollar string as exact micro-dollars."""
    return Fraction(text) * MICROS_PER_USD


def usd(value):
    """Micro-dollars as dollars, six decimal places, rounded up: a figure
    shown against the cap is never smaller than the one checked. Integer
    maths only (formatting a Fraction needs Python 3.12; this runs on 3.11)."""
    whole = int(-(-value // 1))
    if whole < 0:
        raise DemoError(f"a negative amount: {whole} micro-dollars")
    return f"${whole // MICROS_PER_USD}.{whole % MICROS_PER_USD:06d}"


def member_budget(port, key):
    """(limit, remaining) of the member's daily budget, in micro-dollars."""
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    try:
        connection.request("GET", "/garmr/v1/budget", headers={"x-api-key": key})
        response = connection.getresponse()
        body = response.read()
    finally:
        connection.close()
    if response.status != 200:
        raise DemoError(f"GET /garmr/v1/budget answered {response.status}")
    for budget in json.loads(body)["budgets"]:
        if budget["scope"] == "member" and budget["period"] == "daily":
            return micros(budget["limit_usd"]), micros(budget["remaining_usd"])
    raise DemoError("GET /garmr/v1/budget has no daily member budget")


def true_cost(truth_path):
    """(answers, micro-dollars): every answer the stub gave, at its own price."""
    total, answers = Fraction(0), 0
    with open(truth_path, encoding="utf-8") as handle:
        for line in handle:
            record = json.loads(line)
            if record.get("cost_usd") is None:
                raise DemoError(f"the stub could not price request {record['request_id']}")
            total += micros(record["cost_usd"])
            answers += 1
    return answers, total


def run(args):
    key = os.environ.get("DEMO_KEY", "")
    if not key:
        raise DemoError("DEMO_KEY is not set")
    with open(SCENARIO_FILE, "rb") as handle:
        scenarios = tomllib.load(handle)
    if args.scenario not in scenarios:
        raise DemoError(f"no scenario {args.scenario} in {SCENARIO_FILE.name}")
    bodies = workload_bodies(scenarios, args.scenario, "messages", args.burst)

    counts = tally(burst(Gateway(args.port), Member(key), "messages", bodies))
    cap, remaining = member_budget(args.port, key)
    counted = cap - remaining
    answers, truth = true_cost(args.truth)

    print(f"  sent at once     {counts['requests']} requests "
          f"({args.scenario} scenario, {len(bodies[0]):,}-byte prompts)")
    print(f"  admitted         {counts['admitted']}")
    print(f"  refused (403)    {counts['refused']}, before reaching the provider")
    print(f"  stub's answers   {answers}: {args.answers_before} before the burst, "
          f"{answers - args.answers_before} during it, one per admitted request")
    print(f"  daily cap        {usd(cap)}")
    print(f"  Garmr counted    {usd(counted)}  ({float(counted / cap):.3f}x the cap)")
    print(f"  true cost        {usd(truth)}  (the stub's own price for all {answers} answers)")

    if counts["failed"]:
        raise DemoError(f"{counts['failed']} requests failed (neither 200 nor 403)")
    if answers != args.answers_before + counts["admitted"]:
        raise DemoError(
            f"the stub gave {answers - args.answers_before} answers during the burst, "
            f"not one per admitted request ({counts['admitted']}): "
            "a refused request reached it, or an admitted one did not")
    if not counts["refused"]:
        raise DemoError("the cap refused nothing: the burst is too small to test it")
    if counted > cap:
        raise DemoError(f"Garmr counted {usd(counted)}, past the {usd(cap)} cap")
    if counted == cap:
        raise DemoError(f"Garmr counted the whole {usd(cap)} cap: none of it was left unspent")
    if truth > counted:
        raise DemoError(f"the true cost {usd(truth)} is above what Garmr counted")
    return 0


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--truth", required=True)
    parser.add_argument("--answers-before", type=int, required=True)
    parser.add_argument("--burst", type=int, default=200)
    parser.add_argument("--scenario", default="cache-heavy")
    args = parser.parse_args(argv)
    if args.burst < 1:
        parser.error("--burst must be at least 1")
    if args.answers_before < 0:
        parser.error("--answers-before must be 0 or more")
    try:
        return run(args)
    except (DemoError, OSError, ValueError, KeyError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
