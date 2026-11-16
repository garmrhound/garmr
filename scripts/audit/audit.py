#!/usr/bin/env python3
"""The gateway audit, part one (docs/audit.md): stdlib only, Python 3.11+.

    audit.py run --garmr BIN --out DIR [--scenarios cache-heavy,...]
        [--strategies strict,loose] [--formats messages,chat] [--burst 200]
        [--steady 1000] [--concurrency 16] [--members 10]
    audit.py report DIR/results.jsonl [--doc docs/audit.md] [--previous OLD.jsonl]
    audit.py compare A.jsonl B.jsonl

`run` measures each scenario of scripts/audit/scenarios.toml, under each
enforcement strategy, in each wire format:
  - a burst: `--burst` requests at once from one member with a $1.00 daily
    cap, and how far the member's spend ends up past it;
  - a steady load: `--steady` requests, `--concurrency` at a time, across
    `--members` members whose caps don't bind, and each request's recorded
    cost against its true cost from the stub's truth file, joined on the
    provider's request ID.
The provider is scripts/stub-upstream.py, started once per scenario. The
gateway is a Target (start, add a member and cap, send a request, read the
recorded spend per request ID): GarmrTarget is the only one. DATABASE_URL,
from the environment and never argv, names a Postgres whose user may create
databases; each scenario and strategy gets a throwaway one. One JSON line
per measurement goes to DIR/results.jsonl, with the truth files and gateway
logs beside it.

`report` prints the tables, writes them into the doc between its markers,
and exits 0 if every acceptance criterion was met, 2 if one was not.
`compare` checks that two runs agree: the same accuracy figures exactly,
and overshoot within one request. Keys are generated per run, kept in
memory and the seed's SHA-256 only, and never printed.
"""

import argparse
import hashlib
import http.client
import json
import os
import platform
import secrets
import shutil
import signal
import subprocess
import sys
import threading
import time
import tomllib
import urllib.parse
from datetime import datetime, timedelta, timezone
from fractions import Fraction
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
STUB = ROOT / "scripts" / "stub-upstream.py"
SCENARIO_FILE = ROOT / "scripts" / "audit" / "scenarios.toml"
SCENARIOS = ("cache-heavy", "reasoning", "over-estimate", "no-final-usage")
# Settled from reported usage: recorded ÷ true must be exactly 1.
EXACT_SCENARIOS = ("cache-heavy", "reasoning", "over-estimate")
STRATEGIES = ("strict", "loose")
FORMATS = {
    "messages": {"wire": "anthropic_messages", "path": "/v1/messages", "id": "request-id"},
    "chat": {"wire": "openai_chat", "path": "/v1/chat/completions", "id": "x-request-id"},
}
MICROS_PER_USD = 1_000_000
BURST_CAP_USD = "1.00"
STEADY_CAP_USD = "1000.00"
# The PRD's bound on a hard cap's overshoot.
STRICT_BOUND = Fraction(105, 100)
PAD = "The audit's prompt, padded to a fixed size. "
# A provider key the stub never checks.
STUB_PROVIDER_KEY = "sk-ant-stub-not-a-real-key"
HTTP_TIMEOUT_SECONDS = 60
STARTUP_SECONDS = 30
SHUTDOWN_SECONDS = 120
POLL_SECONDS = 0.1
# A retryable 503 is retried as the SDKs do: a few times, after retry-after.
SDK_ATTEMPTS = 5
SDK_BACKOFF_SECONDS = 0.5
MAX_RETRY_AFTER_SECONDS = 5
DOC_START = "<!-- audit:results:start -->"
DOC_END = "<!-- audit:results:end -->"


def usd_micros(text):
    return int(Fraction(text) * MICROS_PER_USD)


def exact(fraction):
    """A Fraction as text that reads back exactly (`3/7`, `0.25`)."""
    return str(fraction)


# --- Requests ---


def request_body(table, index, variants, step_bytes, fmt):
    """Request `index` of a workload: its body, exactly sized, and whether
    it streams."""
    size = table["body_bytes"] + (index % variants) * step_bytes
    stream = {"never": False, "always": True}.get(table["stream"], (index // variants) % 2 == 1)
    cap = "max_tokens" if fmt == "messages" else "max_completion_tokens"
    fields = f'"model":"{table["model"]}","{cap}":{table["max_tokens"]}'
    if stream:
        fields += ',"stream":true'
        if fmt == "chat":
            fields += ',"stream_options":{"include_usage":true}'
    head = '{' + fields + ',"messages":[{"role":"user","content":"'
    tail = '"}]}'
    pad = size - len(head) - len(tail)
    if pad < 0:
        raise ValueError(f"body_bytes {size} is too small for its fields")
    text = (PAD * (pad // len(PAD) + 1))[:pad]
    return (head + text + tail).encode(), stream


class Reply:
    """One attempt's answer."""

    def __init__(self, status, headers=None, error=None):
        headers = headers or {}
        self.status = status
        self.provider_id = headers.get("provider_id")
        self.should_retry = headers.get("x-should-retry") == "true"
        self.retry_after = headers.get("retry-after")
        self.error = error
        self.busy = 0  # retryable 503s answered before this one


# --- The target interface ---


class Member:
    def __init__(self, slug, daily_cap_usd):
        self.slug = slug
        self.daily_cap_usd = daily_cap_usd
        self.key = "sk-garmr-" + secrets.token_hex(32)


class Target:
    """A gateway under audit. Add members before `start`; `stop` must flush
    what the gateway records. Request IDs are the provider's (the stub's),
    which the truth file is keyed by."""

    def add_member(self, slug, daily_cap_usd):
        raise NotImplementedError

    def start(self):
        raise NotImplementedError

    def client(self):
        """A sender for one thread: `.connect()`, then `.send(member, fmt,
        body) -> Reply` on a kept-alive connection."""
        raise NotImplementedError

    def stop(self):
        raise NotImplementedError

    def recorded(self):
        """{provider request ID: (micro-dollars, [flags])} of every settle."""
        raise NotImplementedError

    def member_spent(self, member):
        """The member's daily spend counter, in micro-dollars."""
        raise NotImplementedError

    def ledger_checks(self):
        """What the gateway's own records say about themselves, or None."""
        raise NotImplementedError

    def close(self):
        raise NotImplementedError


class HttpClient:
    """Keep-alive requests from one thread to a gateway at `host:port`."""

    def __init__(self, host, port):
        self.host, self.port = host, port
        self.connection = None

    def connect(self):
        """Opens the connection now, so a burst's requests leave together."""
        try:
            self.connection = http.client.HTTPConnection(
                self.host, self.port, timeout=HTTP_TIMEOUT_SECONDS
            )
            self.connection.connect()
        except OSError:
            self.close()

    def send(self, member, fmt, body):
        spec = FORMATS[fmt]
        headers = {"content-type": "application/json"}
        if fmt == "messages":
            headers.update({"x-api-key": member.key, "anthropic-version": "2023-06-01"})
        else:
            headers["authorization"] = f"Bearer {member.key}"
        try:
            if self.connection is None:
                self.connection = http.client.HTTPConnection(
                    self.host, self.port, timeout=HTTP_TIMEOUT_SECONDS
                )
            self.connection.request("POST", spec["path"], body=body, headers=headers)
            response = self.connection.getresponse()
            response.read()
        except (OSError, http.client.HTTPException) as error:
            self.close()
            return Reply(None, error=type(error).__name__)
        found = {name.lower(): value for name, value in response.getheaders()}
        found["provider_id"] = found.get(spec["id"])
        return Reply(response.status, found)

    def close(self):
        if self.connection is not None:
            self.connection.close()
            self.connection = None


class Postgres:
    """psql against DATABASE_URL's server, the password in PGPASSWORD (never
    argv, where any local user could read it)."""

    def __init__(self, url):
        self.url = url
        parts = urllib.parse.urlsplit(url)
        self.password = urllib.parse.unquote(parts.password or "")
        user = urllib.parse.quote(urllib.parse.unquote(parts.username or ""), safe="")
        host = parts.hostname or "localhost"
        host = f"[{host}]" if ":" in host else host
        port = f":{parts.port}" if parts.port else ""
        self.server = f"{parts.scheme}://{user}@{host}{port}"
        self.secret_server = f"{parts.scheme}://{parts.netloc}"
        self.query = f"?{parts.query}" if parts.query else ""
        self.admin_database = parts.path.lstrip("/") or "postgres"

    def gateway_url(self, database):
        """The URL the gateway gets, in its environment only."""
        return f"{self.secret_server}/{database}{self.query}"

    def run(self, database, sql, variables=None):
        command = ["psql", "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1"]
        for name, value in (variables or {}).items():
            command += ["-v", f"{name}={value}"]
        command += ["-d", f"{self.server}/{database}{self.query}"]
        environment = dict(os.environ, PGPASSWORD=self.password)
        done = subprocess.run(
            command, input=sql, env=environment, capture_output=True, text=True, check=False
        )
        if done.returncode != 0:
            raise RuntimeError(f"psql failed: {done.stderr.strip()}")
        return done.stdout.strip()

    def json(self, database, sql, variables=None):
        return json.loads(self.run(database, sql, variables) or "null")


# Every counter that doesn't equal what the ledger says (each request's
# settle, or its reserve if unsettled, per subject and period): as
# tests/overshoot checks it.
MISMATCHED_COUNTERS = """
WITH charge AS (
    SELECT r.org_id, r.team_id, r.membership_id, r.started_at,
           COALESCE(s.amount_micros, r.amount_micros) AS micros,
           COALESCE(s.tokens, r.tokens) AS tokens
    FROM ledger_entries r
    LEFT JOIN ledger_entries s ON s.request_id = r.request_id AND s.kind = 'settle'
    WHERE r.kind = 'reserve'),
subject AS (
    SELECT 'org' AS kind, org_id AS id, started_at, micros, tokens FROM charge
    UNION ALL SELECT 'team', team_id, started_at, micros, tokens FROM charge
    UNION ALL SELECT 'membership', membership_id, started_at, micros, tokens FROM charge),
expected AS (
    SELECT s.kind, s.id, p.period,
           date_trunc(p.unit, s.started_at AT TIME ZONE 'UTC')::date AS start,
           sum(s.micros) AS micros, sum(s.tokens) AS tokens
    FROM subject s
    CROSS JOIN (VALUES ('daily', 'day'), ('weekly', 'week'), ('monthly', 'month'))
        AS p(period, unit)
    GROUP BY 1, 2, 3, 4)
SELECT count(*)
FROM expected e
FULL JOIN spend_counters c
  ON (c.subject_kind, c.subject_id, c.period, c.period_start)
   = (e.kind, e.id, e.period, e.start)
WHERE COALESCE(e.micros, 0) <> COALESCE(c.spent_micros, 0)
   OR COALESCE(e.tokens, 0) <> COALESCE(c.spent_tokens, 0)
"""


class GarmrTarget(Target):
    """Garmr in durable mode, its own throwaway database, built-in catalogs
    for both providers, both pointing at the stub."""

    def __init__(self, binary, postgres, work, stub_url, strategy, label):
        self.binary, self.postgres, self.work = binary, postgres, work
        self.stub_url, self.strategy = stub_url, strategy
        self.database = f"garmr_audit_{label}_{os.getpid()}".replace("-", "_")
        self.log = work / f"gateway-{label}.log"
        self.members = []
        self.process = None
        self.port = None

    def add_member(self, slug, daily_cap_usd):
        member = Member(slug, daily_cap_usd)
        self.members.append(member)
        return member

    def start(self):
        self.postgres.run(self.postgres.admin_database, f'CREATE DATABASE "{self.database}"')
        seed = self.work / "seed.toml"
        seed.write_text(self.seed(), encoding="utf-8")
        self.port = free_port()
        config = self.work / "garmr.toml"
        config.write_text(self.config(seed), encoding="utf-8")
        environment = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "GARMR_CONFIG": str(config),
            "DATABASE_URL": self.postgres.gateway_url(self.database),
            "ANTHROPIC_API_KEY": STUB_PROVIDER_KEY,
            "RUST_LOG": "info",
        }
        with open(self.log, "wb") as log:
            self.process = subprocess.Popen(
                [str(self.binary)], env=environment, stdout=log, stderr=subprocess.STDOUT
            )
        if not self.healthy():
            raise RuntimeError(f"the gateway did not start; see {self.log}")

    def healthy(self):
        deadline = time.monotonic() + STARTUP_SECONDS
        while time.monotonic() < deadline and self.process.poll() is None:
            connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=1)
            try:
                connection.request("GET", "/healthz")
                if connection.getresponse().status == 200:
                    return True
            except (OSError, http.client.HTTPException):
                pass
            finally:
                connection.close()
            time.sleep(POLL_SECONDS)
        return False

    def seed(self):
        """One org and team; each member with a key and a daily cap. Every
        budget and the policy start yesterday, before any clock drift."""
        since = (datetime.now(timezone.utc) - timedelta(days=1)).strftime("%Y-%m-%dT00:00:00Z")
        lines = [
            '[[orgs]]\nslug = "audit"\nname = "Audit"\n',
            '[[teams]]\norg = "audit"\nslug = "load"\nname = "Load"\n',
            f'[[budgets]]\norg = "audit"\nscope = "org"\nperiod = "monthly"\n'
            f'limit_usd = "1000000.00"\neffective_from = {since}\n',
            f'[[budgets]]\norg = "audit"\nscope = "team"\nteam = "load"\nperiod = "daily"\n'
            f'limit_usd = "100000.00"\neffective_from = {since}\n',
            f'[[policies]]\norg = "audit"\nenforcement = "{self.strategy}"\n'
            f"effective_from = {since}\n",
        ]
        for member in self.members:
            digest = hashlib.sha256(member.key.encode()).hexdigest()
            lines += [
                f'[[members]]\norg = "audit"\nslug = "{member.slug}"\n'
                f'display_name = "{member.slug}"\n',
                f'[[memberships]]\norg = "audit"\nteam = "load"\nmember = "{member.slug}"\n',
                f'[[keys]]\norg = "audit"\nteam = "load"\nmember = "{member.slug}"\n'
                f'label = "audit"\nkey_sha256 = "{digest}"\n',
                f'[[budgets]]\norg = "audit"\nscope = "member"\nteam = "load"\n'
                f'member = "{member.slug}"\nperiod = "daily"\n'
                f'limit_usd = "{member.daily_cap_usd}"\neffective_from = {since}\n',
            ]
        return "\n".join(lines)

    def config(self, seed):
        return (
            f'[server]\nlisten_addr = "127.0.0.1:{self.port}"\n\n'
            f'[[providers]]\nslug = "anthropic"\nformat = "anthropic_messages"\n'
            f'base_url = "{self.stub_url}"\ncatalog = "anthropic"\n\n'
            f'[[providers]]\nslug = "openai"\nformat = "openai_chat"\n'
            f'base_url = "{self.stub_url}/v1"\ncatalog = "openai"\n\n'
            f'[database]\nseed_file = "{seed}"\n'
        )

    def client(self):
        return HttpClient("127.0.0.1", self.port)

    def stop(self):
        """SIGTERM: Garmr drains, then writes every queued settlement."""
        if self.process is None:
            return
        self.process.send_signal(signal.SIGTERM)
        try:
            self.process.wait(timeout=SHUTDOWN_SECONDS)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.process = None

    def recorded(self):
        rows = self.postgres.json(
            self.database,
            "SELECT COALESCE(json_agg(json_build_object('id', upstream_request_id,"
            " 'micros', amount_micros, 'flags', flags)), '[]')"
            " FROM ledger_entries WHERE kind = 'settle' AND upstream_request_id IS NOT NULL",
        )
        return {row["id"]: (row["micros"], row["flags"]) for row in rows}

    def member_spent(self, member):
        return int(
            self.postgres.run(
                self.database,
                "SELECT COALESCE(sum(c.spent_micros), 0) FROM spend_counters c"
                " JOIN memberships m ON m.id = c.subject_id"
                " JOIN developers d ON d.id = m.developer_id"
                " WHERE c.subject_kind = 'membership' AND c.period = 'daily'"
                " AND d.slug = :'slug'",
                {"slug": member.slug},
            )
        )

    def ledger_checks(self):
        counts = self.postgres.json(
            self.database,
            "SELECT json_build_object("
            " 'settles', count(*) FILTER (WHERE kind = 'settle'),"
            " 'unsettled_holds', count(*) FILTER (WHERE kind = 'reserve' AND NOT EXISTS ("
            "   SELECT 1 FROM ledger_entries s"
            "   WHERE s.request_id = ledger_entries.request_id AND s.kind = 'settle')))"
            " FROM ledger_entries",
        )
        counts["mismatched_counters"] = int(self.postgres.run(self.database, MISMATCHED_COUNTERS))
        return counts

    def close(self):
        self.stop()
        self.postgres.run(
            self.postgres.admin_database, f'DROP DATABASE IF EXISTS "{self.database}" WITH (FORCE)'
        )


def free_port():
    import socket

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


# --- The stub ---


class Stub:
    """scripts/stub-upstream.py on one scenario, writing its truth file."""

    def __init__(self, scenario, truth):
        self.truth = truth
        self.process = subprocess.Popen(
            [sys.executable, "-I", str(STUB), "--port", "0", "--scenario", scenario,
             "--truth", str(truth)],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
        )
        first = self.process.stdout.readline().strip()
        prefix = "stub-upstream listening on "
        if not first.startswith(prefix):
            self.stop()
            raise RuntimeError(f"the stub did not start on scenario {scenario}")
        self.url = "http://" + first[len(prefix):]

    def read_truth(self):
        with open(self.truth, encoding="utf-8") as handle:
            return {line["request_id"]: line for line in map(json.loads, handle)}

    def stop(self):
        self.process.send_signal(signal.SIGTERM)
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()


# --- Workloads ---


def send_like_an_sdk(client, member, fmt, body):
    """One request, retried as the SDKs retry a 503 with x-should-retry."""
    busy = 0
    while True:
        reply = client.send(member, fmt, body)
        if not (reply.status == 503 and reply.should_retry and busy + 1 < SDK_ATTEMPTS):
            reply.busy = busy
            return reply
        busy += 1
        try:
            wait = min(float(reply.retry_after), MAX_RETRY_AFTER_SECONDS)
        except (TypeError, ValueError):
            wait = SDK_BACKOFF_SECONDS
        time.sleep(wait)


def burst(target, member, fmt, bodies):
    """Every body at once, one thread and connection each, the connections
    opened before any request leaves."""
    replies = [None] * len(bodies)
    gate = threading.Barrier(len(bodies))

    def one(index):
        client = target.client()
        client.connect()
        gate.wait()
        replies[index] = send_like_an_sdk(client, member, fmt, bodies[index])
        client.close()

    run_threads(one, range(len(bodies)))
    return replies


def steady(target, members, fmt, bodies, concurrency):
    """Request i from member i mod len(members), `concurrency` at a time."""
    replies = [None] * len(bodies)
    lock = threading.Lock()
    queue = iter(range(len(bodies)))

    def worker(_):
        client = target.client()
        while True:
            with lock:
                index = next(queue, None)
            if index is None:
                break
            member = members[index % len(members)]
            replies[index] = send_like_an_sdk(client, member, fmt, bodies[index])
        client.close()

    run_threads(worker, range(concurrency))
    return replies


def run_threads(function, arguments):
    threads = [threading.Thread(target=function, args=(argument,)) for argument in arguments]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()


# --- Measures ---


def tally(replies):
    statuses = [reply.status for reply in replies]
    return {
        "requests": len(replies),
        "admitted": statuses.count(200),
        "refused": statuses.count(403),
        "failed": sum(status not in (200, 403) for status in statuses),
        "busy_retried": sum(reply.busy for reply in replies),
    }


def admitted_ids(replies):
    return [reply.provider_id for reply in replies if reply.status == 200]


def burst_measure(replies, spent, recorded, truth):
    ids = admitted_ids(replies)
    charges = [recorded[i][0] for i in ids if i in recorded]
    costs = [Fraction(truth[i]["cost_usd"]) for i in ids if i in truth]
    return {
        **tally(replies),
        "cap_micros": usd_micros(BURST_CAP_USD),
        "spent_micros": spent,
        "settled": len(charges),
        "largest_charge_micros": max(charges, default=0),
        "true_usd": exact(sum(costs, Fraction(0))),
    }


def steady_measure(replies, recorded, truth):
    """Recorded against true, per request and in total, joined on the
    provider's request ID."""
    ids = admitted_ids(replies)
    joined = [(i, recorded.get(i), truth.get(i)) for i in ids]
    pairs = [(rec, line) for _, rec, line in joined if rec is not None and line is not None]
    recorded_total = sum(rec[0] for rec, _ in pairs)
    true_total = sum((Fraction(line["cost_usd"]) for _, line in pairs), Fraction(0))
    ratios = [Fraction(rec[0], MICROS_PER_USD) / Fraction(line["cost_usd"]) for rec, line in pairs]
    uncertain = [(rec, line) for rec, line in pairs if "usage_uncertain" in rec[1]]
    return {
        **tally(replies),
        "joined": len(pairs),
        "unjoined": len(ids) - len(pairs),
        "recorded_micros": recorded_total,
        "true_usd": exact(true_total),
        "exact": sum(ratio == 1 for ratio in ratios),
        "lowest_ratio": exact(min(ratios, default=Fraction(0))),
        "highest_ratio": exact(max(ratios, default=Fraction(0))),
        "uncertain": len(uncertain),
        "uncertain_recorded_micros": sum(rec[0] for rec, _ in uncertain),
        "uncertain_true_usd": exact(
            sum((Fraction(line["cost_usd"]) for _, line in uncertain), Fraction(0))
        ),
        "charged_below_true": sum(ratio < 1 for ratio in ratios),
        "flags": sorted({flag for rec, _ in pairs for flag in rec[1]}),
    }


# --- Running ---


def workload_bodies(scenarios, scenario, fmt, count):
    table = scenarios[scenario][FORMATS[fmt]["wire"]]
    variants, step = scenarios["variants"], scenarios["step_bytes"]
    return [request_body(table, i, variants, step, fmt)[0] for i in range(count)]


def run_strategy(args, scenarios, scenario, strategy, stub, postgres, out):
    label = f"{scenario}-{strategy}"
    work = out / f"work-{label}"
    work.mkdir(parents=True, exist_ok=True)
    target = GarmrTarget(args.garmr, postgres, work, stub.url, strategy, label)
    bursters = {fmt: target.add_member(f"burst-{fmt}", BURST_CAP_USD) for fmt in args.formats}
    steady_members = [
        target.add_member(f"steady-{n:02d}", STEADY_CAP_USD) for n in range(1, args.members + 1)
    ]
    replies = {}
    try:
        target.start()
        for fmt in args.formats:
            say(f"   {fmt}: burst of {args.burst}")
            bodies = workload_bodies(scenarios, scenario, fmt, args.burst)
            replies[("burst", fmt)] = burst(target, bursters[fmt], fmt, bodies)
            say(f"   {fmt}: steady, {args.steady} at {args.concurrency}")
            bodies = workload_bodies(scenarios, scenario, fmt, args.steady)
            replies[("steady", fmt)] = steady(
                target, steady_members, fmt, bodies, args.concurrency
            )
        target.stop()
        shutil.copy(target.log, out / target.log.name)
        recorded, truth = target.recorded(), stub.read_truth()
        lines = []
        for fmt in args.formats:
            base = {"scenario": scenario, "strategy": strategy, "format": fmt}
            spent = target.member_spent(bursters[fmt])
            lines.append({**base, "kind": "burst", **burst_measure(
                replies[("burst", fmt)], spent, recorded, truth)})
            lines.append({**base, "kind": "steady", **steady_measure(
                replies[("steady", fmt)], recorded, truth)})
        admitted = sum(tally(r)["admitted"] for r in replies.values())
        lines.append({"scenario": scenario, "strategy": strategy, "kind": "ledger",
                      "admitted": admitted, **target.ledger_checks()})
        return lines
    finally:
        target.close()


def run(args):
    postgres = Postgres(os.environ["DATABASE_URL"])
    with open(SCENARIO_FILE, "rb") as handle:
        scenarios = tomllib.load(handle)
    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    results = out / "results.jsonl"
    started = datetime.now(timezone.utc)
    with open(results, "w", encoding="utf-8") as sink:
        sink.write(json.dumps({"kind": "run", **describe_run(args, postgres, started)}) + "\n")
        for scenario in args.scenarios:
            stub = Stub(scenario, out / f"truth-{scenario}.jsonl")
            try:
                for strategy in args.strategies:
                    say(f"== {scenario}, {strategy}")
                    for line in run_strategy(
                        args, scenarios, scenario, strategy, stub, postgres, out
                    ):
                        sink.write(json.dumps(line) + "\n")
                        sink.flush()
            finally:
                stub.stop()
    say(f"== results: {results}")
    return 0


def describe_run(args, postgres, started):
    return {
        "date": started.strftime("%Y-%m-%d"),
        "commit": git_commit(),
        "machine": machine(),
        "postgres": postgres.run(postgres.admin_database, "SHOW server_version"),
        "python": platform.python_version(),
        "burst": args.burst,
        "steady": args.steady,
        "concurrency": args.concurrency,
        "members": args.members,
        "catalogs": catalog_versions(),
    }


def git_commit():
    def git(*arguments):
        done = subprocess.run(
            ["git", "-C", str(ROOT), *arguments], capture_output=True, text=True, check=False
        )
        return done.stdout.strip() if done.returncode == 0 else ""

    commit = git("rev-parse", "--short=12", "HEAD") or "unknown"
    changed = [
        line for line in git("status", "--porcelain", "--untracked-files=no").splitlines()
        if not line.endswith("docs/audit.md")
    ]
    return commit + (" with uncommitted changes" if changed else "")


def machine():
    """The hardware the numbers came from, as scripts/bench/run.sh says it."""
    def sysctl(name):
        done = subprocess.run(["sysctl", "-n", name], capture_output=True, text=True, check=False)
        return done.stdout.strip()

    if shutil.which("sysctl") and sysctl("machdep.cpu.brand_string"):
        memory = int(sysctl("hw.memsize") or 0) // 1024**3
        cpu = f"{sysctl('machdep.cpu.brand_string')}, {sysctl('hw.ncpu')} cores, {memory} GiB"
    else:
        cpu = f"{platform.processor() or platform.machine()}, {os.cpu_count()} cores"
    return f"{cpu}, {platform.system()} {platform.release()}"


def catalog_versions():
    versions = {}
    for name in ("anthropic", "openai"):
        with open(ROOT / "catalog" / f"{name}.toml", "rb") as handle:
            versions[name] = tomllib.load(handle)["version"]
    return versions


def say(text):
    sys.stderr.write(text + "\n")
    sys.stderr.flush()


# --- Reporting ---


def load(path):
    with open(path, encoding="utf-8") as handle:
        lines = [json.loads(line) for line in handle if line.strip()]
    header = next((line for line in lines if line["kind"] == "run"), {})
    return header, [line for line in lines if line["kind"] != "run"]


def usd(micros):
    return f"{Fraction(micros, MICROS_PER_USD):.4f}"


def ratio_text(fraction):
    return f"{float(fraction):.6f}"


def burst_row(line):
    spent = Fraction(line["spent_micros"], line["cap_micros"])
    strict = line["strategy"] == "strict"
    met = ("yes" if spent <= STRICT_BOUND and line["failed"] == 0 else "NO") if strict else "reported"
    return met, (
        f"| {line['scenario']} | {line['format']} | {line['strategy']} | {line['admitted']} "
        f"| {line['refused']} | {line['busy_retried']} | {line['failed']} "
        f"| {usd(line['spent_micros'])} | {float(spent):.3f}x "
        f"| {'1.050x' if strict else 'none'} | {met} |"
    )


def steady_met(line):
    if line["failed"] or line["unjoined"]:
        return False
    if line["scenario"] in EXACT_SCENARIOS:
        return line["exact"] == line["joined"] and line["uncertain"] == 0
    return line["uncertain"] == line["joined"] and line["charged_below_true"] == 0


def steady_row(line):
    true = Fraction(line["true_usd"])
    total = Fraction(line["recorded_micros"], MICROS_PER_USD) / true if true else Fraction(0)
    uncertain_true = Fraction(line["uncertain_true_usd"])
    uncertain = (
        f"{line['uncertain']}, "
        + (ratio_text(Fraction(line["uncertain_recorded_micros"], MICROS_PER_USD) / uncertain_true)
           if uncertain_true else "-")
    )
    return steady_met(line), (
        f"| {line['scenario']} | {line['format']} | {line['strategy']} "
        f"| {line['joined']} of {line['requests']} | {ratio_text(total)} "
        f"| {ratio_text(Fraction(line['lowest_ratio']))} to "
        f"{ratio_text(Fraction(line['highest_ratio']))} | {line['exact']} "
        f"| {uncertain} | {line['charged_below_true']} | {'yes' if steady_met(line) else 'NO'} |"
    )


def ledger_row(line):
    met = line["settles"] == line["admitted"] and line["mismatched_counters"] == 0
    return met, (
        f"| {line['scenario']} | {line['strategy']} | {line['settles']} of {line['admitted']} "
        f"| {line['unsettled_holds']} | {line['mismatched_counters']} "
        f"| {'yes' if met else 'NO'} |"
    )


def tables(lines):
    """The three tables, and whether every row met its criterion."""
    by_kind = {kind: [line for line in lines if line["kind"] == kind]
               for kind in ("burst", "steady", "ledger")}
    rows = {kind: [row(line) for line in by_kind[kind]]
            for kind, row in (("burst", burst_row), ("steady", steady_row), ("ledger", ledger_row))}
    text = [
        "#### Overshoot (burst)",
        "",
        "| Scenario | Format | Enforcement | Admitted | Refused | Busy, retried | Failed "
        "| Spent (USD) | Spent ÷ cap | Bound | Met |",
        "|---|---|---|---|---|---|---|---|---|---|---|",
        *(row for _, row in rows["burst"]),
        "",
        "#### Cost accuracy (steady)",
        "",
        "| Scenario | Format | Enforcement | Joined | Recorded ÷ true | Per request "
        "| Exact | Uncertain, charged ÷ true | Below true | Met |",
        "|---|---|---|---|---|---|---|---|---|---|",
        *(row for _, row in rows["steady"]),
        "",
        "#### Ledger",
        "",
        "| Scenario | Enforcement | Settles of admitted | Holds without a settle "
        "| Counters off the ledger | Met |",
        "|---|---|---|---|---|---|",
        *(row for _, row in rows["ledger"]),
    ]
    burst_met = all(
        met != "NO" for met, _ in rows["burst"]
    )
    met = burst_met and all(m for kind in ("steady", "ledger") for m, _ in rows[kind])
    return "\n".join(text), met, by_kind


def acceptance(by_kind):
    """One line per criterion, with what was measured."""
    def multiple(line):
        return Fraction(line["spent_micros"], line["cap_micros"])

    strict = [line for line in by_kind["burst"] if line["strategy"] == "strict"]
    loose = [line for line in by_kind["burst"] if line["strategy"] == "loose"]
    out = []
    if strict:
        worst = max(strict, key=multiple)
        verdict = "met" if multiple(worst) <= STRICT_BOUND else "NOT met"
        out.append(
            f"- **Hard cap, burst, spent at most 1.05 × cap in every scenario:** {verdict}. "
            f"Highest {float(multiple(worst)):.3f}x ({worst['scenario']}, {worst['format']})."
        )
    if loose:
        low, high = min(map(multiple, loose)), max(map(multiple, loose))
        out.append(f"- **Soft cap, burst (reported, not bounded):** from {float(low):.3f}x to "
                   f"{float(high):.3f}x the cap.")
    for scenarios, criterion in (
        (("cache-heavy", "reasoning"), "recorded ÷ true = 1 in total and for every request"),
        (("over-estimate",), "recorded ÷ true = 1 in total and for every request"),
        (("no-final-usage",), "every request flagged uncertain and charged at least its "
                              "true cost"),
    ):
        lines = [line for line in by_kind["steady"] if line["scenario"] in scenarios]
        if not lines:
            continue
        missed = [line for line in lines if not steady_met(line)]
        names = " and ".join(f"`{name}`" for name in scenarios)
        if not missed:
            out.append(f"- **Steady, {names}, {criterion}:** met.")
            continue
        detail = "; ".join(
            f"{line['format']} {line['strategy']}: {line['uncertain']} of {line['joined']} "
            f"flagged, {line['exact']} exact, {line['charged_below_true']} below true"
            for line in missed
        )
        out.append(f"- **Steady, {names}, {criterion}:** NOT met ({detail}).")
    return out


def render(header, lines, previous):
    text, met, by_kind = tables(lines)
    catalogs = header.get("catalogs", {})
    parts = [
        f"### {header.get('date', '?')}, {header.get('machine', '?').split(',')[0]}",
        "",
        "**The provider is a stub and the prices are a fixed test table.** The provider is "
        "`scripts/stub-upstream.py`, not a real API. The prices are Garmr's built-in catalogs "
        f"(`catalog/anthropic.toml` version {catalogs.get('anthropic', '?')}, "
        f"`catalog/openai.toml` version {catalogs.get('openai', '?')}), which the stub reads "
        "from the same files to compute each request's true cost. The ratios measure Garmr's "
        "accounting against that table, not any provider's billing.",
        "",
        f"- **Generated:** {header.get('date', '?')} (UTC) by `scripts/audit/run.sh`.",
        f"- **Garmr:** `{header.get('commit', '?')}`, release build, durable mode.",
        f"- **Machine:** {header.get('machine', '?')}. Postgres {header.get('postgres', '?')}, "
        f"Python {header.get('python', '?')}.",
        f"- **Workloads:** per scenario, format and enforcement, a burst of "
        f"{header.get('burst', '?')} requests at once from one member with a $1.00 daily cap, "
        f"and {header.get('steady', '?')} requests {header.get('concurrency', '?')} at a time "
        f"across {header.get('members', '?')} members whose caps don't bind.",
        "",
        text,
        "",
        "#### Acceptance",
        "",
        *acceptance(by_kind),
    ]
    if previous is not None:
        agreed, notes, under = compare_lines(previous, lines)
        verdict = "met" if agreed else "NOT met"
        parts.append(f"- **Two runs agree (accuracy exactly, overshoot past the cap within one "
                     f"request):** {verdict}, against the run of "
                     f"{previous[0].get('date', '?')} (`{previous[0].get('commit', '?')}`).")
        parts += [f"  - {note}" for note in notes]
        if under:
            parts.append("  - Not overshoot, but it moved by more than one request: how much "
                         "of the cap a strict burst used, which depends on how many settlements "
                         "land (releasing holds) while the burst is still being admitted:")
            parts += [f"    - {note}" for note in under]
        met = met and agreed
    return "\n".join(parts), met


ACCURACY_FIELDS = (
    "joined", "recorded_micros", "true_usd", "exact", "lowest_ratio", "highest_ratio",
    "uncertain", "uncertain_recorded_micros", "uncertain_true_usd", "charged_below_true",
)


def overshoot(line):
    """How far the burst's spend went past the cap, in micro-dollars."""
    return max(0, line["spent_micros"] - line["cap_micros"])


def compare_lines(previous, lines):
    """Whether two runs agree, how they differ, and how much of the cap
    strict bursts used (under it, so not overshoot), where that moved by
    more than one request."""
    _, before = previous
    key = lambda line: (line["kind"], line["scenario"], line["strategy"], line.get("format"))
    old = {key(line): line for line in before}
    notes, under = [], []
    for line in lines:
        other = old.get(key(line))
        name = " ".join(str(part) for part in key(line)[1:] if part)
        if other is None:
            notes.append(f"{name}: not in the earlier run")
        elif line["kind"] == "steady":
            notes += [f"{name}: {field} {other[field]} then {line[field]}"
                      for field in ACCURACY_FIELDS if other[field] != line[field]]
        elif line["kind"] == "burst":
            one = max(line["largest_charge_micros"], other["largest_charge_micros"])
            moved = (f"{name}: spent {usd(other['spent_micros'])} then "
                     f"{usd(line['spent_micros'])} ({other['admitted']} then "
                     f"{line['admitted']} admitted)")
            if abs(overshoot(line) - overshoot(other)) > one:
                notes.append(f"{moved}: overshoot more than one request apart")
            elif abs(line["spent_micros"] - other["spent_micros"]) > one:
                under.append(f"{moved}: under the cap both times")
    return not notes, notes, under


def report(args):
    header, lines = load(args.results)
    previous = load(args.previous) if args.previous else None
    text, met = render(header, lines, previous)
    print(text)
    if args.doc:
        write_doc(args.doc, text)
    return 0 if met else 2


def write_doc(path, text):
    doc = path.read_text(encoding="utf-8")
    if doc.count(DOC_START) != 1 or doc.count(DOC_END) != 1:
        raise RuntimeError(f"{path} needs one {DOC_START} and one {DOC_END}")
    before, rest = doc.split(DOC_START)
    _, after = rest.split(DOC_END)
    path.write_text(f"{before}{DOC_START}\n\n{text}\n\n{DOC_END}{after}", encoding="utf-8")


def compare(args):
    agreed, notes, under = compare_lines(load(args.first), load(args.second)[1])
    print("the runs agree" if agreed else "the runs differ:")
    for note in notes:
        print(f"- {note}")
    for note in under:
        print(f"- not overshoot: {note}")
    return 0 if agreed else 2


# --- Command line ---


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    measure = commands.add_parser("run")
    measure.add_argument("--garmr", type=Path, required=True)
    measure.add_argument("--out", type=Path, required=True)
    measure.add_argument("--scenarios", default=",".join(SCENARIOS))
    measure.add_argument("--strategies", default=",".join(STRATEGIES))
    measure.add_argument("--formats", default=",".join(FORMATS))
    for name, default in (("burst", 200), ("steady", 1000), ("concurrency", 16), ("members", 10)):
        measure.add_argument(f"--{name}", type=int, default=default)
    tabulate = commands.add_parser("report")
    tabulate.add_argument("results", type=Path)
    tabulate.add_argument("--doc", type=Path)
    tabulate.add_argument("--previous", type=Path)
    pair = commands.add_parser("compare")
    pair.add_argument("first", type=Path)
    pair.add_argument("second", type=Path)
    args = parser.parse_args(argv)
    if args.command == "run":
        for name, allowed in (("scenarios", SCENARIOS), ("strategies", STRATEGIES),
                              ("formats", tuple(FORMATS))):
            chosen = [item for item in getattr(args, name).split(",") if item]
            unknown = sorted(set(chosen) - set(allowed))
            if unknown or not chosen:
                parser.error(f"--{name}: choose from {', '.join(allowed)}")
            setattr(args, name, chosen)
        for name in ("burst", "steady", "concurrency", "members"):
            if getattr(args, name) < 1:
                parser.error(f"--{name} must be at least 1")
        if "DATABASE_URL" not in os.environ:
            parser.error("DATABASE_URL must be set (in the environment, never argv)")
    return args


def main(argv):
    args = parse_args(argv)
    return {"run": run, "report": report, "compare": compare}[args.command](args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
