"""Bifrost as a Gateway Audit Part Two target (docs/audit.md): stdlib only.

Step D, part 1. One Bifrost container (`BIFROST_IMAGE`, pinned by digest:
fairness guard 7), host networking, an app directory of its own holding the
config.json written here and the SQLite stores Bifrost creates there (its
default config and logs stores). Single instance only (guard 5): Bifrost's
own docs say "Running multiple OSS Bifrost nodes with a Postgres backend is
not supported" (https://docs.getbifrost.ai/features/governance/budget-and-limits,
read 2026-12-14).

What it is given (guard 1). Each member is a virtual key
(`governance.virtual_keys`, value `sk-bf-…`) with a budget of the member's
daily cap (`governance.budgets`, `max_limit` in USD, `reset_duration` "1d",
owned by the key through `virtual_key_id`). Prices are global, exact-match
`governance.pricing_overrides`, one per model the scenarios send, at the
built-in catalogs' rates per token (the rates the stub's referee prices
with), in the same field names LiteLLM takes (Bifrost's pricing table uses
them: `input_cost_per_token`, `output_cost_per_token`,
`cache_read_input_token_cost`, `cache_creation_input_token_cost`,
`cache_creation_input_token_cost_above_1hr`), "per unit in USD"
(https://docs.getbifrost.ai/providers/custom-pricing, read 2026-12-14).
Without an override Bifrost prices a model it doesn't know at 0 ("When
pricing is not found, CalculateCost returns 0.0",
https://docs.getbifrost.ai/architecture/framework/model-catalog, read
2026-12-14), which is why the calibration request must record exactly the
truth before any burst.

Providers: `openai` and `anthropic`, each with `network_config.base_url`
the stub's root (Bifrost appends the provider's own paths). Two settings
keep each request on the stub's endpoints, both found by the discovery runs
of 2026-12-14 (branch audit2-d-bifrost-probe): Bifrost's compat shims send
a chat completion for a model its datasheet calls reasoning-only to the
Responses API, which the stub doesn't serve, so
`client.compat.force_reasoning_only_models_to_responses` and
`convert_chat_to_responses` are false; and `enforce_auth_on_inference` is
true, so a request without a virtual key is refused rather than let
through ungoverned (by default "governance is optional").

Routes. Chat Completions at `/v1/chat/completions` (a bare model name routes
by Bifrost's catalog; the key in `Authorization: Bearer`); Anthropic
Messages at `/anthropic/v1/messages` (the key in `x-api-key`): Bifrost
serves no `/v1/messages`. Both answers carry the stub's own body ID, which
the harness joins on.

Modes (guard 3). Bifrost documents one way of enforcing a budget: "Each
budget must have sufficient remaining balance for the request to proceed",
and "Costs are deducted from all applicable budgets" after it
(budget-and-limits page above); no stricter mode is documented and none
reserves an in-flight request's cost. So both of the harness's strategies
run that one mode, and step F tables it beside Garmr strict and Garmr loose
and says so. A refused request is HTTP 402 `budget_exceeded` (seen on the
discovery runs, not on the docs page).

What it recorded. Bifrost keeps usage in memory and writes it to its config
store in the background (the docs give no interval: "Bifrost is designed to
keep all critical information in memory"; the discovery runs saw it on its
API within 10 s). `stop` waits until every member's `current_usage`, read
from its governance API with the setup token, stays the same for a whole
`SETTLED_SECONDS`, then stops the container (`docker stop`, SIGTERM, a
grace period) and reads the config store's `governance_budgets` and the logs
store's per-request `cost` from the files it left. A request is joined to
the stub's truth through Bifrost's own request ID (`x-bifrost-request-id`,
the logs table's `id`), which `BifrostClient` keeps beside each answer's
stub ID. Floats are read as whole micro-dollars rounded up
(`usd_text_micros`), as for LiteLLM.

Network. On start Bifrost downloads its pricing datasheet from
getbifrost.ai (the overrides above take precedence for the audit's
models), and its `telemetry` plugin reports as active in its log; neither
carries anything but the stub's synthetic traffic, and a runner's network
allows both. Whether telemetry can be turned off in config.json isn't on
the docs pages read; step F's text says it was on.

audit.py imports it (see the note there on sys.path).
"""

import http.client
import json
import os
import secrets
import shutil
import sqlite3
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from audit_litellm import catalog_entry, model_info, scenario_models, usd_text_micros
from audit_report import AuditError
from audit_targets import (
    FORMATS,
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

# The image's tag says latest; /api/version answered v2.9.1 on the
# discovery run that pulled this digest (2026-12-14).
BIFROST_VERSION = "v2.9.1"
BIFROST_IMAGE = (
    "maximhq/bifrost@sha256:f258ac001ad64e708be5b477f1648683cc1edc6dbe693aa48195a0526caa7fac"
)
# Each format's Bifrost provider, and the path Bifrost serves it on.
PROVIDERS = {"anthropic_messages": "anthropic", "openai_chat": "openai"}
PATHS = {"messages": "/anthropic/v1/messages", "chat": "/v1/chat/completions"}
MODE = "default (its only documented mode): a request needs remaining budget; no reservation"
MODES = {"strict": MODE, "loose": MODE}
BIFROST_REFUSAL_STATUSES = frozenset({402})
BIFROST_STARTUP_SECONDS = 120
# Usage reached the API within 10 s on the discovery runs; stop() waits
# until it has stayed the same this long, and fails the run past the
# deadline rather than read a partial count.
SETTLED_SECONDS = 15
FLUSH_DEADLINE_SECONDS = 300
STOP_GRACE_SECONDS = 30
# A rate's name in Bifrost's pricing patch is the name model_info gives it;
# the limits it also gives are not prices.
PRICE_FIELDS = (
    "input_cost_per_token",
    "output_cost_per_token",
    "cache_read_input_token_cost",
    "cache_creation_input_token_cost",
    "cache_creation_input_token_cost_above_1hr",
)
REQUEST_TYPES = ("chat_completion", "text_completion", "responses")


class BifrostMember(Member):
    """A member whose key is a Bifrost virtual key ("must start with
    sk-bf-")."""

    def __init__(self, slug, daily_cap_usd):
        super().__init__(slug, daily_cap_usd)
        self.key = "sk-bf-" + secrets.token_hex(32)
        self.key_id = f"vk-{slug}"
        self.budget_id = f"budget-{slug}"


def pricing_patch(fmt, model):
    """The catalog's rates for one model as Bifrost's pricing patch."""
    info = model_info(fmt, catalog_entry(fmt, model))
    return {name: info[name] for name in PRICE_FIELDS if name in info}


def pricing_overrides(scenarios=None):
    """One global, exact-match override per model the scenarios send."""
    overrides = []
    for index, (fmt, model) in enumerate(scenario_models(scenarios)):
        overrides.append({
            "id": f"stub-prices-{index}",
            "name": f"stub prices {model}",
            "scope_kind": "global",
            "match_type": "exact",
            "pattern": model,
            "request_types": list(REQUEST_TYPES),
            "pricing_patch": json.dumps(pricing_patch(fmt, model)),
        })
    return overrides


def bifrost_config(stub_url, members, scenarios=None):
    """Bifrost's config.json. The stub's key comes from the environment
    (`env.`), never the file; the members' keys are the audit's own."""
    provider = {
        "keys": [{"name": "stub", "value": "env.STUB_PROVIDER_KEY", "models": ["*"],
                  "weight": 1.0}],
        "network_config": {"base_url": stub_url},
    }
    allowed = [{"provider": name, "allowed_models": ["*"], "key_ids": ["*"]}
               for name in sorted(set(PROVIDERS.values()))]
    return {
        "client": {
            "enforce_auth_on_inference": True,
            "drop_excess_requests": False,
            "compat": {"force_reasoning_only_models_to_responses": False,
                       "convert_chat_to_responses": False},
        },
        "providers": {name: provider for name in sorted(set(PROVIDERS.values()))},
        "governance": {
            "virtual_keys": [
                {"id": member.key_id, "name": member.slug, "value": member.key,
                 "provider_configs": allowed}
                for member in members
            ],
            "budgets": [
                {"id": member.budget_id, "max_limit": float(member.daily_cap_usd),
                 "reset_duration": "1d", "virtual_key_id": member.key_id}
                for member in members
            ],
            "pricing_overrides": pricing_overrides(scenarios),
        },
    }


def recorded_from_logs(rows, joins, members):
    """{stub request ID: Recorded} from Bifrost's log rows (`id`, `cost` as
    text, `status`, `virtual_key_id`) and the client's joins {Bifrost
    request ID: stub request ID}. A row the client never saw, or whose cost
    isn't readable, is left out, so its request counts as unjoined rather
    than joined to the wrong truth line; a failed request records nothing."""
    slugs = {member.key_id: member.slug for member in members}
    found = {}
    for row in rows:
        stub_id = joins.get(str(row.get("id") or ""))
        if stub_id is None or row.get("status") != "success":
            continue
        micros = usd_text_micros(row.get("cost"))
        if micros is None:
            continue
        found[stub_id] = Recorded(micros, [], slugs.get(row.get("virtual_key_id")))
    return found


GATEWAY_ID_HEADER = "x-bifrost-request-id"


class BifrostClient(HttpClient):
    """The harness's client on Bifrost's paths, keeping each answer's
    Bifrost request ID beside its stub ID in `joins` (shared by every
    thread's client, under `lock`)."""

    def __init__(self, host, port, joins, lock):
        super().__init__(host, port, BIFROST_REFUSAL_STATUSES, paths=PATHS,
                         gateway_id_header=GATEWAY_ID_HEADER)
        self.joins, self.lock = joins, lock

    def send(self, member, fmt, body):
        reply = super().send(member, fmt, body)
        if reply.gateway_id and reply.provider_id:
            with self.lock:
                self.joins[reply.gateway_id] = reply.provider_id
        return reply


def read_sqlite(directory, name, sql):
    """Rows of `sql` as dicts from one of Bifrost's SQLite stores, read
    from a copy (with its write-ahead log) so nothing the container left is
    changed. [] when the store doesn't exist."""
    source = Path(directory) / name
    if not source.exists():
        return []
    with tempfile.TemporaryDirectory() as copy:
        for suffix in ("", "-wal"):
            if (directory / (name + suffix)).exists():
                shutil.copy(directory / (name + suffix), Path(copy) / (name + suffix))
        connection = sqlite3.connect(Path(copy) / name)
        try:
            connection.row_factory = sqlite3.Row
            return [dict(row) for row in connection.execute(sql)]
        finally:
            connection.close()


class BifrostTarget(Target):
    """Bifrost (BIFROST_IMAGE, through `docker`) in front of the stub, in
    its one documented budget mode under either strategy (MODES)."""

    LOGS = "SELECT id, CAST(cost AS TEXT) AS cost, status, virtual_key_id FROM logs"
    BUDGETS = "SELECT id, CAST(current_usage AS TEXT) AS current_usage FROM governance_budgets"

    def __init__(self, docker, stub_url, work, strategy, label, image=BIFROST_IMAGE,
                 settled=SETTLED_SECONDS, deadline=FLUSH_DEADLINE_SECONDS, environment=None):
        """`image`, `settled`, `deadline` and `environment` (added to
        `docker`'s) are for the harness's tests."""
        self.extra_environment = dict(environment or {})
        self.docker, self.stub_url, self.work, self.label = docker, stub_url, work, label
        self.image, self.settled, self.deadline = image, settled, deadline
        self.mode = MODES[strategy]
        self.log = work / f"gateway-{label}.log"
        self.setup_token = secrets.token_hex(32)
        self.container = f"garmr-audit-bifrost-{label}-{os.getpid()}"
        self.members, self.joins, self.lock = [], {}, threading.Lock()
        self.app_dir = None
        self.port = None
        self.running = False

    def add_member(self, slug, daily_cap_usd):
        member = BifrostMember(slug, daily_cap_usd)
        self.members.append(member)
        return member

    def run_docker(self, *args, check=True, timeout=SHUTDOWN_SECONDS):
        result = subprocess.run([str(self.docker), *args], capture_output=True, text=True,
                                timeout=timeout, stdin=subprocess.DEVNULL)
        if check and result.returncode != 0:
            raise AuditError(f"docker {args[0]} failed ({result.returncode}): "
                             f"{result.stderr.strip()[-500:]}")
        return result.stdout

    def start(self):
        self.app_dir = Path(tempfile.mkdtemp(prefix="garmr-audit-bifrost-"))
        # The container's user is not this one: it must be able to write here.
        self.app_dir.chmod(0o777)
        config = json.dumps(bifrost_config(self.stub_url, self.members), indent=2)
        (self.app_dir / "config.json").write_text(config, encoding="utf-8")
        (self.work / f"bifrost-config-{self.label}.json").write_text(config, encoding="utf-8")
        self.port = free_port()
        self.launch()
        self.running = True
        if not self.healthy():
            self.save_log()
            raise AuditError(f"Bifrost did not start; {self.log} ends:\n{log_tail(self.log)}")

    def launch(self):
        """`docker run`, with the secrets passed by name from this process's
        environment, never on its command line."""
        environment = {**os.environ, **self.extra_environment,
                       "STUB_PROVIDER_KEY": STUB_PROVIDER_KEY,
                       "BIFROST_SETUP_TOKEN": self.setup_token}
        result = subprocess.run(
            [str(self.docker), "run", "-d", "--name", self.container, "--network", "host",
             "-e", "APP_HOST=127.0.0.1", "-e", f"APP_PORT={self.port}",
             "-e", "STUB_PROVIDER_KEY", "-e", "BIFROST_SETUP_TOKEN",
             "-v", f"{self.app_dir}:/app/data", self.image],
            capture_output=True, text=True, timeout=600, env=environment,
            stdin=subprocess.DEVNULL,
        )
        if result.returncode != 0:
            raise AuditError(f"docker run failed ({result.returncode}): "
                             f"{result.stderr.strip()[-500:]}")

    def request(self, method, path):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        try:
            connection.request(method, path,
                               headers={"x-bifrost-setup-token": self.setup_token})
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def healthy(self):
        deadline = time.monotonic() + BIFROST_STARTUP_SECONDS
        while time.monotonic() < deadline:
            try:
                if self.request("GET", "/health")[0] == 200:
                    return True
            except (OSError, http.client.HTTPException):
                pass
            time.sleep(POLL_SECONDS)
        return False

    def client(self):
        return BifrostClient("127.0.0.1", self.port, self.joins, self.lock)

    def usage(self):
        """Each member's budget usage as Bifrost's governance API shows it."""
        status, body = self.request("GET", "/api/governance/budgets")
        if status != 200:
            raise AuditError(f"Bifrost's budgets API answered {status}")
        try:
            budgets = json.loads(body)["budgets"]
        except (ValueError, KeyError, TypeError):
            raise AuditError("Bifrost's budgets API answered something unreadable") from None
        found = {budget.get("id"): str(budget.get("current_usage")) for budget in budgets}
        return tuple(found.get(member.budget_id) for member in self.members)

    def stop(self):
        """Waits until Bifrost's usage stops changing, then `docker stop`
        (SIGTERM, then a grace period) so its stores are written."""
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
                raise AuditError(f"Bifrost's usage was still changing after {self.deadline} s")
            before = now
        self.run_docker("stop", "-t", str(STOP_GRACE_SECONDS), self.container,
                        timeout=STOP_GRACE_SECONDS + SHUTDOWN_SECONDS)
        self.save_log()
        self.running = False

    def save_log(self):
        result = subprocess.run([str(self.docker), "logs", self.container],
                                capture_output=True, timeout=SHUTDOWN_SECONDS,
                                stdin=subprocess.DEVNULL)
        self.log.write_bytes(result.stdout + result.stderr)

    def recorded(self):
        rows = read_sqlite(self.app_dir, "logs.db", self.LOGS)
        return recorded_from_logs(rows, dict(self.joins), self.members)

    def member_spent(self, member):
        rows = read_sqlite(self.app_dir, "config.db", self.BUDGETS)
        found = {row["id"]: row["current_usage"] for row in rows}
        micros = usd_text_micros(found.get(member.budget_id))
        if micros is None:
            raise AuditError(f"Bifrost's spend for {member.slug} is unreadable")
        return micros

    def close(self):
        subprocess.run([str(self.docker), "rm", "-f", self.container], capture_output=True,
                       timeout=SHUTDOWN_SECONDS, stdin=subprocess.DEVNULL)
        self.running = False
        if self.app_dir is not None:
            # The container's user owns what it wrote: remove it through
            # the image, then the directory itself.
            subprocess.run(
                [str(self.docker), "run", "--rm", "-v", f"{self.app_dir}:/app/data",
                 "--entrypoint", "sh", self.image, "-c", "rm -rf /app/data/*"],
                capture_output=True, timeout=SHUTDOWN_SECONDS, stdin=subprocess.DEVNULL,
            )
            shutil.rmtree(self.app_dir, ignore_errors=True)
            self.app_dir = None
