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
import subprocess
import sys
import tempfile
import threading
import tomllib
import unittest
import unittest.mock
import urllib.parse
from fractions import Fraction
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.dont_write_bytecode = True
sys.path.insert(0, str(HERE))

import audit  # noqa: E402
from audit import calibration_body, calibration_measure, send_like_an_sdk, tally  # noqa: E402
from audit_report import DOC_END, DOC_START, AuditError, compare_lines, load, render  # noqa: E402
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

    def test_a_503_without_x_should_retry_is_retried_as_the_sdks_do(self):
        client = ScriptedClient([Reply(503, {"retry-after": "0"}), reply(200)])
        answer = send_like_an_sdk(client, None, "chat", b"{}")
        self.assertEqual((answer.status, answer.busy, client.sent), (200, 1, 2))

    def test_a_503_with_x_should_retry_false_is_not_retried(self):
        client = ScriptedClient([Reply(503, {"x-should-retry": "false"}), reply(200)])
        answer = send_like_an_sdk(client, None, "chat", b"{}")
        self.assertEqual((answer.status, answer.busy, client.sent), (503, 0, 1))

    def test_without_the_header_408_409_429_and_5xx_are_retried_and_other_4xx_not(self):
        for status, retried in ((408, True), (409, True), (429, True), (500, True),
                                (502, True), (504, True), (400, False), (401, False),
                                (404, False), (422, False)):
            client = ScriptedClient([Reply(status, {"retry-after": "0"}), reply(200)])
            answer = send_like_an_sdk(client, None, "chat", b"{}")
            self.assertEqual(client.sent, 2 if retried else 1, status)
            self.assertEqual(answer.busy, 1 if retried else 0, status)

    def test_x_should_retry_true_is_honoured_on_any_status(self):
        client = ScriptedClient([Reply(400, {"x-should-retry": "true", "retry-after": "0"}),
                                 reply(200)])
        answer = send_like_an_sdk(client, None, "chat", b"{}")
        self.assertEqual((answer.status, client.sent), (200, 2))

    def test_a_refusal_is_never_retried_even_as_a_429_without_the_header(self):
        client = ScriptedClient([Reply(429, {"retry-after": "0"}, refused=True), reply(200)])
        answer = send_like_an_sdk(client, None, "chat", b"{}")
        self.assertEqual((answer.status, answer.refused, client.sent), (429, True, 1))

    def test_retries_stop_at_five_attempts(self):
        client = ScriptedClient([Reply(500, {"retry-after": "0"}) for _ in range(6)])
        answer = send_like_an_sdk(client, None, "chat", b"{}")
        self.assertEqual((answer.status, answer.busy, client.sent), (500, 4, 5))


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
        self.assertIn("--targets: choose from garmr, litellm", self.parse("--targets", "bifrost"))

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

    def test_a_url_with_no_user_names_the_user_libpq_would_use(self):
        saved = {name: os.environ.get(name) for name in ("PGPASSWORD", "PGUSER")}
        os.environ["PGPASSWORD"], os.environ["PGUSER"] = "pw", "auditor"
        try:
            database = LiteLLMDatabase(audit.Postgres("postgres://127.0.0.1:5432/garmr"), "x")
            url = database.url()
        finally:
            for name, value in saved.items():
                if value is None:
                    os.environ.pop(name, None)
                else:
                    os.environ[name] = value
        self.assertEqual(url, f"postgres://auditor:pw@127.0.0.1:5432/{database.name}")

    def test_two_spend_logs_naming_one_answer_leave_it_unjoined(self):
        alice = Member("alice", "1.00")
        rows = [
            {"id": "msg_stub00000000000000000001", "spend": "0.25",
             "api_key": key_token(alice.key), "status": "success"},
            {"id": "msg_stub00000000000000000001", "spend": "0.25",
             "api_key": key_token(alice.key), "status": "success"},
            {"id": "msg_stub00000000000000000002", "spend": "0.5",
             "api_key": key_token(alice.key), "status": "success"},
        ]
        self.assertEqual(recorded_from_rows(rows, [alice]), {
            "req_stub00000000000000000002": Recorded(500000, [], "alice")})

    def test_an_unreadable_member_spend_fails_the_run(self):
        class Unreadable:
            def key_spend(self, _token):
                return "not a number"
        target = LiteLLMTarget("litellm", Unreadable(), "http://127.0.0.1:9", Path("."),
                               "strict", "x")
        member = target.add_member("alice", "1.00")
        with self.assertRaisesRegex(AuditError, "spend for alice is unreadable"):
            target.member_spent(member)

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


EXITED_EARLY_WAIT_SECONDS = 10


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
        # The fake exits on its own thread just after answering. On a busy
        # runner the harness could reach stop() before that thread ran, and
        # before the fake's writer had written its tables: two unreadable
        # reads looked settled, and the run failed later on a missing
        # tables.json instead. "Exited early" is this test's premise, so
        # stop() is entered only once the fake is gone (bounded; a fake that
        # never exits still reaches stop() and fails the assertions).
        stop = LiteLLMTarget.stop

        def stop_once_exited(target):
            if target.process is not None:
                try:
                    target.process.wait(timeout=EXITED_EARLY_WAIT_SECONDS)
                except subprocess.TimeoutExpired:
                    pass
            return stop(target)

        with unittest.mock.patch.object(LiteLLMTarget, "stop", stop_once_exited):
            status, errors, orphans = self.run_litellm(FAKE_LITELLM_DIE_AFTER_FIRST="1")
        self.assertEqual(status, 1)
        self.assertIn("LiteLLM exited", errors)
        self.assertEqual(orphans, [])

    def test_a_litellm_gone_while_its_writer_looked_settled_fails_the_stop(self):
        class Settled:
            def written(self, _tokens):
                return 0, ()

        class DiesDuringTheWait:
            pid, returncode, polls, signalled = 0, None, 0, False

            def poll(self):
                self.polls += 1
                if self.polls > 1:
                    self.returncode = 3
                return self.returncode

        with tempfile.TemporaryDirectory() as temp:
            target = LiteLLMTarget("litellm", Settled(), "http://127.0.0.1:9", Path(temp),
                                   "loose", "x", flush_wait=0, settled=0, deadline=1)
            target.process = process = DiesDuringTheWait()
            target.signal_group = lambda _signum: setattr(process, "signalled", True)
            with self.assertRaisesRegex(AuditError, r"exited before it was stopped \(3\)"):
                target.stop()
        self.assertFalse(process.signalled)
        self.assertIsNone(target.process)

    def test_a_spend_writer_that_never_settles_fails_the_run(self):
        status, errors, _ = self.run_litellm(FAKE_LITELLM_BATCH_SECONDS="0.02",
                                             FAKE_LITELLM_CHURN="1")
        self.assertEqual(status, 1)
        self.assertIn("still being written after 5 s", errors)


if __name__ == "__main__":
    unittest.main(verbosity=1)
