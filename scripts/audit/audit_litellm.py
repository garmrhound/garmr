"""LiteLLM as a Gateway Audit Part Two target (docs/audit.md): stdlib only.

Step C, part 1: the version LiteLLM is run at and the prices it is given.
Engineering's first fairness guard is that every gateway prices with the
stub's own table, so LiteLLM gets the built-in catalogs' rates (the ones
scripts/stub-upstream.py's referee prices with) as its custom prices per
token, for each model the scenarios send, and its calibration must record
exactly the truth before any burst. `scripts/audit/litellm_prices.py`
checks those prices offline with LiteLLM's own cost function.

The version is pinned, with a hash for every package, in
scripts/audit/litellm-requirements.txt (never 1.82.7 or 1.82.8, the
releases reported compromised on PyPI in March 2026).

Step C, part 2: the target (`LiteLLMTarget`). One LiteLLM proxy, one
worker (fairness guard 5: single instance only), on a throwaway Postgres
database of its own, every member a virtual key with `max_budget` and
`budget_duration = "1d"`; its spend read back from LiteLLM's own tables
once its spend writer has had time to flush (guard 4). The two budget
modes and what they are, from LiteLLM's docs (read 2026-12-14; guard 3):

  - `strict` runs LiteLLM's strictest documented mode: budget reservation
    (on unless `disable_budget_reservation` is set: "Holds a priceable
    request's estimated cost, which reduces concurrent overspend without
    making the cap a hard ceiling", https://docs.litellm.ai/docs/proxy/budgets)
    plus `fail_closed_budget_enforcement: true` ("if true, validates spend
    against the DB for every budgeted request and rejects with 503",
    https://docs.litellm.ai/docs/proxy/config_settings).
  - `loose` runs LiteLLM's default: reservation on, nothing else set.
    Garmr's default is strict, so step F tables this mode beside Garmr
    strict as well as beside Garmr loose, and says which is which.

A key over its budget "is refused, by default with HTTP 422
`budget_exceeded`" (https://docs.litellm.ai/docs/proxy/budgets), so 422 is
its refusal status. "Budgets need a database (`DATABASE_URL`), because
LiteLLM reads spend from it" (same page): LiteLLM reaches it through
Prisma: the lock adds the `prisma` package (its CLI), whose client must
be generated once from LiteLLM's schema after install (the lock's header
has the command; LiteLLM's images do it at build time), and on first start
(litellm_proxy_extras/prisma_toolchain.py) installs a private Node runtime,
the Prisma CLI's npm package and Prisma's engines from binaries.prisma.sh. Those downloads are
not covered by the hash-pinned requirements file, and a run needs those
hosts (Engineering's sandbox refuses binaries.prisma.sh: the first real
run is on a runner, step B). Spend is written in batches every
`proxy_batch_write_at` seconds (10 by default, plus up to 5 of jitter, in
litellm/constants.py and litellm/proxy/proxy_server.py at 1.113.4) and
not flushed at shutdown, so `stop` waits until what LiteLLM has written
stays the same for a whole interval, and fails the run past a deadline.
LiteLLM's float spend is read in whole micro-dollars rounded up, as
Garmr's ledger keeps money (`usd_text_micros`).

audit.py imports it (see the note there on sys.path).
"""

import getpass
import hashlib
import http.client
import json
import os
import re
import secrets
import signal
import subprocess
import time
import tomllib
import urllib.parse
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation
from fractions import Fraction
from pathlib import Path

from audit_report import AuditError
from audit_targets import (
    FORMATS,
    POLL_SECONDS,
    ROOT,
    SHUTDOWN_SECONDS,
    STUB_PROVIDER_KEY,
    HttpClient,
    Member,
    Recorded,
    Target,
    free_port,
    log_tail,
)

HERE = Path(__file__).resolve().parent
LITELLM_VERSION = "1.113.4"
LOCK_FILE = HERE / "litellm-requirements.txt"
SCENARIOS_FILE = HERE / "scenarios.toml"
CATALOGS = {"anthropic_messages": "anthropic.toml", "openai_chat": "openai.toml"}
TOKENS_PER_MTOK = 1_000_000
# The tier the stub's OpenAI answers report (scripts/stub-upstream.py).
CHAT_SERVICE_TIER = "default"
# Each format's LiteLLM provider prefix, and the path under the stub's URL
# its client appends its endpoint to.
PROVIDERS = {"anthropic_messages": ("anthropic", ""), "openai_chat": ("openai", "/v1")}


def load_toml(path):
    with open(path, "rb") as handle:
        return tomllib.load(handle)


def catalog_entry(fmt, model, today=None):
    """The model's catalog entry in force today (UTC), as the stub's
    referee picks it."""
    today = today or datetime.now(timezone.utc).date()
    entries = [
        entry
        for entry in load_toml(ROOT / "catalog" / CATALOGS[fmt])["models"]
        if model in entry["ids"] and entry["effective_from"] <= today
    ]
    if not entries:
        raise AuditError(f"no catalog prices {model} ({fmt})")
    return max(entries, key=lambda entry: entry["effective_from"])


def per_token(rate):
    """A catalog rate (USD per million tokens, a decimal string) as LiteLLM's
    rate per token: the float nearest the exact quotient."""
    return float(Fraction(rate) / TOKENS_PER_MTOK)


def model_info(fmt, entry):
    """LiteLLM's custom prices for one catalog entry: the base rates only.
    The scenarios' prompts stay under every long-context threshold, and
    litellm_prices.py would show a scenario that crossed one."""
    if fmt == "anthropic_messages":
        rates = {
            "input_cost_per_token": entry["input"],
            "output_cost_per_token": entry["output"],
            "cache_creation_input_token_cost": entry["cache_write_5m"],
            "cache_creation_input_token_cost_above_1hr": entry["cache_write_1h"],
            "cache_read_input_token_cost": entry["cache_read"],
        }
    else:
        tier = entry["tiers"][CHAT_SERVICE_TIER]
        rates = {
            "input_cost_per_token": tier["input"],
            "output_cost_per_token": tier["output"],
            "cache_read_input_token_cost": tier["cached_input"],
            "cache_creation_input_token_cost": tier.get("cache_write", tier["input"]),
        }
    info = {name: per_token(rate) for name, rate in rates.items()}
    info["max_input_tokens"] = entry["context_window"]
    info["max_output_tokens"] = entry["max_output"]
    return info


def litellm_model(fmt, model, stub_url):
    """One `model_list` entry: the model under its own name, sent to the
    stub through LiteLLM's provider for its format, at the catalog's rates."""
    provider, path = PROVIDERS[fmt]
    return {
        "model_name": model,
        "litellm_params": {
            "model": f"{provider}/{model}",
            "api_base": stub_url + path,
            "api_key": STUB_PROVIDER_KEY,
        },
        "model_info": model_info(fmt, catalog_entry(fmt, model)),
    }


def scenario_models(scenarios=None):
    """[(format, model)] the scenarios send, each once, in file order."""
    scenarios = scenarios or load_toml(SCENARIOS_FILE)
    found = []
    for tables in scenarios.values():
        if not isinstance(tables, dict):
            continue
        for fmt in (spec["wire"] for spec in FORMATS.values()):
            pair = (fmt, tables[fmt]["model"])
            if pair not in found:
                found.append(pair)
    return found


def model_list(stub_url, scenarios=None):
    """LiteLLM's `model_list` for every model the scenarios send."""
    return [litellm_model(fmt, model, stub_url) for fmt, model in scenario_models(scenarios)]


# --- The target (step C, part 2) ---

# What each harness strategy runs LiteLLM in (see the module's docstring
# for the docs each is quoted from): its `general_settings` beyond the
# master key and database.
MODES = {
    "strict": ("strictest: budget reservation and fail_closed_budget_enforcement",
               {"fail_closed_budget_enforcement": True}),
    "loose": ("default: budget reservation, nothing else set", {}),
}
# LiteLLM's documented budget refusal (litellm.budget_exceeded_status_code).
LITELLM_REFUSAL_STATUSES = frozenset({422})
# proxy_batch_write_at's default and its jitter, at 1.113.4: stop() waits
# twice their sum so every batch of spend is written.
BATCH_WRITE_SECONDS = 10
BATCH_WRITE_JITTER_SECONDS = 5
FLUSH_WAIT_SECONDS = 2 * (BATCH_WRITE_SECONDS + BATCH_WRITE_JITTER_SECONDS)
# Its first start creates its schema through Prisma, which takes a while.
LITELLM_STARTUP_SECONDS = 300
MICROS_PER_USD = 1_000_000
NANOS_PER_MICRO = 1_000
# The spend writer is done when what it has written stays the same for a
# whole batch interval, read after FLUSH_WAIT_SECONDS at least; past
# FLUSH_DEADLINE_SECONDS the run fails rather than read a partial ledger
# (LiteLLM's shutdown doesn't flush spend, and a failed write is retried
# with up to 30 s of backoff: SPEND_LOG_QUEUE_MAX_BACKOFF_SECONDS).
SETTLED_SECONDS = BATCH_WRITE_SECONDS + BATCH_WRITE_JITTER_SECONDS
FLUSH_DEADLINE_SECONDS = 300
# The stub's answer IDs, as LiteLLM keeps them in a spend log's request_id
# (litellm/proxy/spend_tracking/spend_tracking_utils.py, get_spend_logs_id:
# the response's own `id` first).
STUB_ANSWER_ID = re.compile(r"(?:msg_stub|chatcmpl-stub)([0-9]{20})")


def litellm_config(stub_url, mode_settings):
    """LiteLLM's config: JSON, which its YAML loader reads. Secrets come
    from the environment, never the file."""
    return {
        "model_list": model_list(stub_url),
        "general_settings": {
            "master_key": "os.environ/LITELLM_MASTER_KEY",
            "database_url": "os.environ/DATABASE_URL",
            **mode_settings,
        },
    }


def usd_text_micros(text):
    """A spend LiteLLM stored as a float, read through its decimal text, in
    whole micro-dollars the way Garmr's ledger keeps money: rounded up
    (Garmr's `ceil_div`), after the float's noise below a nano-dollar is
    rounded away, so a cost the float holds exactly is never pushed up a
    micro-dollar by its last bit. The stub's truth can be a fraction of a
    micro-dollar, and neither gateway is then counted below it for
    rounding. None for anything that isn't a finite, non-negative amount."""
    try:
        value = Fraction(Decimal(str(text)))
    except (InvalidOperation, ValueError, TypeError, OverflowError):
        return None
    if value < 0:
        return None
    nanos = round(value * MICROS_PER_USD * NANOS_PER_MICRO)
    return -(-nanos // NANOS_PER_MICRO)


def key_token(key):
    """The hash LiteLLM stores a virtual key under (hash_token: SHA-256)."""
    return hashlib.sha256(key.encode()).hexdigest()


def recorded_from_rows(rows, members):
    """{stub request ID: Recorded} from LiteLLM's spend log rows (`id`,
    `spend` as text, `api_key` the key's hash, `status`). A row whose ID
    isn't one stub answer's, or whose spend isn't readable, is left out,
    so its request counts as unjoined rather than joined to the wrong
    truth line; one whose key isn't a member's is charged to nobody; and an
    answer two rows name is left out, as the client leaves an answer named
    twice unjoined."""
    slugs = {key_token(member.key): member.slug for member in members}
    found, seen = {}, set()
    for row in rows:
        match = STUB_ANSWER_ID.fullmatch(str(row.get("id") or ""))
        if match is None:
            continue
        stub_id = f"req_stub{match.group(1)}"
        if stub_id in seen:
            # Two logs naming one answer: neither is trusted as its charge.
            found.pop(stub_id, None)
            continue
        seen.add(stub_id)
        micros = usd_text_micros(row.get("spend"))
        if micros is None:
            continue
        status = row.get("status")
        flags = [] if status in (None, "", "success") else [f"status_{status}"]
        found[stub_id] = Recorded(micros, flags, slugs.get(row.get("api_key")))
    return found


class LiteLLMDatabase:
    """LiteLLM's throwaway database on the audit's Postgres: created
    before it starts, read with psql after it stops, dropped at close.
    Its tables are LiteLLM's own (litellm/proxy/schema.prisma)."""

    SPEND_LOGS = (
        'SELECT COALESCE(json_agg(json_build_object('
        "'id', request_id, 'spend', spend::text, 'api_key', api_key, 'status', status"
        ')), \'[]\') FROM "LiteLLM_SpendLogs"'
    )
    KEY_SPEND = (
        'SELECT COALESCE((SELECT spend::text FROM "LiteLLM_VerificationToken"'
        " WHERE token = :'token'), '0')"
    )

    def __init__(self, postgres, label):
        self.postgres = postgres
        self.name = f"litellm_audit_{label}_{os.getpid()}".replace("-", "_")
        self.created = False

    def create(self):
        self.postgres.run(self.postgres.admin_database, f'CREATE DATABASE "{self.name}"')
        self.created = True

    def url(self):
        """For LiteLLM's environment only. Prisma reads no PGPASSWORD, so a
        password the audit's URL leaves to PGPASSWORD goes into this one."""
        url = self.postgres.gateway_url(self.name)
        if self.postgres.url_has_password or not self.postgres.password:
            return url
        parts = urllib.parse.urlsplit(url)
        password = urllib.parse.quote(self.postgres.password, safe="")
        host = parts.netloc.rpartition("@")[2]
        # No user in the URL: the one libpq would use, which Prisma doesn't.
        user = parts.netloc.rpartition("@")[0] or urllib.parse.quote(
            os.environ.get("PGUSER") or getpass.getuser(), safe="")
        return urllib.parse.urlunsplit(parts._replace(netloc=f"{user}:{password}@{host}"))

    def written(self, tokens):
        """What LiteLLM's spend writer has written so far: the spend log
        count and each key's spend."""
        logs = self.postgres.run(self.name, 'SELECT count(*) FROM "LiteLLM_SpendLogs"')
        return logs, tuple(self.key_spend(token) for token in tokens)

    def spend_logs(self):
        return self.postgres.json(self.name, self.SPEND_LOGS)

    def key_spend(self, token):
        return self.postgres.run(self.name, self.KEY_SPEND, {"token": token})

    def drop(self):
        if self.created:
            self.postgres.run(
                self.postgres.admin_database, f'DROP DATABASE IF EXISTS "{self.name}" WITH (FORCE)'
            )
            self.created = False


class LiteLLMTarget(Target):
    """LiteLLM's proxy (`litellm` from a venv that installed
    litellm-requirements.txt) in front of the stub, in the mode its
    strategy names (MODES)."""

    def __init__(self, binary, database, stub_url, work, strategy, label,
                 flush_wait=FLUSH_WAIT_SECONDS, settled=SETTLED_SECONDS,
                 deadline=FLUSH_DEADLINE_SECONDS, environment=None):
        """`flush_wait`, `settled`, `deadline` and `environment` (added to
        LiteLLM's, which is otherwise only PATH, HOME, its database URL,
        master key and the local cost map switch) are for the harness's
        tests."""
        self.settled, self.deadline = settled, deadline
        self.binary, self.database, self.stub_url = binary, database, stub_url
        self.extra_environment = dict(environment or {})
        self.work, self.strategy, self.flush_wait = work, strategy, flush_wait
        self.mode, self.settings = MODES[strategy]
        self.log = work / f"gateway-{label}.log"
        self.master_key = "sk-" + secrets.token_hex(32)
        self.members = []
        self.process = None
        self.port = None

    def add_member(self, slug, daily_cap_usd):
        member = Member(slug, daily_cap_usd)
        self.members.append(member)
        return member

    def start(self):
        self.database.create()
        config = self.work / "litellm-config.json"
        config.write_text(json.dumps(litellm_config(self.stub_url, self.settings), indent=2),
                          encoding="utf-8")
        self.port = free_port()
        environment = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": os.environ.get("HOME", str(self.work)),
            "DATABASE_URL": self.database.url(),
            "LITELLM_MASTER_KEY": self.master_key,
            # The cost map shipped in the pinned package, not one fetched
            # from GitHub at start (litellm/litellm_core_utils/
            # get_model_cost_map.py); the audit's prices are in the config.
            "LITELLM_LOCAL_MODEL_COST_MAP": "True",
            **self.extra_environment,
        }
        command = [str(self.binary), "--config", str(config), "--host", "127.0.0.1",
                   "--port", str(self.port), "--num_workers", "1"]
        with open(self.log, "wb") as log:
            self.process = subprocess.Popen(
                command, env=environment, stdin=subprocess.DEVNULL,
                stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
            )
        if not self.healthy():
            raise AuditError(f"LiteLLM did not start; {self.log} ends:\n{log_tail(self.log)}")
        for member in self.members:
            self.add_key(member)

    def request(self, method, path, body=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        try:
            connection.request(method, path, body=None if body is None else json.dumps(body),
                               headers={"authorization": f"Bearer {self.master_key}",
                                        "content-type": "application/json"})
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def healthy(self):
        deadline = time.monotonic() + LITELLM_STARTUP_SECONDS
        while time.monotonic() < deadline and self.process.poll() is None:
            try:
                if self.request("GET", "/health/liveliness")[0] == 200:
                    return True
            except (OSError, http.client.HTTPException):
                pass
            time.sleep(POLL_SECONDS)
        return False

    def add_key(self, member):
        """The member's key, as a virtual key LiteLLM keeps under its hash,
        with the member's daily cap."""
        status, _ = self.request("POST", "/key/generate", {
            "key": member.key, "key_alias": member.slug,
            "max_budget": float(member.daily_cap_usd), "budget_duration": "1d",
        })
        if status != 200:
            raise AuditError(f"LiteLLM refused the key for {member.slug} ({status}); "
                             f"{self.log} ends:\n{log_tail(self.log)}")

    def client(self):
        return HttpClient("127.0.0.1", self.port, LITELLM_REFUSAL_STATUSES)

    def stop(self):
        """Waits until LiteLLM's spend writer has written everything (its
        shutdown doesn't flush spend), then SIGTERM to its process group.
        LiteLLM gone before then is a failed run, never a partial read."""
        if self.process is None:
            return
        if self.process.poll() is not None:
            status, self.process = self.process.returncode, None
            raise AuditError(f"LiteLLM exited early ({status}); {self.log} ends:\n"
                             f"{log_tail(self.log)}")
        self.wait_for_spend_writer()
        if self.process.poll() is not None:
            # Gone while the writer looked settled: what it wrote is partial.
            status, self.process = self.process.returncode, None
            raise AuditError(f"LiteLLM exited before it was stopped ({status}); "
                             f"{self.log} ends:\n{log_tail(self.log)}")
        self.signal_group(signal.SIGTERM)
        try:
            self.process.wait(timeout=SHUTDOWN_SECONDS)
        except subprocess.TimeoutExpired:
            self.kill()
        self.process = None

    def wait_for_spend_writer(self):
        tokens = [key_token(member.key) for member in self.members]
        time.sleep(self.flush_wait)
        start = time.monotonic()
        before = self.database.written(tokens)
        while True:
            time.sleep(self.settled)
            now = self.database.written(tokens)
            if now == before:
                return
            if time.monotonic() - start > self.deadline:
                raise AuditError(f"LiteLLM's spend was still being written after "
                                 f"{self.deadline} s; {self.log} ends:\n{log_tail(self.log)}")
            if self.process.poll() is not None:
                raise AuditError(f"LiteLLM exited while writing spend; {self.log} ends:\n"
                                 f"{log_tail(self.log)}")
            before = now

    def signal_group(self, signum):
        """LiteLLM runs in a session of its own (its Prisma engine is a
        child; Prisma's CLI runs in groups of their own, inside it)."""
        try:
            os.killpg(self.process.pid, signum)
        except ProcessLookupError:
            pass

    def kill(self):
        """SIGKILL to everything in LiteLLM's session, then reap it."""
        for pid in session_members(self.process.pid):
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        self.signal_group(signal.SIGKILL)
        self.process.wait()

    def recorded(self):
        return recorded_from_rows(self.database.spend_logs(), self.members)

    def member_spent(self, member):
        micros = usd_text_micros(self.database.key_spend(key_token(member.key)))
        if micros is None:
            raise AuditError(f"LiteLLM's spend for {member.slug} is unreadable")
        return micros

    def close(self):
        if self.process is not None:
            self.kill()
            self.process = None
        self.database.drop()


def session_members(session):
    """The processes in a session (Linux's /proc; none elsewhere)."""
    found = []
    for stat in Path("/proc").glob("[0-9]*/stat"):
        try:
            fields = stat.read_text().rpartition(")")[2].split()
        except OSError:
            continue
        if len(fields) > 3 and fields[3] == str(session):
            found.append(int(stat.parent.name))
    return found
