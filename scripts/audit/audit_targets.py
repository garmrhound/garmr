"""The gateway audit's processes (docs/audit.md): stdlib only.

The target interface (`Target`) and its one implementation, Garmr in
durable mode (`GarmrTarget`, with `Postgres` for its throwaway database),
the HTTP client that sends the workloads, and the stub provider (`Stub`).
audit.py imports it (see the note there on sys.path).
"""

import hashlib
import http.client
import json
import os
import re
import secrets
import select
import signal
import socket
import subprocess
import sys
import time
import urllib.parse
from collections import namedtuple
from datetime import datetime, timedelta, timezone
from pathlib import Path

from audit_report import AuditError

ROOT = Path(__file__).resolve().parents[2]
STUB = ROOT / "scripts" / "stub-upstream.py"
FORMATS = {
    "messages": {"wire": "anthropic_messages", "path": "/v1/messages", "id": "request-id"},
    "chat": {"wire": "openai_chat", "path": "/v1/chat/completions", "id": "x-request-id"},
}
# A provider key the stub never checks.
STUB_PROVIDER_KEY = "sk-ant-stub-not-a-real-key"
HTTP_TIMEOUT_SECONDS = 60
STARTUP_SECONDS = 30
SHUTDOWN_SECONDS = 120
STUB_SHUTDOWN_SECONDS = 10
POLL_SECONDS = 0.1
# Lines of a process's log quoted when it fails to start.
LOG_TAIL_LINES = 20
# Garmr's budget refusal status (docs/clients.md). Each target declares its
# own, from its docs (another gateway may use 429 or 400): a reply with one
# of them counts as refused, never as failed, and is never retried.
GARMR_REFUSAL_STATUSES = frozenset({403})
# The stub numbers each answer N three ways: `msg_stubN` (Anthropic) or
# `chatcmpl-stubN` (OpenAI Chat) as the body's `id`, and `req_stubN` as its
# request-ID header and its truth file's key. A gateway may drop or replace
# the header, so the join reads the body's ID first, in a JSON body or in
# any event of a stream.
STUB_BODY_ID = re.compile(rb'"id"\s*:\s*"(?:msg_stub|chatcmpl-stub)([0-9]{20})"')
STUB_REQUEST_ID = re.compile(r"req_stub[0-9]{20}")


def log_tail(path):
    try:
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return "(no log)"
    return "\n".join(lines[-LOG_TAIL_LINES:]) or "(empty log)"


def provider_id(body, header):
    """The stub's request ID for one answer, the truth file's key: from the
    body's stub ID, else from the request-ID header. A header that isn't a
    stub ID (a gateway's own request ID) is ignored. None, so the request
    counts as unjoined rather than joined to the wrong truth line, when the
    body names two different answers, when the body and a stub-ID header
    disagree, or when neither names one."""
    numbers = set(STUB_BODY_ID.findall(body or b""))
    if len(numbers) > 1:
        return None
    from_body = f"req_stub{numbers.pop().decode()}" if numbers else None
    from_header = header if header and STUB_REQUEST_ID.fullmatch(header) else None
    if from_body is not None and from_header is not None and from_header != from_body:
        return None
    return from_body or from_header


class Reply:
    """One attempt's answer. `refused` is set when the status is one the
    target documents as a budget refusal."""

    def __init__(self, status, headers=None, error=None, refused=False):
        headers = headers or {}
        self.status = status
        self.refused = refused
        self.provider_id = headers.get("provider_id")
        self.gateway_id = headers.get("gateway_id")
        self.should_retry = headers.get("x-should-retry") == "true"
        self.retry_after = headers.get("retry-after")
        self.error = error
        self.busy = 0  # retryable 503s answered before this one


class Member:
    def __init__(self, slug, daily_cap_usd):
        self.slug = slug
        self.daily_cap_usd = daily_cap_usd
        self.key = "sk-garmr-" + secrets.token_hex(32)


# What a gateway recorded for one request: micro-dollars, flags, and the
# slug of the member it charged.
Recorded = namedtuple("Recorded", "micros flags member")


class Target:
    """A gateway under audit. The audit calls, in order: `add_member` for
    each member and its daily cap, `start`, `client` (one per thread) to
    send requests, `stop` (which must flush what the gateway records), then
    `recorded`, `member_spent` and `ledger_checks` to read it, and `close`
    (always, even after a failure). Request IDs are the provider's (the
    stub's), which the truth file is keyed by. Part two adds other
    gateways as other implementations."""

    def add_member(self, slug, daily_cap_usd):
        """A Member the gateway will know, with a key and a daily cap."""
        raise NotImplementedError

    def start(self):
        raise NotImplementedError

    def client(self):
        """A sender for one thread: `.connect()`, then `.send(member, fmt,
        body) -> Reply` on a kept-alive connection, then `.close()`. Each
        Reply's `refused` is set from the gateway's documented budget
        refusal statuses (HttpClient's `refusal_statuses`), and its
        `provider_id` from the stub's ID in the body (`provider_id`), so a
        gateway need not pass the provider's request-ID header on."""
        raise NotImplementedError

    def stop(self):
        raise NotImplementedError

    def recorded(self):
        """{provider request ID: Recorded} of every request it charged."""
        raise NotImplementedError

    def member_spent(self, member):
        """The member's daily spend, in micro-dollars, as the gateway
        counts it for its cap."""
        raise NotImplementedError

    def ledger_checks(self):
        """What the gateway's own records say about themselves: a dict with
        `settles`, `unsettled_holds` and `mismatched_counters`, or None if
        it has no such records (then the report has no ledger table)."""
        return None

    def close(self):
        """Stops it if running and removes what `start` made."""
        raise NotImplementedError


class HttpClient:
    """Keep-alive requests from one thread to a gateway at `host:port`,
    whose budget refusals answer one of `refusal_statuses`. `paths` maps a
    format to the gateway's path for it where that isn't the format's own
    (FORMATS), and `gateway_id_header` names a response header holding the
    gateway's own request ID, kept on each Reply as `gateway_id`, for a
    gateway whose records are keyed by it rather than the stub's.
    `bearer_everywhere` sends Messages' key as `Authorization: Bearer`
    (as the Anthropic SDKs' auth token does) rather than `x-api-key`, for a
    gateway that reads one header for every format."""

    def __init__(self, host, port, refusal_statuses=GARMR_REFUSAL_STATUSES, paths=None,
                 gateway_id_header=None, bearer_everywhere=False):
        self.host, self.port = host, port
        self.refusal_statuses = frozenset(refusal_statuses)
        self.paths = dict(paths or {})
        self.gateway_id_header = gateway_id_header
        self.bearer_everywhere = bearer_everywhere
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
        if fmt == "messages" and not self.bearer_everywhere:
            headers.update({"x-api-key": member.key, "anthropic-version": "2023-06-01"})
        elif fmt == "messages":
            headers.update({"authorization": f"Bearer {member.key}",
                            "anthropic-version": "2023-06-01"})
        else:
            headers["authorization"] = f"Bearer {member.key}"
        try:
            if self.connection is None:
                self.connection = http.client.HTTPConnection(
                    self.host, self.port, timeout=HTTP_TIMEOUT_SECONDS
                )
            path = self.paths.get(fmt, spec["path"])
            self.connection.request("POST", path, body=body, headers=headers)
            response = self.connection.getresponse()
            answer = response.read()
        except (OSError, http.client.HTTPException) as error:
            self.close()
            return Reply(None, error=type(error).__name__)
        found = {name.lower(): value for name, value in response.getheaders()}
        found["provider_id"] = provider_id(answer, found.get(spec["id"]))
        if self.gateway_id_header is not None:
            found["gateway_id"] = found.get(self.gateway_id_header)
        return Reply(response.status, found, refused=response.status in self.refusal_statuses)

    def close(self):
        if self.connection is not None:
            self.connection.close()
            self.connection = None


class Postgres:
    """psql against DATABASE_URL's server, the password in PGPASSWORD (never
    argv, where any local user could read it). A URL without a password uses
    the PGPASSWORD already set, as psql would."""

    def __init__(self, url):
        self.url = url
        parts = urllib.parse.urlsplit(url)
        self.url_has_password = bool(parts.password)
        self.password = (
            urllib.parse.unquote(parts.password)
            if parts.password
            else os.environ.get("PGPASSWORD", "")
        )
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

    def gateway_environment(self):
        """PGPASSWORD for the gateway, when the URL doesn't carry it."""
        return {"PGPASSWORD": self.password} if self.password and not self.url_has_password else {}

    def run(self, database, sql, variables=None):
        command = ["psql", "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1"]
        for name, value in (variables or {}).items():
            command += ["-v", f"{name}={value}"]
        command += ["-d", f"{self.server}/{database}{self.query}"]
        environment = dict(os.environ)
        if self.password:
            environment["PGPASSWORD"] = self.password
        try:
            done = subprocess.run(
                command, input=sql, env=environment, capture_output=True, text=True, check=False
            )
        except OSError as error:
            raise AuditError(f"psql did not run: {error.strerror}") from None
        if done.returncode != 0:
            raise AuditError(f"psql failed: {done.stderr.strip()}")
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

# Every settle with the provider's request ID, and the member it charged.
RECORDED = """
SELECT COALESCE(json_agg(json_build_object(
    'id', s.upstream_request_id, 'micros', s.amount_micros, 'flags', s.flags,
    'member', d.slug)), '[]')
FROM ledger_entries s
JOIN memberships m ON m.id = s.membership_id
JOIN developers d ON d.id = m.developer_id
WHERE s.kind = 'settle' AND s.upstream_request_id IS NOT NULL
"""


class GarmrTarget(Target):
    """Garmr in durable mode, its own throwaway database, built-in catalogs
    for both providers, both pointing at the stub."""

    def __init__(self, binary, postgres, stub_url, work, strategy, label):
        self.binary, self.postgres, self.work = binary, postgres, work
        self.stub_url, self.strategy = stub_url, strategy
        self.database = f"garmr_audit_{label}_{os.getpid()}".replace("-", "_")
        self.log = work / f"gateway-{label}.log"
        self.members = []
        self.process = None
        self.port = None
        self.created = False

    def add_member(self, slug, daily_cap_usd):
        member = Member(slug, daily_cap_usd)
        self.members.append(member)
        return member

    def start(self):
        self.postgres.run(self.postgres.admin_database, f'CREATE DATABASE "{self.database}"')
        self.created = True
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
            **self.postgres.gateway_environment(),
        }
        with open(self.log, "wb") as log:
            self.process = subprocess.Popen(
                [str(self.binary)], env=environment, stdin=subprocess.DEVNULL,
                stdout=log, stderr=subprocess.STDOUT,
            )
        if not self.healthy():
            raise AuditError(f"the gateway did not start; {self.log} ends:\n{log_tail(self.log)}")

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
        """TOML, with the paths and URLs as JSON strings (valid TOML basic
        strings, escaped whatever --out holds)."""
        return (
            f'[server]\nlisten_addr = "127.0.0.1:{self.port}"\n\n'
            f'[[providers]]\nslug = "anthropic"\nformat = "anthropic_messages"\n'
            f"base_url = {json.dumps(self.stub_url)}\ncatalog = \"anthropic\"\n\n"
            f'[[providers]]\nslug = "openai"\nformat = "openai_chat"\n'
            f"base_url = {json.dumps(self.stub_url + '/v1')}\ncatalog = \"openai\"\n\n"
            f"[database]\nseed_file = {json.dumps(str(seed))}\n"
        )

    def client(self):
        return HttpClient("127.0.0.1", self.port, GARMR_REFUSAL_STATUSES)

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
        rows = self.postgres.json(self.database, RECORDED)
        return {row["id"]: Recorded(row["micros"], row["flags"], row["member"]) for row in rows}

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
        if self.created:
            self.postgres.run(
                self.postgres.admin_database,
                f'DROP DATABASE IF EXISTS "{self.database}" WITH (FORCE)',
            )
            self.created = False


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Stub:
    """scripts/stub-upstream.py on one scenario, writing its truth file
    (afresh) and its stderr to `log`."""

    def __init__(self, scenario, truth, log):
        self.truth, self.log = truth, log
        with open(log, "wb") as errors:
            self.process = subprocess.Popen(
                [sys.executable, "-I", str(STUB), "--port", "0", "--scenario", scenario,
                 "--truth", str(truth)],
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=errors, text=True,
            )
        first = self.first_line()
        prefix = "stub-upstream listening on "
        if not first.startswith(prefix):
            self.stop()
            raise AuditError(
                f"the stub did not start on scenario {scenario}; {log} ends:\n{log_tail(log)}"
            )
        self.url = "http://" + first[len(prefix):]

    def first_line(self):
        """The stub's first line, or "" if none comes in STARTUP_SECONDS."""
        ready, _, _ = select.select([self.process.stdout], [], [], STARTUP_SECONDS)
        return self.process.stdout.readline().strip() if ready else ""

    def read_truth(self):
        """{request ID: truth line}, naming the line of anything unreadable."""
        truth = {}
        with open(self.truth, encoding="utf-8") as handle:
            for number, text in enumerate(handle, 1):
                try:
                    line = json.loads(text)
                    truth[line["request_id"]] = line
                except (ValueError, KeyError, TypeError) as error:
                    raise AuditError(f"{self.truth}:{number}: unreadable ({error!r})") from None
        return truth

    def stop(self):
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
        try:
            self.process.wait(timeout=STUB_SHUTDOWN_SECONDS)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.process.stdout.close()
