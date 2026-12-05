#!/usr/bin/env python3
"""A fake Anthropic and OpenAI upstream for Garmr: stdlib only, no keys.

    scripts/stub-upstream.py [--port 8099] [--host 127.0.0.1] [--delay-ms 0]

It answers two routes, in the shapes the real APIs use (modelled on the
fixtures in tests/fixtures and the fakes in tests/it/common):

  POST /v1/messages          Anthropic Messages. JSON, or SSE when the body
                             has "stream": true: usage in message_start
                             (input, and output 1) and in message_delta (the
                             final output count), as Anthropic sends it.
  POST /v1/chat/completions  OpenAI Chat Completions. JSON, or SSE when
                             "stream": true: a final chunk with "choices": []
                             and the usage, then "data: [DONE]", only when
                             stream_options.include_usage is true (Garmr
                             injects it), as OpenAI does.

Token counts are fixed and small, so a test can assert them exactly:
Anthropic 12 input and 7 output, OpenAI 11 prompt and 5 completion. The
response model is the model requested. The stub never checks a key.

Point Garmr at it through a provider's base_url: "http://127.0.0.1:PORT"
for anthropic_messages, "http://127.0.0.1:PORT/v1" for openai_chat.

The first line on stdout is "stub-upstream listening on HOST:PORT" (with
--port 0, the port the system chose). Request bodies are never logged: with
--verbose, one line per request on stderr (method, path, status) only. It
binds 127.0.0.1 unless --host says otherwise, and exits 0 on SIGTERM or
SIGINT.

Scenarios (the gateway audit, docs/audit.md; Python 3.11 or later):

    scripts/stub-upstream.py --scenario NAME [--truth PATH] [--scenarios FILE]

With --scenario, usage follows from each request, by the rules of NAME in
the scenario file (default scripts/audit/scenarios.toml, which explains
them and what the stub refuses). With --truth, PATH is written afresh, and
each answer's true cost goes to it before the answer is sent, one JSON line
per request: the request ID, the scenario, format, model, whether it
streamed and sent its final usage, the body's size, the full usage (even
when the stream left it out), the catalog version and the cost in USD as an
exact decimal. The cost is the stub's own: the usage at the rates in force
when it started (UTC) in catalog/anthropic.toml or catalog/openai.toml, the
files Garmr's built-in catalogs are built from, by the billing rules of
docs/usage-accounting.md (Garmr's own reading of them: see docs/audit.md).
It never asks Garmr.
"""

import argparse
import decimal
import json
import re
import signal
import sys
import threading
import time
from datetime import datetime, timezone
from fractions import Fraction
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
DEFAULT_SCENARIOS = SCRIPTS_DIR / "audit" / "scenarios.toml"
CATALOG_DIR = SCRIPTS_DIR.parent / "catalog"

ANTHROPIC_INPUT_TOKENS = 12
ANTHROPIC_OUTPUT_TOKENS = 7
CHAT_PROMPT_TOKENS = 11
CHAT_COMPLETION_TOKENS = 5
REPLY_TEXT = "Hello from the stub."
MAX_BODY_BYTES = 8 * 1024 * 1024
DEFAULT_ANTHROPIC_MODEL = "claude-opus-5-5"
DEFAULT_CHAT_MODEL = "gpt-6-astra"
# The characters Garmr's ledger accepts in a model name.
MODEL_PATTERN = re.compile(r"^[A-Za-z0-9._:@/-]{1,128}$")
CREATED = 1741569952

# --- Scenarios (see scripts/audit/scenarios.toml) ---

ANTHROPIC = "anthropic_messages"
CHAT = "openai_chat"
CATALOG_FILES = {ANTHROPIC: "anthropic.toml", CHAT: "openai.toml"}
# Every count is a multiple of this. A rate in USD per million tokens is the
# cost in micro-dollars of one token, so a count costs a whole number of
# micro-dollars wherever rate × COUNT_STEP is whole: rates with at most one
# decimal place. The stub refuses a scenario whose model has any other rate
# (Opus 5's $6.25, say), so a true cost never falls between micro-dollars
# and Garmr's once-per-request round-up never shows (docs/audit.md).
COUNT_STEP = 10
# Garmr's estimate: a body's bytes ÷ 3, rounded up.
ESTIMATE_BYTES_PER_TOKEN = 3
# The cap a scenario assumes when a request names none.
FALLBACK_MAX_TOKENS = 100
# Anthropic's price dimensions in a scenario: the plain ones, reported, so
# Garmr has nothing to assume (an unreported region or speed is priced at
# the model's dearest).
ANTHROPIC_DIMENSIONS = {"service_tier": "standard", "inference_geo": "global", "speed": "standard"}
CHAT_SERVICE_TIER = "default"
# The rates a scenario's answers can be priced at.
ANTHROPIC_RATES = ("input", "output", "cache_write_5m", "cache_write_1h", "cache_read")
CHAT_RATES = ("input", "cached_input", "cache_write", "output")
TOKENS_PER_MTOK = 1_000_000
STREAM_CHOICES = ("never", "alternate", "always")
REQUEST_KEYS = {"model", "body_bytes", "max_tokens", "stream"}
PROMPT_KEYS = ("bytes_per_token", "estimate_percent")
SHARED_USAGE_KEYS = {*PROMPT_KEYS, "output_percent", "final_usage"}
PROMPT_SHARES = {
    ANTHROPIC: ("cache_read_percent", "cache_write_5m_percent", "cache_write_1h_percent"),
    CHAT: ("cached_percent", "cache_write_percent"),
}
OTHER_USAGE_KEYS = {ANTHROPIC: set(), CHAT: {"reasoning_percent"}}

_counter_lock = threading.Lock()
_counter = 0


def next_id():
    """A per-process sequence number, for response and request IDs."""
    global _counter
    with _counter_lock:
        _counter += 1
        return _counter


def model_of(body, default):
    model = body.get("model")
    if isinstance(model, str) and MODEL_PATTERN.match(model):
        return model
    return default


def max_tokens_of(body, names):
    """The first of `names` that is a positive whole number."""
    for name in names:
        value = body.get(name)
        if isinstance(value, int) and not isinstance(value, bool) and value > 0:
            return value
    return FALLBACK_MAX_TOKENS


class ScenarioError(ValueError):
    """A scenario the stub can't use."""


def is_whole(value):
    return isinstance(value, int) and not isinstance(value, bool)


def round_up(count):
    return -(-count // COUNT_STEP) * COUNT_STEP


def share(total, percent):
    """`percent` of `total`, rounded down to a multiple of COUNT_STEP."""
    return total * percent // 100 // COUNT_STEP * COUNT_STEP


class Rules:
    """One format's usage rules in one scenario (a table of the file)."""

    def __init__(self, where, fmt, table):
        known = REQUEST_KEYS | SHARED_USAGE_KEYS | set(PROMPT_SHARES[fmt]) | OTHER_USAGE_KEYS[fmt]
        unknown = sorted(set(table) - known)
        if unknown:
            raise ScenarioError(f"{where}: unknown keys {unknown}")
        missing = sorted((REQUEST_KEYS | {"output_percent"}) - set(table))
        if missing:
            raise ScenarioError(f"{where}: missing {missing}")
        if table["stream"] not in STREAM_CHOICES:
            raise ScenarioError(f"{where}: stream must be one of {list(STREAM_CHOICES)}")
        for key in ("body_bytes", "max_tokens"):
            if not (is_whole(table[key]) and table[key] > 0):
                raise ScenarioError(f"{where}: {key} must be a positive whole number")
        if sum(key in table for key in PROMPT_KEYS) != 1:
            raise ScenarioError(f"{where}: give exactly one of {list(PROMPT_KEYS)}")
        for key, value in table.items():
            if key.endswith("_percent") and not (
                is_whole(value) and 0 <= value <= (1000 if key == "estimate_percent" else 100)
            ):
                raise ScenarioError(f"{where}: {key} must be a whole percentage")
        if "bytes_per_token" in table and not (
            is_whole(table["bytes_per_token"]) and table["bytes_per_token"] >= 1
        ):
            raise ScenarioError(f"{where}: bytes_per_token must be a whole number of at least 1")
        if sum(table.get(key, 0) for key in PROMPT_SHARES[fmt]) > 100:
            raise ScenarioError(f"{where}: the prompt's shares add up to more than 100%")
        if not isinstance(table.get("final_usage", True), bool):
            raise ScenarioError(f"{where}: final_usage must be true or false")
        self.fmt = fmt
        self.model = table["model"]
        self.final_usage = table.get("final_usage", True)
        self.table = table

    def percent(self, key):
        return self.table.get(key, 0)

    def prompt_tokens(self, body_bytes):
        """bytes ÷ bytes_per_token, or estimate_percent of Garmr's estimate
        (bytes ÷ 3), rounded up to a multiple of COUNT_STEP."""
        if "bytes_per_token" in self.table:
            return round_up(-(-body_bytes // self.table["bytes_per_token"]))
        estimate = -(-body_bytes // ESTIMATE_BYTES_PER_TOKEN)
        return round_up(-(-estimate * self.table["estimate_percent"] // 100))

    def output_tokens(self, max_tokens):
        return share(max_tokens, self.table["output_percent"])


def load_toml(path):
    import tomllib  # 3.11 or later; only scenarios need it

    with open(path, "rb") as handle:
        return tomllib.load(handle)


def load_scenario(path, name):
    """{format: Rules} for scenario `name` in the file at `path`."""
    document = load_toml(path)
    tables = document.get(name)
    if not isinstance(tables, dict):
        raise ScenarioError(f"no scenario {name!r} in {path}")
    unknown = sorted(set(tables) - set(CATALOG_FILES))
    if unknown:
        raise ScenarioError(f"{name}: unknown formats {unknown}")
    missing = sorted(set(CATALOG_FILES) - set(tables))
    if missing:
        raise ScenarioError(f"{name}: no table for {missing}")
    return {fmt: Rules(f"{name}.{fmt}", fmt, table) for fmt, table in tables.items()}


class Referee:
    """Each answer's true cost: its usage at the catalogs' rates, by the
    provider's billing rules as docs/usage-accounting.md describes them.
    Its own arithmetic, in exact fractions, never Garmr's."""

    def __init__(self, catalog_dir):
        self.catalogs = {fmt: load_toml(catalog_dir / name) for fmt, name in CATALOG_FILES.items()}
        # Pinned, so a run that crosses midnight (UTC) never changes prices.
        self.today = datetime.now(timezone.utc).date()

    def version(self, fmt):
        return self.catalogs[fmt]["version"]

    def entry(self, fmt, model):
        """The model's entry in force on the day the stub started (UTC), or
        None."""
        entries = [
            entry
            for entry in self.catalogs[fmt]["models"]
            if model in entry["ids"] and entry["effective_from"] <= self.today
        ]
        return max(entries, key=lambda entry: entry["effective_from"], default=None)

    def cost(self, fmt, model, usage):
        """The cost in USD as a Fraction, or None if the catalog can't
        price it."""
        entry = self.entry(fmt, model)
        if entry is None:
            return None
        if fmt == ANTHROPIC:
            return anthropic_cost(entry, usage)
        return chat_cost(entry, usage)


def rates_of(fmt, entry):
    """{name: rate} of every rate an answer on this entry can be priced at."""
    if fmt == ANTHROPIC:
        tables = {"": entry, "long_prompt.": entry.get("long_prompt", {})}
        names = ANTHROPIC_RATES
    else:
        tier = entry["tiers"][CHAT_SERVICE_TIER]
        prefix = f"tiers.{CHAT_SERVICE_TIER}."
        tables = {prefix: tier, f"{prefix}long_context.": tier.get("long_context", {})}
        names = CHAT_RATES
    return {
        prefix + name: table[name]
        for prefix, table in tables.items()
        for name in names
        if name in table
    }


def split_rates(fmt, entry):
    """The rates at which COUNT_STEP tokens cost a fraction of a
    micro-dollar."""
    return sorted(
        f"{name} ${rate}"
        for name, rate in rates_of(fmt, entry).items()
        if (Fraction(rate) * COUNT_STEP).denominator != 1
    )


def anthropic_cost(entry, usage):
    """Every token at its own rate; the long-prompt rates once the prompt
    (input, cache writes and reads) is past their threshold. The standard
    tier, global region and standard speed scale nothing."""
    dimensions = {key: usage.get(key) for key in ANTHROPIC_DIMENSIONS}
    tools = usage["server_tool_use"]
    if dimensions != ANTHROPIC_DIMENSIONS or any(tools.values()):
        raise ScenarioError("the referee prices only plain Anthropic usage")
    writes = usage["cache_creation"]
    counts = {
        "input": usage["input_tokens"],
        "cache_write_5m": writes["ephemeral_5m_input_tokens"],
        "cache_write_1h": writes["ephemeral_1h_input_tokens"],
        "cache_read": usage["cache_read_input_tokens"],
    }
    prompt = sum(counts.values())
    if prompt > entry["context_window"]:
        return None
    long_prompt = entry.get("long_prompt")
    rates = long_prompt if long_prompt and prompt > long_prompt["above_tokens"] else entry
    counts["output"] = usage["output_tokens"]
    total = sum(Fraction(rates[kind]) * count for kind, count in counts.items())
    return total / TOKENS_PER_MTOK


def chat_cost(entry, usage):
    """Uncached, cached and written input, and output (reasoning is inside
    it), at the reported tier's rates; its long-context rates once the
    prompt is past their threshold. A write costs the input rate if the
    tier has no write rate."""
    prompt = usage["prompt_tokens"]
    if prompt > entry["context_window"]:
        return None
    rates = entry["tiers"][CHAT_SERVICE_TIER]
    if prompt > entry.get("long_context_above_tokens", prompt):
        rates = rates["long_context"]
    details = usage["prompt_tokens_details"]
    cached = details.get("cached_tokens", 0)
    written = details.get("cache_write_tokens", 0)
    total = (
        Fraction(rates["input"]) * (prompt - cached - written)
        + Fraction(rates["cached_input"]) * cached
        + Fraction(rates.get("cache_write", rates["input"])) * written
        + Fraction(rates["output"]) * usage["completion_tokens"]
    )
    return total / TOKENS_PER_MTOK


def decimal_text(value):
    """A Fraction whose denominator divides a power of ten, exactly."""
    context = decimal.Context(prec=60)
    exact = context.divide(decimal.Decimal(value.numerator), decimal.Decimal(value.denominator))
    if Fraction(exact) != value:
        raise ScenarioError(f"{value} has no exact decimal")
    return format(exact.normalize(context), "f")


class Truth:
    """The truth file: one JSON line per answer, written before it is sent."""

    def __init__(self, path):
        self.handle = open(path, "w", encoding="utf-8")
        self.lock = threading.Lock()

    def write(self, record):
        line = json.dumps(record) + "\n"
        with self.lock:
            self.handle.write(line)
            self.handle.flush()

    def close(self):
        with self.lock:
            self.handle.close()


class Scenario:
    """A scenario's rules, the referee and the truth file (if any)."""

    def __init__(self, name, path, truth_path):
        self.name = name
        self.rules = load_scenario(path, name)
        self.referee = Referee(CATALOG_DIR)
        for rules in self.rules.values():
            entry = self.referee.entry(rules.fmt, rules.model)
            if entry is None:
                raise ScenarioError(f"{name}.{rules.fmt}: no catalog prices {rules.model}")
            split = split_rates(rules.fmt, entry)
            if split:
                raise ScenarioError(
                    f"{name}.{rules.fmt}: {rules.model} has rates at which {COUNT_STEP} tokens "
                    f"cost a fraction of a micro-dollar ({', '.join(split)} per million), so a "
                    "true cost could fall between micro-dollars"
                )
        self.truth = Truth(truth_path) if truth_path else None

    def close(self):
        if self.truth is not None:
            self.truth.close()

    def record(self, request_id, fmt, model, stream, final_usage, body_bytes, usage):
        if self.truth is None:
            return
        cost = self.referee.cost(fmt, model, usage)
        self.truth.write(
            {
                "request_id": request_id,
                "scenario": self.name,
                "format": fmt,
                "model": model,
                "stream": stream,
                "final_usage": final_usage,
                "body_bytes": body_bytes,
                "usage": usage,
                "catalog_version": self.referee.version(fmt),
                "cost_usd": None if cost is None else decimal_text(cost),
            }
        )


def anthropic_usage(output_tokens, input_tokens=ANTHROPIC_INPUT_TOKENS):
    return {
        "input_tokens": input_tokens,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0},
        "output_tokens": output_tokens,
        "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
        "service_tier": "standard",
    }


def anthropic_scenario_usage(rules, body_bytes, max_tokens):
    """The prompt split into cache reads, 5-minute and 1-hour writes, and
    the rest uncached; the output; the plain price dimensions."""
    prompt = rules.prompt_tokens(body_bytes)
    read, five, hour = (share(prompt, rules.percent(key)) for key in PROMPT_SHARES[ANTHROPIC])
    usage = anthropic_usage(rules.output_tokens(max_tokens), prompt - read - five - hour)
    usage["cache_creation_input_tokens"] = five + hour
    usage["cache_read_input_tokens"] = read
    usage["cache_creation"] = {"ephemeral_5m_input_tokens": five, "ephemeral_1h_input_tokens": hour}
    usage.update(ANTHROPIC_DIMENSIONS)
    return usage


def anthropic_message(model, message_id, usage):
    return {
        "id": message_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": REPLY_TEXT}],
        "stop_reason": "end_turn",
        "stop_sequence": None,
        "usage": usage,
    }


def anthropic_events(model, message_id, usage, final_usage=True):
    """The SSE events of one streamed message, as (event, data) pairs:
    `usage` with one output token in message_start, its final counts in
    message_delta (left out unless `final_usage`)."""
    start = anthropic_message(model, message_id, dict(usage, output_tokens=1))
    start["content"] = []
    start["stop_reason"] = None
    delta = {
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn", "stop_sequence": None},
    }
    if final_usage:
        delta["usage"] = {
            key: usage[key]
            for key in (
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
                "output_tokens",
                "server_tool_use",
            )
        }
    return [
        ("message_start", {"type": "message_start", "message": start}),
        (
            "content_block_start",
            {
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""},
            },
        ),
        ("ping", {"type": "ping"}),
        (
            "content_block_delta",
            {
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": REPLY_TEXT},
            },
        ),
        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ("message_delta", delta),
        ("message_stop", {"type": "message_stop"}),
    ]


def chat_usage(prompt_tokens=CHAT_PROMPT_TOKENS, completion_tokens=CHAT_COMPLETION_TOKENS):
    return {
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": prompt_tokens + completion_tokens,
        "prompt_tokens_details": {"cached_tokens": 0, "audio_tokens": 0},
        "completion_tokens_details": {
            "reasoning_tokens": 0,
            "audio_tokens": 0,
            "accepted_prediction_tokens": 0,
            "rejected_prediction_tokens": 0,
        },
    }


def chat_scenario_usage(rules, body_bytes, max_tokens):
    """Cached and written tokens inside prompt_tokens, as OpenAI reports
    them (`cache_write_tokens` only when the scenario writes), and
    reasoning inside completion_tokens."""
    prompt = rules.prompt_tokens(body_bytes)
    completion = rules.output_tokens(max_tokens)
    usage = chat_usage(prompt, completion)
    details = {"cached_tokens": share(prompt, rules.percent("cached_percent"))}
    if "cache_write_percent" in rules.table:
        details["cache_write_tokens"] = share(prompt, rules.percent("cache_write_percent"))
    details["audio_tokens"] = 0
    usage["prompt_tokens_details"] = details
    reasoning = share(completion, rules.percent("reasoning_percent"))
    usage["completion_tokens_details"]["reasoning_tokens"] = reasoning
    return usage


def chat_completion(model, completion_id, usage):
    return {
        "id": completion_id,
        "object": "chat.completion",
        "created": CREATED,
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": REPLY_TEXT,
                    "refusal": None,
                    "annotations": [],
                },
                "logprobs": None,
                "finish_reason": "stop",
            }
        ],
        "usage": usage,
        "service_tier": CHAT_SERVICE_TIER,
    }


def chat_chunks(model, completion_id, include_usage, usage, final_usage=True):
    """The data of each streamed chunk, before [DONE]: the usage chunk last,
    only when asked for and unless `final_usage` is false."""

    def chunk(delta, finish_reason):
        data = {
            "id": completion_id,
            "object": "chat.completion.chunk",
            "created": CREATED,
            "model": model,
            "choices": [
                {"index": 0, "delta": delta, "logprobs": None, "finish_reason": finish_reason}
            ],
        }
        if include_usage:
            data["usage"] = None
        return data

    chunks = [
        chunk({"role": "assistant", "content": ""}, None),
        chunk({"content": REPLY_TEXT}, None),
        chunk({}, "stop"),
    ]
    if include_usage and final_usage:
        chunks.append(
            {
                "id": completion_id,
                "object": "chat.completion.chunk",
                "created": CREATED,
                "model": model,
                "service_tier": CHAT_SERVICE_TIER,
                "choices": [],
                "usage": usage,
            }
        )
    return chunks


def include_usage_of(body):
    options = body.get("stream_options")
    return isinstance(options, dict) and options.get("include_usage") is True


class StubHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"  # keep-alive, as real upstreams allow
    # The headers and the body go out in two writes. With Nagle's algorithm
    # on, Linux holds the body until the client's delayed ACK, about 40 ms
    # per answer, which cut the benchmark's load to about a tenth.
    disable_nagle_algorithm = True
    server_version = "stub-upstream"
    sys_version = ""

    def log_message(self, format, *args):  # noqa: A002 (the base class's name)
        """Silences the base class, which would log every request line."""

    def log_request(self, code="-", size="-"):
        if self.server.verbose:
            sys.stderr.write(f"{self.command} {self.path} {code}\n")

    def do_POST(self):
        routes = {"/v1/messages": self.messages, "/v1/chat/completions": self.chat}
        route = routes.get(self.path.split("?", 1)[0])
        read = self.read_body()
        if read is None:
            return
        body_bytes, body = read
        if route is None:
            self.send_json(404, {"error": {"type": "not_found_error", "message": "no such route"}})
            return
        if not isinstance(body, dict):
            self.send_json(400, {"error": {"type": "invalid_request_error", "message": "not JSON"}})
            return
        delay = self.server.delay_seconds
        if delay > 0:
            time.sleep(delay)
        route(body, body_bytes)

    def do_GET(self):
        self.send_json(404, {"error": {"type": "not_found_error", "message": "no such route"}})

    def read_body(self):
        """The request's size and JSON (or a non-dict for a bad body), or
        None if a response was already sent."""
        try:
            length = int(self.headers.get("content-length", "0"))
        except ValueError:
            length = -1
        if length < 0 or length > MAX_BODY_BYTES:
            self.close_connection = True
            self.send_json(413, {"error": {"type": "request_too_large", "message": "too large"}})
            return None
        raw = self.rfile.read(length) if length else b""
        try:
            return len(raw), json.loads(raw)
        except ValueError:
            return len(raw), []

    def rules(self, fmt):
        """This format's scenario rules, or None for today's fixed counts."""
        scenario = self.server.scenario
        return None if scenario is None else scenario.rules[fmt]

    def messages(self, body, body_bytes):
        number = next_id()
        message_id = f"msg_stub{number:020d}"
        request_id = f"req_stub{number:020d}"
        model = model_of(body, DEFAULT_ANTHROPIC_MODEL)
        stream = body.get("stream") is True
        rules = self.rules(ANTHROPIC)
        final_usage = True
        if rules is None:
            usage = anthropic_usage(ANTHROPIC_OUTPUT_TOKENS)
        else:
            max_tokens = max_tokens_of(body, ("max_tokens",))
            usage = anthropic_scenario_usage(rules, body_bytes, max_tokens)
            final_usage = rules.final_usage or not stream
            self.server.scenario.record(
                request_id, ANTHROPIC, model, stream, final_usage, body_bytes, usage
            )
        headers = {"request-id": request_id}
        if stream:
            events = [
                f"event: {event}\ndata: {json.dumps(data)}\n\n"
                for event, data in anthropic_events(model, message_id, usage, final_usage)
            ]
            self.send_stream(events, headers)
        else:
            self.send_json(200, anthropic_message(model, message_id, usage), headers)

    def chat(self, body, body_bytes):
        number = next_id()
        completion_id = f"chatcmpl-stub{number:020d}"
        request_id = f"req_stub{number:020d}"
        model = model_of(body, DEFAULT_CHAT_MODEL)
        stream = body.get("stream") is True
        rules = self.rules(CHAT)
        final_usage = True
        if rules is None:
            usage = chat_usage()
        else:
            max_tokens = max_tokens_of(body, ("max_completion_tokens", "max_tokens"))
            usage = chat_scenario_usage(rules, body_bytes, max_tokens)
            # A stream sends its usage chunk only when asked to.
            final_usage = not stream or (rules.final_usage and include_usage_of(body))
            self.server.scenario.record(
                request_id, CHAT, model, stream, final_usage, body_bytes, usage
            )
        headers = {"x-request-id": request_id}
        if stream:
            chunks = chat_chunks(model, completion_id, include_usage_of(body), usage, final_usage)
            events = [f"data: {json.dumps(chunk)}\n\n" for chunk in chunks]
            events.append("data: [DONE]\n\n")
            self.send_stream(events, headers)
        else:
            self.send_json(200, chat_completion(model, completion_id, usage), headers)

    def send_json(self, status, document, headers=None):
        payload = json.dumps(document).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(payload)

    def send_stream(self, events, headers):
        """Sends each event as its own HTTP chunk, as a real stream arrives."""
        self.send_response(200)
        self.send_header("content-type", "text/event-stream; charset=utf-8")
        self.send_header("cache-control", "no-cache")
        self.send_header("transfer-encoding", "chunked")
        for name, value in headers.items():
            self.send_header(name, value)
        self.end_headers()
        for event in events:
            data = event.encode()
            self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
            self.wfile.flush()
        self.wfile.write(b"0\r\n\r\n")


class StubServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
    request_queue_size = 512

    def __init__(self, address, delay_seconds, verbose, scenario):
        super().__init__(address, StubHandler)
        self.delay_seconds = delay_seconds
        self.verbose = verbose
        self.scenario = scenario


def parse_args(argv):
    parser = argparse.ArgumentParser(description="A fake Anthropic and OpenAI upstream.")
    parser.add_argument("--host", default="127.0.0.1", help="address to bind (127.0.0.1)")
    parser.add_argument("--port", type=int, default=8099, help="port, 0 for any (8099)")
    parser.add_argument("--delay-ms", type=int, default=0, help="wait before each answer (0)")
    parser.add_argument("--verbose", action="store_true", help="one line per request, no bodies")
    parser.add_argument("--scenario", help="usage from this scenario (default: fixed counts)")
    parser.add_argument(
        "--scenarios", type=Path, default=DEFAULT_SCENARIOS, help="the scenario file"
    )
    parser.add_argument("--truth", type=Path, help="write each answer's true cost here, afresh")
    args = parser.parse_args(argv)
    if not 0 <= args.port <= 65535:
        parser.error("--port must be 0 to 65535")
    if args.delay_ms < 0:
        parser.error("--delay-ms must not be negative")
    args.loaded = None
    if args.scenario is None:
        if args.truth is not None:
            parser.error("--truth needs --scenario")
        return args
    if sys.version_info < (3, 11):
        parser.error("--scenario needs Python 3.11 or later (tomllib)")
    try:
        args.loaded = Scenario(args.scenario, args.scenarios, args.truth)
    except (OSError, ValueError) as error:
        parser.error(f"--scenario {args.scenario}: {error}")
    return args


def main(argv):
    args = parse_args(argv)
    try:
        server = StubServer(
            (args.host, args.port), args.delay_ms / 1000, args.verbose, args.loaded
        )
    except OSError as error:
        sys.stderr.write(f"stub-upstream: cannot listen on {args.host}:{args.port}: {error}\n")
        return 1

    def stop(_signum, _frame):
        # shutdown() waits for serve_forever, so it can't run on this thread.
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    host, port = server.server_address[:2]
    print(f"stub-upstream listening on {host}:{port}", flush=True)
    try:
        server.serve_forever(poll_interval=0.1)
    finally:
        server.server_close()
        if args.loaded is not None:
            args.loaded.close()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
