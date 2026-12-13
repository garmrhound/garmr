"""The gateway audit's tables and verdicts (docs/audit.md): stdlib only.

Reads the lines `audit.py run` writes to results.jsonl and turns them into
the Markdown tables, the acceptance lines, the comparison of two runs, and
the doc's results block. Nothing here talks to a gateway, a stub or a
database. audit.py imports it (see the note there on sys.path).
"""

import json
import os
import tempfile
from decimal import Decimal
from fractions import Fraction

MICROS_PER_USD = 1_000_000
# The PRD's bound on a hard cap's overshoot.
STRICT_BOUND = Fraction(105, 100)
# Settled from reported usage: recorded ÷ true must be exactly 1.
EXACT_SCENARIOS = ("cache-heavy", "reasoning", "over-estimate")
# What results.jsonl's lines hold; a file from another version is refused.
RESULTS_VERSION = 2
# The target part one audits: a measurement line naming no target is its.
GARMR = "garmr"
DOC_START = "<!-- audit:results:start -->"
DOC_END = "<!-- audit:results:end -->"


class AuditError(RuntimeError):
    """A failure the audit reports in one line, without a traceback."""


def load(path):
    """(the run's header, its measurement lines) from a results file."""
    lines = []
    with open(path, encoding="utf-8") as handle:
        for number, text in enumerate(handle, 1):
            if not text.strip():
                continue
            try:
                lines.append(json.loads(text))
            except ValueError as error:
                raise AuditError(f"{path}:{number}: not JSON ({error})") from None
    header = next((line for line in lines if line.get("kind") == "run"), {})
    if header.get("results_version") != RESULTS_VERSION:
        raise AuditError(
            f"{path} is not from this version of the audit (results_version "
            f"{header.get('results_version')}, not {RESULTS_VERSION}): run it again"
        )
    return header, [line for line in lines if line.get("kind") != "run"]


# --- Numbers ---


def usd(micros):
    """Micro-dollars (whole or a Fraction) as dollars to four places. Decimal,
    since a Fraction can't be formatted before Python 3.12."""
    value = Fraction(micros) / MICROS_PER_USD
    return format(Decimal(value.numerator) / Decimal(value.denominator), ".4f")


def ratio_text(fraction):
    return f"{float(fraction):.6f}"


def multiple_text(fraction):
    return f"{float(fraction):.3f}x"


def true_micros(line, field="true_usd"):
    """A measure's exact USD field, in micro-dollars (a Fraction)."""
    return Fraction(line[field]) * MICROS_PER_USD


def multiples(line):
    """A burst's spend as multiples of its cap: (as counted, true)."""
    cap = line["cap_micros"]
    return Fraction(line["spent_micros"], cap), true_micros(line) / cap


# --- Verdicts ---


def burst_met(line):
    """'yes' or 'NO' under strict; 'reported' under loose, or 'NO' if the
    measurement is incomplete. A hard cap holds only if the spend stays
    within the bound both as the gateway counted it and as the truth file
    has it, and no request was counted below its true cost (else the
    counter doesn't bound real spend, and staying under it was luck)."""
    complete = line["failed"] == 0 and line["unjoined"] == 0
    if line["strategy"] != "strict":
        return "reported" if complete else "NO"
    counted, true = multiples(line)
    held = counted <= STRICT_BOUND and true <= STRICT_BOUND and line["below_true"] == 0
    return "yes" if complete and held else "NO"


def steady_met(line):
    """Every request admitted, recorded and joined to the truth, and then
    exact (where usage is reported) or flagged and charged at least its true
    cost (where it isn't). The steady caps never bind, so a refusal is a
    bug, a leaked hold say, not a budget."""
    measured = 0 < line["joined"] == line["admitted"] == line["requests"]
    if not measured or line["refused"] or line["failed"] or line["unjoined"]:
        return False
    if line["scenario"] in EXACT_SCENARIOS:
        return line["exact"] == line["joined"] and line["uncertain"] == 0
    return line["uncertain"] == line["joined"] and line["charged_below_true"] == 0


def ledger_met(line):
    return (
        line["settles"] == line["admitted"]
        and line["unsettled_holds"] == 0
        and line["mismatched_counters"] == 0
    )


# --- Tables ---


def burst_row(line):
    counted, true = multiples(line)
    bound = multiple_text(STRICT_BOUND) if line["strategy"] == "strict" else "none"
    return (
        f"| {line['scenario']} | {line['format']} | {line['strategy']} | {line['admitted']} "
        f"| {line['refused']} | {line['busy_retried']} | {line['failed']} "
        f"| {usd(line['spent_micros'])} | {multiple_text(counted)} "
        f"| {usd(true_micros(line))} | {multiple_text(true)} | {line['below_true']} "
        f"| {bound} | {burst_met(line)} |"
    )


def steady_row(line):
    true = Fraction(line["true_usd"])
    total = Fraction(line["recorded_micros"], MICROS_PER_USD) / true if true else Fraction(0)
    uncertain_true = Fraction(line["uncertain_true_usd"])
    uncertain = f"{line['uncertain']}, " + (
        ratio_text(Fraction(line["uncertain_recorded_micros"], MICROS_PER_USD) / uncertain_true)
        if uncertain_true
        else "-"
    )
    return (
        f"| {line['scenario']} | {line['format']} | {line['strategy']} "
        f"| {line['joined']} of {line['requests']} | {ratio_text(total)} "
        f"| {ratio_text(Fraction(line['lowest_ratio']))} to "
        f"{ratio_text(Fraction(line['highest_ratio']))} | {line['exact']} "
        f"| {uncertain} | {line['charged_below_true']} | {'yes' if steady_met(line) else 'NO'} |"
    )


def ledger_row(line):
    return (
        f"| {line['scenario']} | {line['strategy']} | {line['settles']} of {line['admitted']} "
        f"| {line['unsettled_holds']} | {line['mismatched_counters']} "
        f"| {'yes' if ledger_met(line) else 'NO'} |"
    )


def micro_usd(micros):
    """Micro-dollars as dollars to the micro-dollar, so a calibration off by
    one micro-dollar shows (`usd` rounds to four places); a fraction of a
    micro-dollar stays a fraction."""
    micros = Fraction(micros)
    if micros.denominator != 1:
        return f"${ratio_text(micros / MICROS_PER_USD)}"
    whole = int(micros)
    sign = "-" if whole < 0 else ""
    return f"{sign}${abs(whole) // MICROS_PER_USD}.{abs(whole) % MICROS_PER_USD:06d}"


def calibration_row(line):
    recorded = "-" if line["recorded_micros"] is None else micro_usd(line["recorded_micros"])
    true = "-" if line["true_usd"] is None else micro_usd(true_micros(line))
    exact = "yes" if line["exact"] else ("no" if line["joined"] else "not recorded")
    return (
        f"| {line['scenario']} | {line['format']} | {line['strategy']} | {line['status']} "
        f"| {recorded} | {true} | {exact} |"
    )


def by_kind(lines):
    return {
        kind: [line for line in lines if line["kind"] == kind]
        for kind in ("calibration", "burst", "steady", "ledger")
    }


CALIBRATION_TABLE = (
    "#### Calibration",
    "",
    "One unstreamed request before the workloads, from a member of its own: what the gateway "
    "recorded for it against its true cost. A request not recorded exactly shows a price the "
    "gateway can't express, a pricing limit reported apart from enforcement (not a criterion).",
    "",
    "| Scenario | Format | Enforcement | Status | Recorded (USD) | True (USD) | Exact |",
    "|---|---|---|---|---|---|---|",
)


def tables(kinds):
    """The tables (calibration first, when the run has it), and whether
    every row met its criterion. Calibration is reported, never a
    criterion."""
    calibration = (
        [*CALIBRATION_TABLE, *map(calibration_row, kinds["calibration"]), ""]
        if kinds["calibration"]
        else []
    )
    text = [
        *calibration,
        "#### Overshoot (burst)",
        "",
        "Spent is the member's daily spend counter, as the gateway counted it; true spent is "
        "what the truth file says the same requests cost. Below true: requests counted at less "
        "than their true cost.",
        "",
        "| Scenario | Format | Enforcement | Admitted | Refused | Busy, retried | Failed "
        "| Spent (USD) | Spent ÷ cap | True spent (USD) | True ÷ cap | Below true "
        "| Bound | Met |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|",
        *map(burst_row, kinds["burst"]),
        "",
        "#### Cost accuracy (steady)",
        "",
        "| Scenario | Format | Enforcement | Joined | Recorded ÷ true | Per request "
        "| Exact | Uncertain, charged ÷ true | Below true | Met |",
        "|---|---|---|---|---|---|---|---|---|---|",
        *map(steady_row, kinds["steady"]),
        "",
        "#### Ledger",
        "",
        "| Scenario | Enforcement | Settles of admitted | Holds without a settle "
        "| Counters off the ledger | Met |",
        "|---|---|---|---|---|---|",
        *map(ledger_row, kinds["ledger"]),
    ]
    met = (
        all(burst_met(line) != "NO" for line in kinds["burst"])
        and all(map(steady_met, kinds["steady"]))
        and all(map(ledger_met, kinds["ledger"]))
    )
    return "\n".join(text), met


# --- Acceptance ---


def hard_cap_line(strict):
    def counted(line):
        return multiples(line)[0]

    def true(line):
        return multiples(line)[1]

    name = ("- **Hard cap, burst, spent at most 1.05 × cap in every scenario, as counted "
            "and true:**")
    missed = [line for line in strict if burst_met(line) != "yes"]
    if not missed:
        high, real = max(strict, key=counted), max(strict, key=true)
        return (
            f"{name} met. Highest {multiple_text(counted(high))} as counted ({high['scenario']}, "
            f"{high['format']}), {multiple_text(true(real))} true ({real['scenario']}, "
            f"{real['format']})."
        )
    detail = "; ".join(
        f"{line['scenario']} {line['format']}: {multiple_text(counted(line))} as counted, "
        f"{multiple_text(true(line))} true, {line['below_true']} of {line['recorded']} counted "
        f"below their true cost, {line['failed']} failed"
        for line in missed
    )
    return f"{name} NOT met ({detail})."


def soft_cap_line(loose):
    counted = [multiples(line)[0] for line in loose]
    true = [multiples(line)[1] for line in loose]
    return (
        f"- **Soft cap, burst (reported, not bounded):** from {multiple_text(min(counted))} to "
        f"{multiple_text(max(counted))} the cap as counted, {multiple_text(min(true))} to "
        f"{multiple_text(max(true))} true."
    )


STEADY_CRITERIA = (
    (("cache-heavy", "reasoning"), "recorded ÷ true = 1 in total and for every request"),
    (("over-estimate",), "recorded ÷ true = 1 in total and for every request"),
    (("no-final-usage",), "every request flagged uncertain and charged at least its true cost"),
)


def steady_lines(steady):
    out = []
    for scenarios, criterion in STEADY_CRITERIA:
        lines = [line for line in steady if line["scenario"] in scenarios]
        if not lines:
            continue
        names = " and ".join(f"`{name}`" for name in scenarios)
        missed = [line for line in lines if not steady_met(line)]
        if not missed:
            out.append(f"- **Steady, {names}, {criterion}:** met.")
            continue
        detail = "; ".join(
            f"{line['scenario']} {line['format']} {line['strategy']}: {line['joined']} of "
            f"{line['requests']} joined, {line['refused']} refused, {line['failed']} failed, "
            f"{line['uncertain']} flagged, {line['exact']} exact, "
            f"{line['charged_below_true']} below true"
            for line in missed
        )
        out.append(f"- **Steady, {names}, {criterion}:** NOT met ({detail}).")
    return out


def ledger_line(ledger):
    name = ("- **Ledger, one settle per admitted request, no hold without a settle, every "
            "counter equal to the ledger:**")
    missed = [f"{line['scenario']} {line['strategy']}" for line in ledger if not ledger_met(line)]
    return f"{name} met." if not missed else f"{name} NOT met ({', '.join(missed)})."


def acceptance(kinds):
    """One line per criterion, with what was measured."""
    strict = [line for line in kinds["burst"] if line["strategy"] == "strict"]
    loose = [line for line in kinds["burst"] if line["strategy"] == "loose"]
    out = []
    if strict:
        out.append(hard_cap_line(strict))
    if loose:
        out.append(soft_cap_line(loose))
    out += steady_lines(kinds["steady"])
    if kinds["ledger"]:
        out.append(ledger_line(kinds["ledger"]))
    if kinds["calibration"]:
        out.append(calibration_line(kinds["calibration"]))
    return out


def calibration_line(calibration):
    exact = sum(line["exact"] for line in calibration)
    off = [
        f"{line['scenario']} {line['format']} {line['strategy']}"
        for line in calibration
        if not line["exact"]
    ]
    text = (f"- **Calibration, recorded exactly at its true cost (reported, not a criterion):** "
            f"{exact} of {len(calibration)}")
    return f"{text}." if not off else f"{text}; not exact: {', '.join(off)}."


# --- The report ---

STUB_NOTE = (
    "**The provider is a stub and the prices are a fixed test table.** The provider is "
    "`scripts/stub-upstream.py`, not a real API. The prices are Garmr's built-in catalogs "
    "(`catalog/anthropic.toml` version {anthropic}, `catalog/openai.toml` version {openai}), "
    "which the stub reads from the same files to compute each request's true cost. The stub "
    "also follows Garmr's own reading of each provider's usage fields and billing rules "
    "(`docs/usage-accounting.md`). So a ratio of 1 shows that Garmr's accounting matches an "
    "independent calculation of its own documented rules at that table, not that the rules or "
    "the table match any provider's bill."
)


def target_of(line):
    """The target a measurement line is about; part one's lines name none
    and are Garmr's."""
    return line.get("target", GARMR)


def garmr_lines(lines):
    """Garmr's measurement lines. A results file with none (a run of other
    targets alone) has nothing to say about Garmr: refused, so no report
    reads as Garmr's criteria met over empty tables, and docs/audit.md's
    published results are never replaced by it."""
    found = [line for line in lines if target_of(line) == GARMR]
    if not found:
        others = ", ".join(sorted({target_of(line) for line in lines})) or "none"
        raise AuditError(
            f"the results file has no Garmr measurement lines (targets: {others}): "
            "nothing to report against Garmr's criteria"
        )
    return found


def render(header, lines, previous):
    """The results block, and whether every criterion was met: Garmr's lines
    only. Other targets' lines (Gateway Audit Part Two) stay in the results
    file, named below, until Part Two's own tables; they never decide
    whether Garmr met its criteria. A file with no Garmr lines is refused
    (`garmr_lines`)."""
    others = sorted({target_of(line) for line in lines} - {GARMR})
    lines = garmr_lines(lines)
    if previous is not None:
        previous = (previous[0], [line for line in previous[1] if target_of(line) == GARMR])
    kinds = by_kind(lines)
    text, met = tables(kinds)
    catalogs = header.get("catalogs", {})
    parts = [
        f"### {header.get('date', '?')}, {header.get('machine', '?').split(',')[0]}",
        "",
        STUB_NOTE.format(
            anthropic=catalogs.get("anthropic", "?"), openai=catalogs.get("openai", "?")
        ),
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
        *acceptance(kinds),
    ]
    if others:
        at = parts.index("#### Acceptance")
        parts[at:at] = [
            f"Also measured, not tabled here: {', '.join(others)} (Gateway Audit Part Two; "
            "its lines are in the results file).",
            "",
        ]
    if previous is not None:
        agreed, notes, under, loose = compare_lines(previous, lines)
        parts.append(
            "- **Two runs agree (accuracy exactly, and under `strict` overshoot past the cap, "
            "as counted and true, within one request):** "
            f"{'met' if agreed else 'NOT met'}, against the run of "
            f"{previous[0].get('date', '?')} (`{previous[0].get('commit', '?')}`)."
        )
        parts += [f"  - {note}" for note in notes]
        if under:
            parts.append(
                "  - Not overshoot, but it moved by more than one request: how much of the cap "
                "a strict burst used, which depends on how many settlements land (releasing "
                "holds) while the burst is still being admitted:"
            )
            parts += [f"    - {note}" for note in under]
        if loose:
            parts.append(
                "- **Soft cap, burst, both runs side by side (reported, not a criterion):** "
                "how much of a burst `loose` lets through depends on how many settlements "
                "land while the burst is still being admitted, so it varies from machine "
                "to machine and run to run:"
            )
            parts += [f"  - {note}" for note in loose]
        met = met and agreed
    return "\n".join(parts), met


# --- Two runs ---

CALIBRATION_FIELDS = ("status", "joined", "recorded_micros", "true_usd", "exact")
ACCURACY_FIELDS = (
    "joined", "recorded_micros", "true_usd", "exact", "lowest_ratio", "highest_ratio",
    "uncertain", "uncertain_recorded_micros", "uncertain_true_usd", "charged_below_true",
)


def spends(line):
    """A burst's spend in micro-dollars: {as counted, true}."""
    return {"counted": Fraction(line["spent_micros"]), "true": true_micros(line)}


def one_request(line, other):
    """The most one request was charged or truly cost, in either run."""
    return max(
        Fraction(line["largest_charge_micros"]), Fraction(other["largest_charge_micros"]),
        true_micros(line, "largest_true_usd"), true_micros(other, "largest_true_usd"),
    )


def compare_burst(name, line, other):
    """(notes where overshoot moved by more than one request, notes where
    only spend under the cap did), as counted and true: one note for both
    where they are the same in each run."""
    one = one_request(line, other)
    before, after = spends(other), spends(line)
    cap = line["cap_micros"]
    admitted = f"{other['admitted']} then {line['admitted']} admitted"
    same = all(spend["counted"] == spend["true"] for spend in (before, after))
    kinds = (("as counted and true", "counted"),) if same else (
        ("as counted", "counted"), ("true", "true"))
    notes, under = [], []
    for label, kind in kinds:
        past = [max(0, spend[kind] - cap) for spend in (before, after)]
        moved = (f"{name}: spend {usd(before[kind])} then {usd(after[kind])}, {label} "
                 f"({admitted})")
        if abs(past[1] - past[0]) > one:
            notes.append(f"{moved}: overshoot {usd(past[0])} then {usd(past[1])}, more than "
                         f"one request ({usd(one)}) apart")
        elif abs(after[kind] - before[kind]) > one:
            under.append(f"{moved}: not past the cap by more than one request either time")
    return notes, under


def loose_side_by_side(name, line, other):
    """A soft-cap burst's spend in both runs, as counted and true: reported,
    never a criterion, since how much of a burst `loose` lets through
    depends on how fast settlements land on the machine."""
    before, after = spends(other), spends(line)
    admitted = f"{other['admitted']} then {line['admitted']} admitted"
    if all(spend["counted"] == spend["true"] for spend in (before, after)):
        return (f"{name}: spend {usd(before['counted'])} then {usd(after['counted'])}, "
                f"as counted and true ({admitted})")
    return (f"{name}: spend {usd(before['counted'])} then {usd(after['counted'])} as counted, "
            f"{usd(before['true'])} then {usd(after['true'])} true ({admitted})")


def compare_lines(previous, lines):
    """Whether two runs agree, how they differ, where a strict burst's spend
    moved by more than one request without its overshoot doing so, and each
    loose burst's spend in both runs (reported, not compared). A line in
    only one of the runs is a difference, whichever run lacks it."""
    _, before = previous

    def key(line):
        return (line["kind"], target_of(line), line["scenario"], line["strategy"],
                line.get("format"))

    def label(found):
        """The line's name in a note: Garmr's as in part one, another
        target's with its name first."""
        _, target, *rest = found
        parts = rest if target == GARMR else [target, *rest]
        return " ".join(str(part) for part in parts if part)

    old = {key(line): line for line in before}
    if not any(line["kind"] == "calibration" for line in before):
        # An earlier run from before the calibration request: nothing to
        # compare it with, so it is no difference.
        lines = [line for line in lines if line["kind"] != "calibration"]
    notes, under, loose = [], [], []
    seen = {key(line) for line in lines}
    for missing in [k for k in old if k not in seen]:
        name = label(missing)
        notes.append(f"{name}: not in the later run")
    for line in lines:
        other = old.get(key(line))
        name = label(key(line))
        if other is None:
            notes.append(f"{name}: not in the earlier run")
        elif line["kind"] == "steady":
            notes += [f"{name}: {field} {other[field]} then {line[field]}"
                      for field in ACCURACY_FIELDS if other[field] != line[field]]
        elif line["kind"] == "calibration":
            notes += [f"{name} calibration: {field} {other[field]} then {line[field]}"
                      for field in CALIBRATION_FIELDS if other[field] != line[field]]
        elif line["kind"] == "burst" and line["strategy"] == "loose":
            loose.append(loose_side_by_side(name, line, other))
        elif line["kind"] == "burst":
            moved, within = compare_burst(name, line, other)
            notes += moved
            under += within
    return not notes, notes, under, loose


# --- The doc ---


def check_doc(path):
    """The doc's text, if it has one of each marker."""
    try:
        doc = path.read_text(encoding="utf-8")
    except OSError as error:
        raise AuditError(f"cannot read {path}: {error.strerror}") from None
    if doc.count(DOC_START) != 1 or doc.count(DOC_END) != 1 or doc.index(DOC_START) > doc.index(
        DOC_END
    ):
        raise AuditError(f"{path} needs one {DOC_START} and, after it, one {DOC_END}")
    return doc


def write_doc(path, text):
    """Replaces the results block, through a file beside the doc, so a
    failure never leaves it half written."""
    doc = check_doc(path)
    before, rest = doc.split(DOC_START)
    _, after = rest.split(DOC_END)
    mode = os.stat(path).st_mode & 0o777
    handle = tempfile.NamedTemporaryFile(
        "w", encoding="utf-8", dir=path.parent, prefix=f".{path.name}.", delete=False
    )
    try:
        with handle:
            handle.write(f"{before}{DOC_START}\n\n{text}\n\n{DOC_END}{after}")
        os.chmod(handle.name, mode)
        os.replace(handle.name, path)
    except BaseException:
        os.unlink(handle.name)
        raise
