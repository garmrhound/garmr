#!/usr/bin/env python3
"""Garmr's input estimate on dense text, measured: stdlib only.

Admission sizes a request's input as the body's bytes / 3, rounded up
(src/budget/estimate.rs). Dense input (Chinese, Japanese and Korean text,
base64 inside a text part) can carry more tokens per byte than that, which
is the one way a hard cap's estimate can come out low (docs/limitations.md).
This script puts each sample body in scripts/audit/dense-input/ beside a real
token count for the same body.

Each sample is measured in two encodings, because a client's JSON encoder
decides the byte count: compact UTF-8 (each CJK character three bytes) and
ASCII-escaped (`\\uXXXX`, six bytes each, Python's json.dumps default). The
token count is the same for both; only the estimate differs.

    python3 -I scripts/audit/dense_input.py estimate
        The bytes and the estimate per sample and encoding. No network.

    ANTHROPIC_API_KEY=... python3 -I scripts/audit/dense_input.py count --out FILE
        Adds Anthropic's own count for each sample (POST
        /v1/messages/count_tokens, which is free) and writes one JSON line per
        sample and encoding to FILE, after a header line naming the date, the
        model and the endpoint. Manual, like the other live checks.

    VERTEX_PROJECT=... GOOGLE_APPLICATION_CREDENTIALS=... \
        python3 -I scripts/audit/dense_input.py count --via vertex --out FILE
        The same count from Claude on Vertex AI instead, for an account that
        reaches Claude only through Google Cloud. The token comes exactly as
        scripts/live-vertex.py gets it (that script's own code, loaded from
        beside this one): VERTEX_TOKEN if set, else minted from the key file
        in a throwaway gcloud profile. VERTEX_LOCATION defaults to `global`.
        Every result line records which counter answered (`counter`).

Vertex AI's token counting for Claude, as documented on 13 December 2026:

    POST https://LOCATION-aiplatform.googleapis.com/v1/projects/PROJECT_ID/
         locations/LOCATION/publishers/anthropic/models/count-tokens:rawPredict
    body {"model": "<Claude model ID>", "messages": [...]}  ->  {"input_tokens": N}

"There is no cost for using the count-tokens endpoint" (Google Cloud,
https://docs.cloud.google.com/vertex-ai/generative-ai/docs/partner-models/claude/count-tokens,
page last updated 2026-12-07, read 2026-12-13). The host for each location
follows Anthropic's page on Claude on Google Cloud (read 2026-12-13,
https://platform.claude.com/docs/en/build-with-claude/claude-models-on-google-cloud/google-managed.md):
`aiplatform.googleapis.com` for `global`, `aiplatform.{us,eu}.rep.googleapis.com`
for the multi-regions, `{region}-aiplatform.googleapis.com` otherwise. Unlike
rawPredict for a model, the model is named in the body, because the URL names
the counter.

    python3 -I scripts/audit/dense_input.py report FILE
        The table from a results file: real tokens / estimate per sample and
        encoding, the largest ratio last. A ratio above 1 means the estimate
        was low.
"""

import argparse
import importlib.util
import json
import os
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

SAMPLES = Path(__file__).resolve().parent / "dense-input"
# Garmr's divisor (src/budget/estimate.rs, BYTES_PER_TOKEN).
BYTES_PER_TOKEN = 3
ENCODINGS = ("utf8", "escaped")
COUNT_URL = "https://api.anthropic.com/v1/messages/count_tokens"
COUNTERS = ("anthropic", "vertex")
VERTEX_DEFAULT_LOCATION = "global"
VERTEX_MULTI_REGIONS = ("us", "eu")
VERTEX_COUNT_PATH = "/v1/projects/{project}/locations/{location}/publishers/anthropic/models/count-tokens:rawPredict"
LIVE_VERTEX = Path(__file__).resolve().parent.parent / "live-vertex.py"
# Tests only: send to a stub on this machine instead. Nothing else is accepted,
# so a token or key never leaves for a host this script doesn't name.
TEST_HOST_ENV = "DENSE_INPUT_TEST_HOST"
TEST_HOST_PREFIX = "http://127.0.0.1:"
ANTHROPIC_VERSION = "2023-06-01"
# count_tokens takes the prompt, not the generation settings.
COUNTED_FIELDS = ("model", "messages", "system", "tools", "tool_choice", "thinking")
HTTP_TIMEOUT_SECONDS = 30
RESULTS_VERSION = 1


class DenseInputError(Exception):
    """A failure the script reports in one line, with no traceback."""


def encode(body, encoding):
    """The body as a client would send it, in one of ENCODINGS."""
    if encoding == "utf8":
        text = json.dumps(body, ensure_ascii=False, separators=(",", ":"))
    elif encoding == "escaped":
        text = json.dumps(body, ensure_ascii=True, separators=(",", ":"))
    else:
        raise DenseInputError(f"unknown encoding {encoding!r}")
    return text.encode("utf-8")


def estimate(body_bytes):
    """Garmr's input estimate for a body of this many bytes."""
    return -(-body_bytes // BYTES_PER_TOKEN)


def samples(directory=SAMPLES):
    """(name, body) for every sample, sorted by name."""
    found = sorted(directory.glob("*.json"))
    if not found:
        raise DenseInputError(f"no samples in {directory}")
    out = []
    for path in found:
        try:
            body = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as error:
            raise DenseInputError(f"{path.name}: not a JSON body ({error})") from None
        if not isinstance(body, dict) or not isinstance(body.get("model"), str):
            raise DenseInputError(f"{path.name}: not a Messages request body")
        out.append((path.stem, body))
    return out


def measure(name, body, encoding, tokens=None, counter=None):
    """One result line: bytes, estimate and, when known, the real count and
    which counter gave it."""
    size = len(encode(body, encoding))
    line = {
        "sample": name,
        "encoding": encoding,
        "bytes": size,
        "estimate": estimate(size),
    }
    if tokens is not None:
        line["input_tokens"] = tokens
        line["counter"] = counter
    return line


def counted_prompt(body):
    """The fields a token count takes: the prompt, not the generation settings."""
    return {field: body[field] for field in COUNTED_FIELDS if field in body}


def test_host():
    """The stub's origin when a test names one, else None. Only loopback."""
    host = os.environ.get(TEST_HOST_ENV, "")
    if not host:
        return None
    port = host[len(TEST_HOST_PREFIX):]
    if not host.startswith(TEST_HOST_PREFIX) or not port.isdigit():
        raise DenseInputError(f"{TEST_HOST_ENV} must be {TEST_HOST_PREFIX}<port>")
    return host


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """Refuses every redirect: a 3xx would carry the key or token to another
    host and take that host's answer as the count."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def post_count(url, payload, headers, name):
    """POSTs a count request and returns its input_tokens. A redirect is an
    error ("<name> answered 302"), never followed."""
    request = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        method="POST",
        headers={**headers, "content-type": "application/json"},
    )
    try:
        with OPENER.open(request, timeout=HTTP_TIMEOUT_SECONDS) as response:
            answer = json.load(response)
    except urllib.error.HTTPError as error:
        # The status only: the body may echo the request.
        raise DenseInputError(f"{name} answered {error.code}") from None
    except (urllib.error.URLError, OSError, ValueError) as error:
        raise DenseInputError(f"{name} failed: {type(error).__name__}") from None
    tokens = answer.get("input_tokens") if isinstance(answer, dict) else None
    if not isinstance(tokens, int) or isinstance(tokens, bool) or tokens <= 0:
        raise DenseInputError(f"{name} gave no input_tokens")
    return tokens


def count_tokens(body, key, url=COUNT_URL):
    """Anthropic's own input-token count for the body's prompt."""
    return post_count(
        url,
        counted_prompt(body),
        {"x-api-key": key, "anthropic-version": ANTHROPIC_VERSION},
        "count_tokens",
    )


def vertex_host(location):
    """The Vertex AI origin that serves this location."""
    if location == "global":
        return "https://aiplatform.googleapis.com"
    if location in VERTEX_MULTI_REGIONS:
        return f"https://aiplatform.{location}.rep.googleapis.com"
    return f"https://{location}-aiplatform.googleapis.com"


def vertex_count_url(project, location, host=None):
    """Vertex AI's count-tokens:rawPredict URL for Claude models."""
    for name, value in (("VERTEX_PROJECT", project), ("VERTEX_LOCATION", location)):
        if not value or not all(c.isalnum() or c in "-_" for c in value):
            raise DenseInputError(f"{name} must be letters, digits, '-' or '_'")
    origin = host or vertex_host(location)
    return origin + VERTEX_COUNT_PATH.format(project=project, location=location)


def vertex_token():
    """A Vertex token, exactly as scripts/live-vertex.py gets one: its own code."""
    token = os.environ.get("VERTEX_TOKEN")
    if token:
        return token
    spec = importlib.util.spec_from_file_location("live_vertex", LIVE_VERTEX)
    if spec is None or spec.loader is None:
        raise DenseInputError(f"cannot load {LIVE_VERTEX.name}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    token = module.mint_token()
    if not token:
        raise DenseInputError("no Vertex token was produced")
    return token


def vertex_count_tokens(body, token, url):
    """Claude's input-token count for the body's prompt, from Vertex AI."""
    return post_count(
        url,
        counted_prompt(body),
        {"authorization": f"Bearer {token}"},
        "Vertex count-tokens",
    )


class Counter:
    """One way to count: its name, its header text and its call."""

    def __init__(self, via):
        host = test_host()
        if via == "anthropic":
            key = os.environ.get("ANTHROPIC_API_KEY", "")
            if not key:
                raise DenseInputError("count needs ANTHROPIC_API_KEY")
            url = (host + "/v1/messages/count_tokens") if host else COUNT_URL
            self.name = "anthropic"
            self.text = f"Anthropic's POST /v1/messages/count_tokens (anthropic-version {ANTHROPIC_VERSION})"
            self.count = lambda body: count_tokens(body, key, url)
        elif via == "vertex":
            project = os.environ.get("VERTEX_PROJECT", "")
            if not project:
                raise DenseInputError("count --via vertex needs VERTEX_PROJECT")
            location = os.environ.get("VERTEX_LOCATION", "") or VERTEX_DEFAULT_LOCATION
            url = vertex_count_url(project, location, host)
            self.name = "vertex"
            self.text = f"Vertex AI's POST publishers/anthropic/models/count-tokens:rawPredict (location {location})"
            self._url = url
            self._token = None
            self.count = self._vertex
        else:
            raise DenseInputError(f"unknown counter {via!r}")

    def _vertex(self, body):
        if self._token is None:
            self._token = vertex_token()
        return vertex_count_tokens(body, self._token, self._url)


def ratio(line):
    """Real tokens / estimate, to three decimal places, as text."""
    return f"{line['input_tokens'] / line['estimate']:.3f}"


def read_results(path):
    """The header and the result lines of a results file."""
    try:
        lines = [json.loads(text) for text in Path(path).read_text(encoding="utf-8").splitlines() if text.strip()]
    except (OSError, ValueError) as error:
        raise DenseInputError(f"{path}: not a results file ({error})") from None
    if not lines or lines[0].get("kind") != "header" or lines[0].get("results_version") != RESULTS_VERSION:
        raise DenseInputError(f"{path}: no version {RESULTS_VERSION} header")
    results = lines[1:]
    for line in results:
        if not isinstance(line.get("input_tokens"), int) or not isinstance(line.get("estimate"), int) or line["estimate"] <= 0:
            raise DenseInputError(f"{path}: a line has no token count or estimate")
    return lines[0], results


def report(header, results):
    """The report's text: one row per sample and encoding, then the largest ratio."""
    rows = [
        f"Counted {header['date']} with {header['counter']} for {header['model']}.",
        "",
        "| Sample | Encoding | Bytes | Estimate (bytes / 3) | Real input tokens | Real / estimate |",
        "|---|---|---:|---:|---:|---:|",
    ]
    for line in results:
        rows.append(
            f"| {line['sample']} | {line['encoding']} | {line['bytes']} | {line['estimate']} "
            f"| {line['input_tokens']} | {ratio(line)} |"
        )
    worst = max(results, key=lambda line: line["input_tokens"] / line["estimate"])
    rows += ["", f"Largest: {worst['sample']} ({worst['encoding']}), {ratio(worst)} times the estimate."]
    return "\n".join(rows)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("estimate", help="bytes and estimate per sample, no network")
    count = commands.add_parser(
        "count",
        help="add Claude's own count (ANTHROPIC_API_KEY, or --via vertex with VERTEX_PROJECT)",
    )
    count.add_argument("--out", required=True, help="results file to write (refuses to overwrite)")
    count.add_argument(
        "--via",
        choices=COUNTERS,
        default="anthropic",
        help="who counts: Anthropic's API (default) or Claude on Vertex AI",
    )
    reported = commands.add_parser("report", help="the table from a results file")
    reported.add_argument("results")
    args = parser.parse_args(argv)

    try:
        if args.command == "estimate":
            print("| Sample | Encoding | Bytes | Estimate (bytes / 3) |")
            print("|---|---|---:|---:|")
            for name, body in samples():
                for encoding in ENCODINGS:
                    line = measure(name, body, encoding)
                    print(f"| {name} | {encoding} | {line['bytes']} | {line['estimate']} |")
        elif args.command == "count":
            counter = Counter(args.via)
            out = Path(args.out)
            if out.exists():
                raise DenseInputError(f"{out} exists: a second run is written to a new file")
            found = samples()
            models = {body["model"] for _, body in found}
            if len(models) != 1:
                raise DenseInputError("the samples name more than one model")
            lines = [{
                "kind": "header",
                "results_version": RESULTS_VERSION,
                "date": datetime.now(timezone.utc).strftime("%Y-%m-%d"),
                "model": models.pop(),
                "counter": counter.text,
                "via": counter.name,
            }]
            for name, body in found:
                tokens = counter.count(body)
                lines += [measure(name, body, encoding, tokens, counter.name) for encoding in ENCODINGS]
            out.parent.mkdir(parents=True, exist_ok=True)
            with out.open("x", encoding="utf-8") as file:
                for line in lines:
                    file.write(json.dumps(line) + "\n")
            print(report(lines[0], lines[1:]))
        else:
            print(report(*read_results(args.results)))
    except DenseInputError as error:
        print(f"dense_input: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
