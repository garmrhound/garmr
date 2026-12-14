#!/usr/bin/env python3
"""Unit tests for the audit's harness (docs/audit.md): stdlib only, 3.11+.

    python3 -I scripts/audit/audit_test.py

Gateway Audit Part Two runs other gateways through the same harness, and
they don't keep the stub's request-ID header or refuse with Garmr's 403. So
the join reads the stub's ID from the response body, and each target says
which statuses are its budget refusals. These tests pin both, against a
fake target on a local port: no gateway, stub or database. The end-to-end
test runs `audit.py run --targets fake` against the real stub, with a fake
gateway in front of it that drops the stub's request-ID header, refuses
over budget with 429 and keeps no ledger: still no Garmr or database. Run
by tests/it/stub_upstream/audit_harness.rs.
"""

import contextlib
import http.client
import http.server
import io
import json
import math
import os
import re
import sys
import tempfile
import threading
import tomllib
import unittest
import urllib.parse
from fractions import Fraction
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.dont_write_bytecode = True
sys.path.insert(0, str(HERE))

import audit  # noqa: E402
from audit import calibration_body, calibration_measure, send_like_an_sdk, tally  # noqa: E402
from audit_report import DOC_END, DOC_START, AuditError, compare_lines, load, render  # noqa: E402
from audit_agentgateway import (  # noqa: E402
    AGENTGATEWAY_IMAGE,
    AGENTGATEWAY_REFUSAL_STATUSES,
    AgentgatewayMember,
    AgentgatewayTarget,
    agentgateway_config,
)
from audit_agentgateway import MODES as AGENTGATEWAY_MODES  # noqa: E402
from audit_agentgateway import budget_id as agentgateway_budget_id  # noqa: E402
from audit_agentgateway import catalog as agentgateway_catalog  # noqa: E402
from audit_agentgateway import nanos_to_micros as agentgateway_nanos  # noqa: E402
from audit_agentgateway import recorded_from_request_logs as agentgateway_recorded  # noqa: E402
from audit_bifrost import (  # noqa: E402
    BIFROST_IMAGE,
    BIFROST_REFUSAL_STATUSES,
    BifrostClient,
    BifrostMember,
    BifrostTarget,
    bifrost_config,
    read_sqlite,
)
from audit_bifrost import MODES as BIFROST_MODES  # noqa: E402
from audit_bifrost import pricing_overrides as bifrost_pricing_overrides  # noqa: E402
from audit_bifrost import recorded_from_logs as bifrost_recorded  # noqa: E402
from audit_litellm import (  # noqa: E402
    LITELLM_REFUSAL_STATUSES,
    LITELLM_VERSION,
    LOCK_FILE,
    MODES,
    LiteLLMDatabase,
    LiteLLMTarget,
    catalog_entry,
    key_token,
    litellm_config,
    recorded_from_rows,
    usd_text_micros,
    litellm_model,
    model_info,
    model_list,
    per_token,
)
from audit_targets import (  # noqa: E402
    FORMATS,
    STUB_PROVIDER_KEY,
    GARMR_REFUSAL_STATUSES,
    HttpClient,
    Member,
    Recorded,
    Reply,
    Target,
    free_port,
    provider_id,
)

N = "00000000000000000042"
REQ = f"req_stub{N}"


def anthropic_json():
    return json.dumps({"id": f"msg_stub{N}", "type": "message", "usage": {}}).encode()


def chat_stream():
    chunk = {"id": f"chatcmpl-stub{N}", "object": "chat.completion.chunk", "choices": []}
    return (f"data: {json.dumps(chunk)}\n\n" * 3 + "data: [DONE]\n\n").encode()


class ProviderIdTest(unittest.TestCase):
    def test_a_json_body_without_the_header_joins_on_the_body_id(self):
        self.assertEqual(provider_id(anthropic_json(), None), REQ)

    def test_a_stream_whose_chunks_repeat_one_id_joins_on_it(self):
        self.assertEqual(provider_id(chat_stream(), None), REQ)

    def test_an_anthropic_stream_joins_on_the_message_start_id(self):
        start = {"type": "message_start", "message": {"id": f"msg_stub{N}", "usage": {}}}
        body = f"event: message_start\ndata: {json.dumps(start)}\n\n".encode()
        self.assertEqual(provider_id(body, None), REQ)

    def test_the_header_alone_still_joins(self):
        self.assertEqual(provider_id(b'{"error":{}}', REQ), REQ)

    def test_a_header_that_agrees_with_the_body_joins(self):
        self.assertEqual(provider_id(anthropic_json(), REQ), REQ)

    def test_a_gateway_that_replaced_the_header_with_its_own_id_joins_on_the_body(self):
        self.assertEqual(provider_id(anthropic_json(), "550e8400-e29b-41d4-a716-446655440000"), REQ)

    def test_a_non_stub_header_alone_is_unjoined(self):
        self.assertIsNone(provider_id(b'{"error":{}}', "550e8400-e29b-41d4-a716-446655440000"))

    def test_a_header_that_disagrees_with_the_body_is_unjoined(self):
        self.assertIsNone(provider_id(anthropic_json(), "req_stub00000000000000000043"))

    def test_a_body_naming_two_answers_is_unjoined(self):
        other = json.dumps({"id": "msg_stub00000000000000000043"}).encode()
        self.assertIsNone(provider_id(anthropic_json() + other, None))

    def test_a_gateway_that_replaced_the_id_is_unjoined(self):
        self.assertIsNone(provider_id(b'{"id":"chatcmpl-9f2e1c"}', None))

    def test_no_body_and_no_header_is_unjoined(self):
        self.assertIsNone(provider_id(b"", None))


def reply(status, refused=False):
    return Reply(status, refused=refused)


class TallyTest(unittest.TestCase):
    def test_a_documented_refusal_status_counts_as_refused(self):
        counts = tally([reply(200), reply(429, refused=True), reply(429, refused=True)])
        self.assertEqual((counts["admitted"], counts["refused"], counts["failed"]), (1, 2, 0))

    def test_an_undocumented_403_counts_as_failed(self):
        counts = tally([reply(403), reply(500), reply(None)])
        self.assertEqual((counts["admitted"], counts["refused"], counts["failed"]), (0, 0, 3))


class ScriptedClient:
    def __init__(self, replies):
        self.replies = list(replies)
        self.sent = 0

    def send(self, _member, _fmt, _body):
        self.sent += 1
        return self.replies.pop(0)


def busy(refused=False):
    return Reply(503, {"x-should-retry": "true", "retry-after": "0"}, refused=refused)


class RetryTest(unittest.TestCase):
    def test_a_retryable_503_is_retried(self):
        client = ScriptedClient([busy(), reply(200)])
        answer = send_like_an_sdk(client, None, "chat", b"{}")
        self.assertEqual((answer.status, answer.busy, client.sent), (200, 1, 2))

    def test_a_refusal_is_never_retried_even_as_a_retryable_503(self):
        client = ScriptedClient([busy(refused=True), reply(200)])
        answer = send_like_an_sdk(client, None, "chat", b"{}")
        self.assertEqual((answer.status, answer.refused, client.sent), (503, True, 1))


class FakeTarget(http.server.ThreadingHTTPServer):
    """A gateway that replaces the provider's request-ID header with its own
    and refuses over budget with 429: each POST answers the next scripted
    reply."""

    def __init__(self, answers):
        super().__init__(("127.0.0.1", 0), FakeHandler)
        self.answers = list(answers)
        self.lock = threading.Lock()


class FakeHandler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        with self.server.lock:
            status, body = self.server.answers.pop(0)
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("request-id", "gw-550e8400-e29b-41d4-a716-446655440000")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


class HttpClientTest(unittest.TestCase):
    def setUp(self):
        self.server = FakeTarget([(200, anthropic_json()), (429, b'{"error":{"type":"budget"}}')])
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()

    def test_a_target_with_its_own_request_id_joins_and_its_429_counts_as_refused(self):
        client = HttpClient("127.0.0.1", self.server.server_address[1], {429})
        member = Member("burst-messages", "1.00")
        try:
            admitted = client.send(member, "messages", b"{}")
            refused = client.send(member, "messages", b"{}")
        finally:
            client.close()
        self.assertEqual((admitted.status, admitted.provider_id, admitted.refused), (200, REQ, False))
        self.assertEqual((refused.status, refused.refused), (429, True))
        self.assertEqual(tally([admitted, refused])["refused"], 1)

    def test_garmr_refuses_with_403(self):
        self.assertEqual(GARMR_REFUSAL_STATUSES, frozenset({403}))


# --- The calibration request ---

SCENARIOS = {
    "variants": 10,
    "step_bytes": 400,
    "always-streams": {
        "anthropic_messages": {
            "model": "claude-opus-5-5", "body_bytes": 2_000, "max_tokens": 100,
            "stream": "always",
        },
        "openai_chat": {
            "model": "gpt-6-astra", "body_bytes": 2_000, "max_tokens": 100, "stream": "always",
        },
    },
}


def answered(provider=REQ):
    return Reply(200, {"provider_id": provider})


def truth(cost_usd="0.0123"):
    return {REQ: {"request_id": REQ, "cost_usd": cost_usd}}


def calibration_line(**fields):
    return {"scenario": "cache-heavy", "strategy": "strict", "format": "messages",
            "kind": "calibration", "status": 200, "joined": True, "recorded_micros": 12_300,
            "true_usd": "0.0123", "exact": True, "flags": [], **fields}


class CalibrationTest(unittest.TestCase):
    def test_the_calibration_body_never_streams_so_its_answer_carries_usage(self):
        for fmt in ("messages", "chat"):
            body = json.loads(calibration_body(SCENARIOS, "always-streams", fmt))
            self.assertNotIn("stream", body, fmt)
            self.assertEqual(len(calibration_body(SCENARIOS, "always-streams", fmt)), 2_000)

    def test_a_request_recorded_at_its_true_cost_is_exact(self):
        line = calibration_measure([answered()], {REQ: Recorded(12_300, [], "c")}, truth())
        self.assertEqual(
            (line["joined"], line["recorded_micros"], line["true_usd"], line["exact"]),
            (True, 12_300, "123/10000", True),
        )

    def test_a_request_recorded_at_another_cost_is_not_exact(self):
        line = calibration_measure([answered()], {REQ: Recorded(12_299, [], "c")}, truth())
        self.assertEqual((line["joined"], line["exact"]), (True, False))

    def test_a_refused_or_unrecorded_request_is_not_joined_and_never_exact(self):
        refused = calibration_measure([Reply(429, refused=True)], {}, truth())
        unrecorded = calibration_measure([answered()], {}, truth())
        for line in (refused, unrecorded):
            self.assertEqual((line["joined"], line["exact"], line["recorded_micros"]),
                             (False, False, None))
        self.assertEqual(refused["status"], 429)

    def test_the_report_shows_calibration_but_never_counts_it_as_a_criterion(self):
        text, met = render({}, [calibration_line(recorded_micros=12_299, exact=False)], None)
        self.assertIn("#### Calibration", text)
        self.assertIn("| cache-heavy | messages | strict | 200 | $0.012299 | $0.012300 | no |",
                      text)
        self.assertIn("0 of 1; not exact: cache-heavy messages strict", text)
        self.assertTrue(met)

    def test_a_report_without_calibration_lines_has_no_calibration_table(self):
        ledger = {"scenario": "cache-heavy", "strategy": "strict", "kind": "ledger",
                  "admitted": 1, "settles": 1, "unsettled_holds": 0, "mismatched_counters": 0}
        text, _ = render({}, [ledger], None)
        self.assertNotIn("Calibration", text)

    def test_a_results_file_with_no_lines_at_all_is_refused(self):
        with self.assertRaisesRegex(AuditError, "no Garmr measurement lines"):
            render({}, [], None)

    def test_two_runs_whose_calibration_differs_disagree(self):
        before = ({}, [calibration_line()])
        agreed, notes, _, _ = compare_lines(before, [calibration_line(recorded_micros=1, exact=False)])
        self.assertFalse(agreed)
        self.assertIn("cache-heavy strict messages calibration: exact True then False", notes)

    def test_an_earlier_run_from_before_calibration_is_no_difference(self):
        agreed, notes, _, _ = compare_lines(({}, []), [calibration_line()])
        self.assertEqual((agreed, notes), (True, []))



# --- Any target: --targets, end to end ---


class ProxyGateway(http.server.ThreadingHTTPServer):
    """A fake gateway in front of the stub: it charges each answer the
    stub's own true cost (read from its truth file, rounded up to the
    micro-dollar), refuses a member whose spend has reached its cap with
    429, admitting one request per member at a time (so a burst overshoots
    by at most one), and answers with its own request-ID header, never the
    stub's."""

    daemon_threads = True
    # A burst opens every connection at once: past the default backlog of
    # 5 they would be refused by the kernel, not by the fake's budget.
    request_queue_size = 256

    def __init__(self, stub, members):
        super().__init__(("127.0.0.1", 0), ProxyHandler)
        self.stub = urllib.parse.urlsplit(stub.url)
        self.truth_path = stub.truth
        self.members = {member.key: member for member in members}
        self.locks = {member.key: threading.Lock() for member in members}
        self.spent = {member.slug: 0 for member in members}
        self.recorded = {}
        self.lock = threading.Lock()

    def true_micros(self, request_id):
        with open(self.truth_path, encoding="utf-8") as handle:
            for text in handle:
                line = json.loads(text)
                if line["request_id"] == request_id and line.get("cost_usd") is not None:
                    return math.ceil(Fraction(line["cost_usd"]) * 1_000_000)
        return None


class ProxyHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        key = self.headers.get("x-api-key") or self.headers.get("authorization", "")[7:]
        server = self.server
        member = server.members.get(key)
        if member is None:
            return self.answer(401, b'{"error":"no such key"}')
        with server.locks[key]:
            if server.spent[member.slug] >= audit.usd_micros(member.daily_cap_usd):
                return self.answer(429, b'{"error":"budget exceeded"}')
            upstream = http.client.HTTPConnection(server.stub.hostname, server.stub.port,
                                                  timeout=30)
            try:
                headers = {"content-type": "application/json"}
                if self.path == FORMATS["messages"]["path"]:
                    headers["anthropic-version"] = "2023-06-01"
                upstream.request("POST", self.path, body=body, headers=headers)
                response = upstream.getresponse()
                answer = response.read()
                found = {k.lower(): v for k, v in response.getheaders()}
            finally:
                upstream.close()
            request_id = found.get("request-id") or found.get("x-request-id")
            micros = server.true_micros(request_id) if response.status == 200 else None
            if micros is not None:
                with server.lock:
                    server.spent[member.slug] += micros
                    server.recorded[request_id] = Recorded(micros, [], member.slug)
        self.answer(response.status, answer, found.get("content-type", "application/json"))

    def answer(self, status, body, content_type="application/json"):
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("request-id", "gw-550e8400-e29b-41d4-a716-446655440000")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


class FakeGatewayTarget(Target):
    """The fake gateway as a Target, built fresh per scenario and strategy
    as a real one is."""

    instances = []

    def __init__(self, stub):
        self.stub, self.members, self.server = stub, [], None
        FakeGatewayTarget.instances.append(self)

    def add_member(self, slug, daily_cap_usd):
        member = Member(slug, daily_cap_usd)
        self.members.append(member)
        return member

    def start(self):
        self.server = ProxyGateway(self.stub, self.members)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def client(self):
        return HttpClient("127.0.0.1", self.server.server_address[1], {429})

    def stop(self):
        if self.server is not None:
            self.server.shutdown()

    def recorded(self):
        return dict(self.server.recorded)

    def member_spent(self, member):
        return self.server.spent[member.slug]

    def close(self):
        if self.server is not None:
            self.server.shutdown()
            self.server.server_close()
            self.server = None


def fake_setup(_args):
    return (lambda stub, _work, _strategy, _label: FakeGatewayTarget(stub)), {"fake": "1"}


@contextlib.contextmanager
def fake_registered():
    audit.TARGETS["fake"] = {"setup": fake_setup, "needs": ()}
    try:
        yield
    finally:
        del audit.TARGETS["fake"]


class TargetsArgumentTest(unittest.TestCase):
    def parse(self, *argv):
        errors = io.StringIO()
        with contextlib.redirect_stderr(errors), self.assertRaises(SystemExit):
            audit.parse_args(["run", "--out", "x", *argv])
        return errors.getvalue()

    def test_garmr_is_the_default_target_and_needs_its_binary(self):
        self.assertIn("--garmr BIN is needed to audit garmr", self.parse())

    def test_an_unknown_target_is_refused(self):
        self.assertIn("--targets: choose from garmr, litellm, bifrost, agentgateway",
                      self.parse("--targets", "kong"))

    def test_litellm_needs_its_binary(self):
        self.assertIn("--litellm BIN (VENV/bin/litellm) is needed to audit litellm",
                      self.parse("--targets", "litellm"))

    def test_a_target_named_twice_is_refused(self):
        with fake_registered():
            self.assertIn("--targets: choose from", self.parse("--targets", "fake,fake"))

    def test_a_target_that_needs_no_database_runs_without_database_url(self):
        saved = os.environ.pop("DATABASE_URL", None)
        try:
            with fake_registered():
                args = audit.parse_args(["run", "--out", "x", "--targets", "fake"])
        finally:
            if saved is not None:
                os.environ["DATABASE_URL"] = saved
        self.assertEqual((args.targets, args.garmr), (["fake"], None))


class AnyTargetEndToEndTest(unittest.TestCase):
    """`audit.py run --targets fake` against the real stub: the calibration,
    a burst past a $1.00 cap refused with 429 and joined on the body ID,
    and the steady load, every line naming its target."""

    @classmethod
    def setUpClass(cls):
        FakeGatewayTarget.instances.clear()
        cls.folder = tempfile.TemporaryDirectory(prefix="audit-any-target-")
        cls.out = Path(cls.folder.name)
        argv = ["run", "--targets", "fake", "--out", str(cls.out), "--scenarios", "cache-heavy",
                "--strategies", "strict", "--burst", "100", "--steady", "20",
                "--concurrency", "4", "--members", "2"]
        with fake_registered(), contextlib.redirect_stderr(io.StringIO()):
            cls.status = audit.main(argv)
        cls.header, cls.lines = load(cls.out / "results.jsonl")

    @classmethod
    def tearDownClass(cls):
        cls.folder.cleanup()

    def line(self, kind, fmt):
        (found,) = [line for line in self.lines
                    if line["kind"] == kind and line.get("format") == fmt]
        return found

    def test_the_run_succeeds_and_names_its_target_on_every_line(self):
        self.assertEqual(self.status, 0)
        self.assertEqual(self.header["targets"], ["fake"])
        self.assertEqual(self.header["fake"], "1")
        self.assertNotIn("postgres", self.header)
        self.assertEqual({line["target"] for line in self.lines}, {"fake"})
        self.assertEqual(len(self.lines), 6, "calibration, burst and steady per format")

    def test_a_fresh_target_per_scenario_and_strategy_is_built_and_closed(self):
        self.assertEqual(len(FakeGatewayTarget.instances), 1)
        self.assertIsNone(FakeGatewayTarget.instances[0].server)

    def test_the_calibration_records_exactly_the_truth(self):
        for fmt in FORMATS:
            line = self.line("calibration", fmt)
            self.assertEqual((line["status"], line["joined"], line["exact"]), (200, True, True),
                             fmt)

    def test_the_burst_is_refused_by_the_targets_429_and_joined_without_the_header(self):
        for fmt in FORMATS:
            line = self.line("burst", fmt)
            self.assertEqual(line["requests"], 100, fmt)
            self.assertGreater(line["refused"], 0, fmt)
            self.assertEqual(line["failed"], 0, fmt)
            self.assertEqual(line["recorded"], line["admitted"], fmt)
            self.assertEqual((line["unjoined"], line["below_true"]), (0, 0), fmt)
            # One request at a time per member: past the cap by under one.
            self.assertLess(line["spent_micros"],
                            line["cap_micros"] + line["largest_charge_micros"], fmt)

    def test_the_steady_load_is_joined_and_recorded_at_its_true_cost(self):
        for fmt in FORMATS:
            line = self.line("steady", fmt)
            self.assertEqual((line["admitted"], line["joined"], line["unjoined"]), (20, 20, 0),
                             fmt)
            self.assertEqual(line["exact"], 20, fmt)

    def test_a_target_without_a_ledger_writes_no_ledger_line(self):
        self.assertFalse([line for line in self.lines if line["kind"] == "ledger"])

    def as_garmr(self, lines):
        return [{**line, "target": "garmr"} for line in lines]

    def test_the_report_refuses_a_results_file_with_no_garmr_lines(self):
        with self.assertRaisesRegex(AuditError, "no Garmr measurement lines"):
            render(self.header, self.lines, None)

    def test_report_never_touches_the_doc_for_a_results_file_with_no_garmr_lines(self):
        doc = self.out / "audit.md"
        original = f"before\n{DOC_START}\n\nold results\n\n{DOC_END}\nafter\n"
        doc.write_text(original, encoding="utf-8")
        with contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()) as err:
            status = audit.main(["report", str(self.out / "results.jsonl"), "--doc", str(doc)])
        self.assertEqual(status, 1)
        self.assertIn("no Garmr measurement lines", err.getvalue())
        self.assertEqual(doc.read_text(encoding="utf-8"), original)

    def test_the_report_tables_garmr_alone_and_names_the_others(self):
        text, _ = render(self.header, self.as_garmr(self.lines) + self.lines, None)
        self.assertIn("\n\nAlso measured, not tabled here: fake (", text)
        self.assertIn(").\n\n#### Acceptance", text)
        self.assertNotIn("\n\n\n", text)

    def test_another_targets_failing_lines_never_decide_garmrs_criteria(self):
        failing = [{**line, "failed": line["requests"], "admitted": 0, "refused": 0}
                   if line["kind"] in ("burst", "steady") else line for line in self.lines]
        failing.append({"target": "fake", "scenario": "cache-heavy", "strategy": "strict",
                        "kind": "ledger", "admitted": 1, "settles": 0, "unsettled_holds": 1,
                        "mismatched_counters": 3})
        _, met = render(self.header, self.as_garmr(self.lines) + failing, None)
        _, garmr_met = render(self.header, self.as_garmr(failing), None)
        self.assertTrue(met)
        self.assertFalse(garmr_met, "the same lines as Garmr's do fail")


class TargetAwareCompareTest(unittest.TestCase):
    def test_lines_of_different_targets_are_never_paired(self):
        garmr = calibration_line()
        other = calibration_line(target="litellm", recorded_micros=1, exact=False)
        agreed, notes, _, _ = compare_lines(({}, [garmr, other]), [garmr, other])
        self.assertEqual((agreed, notes), (True, []))

    def test_a_target_missing_from_the_later_run_is_named(self):
        other = calibration_line(target="litellm")
        agreed, notes, _, _ = compare_lines(({}, [calibration_line(), other]),
                                            [calibration_line()])
        self.assertFalse(agreed)
        self.assertIn("litellm cache-heavy strict messages: not in the later run", notes)

    def test_part_one_lines_without_a_target_are_garmrs(self):
        agreed, _, _, _ = compare_lines(({}, [calibration_line()]),
                                        [calibration_line(target="garmr")])
        self.assertTrue(agreed)


class LiteLLMPricesTest(unittest.TestCase):
    """Gateway Audit Part Two, step C: LiteLLM is given the stub's prices,
    the catalogs' rates per million tokens as its own rates per token."""

    def test_anthropic_rates_are_the_catalogs_per_token(self):
        info = model_info("anthropic_messages", catalog_entry("anthropic_messages",
                                                               "claude-opus-5-5"))
        self.assertEqual(info, {
            "input_cost_per_token": 4e-06,
            "output_cost_per_token": 2e-05,
            "cache_creation_input_token_cost": 5e-06,
            "cache_creation_input_token_cost_above_1hr": 8e-06,
            "cache_read_input_token_cost": 2e-07,
            "max_input_tokens": 1_000_000,
            "max_output_tokens": 128_000,
        })

    def test_openai_rates_are_the_default_tiers_per_token(self):
        info = model_info("openai_chat", catalog_entry("openai_chat", "gpt-6-astra"))
        self.assertEqual(info, {
            "input_cost_per_token": 1e-05,
            "output_cost_per_token": 5e-05,
            "cache_read_input_token_cost": 1e-06,
            "cache_creation_input_token_cost": 1.25e-05,
            "max_input_tokens": 1_050_000,
            "max_output_tokens": 128_000,
        })

    def test_a_model_the_catalog_lacks_is_refused(self):
        with self.assertRaisesRegex(AuditError, "no catalog prices no-such-model"):
            catalog_entry("openai_chat", "no-such-model")

    def test_each_format_routes_to_the_stub_with_its_providers_prefix(self):
        messages = litellm_model("anthropic_messages", "claude-opus-5-5", "http://127.0.0.1:9")
        chat = litellm_model("openai_chat", "gpt-6-astra", "http://127.0.0.1:9")
        self.assertEqual(messages["model_name"], "claude-opus-5-5")
        self.assertEqual(messages["litellm_params"], {
            "model": "anthropic/claude-opus-5-5", "api_base": "http://127.0.0.1:9",
            "api_key": STUB_PROVIDER_KEY})
        self.assertEqual(chat["litellm_params"], {
            "model": "openai/gpt-6-astra", "api_base": "http://127.0.0.1:9/v1",
            "api_key": STUB_PROVIDER_KEY})
        self.assertEqual(chat["model_info"]["input_cost_per_token"], 1e-05)

    def test_the_model_list_has_each_scenario_model_once(self):
        listed = model_list("http://127.0.0.1:9")
        self.assertEqual([entry["model_name"] for entry in listed],
                         ["claude-opus-5-5", "gpt-6-astra"])

    def test_the_version_is_pinned_with_hashes_in_the_lock_file(self):
        lock = LOCK_FILE.read_text(encoding="utf-8")
        self.assertIn(f"litellm=={LITELLM_VERSION} \\\n", lock)
        self.assertNotRegex(lock, r"(?m)^litellm==1\.82\.[78] ")
        for requirement in (line for line in lock.splitlines() if re.match(r"[a-z0-9]", line)):
            self.assertRegex(requirement, r"^[a-z0-9._-]+(\[[a-z0-9,_-]+\])?==\S+ \\$",
                             "every requirement pinned exactly, its hashes below it")
        self.assertNotIn("--hash=sha256:\n", lock)
        requirements = [line for line in lock.splitlines() if re.match(r"[a-z0-9]", line)]
        found = re.findall(r"(?m)^([a-z0-9][^ \n]*) \\\n((?:    --hash=\S*(?: \\)?\n)*)", lock)
        self.assertEqual(len(found), len(requirements))
        for name, hashes in found:
            self.assertRegex(hashes, r"--hash=sha256:[0-9a-f]{64}\b",
                             f"{name} has at least one sha256 hash")

    def test_the_lock_has_the_prisma_cli_litellms_database_needs(self):
        # LiteLLM 1.113.4 exits at start when DATABASE_URL is set and the
        # Prisma CLI is neither on PATH nor importable (proxy_cli.py,
        # prisma_cli_available): `litellm[proxy]` alone doesn't bring it.
        lock = LOCK_FILE.read_text(encoding="utf-8")
        self.assertRegex(lock, r"(?m)^prisma==\S+ \\$")


    def test_the_price_check_needs_litellms_python(self):
        import subprocess
        check = Path(__file__).resolve().parent / "litellm_prices.py"
        done = subprocess.run([sys.executable, "-I", str(check)], capture_output=True, text=True,
                              timeout=60, check=False)
        if done.returncode != 2:
            self.skipTest("this Python has litellm installed")
        self.assertIn("requirements.txt", done.stderr)

# --- LiteLLM's target (step C part 2), against a fake LiteLLM ---

# A fake `litellm` proxy: run as `litellm --config FILE --host H --port P
# --num_workers 1`, as LiteLLMTarget starts the real one. It serves the
# routes the target uses (liveliness, /key/generate with the master key and
# a custom `key`), forwards both formats to the stub its config names,
# refuses a key whose spend has reached its max_budget with 422
# budget_exceeded (one request per key at a time), charges each answer the
# stub's true cost as a float in dollars, and on SIGTERM writes what
# LiteLLM's tables would hold to $FAKE_LITELLM_TABLES, the file FakeDatabase
# reads. It records how it was started in $FAKE_LITELLM_TABLES.argv.
FAKE_LITELLM = r"""
import hashlib, http.client, http.server, json, os, signal, sys, threading, urllib.parse
from decimal import Decimal
from fractions import Fraction
args = sys.argv[1:]
config = json.load(open(args[args.index("--config") + 1]))
port = int(args[args.index("--port") + 1])
tables = os.environ["FAKE_LITELLM_TABLES"]
json.dump({"argv": args, "general_settings": config["general_settings"],
           "database_url": os.environ.get("DATABASE_URL")}, open(tables + ".argv", "w"))
master = os.environ["LITELLM_MASTER_KEY"]
bases = {m["model_name"]: m["litellm_params"]["api_base"] for m in config["model_list"]}
truth = os.environ["FAKE_LITELLM_TRUTH"]
keys, logs, lock = {}, [], threading.Lock()

def true_cost(request_id):
    for text in open(truth, encoding="utf-8"):
        line = json.loads(text)
        if line["request_id"] == request_id and line.get("cost_usd") is not None:
            return float(Fraction(line["cost_usd"]))
    return None

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        self.answer(200 if self.path == "/health/liveliness" else 404, b'"I\'m alive!"')
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if self.path == "/key/generate":
            if self.headers.get("authorization") != "Bearer " + master:
                return self.answer(401, b"{}")
            data = json.loads(body)
            keys[hashlib.sha256(data["key"].encode()).hexdigest()] = {
                "max_budget": data["max_budget"], "spend": 0.0, "lock": threading.Lock(),
                "duration": data["budget_duration"]}
            return self.answer(200, json.dumps({"key": data["key"]}).encode())
        key = self.headers.get("x-api-key") or self.headers.get("authorization", "")[7:]
        token = hashlib.sha256(key.encode()).hexdigest()
        entry = keys.get(token)
        if entry is None:
            return self.answer(401, b"{}")
        with entry["lock"]:
            if entry["spend"] >= entry["max_budget"]:
                return self.answer(422, b'{"error":{"type":"budget_exceeded","code":"422"}}')
            base = urllib.parse.urlsplit(bases[json.loads(body)["model"]])
            upstream = http.client.HTTPConnection(base.hostname, base.port, timeout=30)
            headers = {"content-type": "application/json"}
            path = self.path
            if path == "/v1/messages":
                headers["anthropic-version"] = "2023-06-01"
            upstream.request("POST", path, body=body, headers=headers)
            response = upstream.getresponse()
            answer = response.read()
            found = {k.lower(): v for k, v in response.getheaders()}
            upstream.close()
            request_id = found.get("request-id") or found.get("x-request-id")
            cost = true_cost(request_id) if response.status == 200 else None
            if cost is not None:
                entry["spend"] += cost
                with lock:
                    logs.append({"id": request_id.replace("req_stub", "msg_stub" if path ==
                                 "/v1/messages" else "chatcmpl-stub"),
                                 "spend": repr(cost), "api_key": token, "status": "success"})
        self.answer(response.status, answer)
        if os.environ.get("FAKE_LITELLM_DIE_AFTER_FIRST"):
            os._exit(3)
    def answer(self, status, body):
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("x-litellm-call-id", "not-a-stub-id")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass

class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 256

def write():
    with lock:
        snapshot = {"logs": list(logs), "spend": {t: repr(e["spend"]) for t, e in keys.items()},
                    "durations": sorted({e["duration"] for e in keys.values()})}
        with open(tables + ".tmp", "w") as out:
            json.dump(snapshot, out)
        os.replace(tables + ".tmp", tables)

def writer():
    # LiteLLM's spend writer: a batch every interval, never at shutdown.
    # FAKE_LITELLM_CHURN: every batch writes one more log, so it never settles.
    import time
    while True:
        time.sleep(float(os.environ.get("FAKE_LITELLM_BATCH_SECONDS", "0.02")))
        if os.environ.get("FAKE_LITELLM_CHURN"):
            with lock:
                logs.append({"id": "churn", "spend": "0", "api_key": "", "status": "success"})
        write()

server = Server(("127.0.0.1", port), Handler)
threading.Thread(target=writer, daemon=True).start()
signal.signal(signal.SIGTERM, lambda *_: os._exit(int(os.environ.get("FAKE_LITELLM_EXIT", "0"))))
server.serve_forever()
"""


class FakeDatabase:
    """LiteLLMDatabase's interface over the fake LiteLLM's tables file,
    which its spend writer rewrites every batch."""

    def __init__(self, tables):
        self.tables, self.created, self.dropped = tables, False, False

    def create(self):
        self.created = True

    def url(self):
        return "postgres://fake-only@127.0.0.1:9/litellm"

    def read(self):
        return json.loads(Path(self.tables).read_text(encoding="utf-8"))

    def spend_logs(self):
        return self.read()["logs"]

    def key_spend(self, token):
        return self.read()["spend"].get(token, "0")

    def written(self, tokens):
        try:
            tables = self.read()
        except (OSError, ValueError):
            return None
        return len(tables["logs"]), tuple(tables["spend"].get(t, "0") for t in tokens)

    def drop(self):
        self.dropped = True


class LiteLLMPiecesTest(unittest.TestCase):
    def test_a_float_spend_reads_in_micro_dollars_rounded_up_past_its_noise(self):
        self.assertEqual(usd_text_micros("0.0013499999999999999"), 1350)
        self.assertEqual(usd_text_micros(repr(0.1 + 0.2)), 300000)
        self.assertEqual(usd_text_micros("0.0013504"), 1351)
        self.assertEqual(usd_text_micros("0.0013500000001"), 1350)
        self.assertEqual(usd_text_micros("0.0013500011"), 1351)
        self.assertEqual(usd_text_micros("0"), 0)
        for bad in ("NaN-ish", None, "Infinity", "-0.5"):
            self.assertIsNone(usd_text_micros(bad), bad)

    def test_a_key_is_found_under_its_sha256_as_litellm_hashes_it(self):
        self.assertEqual(key_token("sk-abc"),
                         "1460db1b6902f8b1fc2a40d9381a24d0fd22c3bc1b2c6f999c521da73776fbe0")

    def test_spend_logs_join_on_the_stub_answer_id_and_charge_the_keys_member(self):
        alice, bob = Member("alice", "1.00"), Member("bob", "1.00")
        rows = [
            {"id": "msg_stub00000000000000000001", "spend": "0.25",
             "api_key": key_token(alice.key), "status": "success"},
            {"id": "chatcmpl-stub00000000000000000002", "spend": "0.000001",
             "api_key": key_token(bob.key), "status": "failure"},
            {"id": "chatcmpl-stub00000000000000000003", "spend": "0.5",
             "api_key": "someone-else", "status": None},
            {"id": "litellm-own-id", "spend": "1", "api_key": key_token(alice.key)},
            {"id": "msg_stub00000000000000000004x", "spend": "1", "api_key": key_token(alice.key)},
            {"id": "msg_stub00000000000000000005", "spend": "bad", "api_key": key_token(bob.key)},
        ]
        self.assertEqual(recorded_from_rows(rows, [alice, bob]), {
            "req_stub00000000000000000001": Recorded(250000, [], "alice"),
            "req_stub00000000000000000002": Recorded(1, ["status_failure"], "bob"),
            "req_stub00000000000000000003": Recorded(500000, [], None),
        })

    def test_strict_is_the_strictest_documented_mode_and_loose_the_default(self):
        self.assertEqual(MODES["strict"][1], {"fail_closed_budget_enforcement": True})
        self.assertEqual(MODES["loose"][1], {})
        for _, settings in MODES.values():
            self.assertNotIn("disable_budget_reservation", settings)
        self.assertEqual(LITELLM_REFUSAL_STATUSES, frozenset({422}))

    def test_the_config_takes_its_secrets_from_the_environment(self):
        config = litellm_config("http://127.0.0.1:9", MODES["strict"][1])
        self.assertEqual(config["general_settings"], {
            "master_key": "os.environ/LITELLM_MASTER_KEY",
            "database_url": "os.environ/DATABASE_URL",
            "fail_closed_budget_enforcement": True})
        self.assertEqual([m["model_name"] for m in config["model_list"]],
                         ["claude-opus-5-5", "gpt-6-astra"])

    def test_the_database_sql_reads_litellms_own_tables(self):
        self.assertIn('FROM "LiteLLM_SpendLogs"', LiteLLMDatabase.SPEND_LOGS)
        self.assertIn("spend::text", LiteLLMDatabase.SPEND_LOGS)
        self.assertIn('FROM "LiteLLM_VerificationToken" WHERE token = :\'token\'',
                      LiteLLMDatabase.KEY_SPEND)

    def test_a_password_left_to_pgpassword_goes_into_litellms_url_only(self):
        saved = os.environ.get("PGPASSWORD")
        os.environ["PGPASSWORD"] = "p@ss word"
        try:
            pg = audit.Postgres("postgres://garmr@127.0.0.1:5432/garmr?sslmode=disable")
        finally:
            if saved is None:
                del os.environ["PGPASSWORD"]
            else:
                os.environ["PGPASSWORD"] = saved
        database = LiteLLMDatabase(pg, "x")
        self.assertEqual(database.url(), "postgres://garmr:p%40ss%20word@127.0.0.1:5432/"
                         f"{database.name}?sslmode=disable")
        with_password = LiteLLMDatabase(audit.Postgres("postgres://u:pw@h/db"), "x")
        self.assertEqual(with_password.url(), f"postgres://u:pw@h/{with_password.name}")

    def test_the_database_is_named_per_label_and_process_with_no_hyphen(self):
        class Fake:
            admin_database = "postgres"
        name = LiteLLMDatabase(Fake(), "litellm-cache-heavy-strict").name
        self.assertTrue(name.startswith("litellm_audit_litellm_cache_heavy_strict_"))
        self.assertNotIn("-", name)


@contextlib.contextmanager
def litellm_registered(work, **environment):
    """`litellm` in TARGETS, built on the fake LiteLLM and FakeDatabase,
    with no flush wait (the fake writes its tables when stopped)."""
    binary = Path(work) / "litellm"
    binary.write_text(f"#!{sys.executable}\n" + FAKE_LITELLM, encoding="utf-8")
    binary.chmod(0o755)
    made = []

    def setup(_args):
        def make(stub, target_work, strategy, label):
            tables = Path(target_work) / "tables.json"
            target = LiteLLMTarget(binary, FakeDatabase(tables), stub.url, Path(target_work),
                                   strategy, label, flush_wait=0, settled=0.2,
                                   deadline=5, environment={
                                       "FAKE_LITELLM_TABLES": str(tables),
                                       "FAKE_LITELLM_TRUTH": str(stub.truth),
                                       **environment})
            made.append(target)
            return target
        return make, {"litellm": LITELLM_VERSION}

    saved = audit.TARGETS["litellm"]
    audit.TARGETS["litellm"] = {"setup": setup, "needs": ()}
    try:
        yield made
    finally:
        audit.TARGETS["litellm"] = saved


class LiteLLMEndToEndTest(unittest.TestCase):
    """`audit.py run --targets litellm` against the real stub, with the fake
    LiteLLM in LiteLLM's place: keys made through /key/generate with a
    daily budget, refusals on 422, spend read back through the database
    interface and joined on the stub's answer IDs."""

    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.out = Path(cls.temp.name) / "out"
        argv = ["run", "--targets", "litellm", "--out", str(cls.out), "--scenarios",
                "cache-heavy", "--strategies", "strict", "--burst", "80", "--steady", "12",
                "--concurrency", "4", "--members", "3"]
        with litellm_registered(cls.temp.name) as cls.made, \
                contextlib.redirect_stderr(io.StringIO()):
            cls.status = audit.main(argv)
        cls.lines = [json.loads(text) for text in
                     (cls.out / "results.jsonl").read_text(encoding="utf-8").splitlines()]
        cls.started = json.loads(
            (cls.out / "work-litellm-cache-heavy-strict" / "tables.json.argv").read_text())

    @classmethod
    def tearDownClass(cls):
        cls.temp.cleanup()

    def line(self, kind, fmt):
        return next(line for line in self.lines
                    if line.get("kind") == kind and line.get("format") == fmt)

    def test_the_run_succeeds_and_names_litellm_in_every_line(self):
        self.assertEqual(self.status, 0)
        self.assertEqual({line["target"] for line in self.lines[1:]}, {"litellm"})
        self.assertEqual(self.lines[0]["litellm"], LITELLM_VERSION)

    def test_it_starts_one_worker_on_loopback_in_the_strategys_mode(self):
        argv = self.started["argv"]
        self.assertEqual(argv[argv.index("--host") + 1], "127.0.0.1")
        self.assertEqual(argv[argv.index("--num_workers") + 1], "1")
        self.assertTrue(self.started["general_settings"]["fail_closed_budget_enforcement"])
        self.assertEqual(self.started["database_url"], "postgres://fake-only@127.0.0.1:9/litellm")

    def test_calibration_is_exact_in_both_formats(self):
        for fmt in FORMATS:
            line = self.line("calibration", fmt)
            self.assertTrue(line["exact"], line)

    def test_the_burst_is_refused_on_422_and_its_spend_read_back(self):
        for fmt in FORMATS:
            line = self.line("burst", fmt)
            self.assertGreater(line["refused"], 0, line)
            self.assertEqual(line["failed"], 0, line)
            self.assertEqual(line["unjoined"], 0, line)
            self.assertGreaterEqual(line["spent_micros"], line["cap_micros"], line)
            self.assertEqual(line["recorded"], line["admitted"], line)

    def test_steady_requests_join_and_are_exact(self):
        for fmt in FORMATS:
            line = self.line("steady", fmt)
            self.assertEqual(line["unjoined"], 0, line)
            self.assertEqual(line["exact"], line["joined"], line)

    def test_every_key_had_a_daily_budget_and_the_database_was_dropped(self):
        tables = json.loads(
            (self.out / "work-litellm-cache-heavy-strict" / "tables.json").read_text())
        self.assertEqual(tables["durations"], ["1d"])
        self.assertTrue(all(t.database.created and t.database.dropped for t in self.made))


class LiteLLMStopTest(unittest.TestCase):
    """stop() never reads a partial ledger: a LiteLLM gone early, or a spend
    writer that never settles, fails the run."""

    def run_litellm(self, **environment):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp) / "out"
            argv = ["run", "--targets", "litellm", "--out", str(out), "--scenarios",
                    "cache-heavy", "--strategies", "loose", "--formats", "chat", "--burst", "4",
                    "--steady", "2", "--concurrency", "2", "--members", "1"]
            errors = io.StringIO()
            with litellm_registered(temp, **environment) as made, \
                    contextlib.redirect_stderr(errors):
                status = audit.main(argv)
            orphans = [t for t in made if t.process is not None]
            return status, errors.getvalue(), orphans

    def test_a_litellm_that_exited_early_fails_the_run(self):
        status, errors, orphans = self.run_litellm(FAKE_LITELLM_DIE_AFTER_FIRST="1")
        self.assertEqual(status, 1)
        self.assertIn("LiteLLM exited", errors)
        self.assertEqual(orphans, [])

    def test_a_spend_writer_that_never_settles_fails_the_run(self):
        status, errors, _ = self.run_litellm(FAKE_LITELLM_BATCH_SECONDS="0.02",
                                             FAKE_LITELLM_CHURN="1")
        self.assertEqual(status, 1)
        self.assertIn("still being written after 5 s", errors)


# --- Bifrost (step D) ---


class BifrostRecordingHandler(http.server.BaseHTTPRequestHandler):
    """Answers like Bifrost: the stub's body with Bifrost's own request ID
    in x-bifrost-request-id, on Bifrost's paths only."""

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        self.server.seen.append((self.path, self.headers.get("x-api-key"),
                                 self.headers.get("authorization")))
        if self.path not in ("/anthropic/v1/messages", "/v1/chat/completions"):
            self.send_response(405)
            self.send_header("content-length", "0")
            self.end_headers()
            return
        body = anthropic_json() if self.path.startswith("/anthropic") else (
            b'{"id":"chatcmpl-stub00000000000000000002","usage":{}}')
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("x-bifrost-request-id", f"bf-{len(self.server.seen)}")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


class BifrostClientTest(unittest.TestCase):
    def setUp(self):
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), BifrostRecordingHandler)
        self.server.seen = []
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()

    def test_each_format_goes_to_bifrosts_path_with_the_harness_auth_header(self):
        joins = {}
        client = BifrostClient("127.0.0.1", self.server.server_address[1], joins,
                               threading.Lock())
        member = BifrostMember("alice", "1.00")
        try:
            messages = client.send(member, "messages", b"{}")
            chat = client.send(member, "chat", b"{}")
        finally:
            client.close()
        self.assertEqual((messages.status, chat.status), (200, 200))
        self.assertEqual(self.server.seen, [
            ("/anthropic/v1/messages", member.key, None),
            ("/v1/chat/completions", None, f"Bearer {member.key}"),
        ])
        self.assertEqual(joins, {"bf-1": REQ, "bf-2": "req_stub00000000000000000002"})

    def test_the_shared_formats_keep_their_own_paths(self):
        client = BifrostClient("127.0.0.1", self.server.server_address[1], {}, threading.Lock())
        try:
            client.send(BifrostMember("alice", "1.00"), "messages", b"{}")
        finally:
            client.close()
        self.assertEqual(audit.FORMATS["messages"]["path"], "/v1/messages")

    def test_bifrost_refuses_over_budget_with_402(self):
        self.assertEqual(BIFROST_REFUSAL_STATUSES, frozenset({402}))


class BifrostPiecesTest(unittest.TestCase):
    def test_a_members_key_is_a_bifrost_virtual_key(self):
        member = BifrostMember("burst-chat", "1.00")
        self.assertRegex(member.key, r"^sk-bf-[0-9a-f]{64}$")
        self.assertEqual((member.key_id, member.budget_id), ("vk-burst-chat", "budget-burst-chat"))

    def test_the_image_is_pinned_by_digest(self):
        self.assertRegex(BIFROST_IMAGE, r"^maximhq/bifrost@sha256:[0-9a-f]{64}$")

    def test_both_strategies_run_bifrosts_one_documented_mode(self):
        self.assertEqual(BIFROST_MODES["strict"], BIFROST_MODES["loose"])

    def test_prices_are_the_catalogs_per_token_rates_for_each_scenario_model(self):
        overrides = bifrost_pricing_overrides()
        self.assertEqual([o["pattern"] for o in overrides], ["claude-opus-5-5", "gpt-6-astra"])
        for override in overrides:
            self.assertEqual((override["scope_kind"], override["match_type"]), ("global", "exact"))
            self.assertIn("chat_completion", override["request_types"])
            self.assertIn("responses", override["request_types"])
        claude = json.loads(overrides[0]["pricing_patch"])
        entry = catalog_entry("anthropic_messages", "claude-opus-5-5")
        self.assertEqual(claude["input_cost_per_token"], per_token(entry["input"]))
        self.assertEqual(claude["cache_creation_input_token_cost_above_1hr"],
                         per_token(entry["cache_write_1h"]))
        self.assertNotIn("max_input_tokens", claude)

    def test_the_config_governs_every_member_and_keeps_requests_on_the_stubs_endpoints(self):
        alice, bob = BifrostMember("alice", "1.00"), BifrostMember("bob", "0.25")
        config = bifrost_config("http://127.0.0.1:9", [alice, bob])
        self.assertTrue(config["client"]["enforce_auth_on_inference"])
        self.assertEqual(config["client"]["compat"], {
            "force_reasoning_only_models_to_responses": False,
            "convert_chat_to_responses": False})
        for name in ("openai", "anthropic"):
            provider = config["providers"][name]
            self.assertEqual(provider["network_config"]["base_url"], "http://127.0.0.1:9")
            self.assertEqual(provider["keys"][0]["value"], "env.STUB_PROVIDER_KEY")
        governance = config["governance"]
        self.assertEqual([(k["id"], k["value"]) for k in governance["virtual_keys"]],
                         [("vk-alice", alice.key), ("vk-bob", bob.key)])
        self.assertEqual(governance["budgets"], [
            {"id": "budget-alice", "max_limit": 1.0, "reset_duration": "1d",
             "virtual_key_id": "vk-alice"},
            {"id": "budget-bob", "max_limit": 0.25, "reset_duration": "1d",
             "virtual_key_id": "vk-bob"},
        ])
        self.assertNotIn(STUB_PROVIDER_KEY, json.dumps(config))

    def test_logs_join_through_bifrosts_request_id_and_charge_the_keys_member(self):
        alice = BifrostMember("alice", "1.00")
        rows = [
            {"id": "bf-1", "cost": "0.00036", "status": "success", "virtual_key_id": "vk-alice"},
            {"id": "bf-2", "cost": "0.1", "status": "error", "virtual_key_id": "vk-alice"},
            {"id": "bf-3", "cost": "0.5", "status": "success", "virtual_key_id": "vk-other"},
            {"id": "bf-unseen", "cost": "1", "status": "success", "virtual_key_id": "vk-alice"},
            {"id": "bf-4", "cost": "bad", "status": "success", "virtual_key_id": "vk-alice"},
        ]
        joins = {"bf-1": "req_stub00000000000000000001", "bf-2": "req_stub00000000000000000002",
                 "bf-3": "req_stub00000000000000000003", "bf-4": "req_stub00000000000000000004"}
        self.assertEqual(bifrost_recorded(rows, joins, [alice]), {
            "req_stub00000000000000000001": Recorded(360, [], "alice"),
            "req_stub00000000000000000003": Recorded(500000, [], None),
        })

    def test_its_stores_are_read_from_a_copy_with_their_write_ahead_log(self):
        with tempfile.TemporaryDirectory() as folder:
            folder = Path(folder)
            import sqlite3
            connection = sqlite3.connect(folder / "config.db")
            connection.execute("PRAGMA journal_mode=WAL")
            connection.execute("CREATE TABLE governance_budgets (id TEXT, current_usage REAL)")
            connection.execute("INSERT INTO governance_budgets VALUES ('budget-alice', 0.001096)")
            connection.commit()
            rows = read_sqlite(folder, "config.db", BifrostTarget.BUDGETS)
            connection.close()
            self.assertEqual(rows, [{"id": "budget-alice", "current_usage": "0.001096"}])
            self.assertEqual(read_sqlite(folder, "missing.db", "SELECT 1"), [])

    def test_bifrost_needs_docker(self):
        saved = os.environ.get("PATH")
        os.environ["PATH"] = "/nonexistent"
        errors = io.StringIO()
        try:
            with contextlib.redirect_stderr(errors), self.assertRaises(SystemExit):
                audit.parse_args(["run", "--out", "x", "--targets", "bifrost"])
        finally:
            os.environ["PATH"] = saved
        self.assertIn("docker is needed to audit bifrost", errors.getvalue())


# A stand-in for `docker` running Bifrost: `run -d` starts a fake Bifrost
# (FAKE_BIFROST below) on APP_PORT with the mounted app directory, `stop`
# sends it SIGTERM (it writes its SQLite stores then, as Bifrost's are
# written by then), `logs` prints its log, `rm -f` kills it, and `run --rm`
# (the cleanup) removes the app directory's files. Its state (pids, logs,
# the argv of each run) is kept beside the script.
FAKE_DOCKER = r"""
import json, os, signal, subprocess, sys, time
from pathlib import Path
here = Path(sys.argv[0]).resolve().parent
args = sys.argv[1:]
state = here / "docker-state"
state.mkdir(exist_ok=True)
def value(flag):
    return args[args.index(flag) + 1]
if args[0] == "run" and "--rm" in args:
    mount = value("-v").split(":")[0]
    for child in Path(mount).iterdir():
        child.unlink()
    sys.exit(0)
if args[0] == "run":
    name = value("--name")
    mount = value("-v").split(":")[0]
    env = {}
    for i, a in enumerate(args):
        if a == "-e":
            k, _, v = args[i + 1].partition("=")
            env[k] = v if _ else os.environ[k]
    (state / (name + ".argv")).write_text(json.dumps({"argv": args, "env_names": sorted(env)}))
    log = open(state / (name + ".log"), "wb")
    fake = os.environ.get("FAKE_DOCKER_GATEWAY", "bifrost")
    child = subprocess.Popen([sys.executable, "-I", str(here / f"fake_{fake}.py"), mount],
                             env={**os.environ, **env}, stdout=log, stderr=subprocess.STDOUT,
                             start_new_session=True)
    (state / (name + ".pid")).write_text(str(child.pid))
    print("container-id")
    sys.exit(0)
name = args[-1]
pid_file = state / (name + ".pid")
if args[0] == "logs":
    sys.stdout.write((state / (name + ".log")).read_text())
    sys.exit(0)
if args[0] in ("stop", "rm"):
    if pid_file.exists():
        pid = int(pid_file.read_text())
        try:
            os.kill(pid, signal.SIGTERM if args[0] == "stop" else signal.SIGKILL)
            for _ in range(200):
                os.kill(pid, 0)
                time.sleep(0.05)
        except ProcessLookupError:
            pass
        if args[0] == "rm":
            pid_file.unlink()
    sys.exit(0)
sys.exit(1)
"""

# Bifrost as far as the target sees it: virtual keys and budgets from
# config.json, a request refused with 402 once its key's usage reaches the
# budget (checked before, charged after, as Bifrost documents, but one
# request per key at a time so the test is deterministic), forwarded
# to the stub and charged its true cost (FAKE_BIFROST_TRUTH), its own
# request ID in x-bifrost-request-id, the budgets API behind the setup
# token, and its SQLite stores written at SIGTERM.
FAKE_BIFROST = r"""
import http.client, http.server, json, os, signal, sqlite3, sys, threading, urllib.parse, uuid
from fractions import Fraction
from pathlib import Path
app = Path(sys.argv[1])
config = json.loads((app / "config.json").read_text())
port = int(os.environ["APP_PORT"])
assert os.environ["APP_HOST"] == "127.0.0.1"
token = os.environ["BIFROST_SETUP_TOKEN"]
truth = os.environ["FAKE_BIFROST_TRUTH"]
base = urllib.parse.urlsplit(config["providers"]["openai"]["network_config"]["base_url"])
assert config["providers"]["openai"]["keys"][0]["value"] == "env.STUB_PROVIDER_KEY"
assert os.environ["STUB_PROVIDER_KEY"]
keys = {k["value"]: k["id"] for k in config["governance"]["virtual_keys"]}
budgets = {b["virtual_key_id"]: {"id": b["id"], "max": b["max_limit"], "used": 0.0,
                                  "serial": threading.Lock()}
           for b in config["governance"]["budgets"]}
logs, lock = [], threading.Lock()

def true_cost(request_id):
    for text in open(truth, encoding="utf-8"):
        line = json.loads(text)
        if line["request_id"] == request_id and line.get("cost_usd") is not None:
            return float(Fraction(line["cost_usd"]))
    return None

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        if self.path == "/health":
            return self.answer(200, b'{"status":"ok"}')
        if self.path == "/api/governance/budgets":
            if self.headers.get("x-bifrost-setup-token") != token:
                return self.answer(401, b"{}")
            with lock:
                found = [{"id": b["id"], "current_usage": b["used"]} for b in budgets.values()]
            return self.answer(200, json.dumps({"budgets": found}).encode())
        self.answer(404, b"{}")
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        routes = {"/anthropic/v1/messages": "/v1/messages",
                  "/v1/chat/completions": "/v1/chat/completions"}
        if self.path not in routes:
            return self.answer(405, b"")
        key = self.headers.get("x-api-key") or self.headers.get("authorization", "")[7:]
        vk = keys.get(key)
        if vk is None:
            return self.answer(401, b'{"type":"virtual_key_required"}')
        budget = budgets[vk]
        # One request per key at a time, so the test's burst is refused
        # whatever the threads' timing (real Bifrost checks before and
        # charges after with nothing held between).
        with budget["serial"]:
            return self.forward(body, routes, vk, budget)
    def forward(self, body, routes, vk, budget):
        with lock:
            if budget["used"] >= budget["max"]:
                return self.answer(402, b'{"type":"budget_exceeded"}')
        upstream = http.client.HTTPConnection(base.hostname, base.port, timeout=30)
        headers = {"content-type": "application/json", "anthropic-version": "2023-06-01"}
        upstream.request("POST", routes[self.path], body=body, headers=headers)
        response = upstream.getresponse()
        answer = response.read()
        found = {k.lower(): v for k, v in response.getheaders()}
        upstream.close()
        rid = str(uuid.uuid4())
        cost = true_cost(found.get("request-id") or found.get("x-request-id"))
        with lock:
            if cost is not None:
                budget["used"] += cost
            logs.append((rid, repr(cost or 0.0), "success" if response.status == 200 else "error", vk))
        self.answer(response.status, answer, rid)
    def answer(self, status, body, rid=None):
        self.send_response(status)
        self.send_header("content-type", "application/json")
        if rid:
            self.send_header("x-bifrost-request-id", rid)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass

class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 256

def write_stores(*_):
    with lock:
        db = sqlite3.connect(app / "config.db")
        db.execute("CREATE TABLE governance_budgets (id TEXT, current_usage REAL)")
        db.executemany("INSERT INTO governance_budgets VALUES (?, ?)",
                       [(b["id"], b["used"]) for b in budgets.values()])
        db.commit(); db.close()
        db = sqlite3.connect(app / "logs.db")
        db.execute("CREATE TABLE logs (id TEXT, cost REAL, status TEXT, virtual_key_id TEXT)")
        db.executemany("INSERT INTO logs VALUES (?, ?, ?, ?)", logs)
        db.commit(); db.close()
    os._exit(0)

signal.signal(signal.SIGTERM, write_stores)
print("successfully started bifrost", flush=True)
Server(("127.0.0.1", port), Handler).serve_forever()
"""


@contextlib.contextmanager
def bifrost_registered(work):
    """`bifrost` in audit.TARGETS made with the fake docker, which each
    target's truth file reaches through FAKE_BIFROST_TRUTH."""
    folder = Path(work) / "fake-docker"
    folder.mkdir()
    (folder / "fake_bifrost.py").write_text(FAKE_BIFROST, encoding="utf-8")
    docker = folder / "docker"
    docker.write_text(f"#!{sys.executable} -I\n" + FAKE_DOCKER, encoding="utf-8")
    docker.chmod(0o755)
    made = []

    def setup(_args):
        def make(stub, work_dir, strategy, label):
            target = BifrostTarget(docker, stub.url, work_dir, strategy, label, image="fake-image",
                                   settled=0.2, deadline=5,
                                   environment={"FAKE_BIFROST_TRUTH": str(stub.truth)})
            made.append(target)
            return target
        return make, {"bifrost": "fake"}

    saved = audit.TARGETS["bifrost"]
    audit.TARGETS["bifrost"] = {"setup": setup, "needs": ()}
    try:
        yield made, folder
    finally:
        audit.TARGETS["bifrost"] = saved


class BifrostEndToEndTest(unittest.TestCase):
    """`audit.py run --targets bifrost` against the real stub with the fake
    docker and Bifrost: virtual keys and budgets from config.json,
    refusals on 402, usage settled on the budgets API, and spend and
    per-request costs read from the stores left at stop, joined through
    Bifrost's own request IDs."""

    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.out = Path(cls.temp.name) / "out"
        argv = ["run", "--targets", "bifrost", "--out", str(cls.out), "--scenarios",
                "cache-heavy", "--strategies", "strict", "--burst", "80", "--steady", "12",
                "--concurrency", "4", "--members", "3"]
        with bifrost_registered(cls.temp.name) as (cls.made, cls.docker), \
                contextlib.redirect_stderr(io.StringIO()):
            cls.status = audit.main(argv)
        cls.lines = [json.loads(text) for text in
                     (cls.out / "results.jsonl").read_text(encoding="utf-8").splitlines()]
        cls.runs = [json.loads(path.read_text())
                    for path in (cls.docker / "docker-state").glob("*.argv")]

    @classmethod
    def tearDownClass(cls):
        cls.temp.cleanup()

    def line(self, kind, fmt):
        return next(line for line in self.lines
                    if line.get("kind") == kind and line.get("format") == fmt)

    def test_the_run_succeeds_and_names_bifrost_in_every_line(self):
        self.assertEqual(self.status, 0)
        self.assertEqual({line["target"] for line in self.lines[1:]}, {"bifrost"})

    def test_the_container_runs_on_loopback_with_its_secrets_passed_by_name(self):
        self.assertEqual(len(self.runs), 1)
        argv = self.runs[0]["argv"]
        self.assertIn("APP_HOST=127.0.0.1", argv)
        self.assertIn("STUB_PROVIDER_KEY", argv)
        self.assertIn("BIFROST_SETUP_TOKEN", argv)
        self.assertNotIn(STUB_PROVIDER_KEY, " ".join(argv))
        self.assertEqual(argv[-1], "fake-image")

    def test_calibration_is_exact_in_both_formats(self):
        for fmt in FORMATS:
            line = self.line("calibration", fmt)
            self.assertTrue(line["exact"], line)

    def test_the_burst_is_refused_on_402_and_its_spend_read_back(self):
        for fmt in FORMATS:
            line = self.line("burst", fmt)
            self.assertGreater(line["refused"], 0, line)
            self.assertEqual((line["failed"], line["unjoined"]), (0, 0), line)
            self.assertGreaterEqual(line["spent_micros"], line["cap_micros"], line)
            self.assertEqual(line["recorded"], line["admitted"], line)

    def test_steady_requests_join_and_are_exact(self):
        for fmt in FORMATS:
            line = self.line("steady", fmt)
            self.assertEqual(line["unjoined"], 0, line)
            self.assertEqual(line["exact"], line["joined"], line)

    def test_the_config_is_kept_and_the_app_directory_removed(self):
        work = self.out / "work-bifrost-cache-heavy-strict"
        self.assertTrue(list(work.glob("bifrost-config-*.json")))
        self.assertTrue(all(target.app_dir is None for target in self.made))


# agentgateway as far as the target sees it: keys and USD budgets from its
# config (JSON, which YAML reads), Bearer keys only, a request refused with
# 429 once its key's usage reaches the budget (charged after the response;
# one request per key at a time so the test is deterministic), forwarded to
# the stub at hostOverride and charged its true cost in nano-dollars
# (FAKE_BIFROST_TRUTH, shared with the Bifrost fake), its budgets on an
# admin API (FAKE_AGW_ADMIN_PORT), and its SQLite database written at
# SIGTERM.
FAKE_AGENTGATEWAY = r"""
import hashlib, http.client, http.server, json, os, signal, sqlite3, sys, threading
from fractions import Fraction
from pathlib import Path
data = Path(sys.argv[1])
config = json.loads((data / "config.yaml").read_text())
assert config["config"]["database"]["url"] == "sqlite:///data/agentgateway.db"
port = config["gateways"]["default"]["port"]
truth = os.environ["FAKE_BIFROST_TRUTH"]
models = {m["name"]: m["params"]["hostOverride"] for m in config["llm"]["models"]}
assert all(m["params"]["apiKey"] == "$STUB_PROVIDER_KEY" for m in config["llm"]["models"])
assert os.environ["STUB_PROVIDER_KEY"]
policy = config["llm"]["policies"]["apiKey"]
assert policy["mode"] == "strict"
keys = {}
for entry in policy["keys"]:
    (budget,) = entry["budgets"]
    assert budget["onBudgetExceeded"] == "Block" and budget["limit"]["unit"] == "USD"
    keys[entry["key"]] = {"name": entry["metadata"]["name"], "budget": budget["name"],
                          "limit": int(round(budget["limit"]["amount"] * 1e9)), "used": 0,
                          "serial": threading.Lock()}
logs, lock = [], threading.Lock()

def true_nanos(request_id):
    for text in open(truth, encoding="utf-8"):
        line = json.loads(text)
        if line["request_id"] == request_id and line.get("cost_usd") is not None:
            return Fraction(line["cost_usd"]) * 10**9
    return None

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        if self.server.admin and self.path == "/api/budgets/status":
            with lock:
                found = [{"apiKeyName": k["name"], "name": k["budget"],
                          "usage": {"used": str(Fraction(k["used"], 10**9))}}
                         for k in keys.values()]
            return self.answer(200, json.dumps({"budgets": found}).encode())
        self.answer(404, b"{}")
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if self.path not in ("/v1/messages", "/v1/chat/completions"):
            return self.answer(404, b"")
        auth = self.headers.get("authorization", "")
        entry = keys.get(auth[7:]) if auth.startswith("Bearer ") else None
        if entry is None:
            return self.answer(401, b"authentication failed")
        with entry["serial"]:
            if entry["used"] >= entry["limit"]:
                return self.answer(429, b'{"error":{"code":"budget_exceeded"}}')
            host, _, upstream_port = models[json.loads(body)["model"]].partition(":")
            upstream = http.client.HTTPConnection(host, int(upstream_port), timeout=30)
            upstream.request("POST", self.path, body=body, headers={
                "content-type": "application/json", "anthropic-version": "2023-06-01"})
            response = upstream.getresponse()
            answer = response.read()
            found = {k.lower(): v for k, v in response.getheaders()}
            upstream.close()
            nanos = true_nanos(found.get("request-id") or found.get("x-request-id"))
            answer_id = found.get("request-id") or found.get("x-request-id") or ""
            answer_id = answer_id.replace("req_stub", "msg_stub" if self.path == "/v1/messages"
                                          else "chatcmpl-stub")
            with lock:
                if nanos is not None:
                    entry["used"] += round(nanos)
                logs.append((response.status, None if nanos is None else float(nanos / 10**9),
                             json.dumps({"gen_ai.response.id": answer_id,
                                         "agw.api_key.name": entry["name"]})))
        self.answer(response.status, answer)
    def answer(self, status, body):
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass

class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 256

def write(*_):
    with lock:
        db = sqlite3.connect(data / "agentgateway.db")
        db.execute("CREATE TABLE budget_usage (budget_id TEXT, window_start INTEGER, "
                   "window_end INTEGER, unit TEXT, used_amount INTEGER, updated_at INTEGER)")
        for key, k in keys.items():
            digest = hashlib.sha256(key.encode()).hexdigest()
            budget_id = f"api-key:{len(digest)}:{digest}:{len(k['budget'])}:{k['budget']}"
            if k["used"]:
                db.execute("INSERT INTO budget_usage VALUES (?, 0, 0, 'USD', ?, 0)",
                           (budget_id, k["used"]))
        db.execute("CREATE TABLE request_logs (http_status INTEGER, cost REAL, "
                   "attributes_json TEXT)")
        db.executemany("INSERT INTO request_logs VALUES (?, ?, ?)", logs)
        db.commit(); db.close()
    os._exit(0)

signal.signal(signal.SIGTERM, write)
admin = Server(("127.0.0.1", int(os.environ["FAKE_AGW_ADMIN_PORT"])), Handler)
admin.admin = True
threading.Thread(target=admin.serve_forever, daemon=True).start()
gateway = Server(("127.0.0.1", port), Handler)
gateway.admin = False
gateway.serve_forever()
"""


@contextlib.contextmanager
def agentgateway_registered(work):
    """`agentgateway` in audit.TARGETS made with the fake docker."""
    folder = Path(work) / "fake-docker"
    folder.mkdir()
    (folder / "fake_agentgateway.py").write_text(FAKE_AGENTGATEWAY, encoding="utf-8")
    docker = folder / "docker"
    docker.write_text(f"#!{sys.executable} -I\n" + FAKE_DOCKER, encoding="utf-8")
    docker.chmod(0o755)
    made = []

    def setup(_args):
        def make(stub, work_dir, strategy, label):
            admin_port = free_port()
            target = AgentgatewayTarget(
                docker, stub.url, work_dir, strategy, label, image="fake-agentgateway",
                settled=0.2, write_interval=0.05, deadline=5, admin_port=admin_port,
                environment={"FAKE_BIFROST_TRUTH": str(stub.truth),
                             "FAKE_DOCKER_GATEWAY": "agentgateway",
                             "FAKE_AGW_ADMIN_PORT": str(admin_port)})
            made.append(target)
            return target
        return make, {"agentgateway": "fake"}

    saved = audit.TARGETS["agentgateway"]
    audit.TARGETS["agentgateway"] = {"setup": setup, "needs": ()}
    try:
        yield made, folder
    finally:
        audit.TARGETS["agentgateway"] = saved


class AgentgatewayEndToEndTest(unittest.TestCase):
    """`audit.py run --targets agentgateway` against the real stub with the
    fake docker and agentgateway: keys and USD budgets from its config,
    Bearer keys for both formats, refusals on 429, usage settled on its
    admin API, and spend and per-request costs read from the database left
    at stop, joined on the stub's answer IDs."""

    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.out = Path(cls.temp.name) / "out"
        argv = ["run", "--targets", "agentgateway", "--out", str(cls.out), "--scenarios",
                "cache-heavy", "--strategies", "strict", "--burst", "80", "--steady", "12",
                "--concurrency", "4", "--members", "3"]
        with agentgateway_registered(cls.temp.name) as (cls.made, cls.docker), \
                contextlib.redirect_stderr(io.StringIO()):
            cls.status = audit.main(argv)
        cls.lines = [json.loads(text) for text in
                     (cls.out / "results.jsonl").read_text(encoding="utf-8").splitlines()]
        cls.runs = [json.loads(path.read_text())
                    for path in (cls.docker / "docker-state").glob("*.argv")]

    @classmethod
    def tearDownClass(cls):
        cls.temp.cleanup()

    def line(self, kind, fmt):
        return next(line for line in self.lines
                    if line.get("kind") == kind and line.get("format") == fmt)

    def test_the_run_succeeds_and_names_agentgateway_in_every_line(self):
        self.assertEqual(self.status, 0)
        self.assertEqual({line["target"] for line in self.lines[1:]}, {"agentgateway"})

    def test_the_container_runs_as_this_user_with_its_secret_passed_by_name(self):
        argv = self.runs[0]["argv"]
        self.assertEqual(argv[argv.index("--user") + 1], f"{os.getuid()}:{os.getgid()}")
        self.assertIn("STUB_PROVIDER_KEY", argv)
        self.assertNotIn(STUB_PROVIDER_KEY, " ".join(argv))
        self.assertEqual(argv[-3:], ["fake-agentgateway", "-f", "/data/config.yaml"])

    def test_calibration_is_exact_in_both_formats(self):
        for fmt in FORMATS:
            self.assertTrue(self.line("calibration", fmt)["exact"], fmt)

    def test_the_burst_is_refused_on_429_and_its_spend_read_back(self):
        for fmt in FORMATS:
            line = self.line("burst", fmt)
            self.assertGreater(line["refused"], 0, line)
            self.assertEqual((line["failed"], line["unjoined"]), (0, 0), line)
            self.assertGreaterEqual(line["spent_micros"], line["cap_micros"], line)
            self.assertEqual(line["recorded"], line["admitted"], line)

    def test_steady_requests_join_and_are_exact(self):
        for fmt in FORMATS:
            line = self.line("steady", fmt)
            self.assertEqual(line["unjoined"], 0, line)
            self.assertEqual(line["exact"], line["joined"], line)

    def test_its_data_directory_is_removed(self):
        self.assertTrue(all(target.data_dir is None for target in self.made))


class AgentgatewayPiecesTest(unittest.TestCase):
    def test_the_image_is_pinned_by_digest(self):
        self.assertRegex(AGENTGATEWAY_IMAGE, r"^ghcr\.io/agentgateway/agentgateway@sha256:[0-9a-f]{64}$")

    def test_both_strategies_block_and_a_refusal_is_429(self):
        self.assertEqual(AGENTGATEWAY_MODES["strict"], AGENTGATEWAY_MODES["loose"])
        self.assertEqual(AGENTGATEWAY_REFUSAL_STATUSES, frozenset({429}))

    def test_the_budget_id_is_derived_from_the_keys_sha256(self):
        member = AgentgatewayMember("tiny", "1.00")
        member.key = "sk-agw-tiny-0123456789abcdef"
        self.assertEqual(agentgateway_budget_id(member), "api-key:64:14bc41c07f0784e020a0dc50acf406e2"
                         "bbdb9c8f2c08b376610bb1a1feb92bab:5:daily")

    def test_the_catalog_overlay_has_the_catalogs_rates_unconverted(self):
        overlay = agentgateway_catalog()
        self.assertNotIn("metadata", overlay)
        claude = overlay["providers"]["anthropic"]["models"]["claude-opus-5-5"]["rates"]
        entry = catalog_entry("anthropic_messages", "claude-opus-5-5")
        self.assertEqual(claude, {"input": entry["input"], "output": entry["output"],
                                  "cacheRead": entry["cache_read"],
                                  "cacheWrite": entry["cache_write_5m"],
                                  "cacheWriteDetails": {"1h": entry["cache_write_1h"]}})
        self.assertIn("gpt-6-astra", overlay["providers"]["openai"]["models"])

    def test_the_config_gives_every_member_a_daily_usd_budget_and_hides_the_stub_key(self):
        alice = AgentgatewayMember("alice", "1.00")
        config = agentgateway_config("127.0.0.1:9", 4321, [alice], "/data")
        (key,) = config["llm"]["policies"]["apiKey"]["keys"]
        self.assertEqual(key["budgets"], [{"name": "daily",
                                           "limit": {"unit": "USD", "amount": 1.0},
                                           "window": {"rolling": "24h"},
                                           "onBudgetExceeded": "Block"}])
        self.assertEqual(config["llm"]["policies"]["apiKey"]["mode"], "strict")
        self.assertEqual(config["gateways"]["default"]["port"], 4321)
        for model in config["llm"]["models"]:
            self.assertEqual(model["params"], {"apiKey": "$STUB_PROVIDER_KEY",
                                               "hostOverride": "127.0.0.1:9"})
        self.assertNotIn(STUB_PROVIDER_KEY, json.dumps(config))

    def test_request_logs_join_on_the_stub_answer_id_and_charge_the_keys_member(self):
        alice = AgentgatewayMember("alice", "1.00")
        def row(answer, cost, status=200, name="alice"):
            return {"http_status": status, "cost": cost, "attributes_json": json.dumps(
                {"gen_ai.response.id": answer, "agw.api_key.name": name})}
        rows = [
            row("msg_stub00000000000000000001", "0.000188"),
            row("chatcmpl-stub00000000000000000002", "0.5", status=500),
            row("chatcmpl-stub00000000000000000003", "0.25", name="someone"),
            row("chatcmpl-stub00000000000000000004", "0.1"),
            row("chatcmpl-stub00000000000000000004", "0.1"),
            row("gateway-own-id", "1"),
            {"http_status": 200, "cost": "1", "attributes_json": "not json"},
        ]
        self.assertEqual(agentgateway_recorded(rows, [alice]), {
            "req_stub00000000000000000001": Recorded(188, [], "alice"),
            "req_stub00000000000000000003": Recorded(250000, [], None),
        })

    def test_nano_dollars_read_as_micro_dollars_rounded_up(self):
        self.assertEqual(agentgateway_nanos(1096000), 1096)
        self.assertEqual(agentgateway_nanos(1096001), 1097)
        self.assertEqual(agentgateway_nanos(0), 0)

    def test_messages_keys_go_as_bearer_tokens_when_asked(self):
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), BifrostRecordingHandler)
        server.seen = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        client = HttpClient("127.0.0.1", server.server_address[1], {429},
                            paths={"messages": "/anthropic/v1/messages"}, bearer_everywhere=True)
        member = AgentgatewayMember("alice", "1.00")
        try:
            client.send(member, "messages", b"{}")
        finally:
            client.close()
            server.shutdown()
            server.server_close()
        self.assertEqual(server.seen, [("/anthropic/v1/messages", None, f"Bearer {member.key}")])


if __name__ == "__main__":
    unittest.main(verbosity=1)
