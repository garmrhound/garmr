"""agentgateway as a Gateway Audit Part Two target (docs/audit.md): stdlib
only.

Step E. One agentgateway container (`AGENTGATEWAY_IMAGE`, v1.8.1, pinned by
its index digest: fairness guard 7), host networking, run as this user with
a data directory of its own holding the config.yaml and model catalog
written here and the SQLite database it keeps budgets and request logs in.
Single instance only (guard 5): with several instances on one database
"each instance replaces the usage that the others store, so the budget
undercounts usage" (https://agentgateway.dev/docs/standalone/latest/
documentation/llm/cost-controls/budget-limits/, read 2026-12-14).

What it is given (guard 1). Each member is a key in the `apiKey` policy
(`mode: strict`, so a request without a valid key is refused) with one
budget of the member's daily cap: `limit.unit: USD`, `window.rolling: 24h`
(a window "aligned to the Unix epoch": midnight UTC, as Garmr's daily
period), `onBudgetExceeded: Block`. Prices are a model catalog overlay (a
catalog with no `metadata`, applied over the built-in one) giving each
model the scenarios send the built-in catalogs' rates, which agentgateway
takes as exact decimal strings in USD per million tokens, the same unit as
Garmr's catalogs, so no rate is converted: `input`, `output`, `cacheRead`,
`cacheWrite` (Anthropic's 5-minute write) and `cacheWriteDetails.1h`
(https://agentgateway.dev/docs/standalone/latest/documentation/llm/
cost-controls/costs/, read 2026-12-14). A USD budget for a model it can't
price "stays at zero usage and never rejects a request" (the budget page),
which is why the calibration request must record exactly the truth.

Providers: `openAI` and `anthropic` models by exact name, each sent to the
stub with `params.hostOverride` (plain HTTP, no TLS configured). It serves
`/v1/chat/completions` and `/v1/messages` on one port, as the harness
sends them. Its `apiKey` policy reads one header, by default
`Authorization: Bearer` (a request carrying `x-api-key` alone was refused
with 401 on the discovery run of 2026-12-14, branch
audit2-d-bifrost-probe), so the client sends Messages' key as a bearer
token too, as the Anthropic SDKs do with an auth token.

Modes (guard 3). agentgateway documents one blocking behaviour for a
budget, `Block`, which charges "usage to a budget after the LLM response
returns", so the request that crosses the limit completes and "rejects the
next request" (the budget page); `Audit` never refuses. So both of the
harness's strategies run `Block`, and step F tables it beside Garmr strict
and Garmr loose and says so. A refusal is HTTP 429 `budget_exceeded` with a
`retry-after` to the window's end (the budget page, and seen on the
discovery run): the harness never retries a refusal.

What it recorded. It "holds the running count in memory and writes it to
the database every five seconds" (the budget page). `stop` waits until
every member's usage on its admin API (`/api/budgets/status`, on loopback
port 15000) stays the same for `SETTLED_SECONDS`, then past two of those
five-second writes (guard 4), then stops the container and reads the
database it left: `budget_usage.used_amount` (an exact integer of
nano-dollars) for a member's spend, under the budget ID it derives from the
key's SHA-256, and `request_logs` for each request's `cost`, joined to the
stub's truth by the stub's own answer ID (`gen_ai.response.id` in the row's
attributes) and charged to the member its `agw.api_key.name` names.

audit.py imports it (see the note there on sys.path).
"""

import hashlib
import http.client
import json
import os
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time
from pathlib import Path

from audit_litellm import CHAT_SERVICE_TIER, catalog_entry, scenario_models, usd_text_micros
from audit_report import AuditError
from audit_targets import (
    POLL_SECONDS,
    SHUTDOWN_SECONDS,
    STUB_PROVIDER_KEY,
    HttpClient,
    Member,
    Recorded,
    Target,
    free_port,
    log_tail,
)

AGENTGATEWAY_VERSION = "v1.8.1"
AGENTGATEWAY_IMAGE = (
    "ghcr.io/agentgateway/agentgateway"
    "@sha256:d6298255637ec9712b02287d7eb097dc419dd2093b0946567714b51838b9b695"
)
PROVIDERS = {"anthropic_messages": "anthropic", "openai_chat": "openAI"}
CATALOG_PROVIDERS = {"anthropic_messages": "anthropic", "openai_chat": "openai"}
MODE = "Block (its only refusing mode): charged after the response, the next request refused"
MODES = {"strict": MODE, "loose": MODE}
AGENTGATEWAY_REFUSAL_STATUSES = frozenset({429})
ADMIN_PORT = 15000
BUDGET_NAME = "daily"
STARTUP_SECONDS = 120
WRITE_INTERVAL_SECONDS = 5
SETTLED_SECONDS = 2
FLUSH_DEADLINE_SECONDS = 300
STOP_GRACE_SECONDS = 30
NANOS_PER_MICRO = 1_000
STUB_ANSWER_ID = "gen_ai.response.id"
KEY_NAME = "agw.api_key.name"


class AgentgatewayMember(Member):
    """A member whose key agentgateway's apiKey policy knows."""

    def __init__(self, slug, daily_cap_usd):
        super().__init__(slug, daily_cap_usd)
        self.key = "sk-agw-" + self.key.removeprefix("sk-garmr-")


def budget_id(member):
    """The ID agentgateway stores a key's budget under, from the key's
    SHA-256 (seen on the discovery run)."""
    digest = hashlib.sha256(member.key.encode()).hexdigest()
    return f"api-key:{len(digest)}:{digest}:{len(BUDGET_NAME)}:{BUDGET_NAME}"


def rates(fmt, model):
    """The catalog's rates for one model in agentgateway's catalog shape
    (both are USD per million tokens, as decimal strings)."""
    entry = catalog_entry(fmt, model)
    if fmt == "anthropic_messages":
        return {"input": entry["input"], "output": entry["output"],
                "cacheRead": entry["cache_read"], "cacheWrite": entry["cache_write_5m"],
                "cacheWriteDetails": {"1h": entry["cache_write_1h"]}}
    tier = entry["tiers"][CHAT_SERVICE_TIER]
    found = {"input": tier["input"], "output": tier["output"], "cacheRead": tier["cached_input"]}
    if "cache_write" in tier:
        found["cacheWrite"] = tier["cache_write"]
    return found


def catalog(scenarios=None):
    """A catalog overlay (no `metadata`) for every model the scenarios send."""
    providers = {}
    for fmt, model in scenario_models(scenarios):
        provider = providers.setdefault(CATALOG_PROVIDERS[fmt], {"models": {}})
        provider["models"][model] = {"rates": rates(fmt, model)}
    return {"providers": providers}


def agentgateway_config(stub_host, port, members, data_dir, scenarios=None):
    """agentgateway's config.yaml, written as JSON (YAML's superset). The
    stub's key comes from the environment (`$STUB_PROVIDER_KEY`), never the
    file; the members' keys are the audit's own."""
    models = [
        {"name": model, "provider": PROVIDERS[fmt],
         "params": {"apiKey": "$STUB_PROVIDER_KEY", "hostOverride": stub_host}}
        for fmt, model in scenario_models(scenarios)
    ]
    keys = [
        {"key": member.key, "metadata": {"name": member.slug},
         "budgets": [{"name": BUDGET_NAME,
                      "limit": {"unit": "USD", "amount": float(member.daily_cap_usd)},
                      "window": {"rolling": "24h"}, "onBudgetExceeded": "Block"}]}
        for member in members
    ]
    return {
        "config": {"database": {"url": f"sqlite://{data_dir}/agentgateway.db"},
                   "modelCatalog": [{"file": f"{data_dir}/catalog.json"}]},
        "gateways": {"default": {"port": port}},
        "llm": {"policies": {"apiKey": {"mode": "strict", "keys": keys}}, "models": models},
    }


def recorded_from_request_logs(rows, members):
    """{stub request ID: Recorded} from agentgateway's request log rows
    (`http_status`, `cost` as text, `attributes_json`). A row naming no
    stub answer, or whose cost isn't readable, is left out, and so is an
    answer two rows name (as the client leaves one named twice unjoined)."""
    slugs = {member.slug for member in members}
    found, seen = {}, set()
    for row in rows:
        try:
            attributes = json.loads(row.get("attributes_json") or "{}")
        except ValueError:
            continue
        answer = str(attributes.get(STUB_ANSWER_ID) or "")
        for prefix in ("msg_stub", "chatcmpl-stub"):
            digits = answer.removeprefix(prefix)
            if answer.startswith(prefix) and len(digits) == 20 and digits.isdigit():
                break
        else:
            continue
        stub_id = f"req_stub{digits}"
        if stub_id in seen:
            found.pop(stub_id, None)
            continue
        seen.add(stub_id)
        micros = usd_text_micros(row.get("cost"))
        if row.get("http_status") != 200 or micros is None:
            continue
        name = attributes.get(KEY_NAME)
        found[stub_id] = Recorded(micros, [], name if name in slugs else None)
    return found


def nanos_to_micros(nanos):
    """Whole micro-dollars rounded up, as Garmr's ledger keeps money."""
    return -(-int(nanos) // NANOS_PER_MICRO)


def read_database(path, sql, parameters=()):
    """Rows of `sql` as dicts from agentgateway's SQLite database, read
    from a copy (with its write-ahead log). [] when it doesn't exist."""
    if not path.exists():
        return []
    with tempfile.TemporaryDirectory() as copy:
        for suffix in ("", "-wal"):
            if Path(str(path) + suffix).exists():
                shutil.copy(str(path) + suffix, Path(copy) / (path.name + suffix))
        connection = sqlite3.connect(Path(copy) / path.name)
        try:
            connection.row_factory = sqlite3.Row
            return [dict(row) for row in connection.execute(sql, parameters)]
        finally:
            connection.close()


class AgentgatewayTarget(Target):
    """agentgateway (AGENTGATEWAY_IMAGE, through `docker`) in front of the
    stub, its budgets in `Block` under either strategy (MODES)."""

    REQUEST_LOGS = ("SELECT http_status, CAST(cost AS TEXT) AS cost, attributes_json "
                    "FROM request_logs")
    BUDGET_USAGE = "SELECT used_amount FROM budget_usage WHERE budget_id = ? AND unit = 'USD'"

    def __init__(self, docker, stub_url, work, strategy, label, image=AGENTGATEWAY_IMAGE,
                 settled=SETTLED_SECONDS, write_interval=WRITE_INTERVAL_SECONDS,
                 deadline=FLUSH_DEADLINE_SECONDS, admin_port=ADMIN_PORT, environment=None):
        """`image`, `settled`, `write_interval`, `deadline`, `admin_port`
        and `environment` (added to `docker`'s) are for the harness's
        tests."""
        self.docker, self.stub_url, self.work, self.label = docker, stub_url, work, label
        self.image, self.settled, self.deadline = image, settled, deadline
        self.write_interval, self.admin_port = write_interval, admin_port
        self.extra_environment = dict(environment or {})
        self.mode = MODES[strategy]
        self.log = work / f"gateway-{label}.log"
        self.container = f"garmr-audit-agentgateway-{label}-{os.getpid()}"
        self.members = []
        self.data_dir = None
        self.port = None
        self.running = False

    def add_member(self, slug, daily_cap_usd):
        member = AgentgatewayMember(slug, daily_cap_usd)
        self.members.append(member)
        return member

    def start(self):
        self.data_dir = Path(tempfile.mkdtemp(prefix="garmr-audit-agentgateway-"))
        self.port = free_port()
        stub_host = self.stub_url.removeprefix("http://").rstrip("/")
        config = json.dumps(agentgateway_config(stub_host, self.port, self.members, "/data"),
                            indent=2)
        (self.data_dir / "config.yaml").write_text(config, encoding="utf-8")
        (self.data_dir / "catalog.json").write_text(json.dumps(catalog(), indent=2),
                                                    encoding="utf-8")
        (self.work / f"agentgateway-config-{self.label}.yaml").write_text(config,
                                                                         encoding="utf-8")
        environment = {**os.environ, **self.extra_environment,
                       "STUB_PROVIDER_KEY": STUB_PROVIDER_KEY}
        result = subprocess.run(
            [str(self.docker), "run", "-d", "--name", self.container, "--network", "host",
             "--user", f"{os.getuid()}:{os.getgid()}", "-e", "STUB_PROVIDER_KEY",
             "-v", f"{self.data_dir}:/data", self.image, "-f", "/data/config.yaml"],
            capture_output=True, text=True, timeout=600, env=environment,
            stdin=subprocess.DEVNULL,
        )
        if result.returncode != 0:
            raise AuditError(f"docker run failed ({result.returncode}): "
                             f"{result.stderr.strip()[-500:]}")
        self.running = True
        if not self.healthy():
            self.save_log()
            raise AuditError(f"agentgateway did not start; {self.log} ends:\n"
                             f"{log_tail(self.log)}")

    def admin(self, path):
        connection = http.client.HTTPConnection("127.0.0.1", self.admin_port, timeout=30)
        try:
            connection.request("GET", path)
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def healthy(self):
        """Up when its admin API answers and its gateway port accepts."""
        deadline = time.monotonic() + STARTUP_SECONDS
        while time.monotonic() < deadline:
            try:
                if self.admin("/api/budgets/status")[0] == 200:
                    socket.create_connection(("127.0.0.1", self.port), timeout=5).close()
                    return True
            except (OSError, http.client.HTTPException):
                pass
            time.sleep(POLL_SECONDS)
        return False

    def client(self):
        return HttpClient("127.0.0.1", self.port, AGENTGATEWAY_REFUSAL_STATUSES,
                          bearer_everywhere=True)

    def usage(self):
        """Each member's usage as its admin API shows it."""
        status, body = self.admin("/api/budgets/status")
        if status != 200:
            raise AuditError(f"agentgateway's budget status answered {status}")
        try:
            budgets = json.loads(body)["budgets"]
        except (ValueError, KeyError, TypeError):
            raise AuditError("agentgateway's budget status was unreadable") from None
        found = {budget.get("apiKeyName"): str((budget.get("usage") or {}).get("used"))
                 for budget in budgets}
        return tuple(found.get(member.slug) for member in self.members)

    def stop(self):
        """Waits until its usage stops changing and then past two of its
        database writes, then `docker stop` (SIGTERM, a grace period)."""
        if not self.running:
            return
        start = time.monotonic()
        before = self.usage()
        while True:
            time.sleep(self.settled)
            now = self.usage()
            if now == before:
                break
            if time.monotonic() - start > self.deadline:
                raise AuditError(f"agentgateway's usage was still changing after "
                                 f"{self.deadline} s")
            before = now
        time.sleep(2 * self.write_interval)
        result = subprocess.run(
            [str(self.docker), "stop", "-t", str(STOP_GRACE_SECONDS), self.container],
            capture_output=True, text=True, timeout=STOP_GRACE_SECONDS + SHUTDOWN_SECONDS,
            stdin=subprocess.DEVNULL)
        self.save_log()
        self.running = False
        if result.returncode != 0:
            raise AuditError(f"docker stop failed: {result.stderr.strip()[-500:]}")

    def save_log(self):
        result = subprocess.run([str(self.docker), "logs", self.container],
                                capture_output=True, timeout=SHUTDOWN_SECONDS,
                                stdin=subprocess.DEVNULL)
        self.log.write_bytes(result.stdout + result.stderr)

    def database(self):
        return self.data_dir / "agentgateway.db"

    def recorded(self):
        return recorded_from_request_logs(read_database(self.database(), self.REQUEST_LOGS),
                                          self.members)

    def member_spent(self, member):
        rows = read_database(self.database(), self.BUDGET_USAGE, (budget_id(member),))
        if len(rows) > 1:
            raise AuditError(f"agentgateway has {len(rows)} windows of spend for "
                             f"{member.slug}; the audit runs within one day")
        try:
            return nanos_to_micros(rows[0]["used_amount"]) if rows else 0
        except (TypeError, ValueError):
            raise AuditError(f"agentgateway's spend for {member.slug} is unreadable") from None

    def close(self):
        subprocess.run([str(self.docker), "rm", "-f", self.container], capture_output=True,
                       timeout=SHUTDOWN_SECONDS, stdin=subprocess.DEVNULL)
        self.running = False
        if self.data_dir is not None:
            shutil.rmtree(self.data_dir, ignore_errors=True)
            self.data_dir = None

