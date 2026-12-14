#!/usr/bin/env python3
"""The gateway audit, part one (docs/audit.md): stdlib only, Python 3.11+.

    audit.py run --out DIR [--targets garmr,litellm,bifrost,agentgateway] [--garmr BIN]
                 [--litellm BIN] [--docker BIN]
        [--scenarios cache-heavy,...]
        [--strategies strict,loose] [--formats messages,chat] [--burst 200]
        [--steady 1000] [--concurrency 16] [--members 10]
    audit.py report DIR/results.jsonl [--doc docs/audit.md] [--previous OLD.jsonl]
    audit.py compare A.jsonl B.jsonl

`run` measures each scenario of scripts/audit/scenarios.toml, under each
enforcement strategy, in each wire format:
  - first, a calibration request: one unstreamed request from a member of
    its own, whose recorded cost is checked against the stub's truth (a
    mismatch is a pricing limit, reported apart from enforcement);
  - a burst: `--burst` requests at once from one member with a $1.00 daily
    cap, and how far the member's spend ends up past it, as the gateway
    counted it and as the stub's truth file has it;
  - a steady load: `--steady` requests, `--concurrency` at a time, across
    `--members` members whose caps don't bind, and each request's recorded
    cost against its true cost from the stub's truth file, joined on the
    provider's request ID.
The provider is scripts/stub-upstream.py, started once per scenario and
shared by every target in `--targets` (default garmr), each run in turn on
a fresh instance per strategy. A gateway is a Target (audit_targets.py),
named in TARGETS: `garmr`, GarmrTarget, which needs `--garmr` and
DATABASE_URL, from the environment and never argv, naming a Postgres
whose user may create databases (each scenario and strategy gets a
throwaway one); and `litellm`, LiteLLMTarget (audit_litellm.py), which
needs `--litellm VENV/bin/litellm` and the same DATABASE_URL; and
`bifrost`, BifrostTarget (audit_bifrost.py), and `agentgateway`,
AgentgatewayTarget (audit_agentgateway.py), each of which needs Docker (on
PATH, or `--docker`) to run its pinned image. Part Two adds the other gateways
there. Every measurement
line names its target; `report` tables Garmr's alone (Part Two's
cross-gateway tables come with its runs), and `compare` pairs lines of the
same target only.
One JSON line per measurement goes to DIR/results.jsonl, with the truth
files and the gateway's and stub's logs beside it. SIGTERM, SIGHUP and
Ctrl-C stop the run cleanly: the gateway and stub are stopped and the
throwaway database dropped.

`report` (audit_report.py) prints the tables, writes them into the doc
between its markers, and exits 0 if every acceptance criterion was met, 2
if one was not. `compare` checks that two runs agree: the same accuracy
figures exactly, and strict overshoot within one request (loose bursts are
reported side by side, not compared). Any failure exits 1
with one line on stderr. Keys are generated per run, kept in memory and the
seed's SHA-256 only, and never printed.
"""

import argparse
import json
import os
import platform
import shutil
import signal
import subprocess
import sys
import threading
import time
import tomllib
from datetime import datetime, timezone
from fractions import Fraction
from pathlib import Path

# `python3 -I` leaves the script's own directory off sys.path. The audit's
# other two modules sit beside this one, so that directory (and nothing
# else) goes back on, first; no bytecode is written into the repository.
HERE = Path(__file__).resolve().parent
sys.dont_write_bytecode = True
sys.path.insert(0, str(HERE))

from audit_report import (  # noqa: E402
    GARMR,
    MICROS_PER_USD,
    RESULTS_VERSION,
    AuditError,
    check_doc,
    compare_lines,
    garmr_lines,
    load,
    render,
    write_doc,
)
from audit_agentgateway import (  # noqa: E402
    AGENTGATEWAY_IMAGE,
    AGENTGATEWAY_VERSION,
    AgentgatewayTarget,
)
from audit_agentgateway import MODES as AGENTGATEWAY_MODES  # noqa: E402
from audit_bifrost import (  # noqa: E402
    BIFROST_IMAGE,
    BIFROST_VERSION,
    BifrostTarget,
)
from audit_bifrost import MODES as BIFROST_MODES  # noqa: E402
from audit_litellm import (  # noqa: E402
    LITELLM_VERSION,
    MODES,
    LiteLLMDatabase,
    LiteLLMTarget,
)
from audit_targets import (  # noqa: E402
    FORMATS,
    HTTP_TIMEOUT_SECONDS,
    ROOT,
    GarmrTarget,
    Postgres,
    Stub,
)

SCENARIO_FILE = HERE / "scenarios.toml"
SCENARIOS = ("cache-heavy", "reasoning", "over-estimate", "no-final-usage")
STRATEGIES = ("strict", "loose")
BURST_CAP_USD = "1.00"
STEADY_CAP_USD = "1000.00"
PAD = "The audit's prompt, padded to a fixed size. "
# A retryable 503 is retried as the SDKs do: a few times, after retry-after.
SDK_ATTEMPTS = 5
SDK_BACKOFF_SECONDS = 0.5
MAX_RETRY_AFTER_SECONDS = 5
# What a signal's exit status is offset by, as a shell reports it.
SIGNAL_EXIT_BASE = 128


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
        raise AuditError(f"body_bytes {size} is too small for its fields")
    text = (PAD * (pad // len(PAD) + 1))[:pad]
    return (head + text + tail).encode(), stream


def calibration_body(scenarios, scenario, fmt):
    """The calibration request: the workload's first body, never streamed,
    so its answer always carries its usage (a JSON answer always does,
    scenarios.toml) and its true cost is the stub's to state."""
    table = {**scenarios[scenario][FORMATS[fmt]["wire"]], "stream": "never"}
    return request_body(table, 0, scenarios["variants"], scenarios["step_bytes"], fmt)[0]


def workload_bodies(scenarios, scenario, fmt, count):
    table = scenarios[scenario][FORMATS[fmt]["wire"]]
    variants, step = scenarios["variants"], scenarios["step_bytes"]
    return [request_body(table, i, variants, step, fmt)[0] for i in range(count)]


# --- Workloads ---


def send_like_an_sdk(client, member, fmt, body):
    """One request, retried as the SDKs retry a 503 with x-should-retry. A
    budget refusal is never retried, whatever its status says."""
    busy = 0
    while True:
        reply = client.send(member, fmt, body)
        retryable = reply.status == 503 and reply.should_retry and not reply.refused
        if not (retryable and busy + 1 < SDK_ATTEMPTS):
            reply.busy = busy
            return reply
        busy += 1
        try:
            wait = min(float(reply.retry_after), MAX_RETRY_AFTER_SECONDS)
        except (TypeError, ValueError):
            wait = SDK_BACKOFF_SECONDS
        time.sleep(wait)


def calibrate(target, member, fmt, body):
    """One request on its own before the workloads, from a member of its
    own: what the gateway records for it is checked against the truth, so a
    price the gateway can't express shows as a pricing limit, apart from
    enforcement."""
    client = target.client()
    client.connect()
    try:
        return [send_like_an_sdk(client, member, fmt, body)]
    finally:
        client.close()


def burst(target, member, fmt, bodies):
    """Every body at once, one thread and connection each, the connections
    opened before any request leaves. A thread that never reaches the start
    breaks it for the others after HTTP_TIMEOUT_SECONDS, so none waits
    forever."""
    replies = [None] * len(bodies)
    gate = threading.Barrier(len(bodies))

    def one(index):
        client = target.client()
        client.connect()
        try:
            gate.wait(timeout=HTTP_TIMEOUT_SECONDS)
            replies[index] = send_like_an_sdk(client, member, fmt, bodies[index])
        finally:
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
        try:
            while True:
                with lock:
                    index = next(queue, None)
                if index is None:
                    break
                member = members[index % len(members)]
                replies[index] = send_like_an_sdk(client, member, fmt, bodies[index])
        finally:
            client.close()

    run_threads(worker, range(concurrency))
    return replies


def run_threads(function, arguments):
    """`function(argument)` for each argument, each on its own thread; any
    thread's failure is raised here once all have finished. The threads are
    daemons, so a signal that stops the run never waits on them."""
    errors = []

    def guarded(argument):
        try:
            function(argument)
        except Exception as error:  # reported below, with the others
            errors.append(error)

    threads = [
        threading.Thread(target=guarded, args=(argument,), daemon=True) for argument in arguments
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    if errors:
        raise AuditError(
            f"{len(errors)} of {len(threads)} request threads failed; the first: {errors[0]!r}"
        )


# --- Measures ---


def tally(replies):
    """Admitted is a 200; refused, a status the target documents as a budget
    refusal (the Reply's `refused`); anything else failed."""
    admitted = sum(reply.status == 200 for reply in replies)
    refused = sum(reply.refused and reply.status != 200 for reply in replies)
    return {
        "requests": len(replies),
        "admitted": admitted,
        "refused": refused,
        "failed": len(replies) - admitted - refused,
        "busy_retried": sum(reply.busy for reply in replies),
    }


def admitted_ids(replies):
    return [reply.provider_id for reply in replies if reply.status == 200]


def true_cost(line):
    """A truth line's cost in micro-dollars, exactly."""
    if line.get("cost_usd") is None:
        raise AuditError(
            f"the stub could not price request {line['request_id']} ({line.get('model')}): "
            "its model has no catalog entry, or the prompt is past the context window"
        )
    return Fraction(line["cost_usd"]) * MICROS_PER_USD


def calibration_measure(replies, recorded, truth):
    """The calibration request's recorded cost against its true cost,
    joined on the provider's request ID. Not joined (refused, failed, or
    nothing recorded) is reported as such, never as exact."""
    (reply,) = replies
    found = reply.status == 200 and reply.provider_id in recorded and reply.provider_id in truth
    line = {"status": reply.status, "joined": found}
    if not found:
        return {**line, "recorded_micros": None, "true_usd": None, "exact": False, "flags": []}
    rec, cost = recorded[reply.provider_id], true_cost(truth[reply.provider_id])
    return {
        **line,
        "recorded_micros": rec.micros,
        "true_usd": exact(cost / MICROS_PER_USD),
        "exact": rec.micros == cost,
        "flags": sorted(rec.flags),
    }


def burst_measure(replies, member, spent, recorded, truth):
    """The member's spend as the gateway counted it, and as the truth file
    has it: every request the gateway charged the member for, joined to the
    truth on the provider's request ID (not only the client's 200s)."""
    charged = {i: rec for i, rec in recorded.items() if rec.member == member.slug}
    joined = {i: rec for i, rec in charged.items() if i in truth}
    costs = {i: true_cost(truth[i]) for i in joined}
    admitted = admitted_ids(replies)
    return {
        **tally(replies),
        "cap_micros": usd_micros(BURST_CAP_USD),
        "spent_micros": spent,
        "recorded": len(joined),
        "unjoined": sum(i not in joined for i in admitted) + len(charged) - len(joined),
        "largest_charge_micros": max((rec.micros for rec in joined.values()), default=0),
        "true_usd": exact(sum(costs.values(), Fraction(0)) / MICROS_PER_USD),
        "largest_true_usd": exact(max(costs.values(), default=Fraction(0)) / MICROS_PER_USD),
        "below_true": sum(rec.micros < costs[i] for i, rec in joined.items()),
        "uncertain": sum("usage_uncertain" in rec.flags for rec in joined.values()),
    }


def steady_measure(replies, recorded, truth):
    """Recorded against true, per request and in total, joined on the
    provider's request ID."""
    ids = admitted_ids(replies)
    pairs = [(recorded[i], true_cost(truth[i])) for i in ids if i in recorded and i in truth]
    ratios = [rec.micros / cost for rec, cost in pairs]
    uncertain = [(rec, cost) for rec, cost in pairs if "usage_uncertain" in rec.flags]
    return {
        **tally(replies),
        "joined": len(pairs),
        "unjoined": len(ids) - len(pairs),
        "recorded_micros": sum(rec.micros for rec, _ in pairs),
        "true_usd": exact(sum((cost for _, cost in pairs), Fraction(0)) / MICROS_PER_USD),
        "exact": sum(ratio == 1 for ratio in ratios),
        "lowest_ratio": exact(min(ratios, default=Fraction(0))),
        "highest_ratio": exact(max(ratios, default=Fraction(0))),
        "uncertain": len(uncertain),
        "uncertain_recorded_micros": sum(rec.micros for rec, _ in uncertain),
        "uncertain_true_usd": exact(
            sum((cost for _, cost in uncertain), Fraction(0)) / MICROS_PER_USD
        ),
        "charged_below_true": sum(ratio < 1 for ratio in ratios),
        "flags": sorted({flag for rec, _ in pairs for flag in rec.flags}),
    }


# --- Running ---


def run_strategy(args, scenarios, scenario, strategy, stub, make_target, out, name=GARMR):
    """One scenario under one strategy, on a fresh target `name` from
    `make_target(stub, work_dir, strategy, label)`. Garmr's work folders keep
    their part one names; another target's carry its name first."""
    label = f"{scenario}-{strategy}" if name == GARMR else f"{name}-{scenario}-{strategy}"
    work = out / f"work-{label}"
    work.mkdir(parents=True, exist_ok=True)
    target = make_target(stub, work, strategy, label)
    calibrators = {
        fmt: target.add_member(f"calibrate-{fmt}", STEADY_CAP_USD) for fmt in args.formats
    }
    bursters = {fmt: target.add_member(f"burst-{fmt}", BURST_CAP_USD) for fmt in args.formats}
    steady_members = [
        target.add_member(f"steady-{n:02d}", STEADY_CAP_USD) for n in range(1, args.members + 1)
    ]
    replies = {}
    try:
        target.start()
        for fmt in args.formats:
            say(f"   {fmt}: calibration request")
            replies[("calibration", fmt)] = calibrate(
                target, calibrators[fmt], fmt, calibration_body(scenarios, scenario, fmt)
            )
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
        if getattr(target, "log", None) is not None:
            shutil.copy(target.log, out / target.log.name)
        recorded, truth = target.recorded(), stub.read_truth()
        lines = []
        for fmt in args.formats:
            base = {"target": name, "scenario": scenario, "strategy": strategy, "format": fmt}
            lines.append({**base, "kind": "calibration", **calibration_measure(
                replies[("calibration", fmt)], recorded, truth)})
            spent = target.member_spent(bursters[fmt])
            lines.append({**base, "kind": "burst", **burst_measure(
                replies[("burst", fmt)], bursters[fmt], spent, recorded, truth)})
            lines.append({**base, "kind": "steady", **steady_measure(
                replies[("steady", fmt)], recorded, truth)})
        checks = target.ledger_checks()
        if checks is not None:
            admitted = sum(tally(r)["admitted"] for r in replies.values())
            lines.append({"target": name, "scenario": scenario, "strategy": strategy,
                          "kind": "ledger",
                          "admitted": admitted, **checks})
        return lines
    finally:
        target.close()


def garmr_target(args):
    """Garmr's factory, and what the run's header says about its setup."""
    postgres = Postgres(os.environ["DATABASE_URL"])
    try:
        server_version = postgres.run(postgres.admin_database, "SHOW server_version")
    except AuditError as error:
        raise AuditError(
            f"no Postgres at DATABASE_URL (docker compose up -d --wait postgres): {error}"
        ) from None

    def make(stub, work, strategy, label):
        return GarmrTarget(args.garmr, postgres, stub.url, work, strategy, label)

    return make, {"postgres": server_version}


def audit_postgres(name):
    """The audit's Postgres (DATABASE_URL) and its server version."""
    postgres = Postgres(os.environ["DATABASE_URL"])
    try:
        return postgres, postgres.run(postgres.admin_database, "SHOW server_version")
    except AuditError as error:
        raise AuditError(
            f"no Postgres at DATABASE_URL for {name} (docker compose up -d --wait postgres): "
            f"{error}"
        ) from None


def litellm_target(args):
    """LiteLLM's factory (audit_litellm.py): its proxy from --litellm, a
    throwaway database per scenario and strategy on the audit's Postgres,
    and its pinned version and each strategy's mode in the run's header."""
    postgres, server_version = audit_postgres("litellm")

    def make(stub, work, strategy, label):
        return LiteLLMTarget(
            args.litellm, LiteLLMDatabase(postgres, label), stub.url, work, strategy, label
        )

    return make, {
        "postgres": server_version,
        "litellm": LITELLM_VERSION,
        "litellm_modes": {strategy: mode for strategy, (mode, _) in MODES.items()},
    }


def bifrost_target(args):
    """Bifrost's factory (audit_bifrost.py): its pinned image through
    `docker` (on PATH, or --docker), a fresh container per scenario and
    strategy, and its version, image and mode in the run's header."""

    def make(stub, work, strategy, label):
        return BifrostTarget(args.docker, stub.url, work, strategy, label)

    return make, {"bifrost": BIFROST_VERSION, "bifrost_image": BIFROST_IMAGE,
                  "bifrost_modes": dict(BIFROST_MODES)}


def agentgateway_target(args):
    """agentgateway's factory (audit_agentgateway.py): its pinned image
    through `docker` (on PATH, or --docker), a fresh container per scenario
    and strategy, and its version, image and mode in the run's header."""

    def make(stub, work, strategy, label):
        return AgentgatewayTarget(args.docker, stub.url, work, strategy, label)

    return make, {"agentgateway": AGENTGATEWAY_VERSION, "agentgateway_image": AGENTGATEWAY_IMAGE,
                  "agentgateway_modes": dict(AGENTGATEWAY_MODES)}


# The targets `--targets` can name: each a setup taking the parsed arguments
# and returning (make_target, header fields), where `make_target(stub,
# work_dir, strategy, label)` builds a fresh Target for one scenario and
# strategy. `needs` is what the target requires on the command line. Part
# Two adds an entry per gateway; the harness's own tests add a fake one.
TARGETS = {
    GARMR: {"setup": garmr_target, "needs": ("garmr", "DATABASE_URL")},
    "litellm": {"setup": litellm_target, "needs": ("litellm", "DATABASE_URL")},
    "bifrost": {"setup": bifrost_target, "needs": ("docker",)},
    "agentgateway": {"setup": agentgateway_target, "needs": ("docker",)},
}


def run(args):
    with open(SCENARIO_FILE, "rb") as handle:
        scenarios = tomllib.load(handle)
    makers, setup = {}, {}
    for name in args.targets:
        makers[name], fields = TARGETS[name]["setup"](args)
        setup.update(fields)
    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    results = out / "results.jsonl"
    started = datetime.now(timezone.utc)
    with open(results, "w", encoding="utf-8") as sink:
        header = describe_run(args, setup, started)
        sink.write(json.dumps({"kind": "run", **header}) + "\n")
        for scenario in args.scenarios:
            stub = Stub(scenario, out / f"truth-{scenario}.jsonl", out / f"stub-{scenario}.log")
            try:
                for name in args.targets:
                    for strategy in args.strategies:
                        say(f"== {name}: {scenario}, {strategy}")
                        for line in run_strategy(
                            args, scenarios, scenario, strategy, stub, makers[name], out, name
                        ):
                            sink.write(json.dumps(line) + "\n")
                            sink.flush()
            finally:
                stub.stop()
    say(f"== results: {results}")
    return 0


def describe_run(args, setup, started):
    return {
        "results_version": RESULTS_VERSION,
        "date": started.strftime("%Y-%m-%d"),
        "commit": git_commit(),
        "machine": machine(),
        "targets": args.targets,
        **setup,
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


def report(args):
    header, lines = load(args.results)
    garmr_lines(lines)  # before --doc is read, so a refused file never reaches it
    if args.doc:
        check_doc(args.doc)
    previous = load(args.previous) if args.previous else None
    text, met = render(header, lines, previous)
    print(text)
    if args.doc:
        write_doc(args.doc, text)
    return 0 if met else 2


def compare(args):
    agreed, notes, under, loose = compare_lines(load(args.first), load(args.second)[1])
    print("the runs agree" if agreed else "the runs differ:")
    for note in notes:
        print(f"- {note}")
    for note in under:
        print(f"- not overshoot: {note}")
    for note in loose:
        print(f"- loose, reported: {note}")
    return 0 if agreed else 2


# --- Command line ---


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    measure = commands.add_parser("run")
    measure.add_argument("--garmr", type=Path)
    measure.add_argument("--litellm", type=Path)
    measure.add_argument("--docker", type=Path)
    measure.add_argument("--out", type=Path, required=True)
    measure.add_argument("--targets", default=GARMR)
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
        for name, allowed in (("targets", tuple(TARGETS)), ("scenarios", SCENARIOS),
                              ("strategies", STRATEGIES), ("formats", tuple(FORMATS))):
            chosen = [item for item in getattr(args, name).split(",") if item]
            unknown = sorted(set(chosen) - set(allowed))
            if unknown or not chosen or len(set(chosen)) != len(chosen):
                parser.error(f"--{name}: choose from {', '.join(allowed)}")
            setattr(args, name, chosen)
        for name in ("burst", "steady", "concurrency", "members"):
            if getattr(args, name) < 1:
                parser.error(f"--{name} must be at least 1")
        needs = {need for name in args.targets for need in TARGETS[name]["needs"]}
        if "garmr" in needs and args.garmr is None:
            parser.error("--garmr BIN is needed to audit garmr")
        if "litellm" in needs and args.litellm is None:
            parser.error("--litellm BIN (VENV/bin/litellm) is needed to audit litellm")
        if "docker" in needs and args.docker is None:
            found = shutil.which("docker")
            if found is None:
                parser.error("docker is needed to audit bifrost and agentgateway "
                             "(on PATH, or --docker BIN)")
            args.docker = Path(found)
        if "DATABASE_URL" in needs and "DATABASE_URL" not in os.environ:
            parser.error("DATABASE_URL must be set (in the environment, never argv)")
    return args


def exit_on_signal(signum, _frame):
    """SIGTERM or SIGHUP: unwind, so every `finally` stops the gateway and
    stub and drops the database. A second signal is ignored meanwhile."""
    for other in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(other, signal.SIG_IGN)
    sys.exit(SIGNAL_EXIT_BASE + signum)


def main(argv):
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, exit_on_signal)
    args = parse_args(argv)
    try:
        return {"run": run, "report": report, "compare": compare}[args.command](args)
    except (AuditError, OSError) as error:
        say(f"audit: {error}")
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
