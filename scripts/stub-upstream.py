#!/usr/bin/env python3
"""A fake Anthropic and OpenAI upstream for Garmr: stdlib only, no keys.

    scripts/stub-upstream.py [--port 8099] [--host 127.0.0.1] [--delay-ms 0]

It answers two routes, in the shapes the real APIs use (modelled on the
fixtures in tests/fixtures and the fakes in tests/common):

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
"""

import argparse
import json
import re
import signal
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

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


def anthropic_usage(output_tokens):
    return {
        "input_tokens": ANTHROPIC_INPUT_TOKENS,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0},
        "output_tokens": output_tokens,
        "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
        "service_tier": "standard",
    }


def anthropic_message(model, message_id):
    return {
        "id": message_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": REPLY_TEXT}],
        "stop_reason": "end_turn",
        "stop_sequence": None,
        "usage": anthropic_usage(ANTHROPIC_OUTPUT_TOKENS),
    }


def anthropic_events(model, message_id):
    """The SSE events of one streamed message, as (event, data) pairs."""
    start = anthropic_message(model, message_id)
    start["content"] = []
    start["stop_reason"] = None
    start["usage"] = anthropic_usage(1)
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
        (
            "message_delta",
            {
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn", "stop_sequence": None},
                "usage": {
                    "input_tokens": ANTHROPIC_INPUT_TOKENS,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "output_tokens": ANTHROPIC_OUTPUT_TOKENS,
                    "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
                },
            },
        ),
        ("message_stop", {"type": "message_stop"}),
    ]


def chat_usage():
    return {
        "prompt_tokens": CHAT_PROMPT_TOKENS,
        "completion_tokens": CHAT_COMPLETION_TOKENS,
        "total_tokens": CHAT_PROMPT_TOKENS + CHAT_COMPLETION_TOKENS,
        "prompt_tokens_details": {"cached_tokens": 0, "audio_tokens": 0},
        "completion_tokens_details": {
            "reasoning_tokens": 0,
            "audio_tokens": 0,
            "accepted_prediction_tokens": 0,
            "rejected_prediction_tokens": 0,
        },
    }


def chat_completion(model, completion_id):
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
        "usage": chat_usage(),
        "service_tier": "default",
    }


def chat_chunks(model, completion_id, include_usage):
    """The data of each streamed chunk, before [DONE]."""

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
    if include_usage:
        chunks.append(
            {
                "id": completion_id,
                "object": "chat.completion.chunk",
                "created": CREATED,
                "model": model,
                "service_tier": "default",
                "choices": [],
                "usage": chat_usage(),
            }
        )
    return chunks


def include_usage_of(body):
    options = body.get("stream_options")
    return isinstance(options, dict) and options.get("include_usage") is True


class StubHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"  # keep-alive, as real upstreams allow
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
        body = self.read_body()
        if body is None:
            return
        if route is None:
            self.send_json(404, {"error": {"type": "not_found_error", "message": "no such route"}})
            return
        if not isinstance(body, dict):
            self.send_json(400, {"error": {"type": "invalid_request_error", "message": "not JSON"}})
            return
        delay = self.server.delay_seconds
        if delay > 0:
            time.sleep(delay)
        route(body)

    def do_GET(self):
        self.send_json(404, {"error": {"type": "not_found_error", "message": "no such route"}})

    def read_body(self):
        """The request's JSON (or a non-dict for a bad body), or None if
        a response was already sent."""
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
            return json.loads(raw)
        except ValueError:
            return []

    def messages(self, body):
        number = next_id()
        message_id = f"msg_stub{number:020d}"
        headers = {"request-id": f"req_stub{number:020d}"}
        model = model_of(body, DEFAULT_ANTHROPIC_MODEL)
        if body.get("stream") is True:
            events = [
                f"event: {event}\ndata: {json.dumps(data)}\n\n"
                for event, data in anthropic_events(model, message_id)
            ]
            self.send_stream(events, headers)
        else:
            self.send_json(200, anthropic_message(model, message_id), headers)

    def chat(self, body):
        number = next_id()
        completion_id = f"chatcmpl-stub{number:020d}"
        headers = {"x-request-id": f"req_stub{number:020d}"}
        model = model_of(body, DEFAULT_CHAT_MODEL)
        if body.get("stream") is True:
            chunks = chat_chunks(model, completion_id, include_usage_of(body))
            events = [f"data: {json.dumps(chunk)}\n\n" for chunk in chunks]
            events.append("data: [DONE]\n\n")
            self.send_stream(events, headers)
        else:
            self.send_json(200, chat_completion(model, completion_id), headers)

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

    def __init__(self, address, delay_seconds, verbose):
        super().__init__(address, StubHandler)
        self.delay_seconds = delay_seconds
        self.verbose = verbose


def parse_args(argv):
    parser = argparse.ArgumentParser(description="A fake Anthropic and OpenAI upstream.")
    parser.add_argument("--host", default="127.0.0.1", help="address to bind (127.0.0.1)")
    parser.add_argument("--port", type=int, default=8099, help="port, 0 for any (8099)")
    parser.add_argument("--delay-ms", type=int, default=0, help="wait before each answer (0)")
    parser.add_argument("--verbose", action="store_true", help="one line per request, no bodies")
    args = parser.parse_args(argv)
    if not 0 <= args.port <= 65535:
        parser.error("--port must be 0 to 65535")
    if args.delay_ms < 0:
        parser.error("--delay-ms must not be negative")
    return args


def main(argv):
    args = parse_args(argv)
    try:
        server = StubServer((args.host, args.port), args.delay_ms / 1000, args.verbose)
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
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
