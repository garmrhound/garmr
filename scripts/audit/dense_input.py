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

    python3 -I scripts/audit/dense_input.py report FILE
        The table from a results file: real tokens / estimate per sample and
        encoding, the largest ratio last. A ratio above 1 means the estimate
        was low.
"""

import argparse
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


def measure(name, body, encoding, tokens=None):
    """One result line: bytes, estimate and, when known, the real count."""
    size = len(encode(body, encoding))
    line = {
        "sample": name,
        "encoding": encoding,
        "bytes": size,
        "estimate": estimate(size),
    }
    if tokens is not None:
        line["input_tokens"] = tokens
    return line


def count_tokens(body, key, url=COUNT_URL):
    """Anthropic's own input-token count for the body's prompt."""
    counted = {field: body[field] for field in COUNTED_FIELDS if field in body}
    request = urllib.request.Request(
        url,
        data=json.dumps(counted).encode("utf-8"),
        method="POST",
        headers={
            "x-api-key": key,
            "anthropic-version": ANTHROPIC_VERSION,
            "content-type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=HTTP_TIMEOUT_SECONDS) as response:
            answer = json.load(response)
    except urllib.error.HTTPError as error:
        # The status only: the body may echo the request.
        raise DenseInputError(f"count_tokens answered {error.code}") from None
    except (urllib.error.URLError, OSError, ValueError) as error:
        raise DenseInputError(f"count_tokens failed: {type(error).__name__}") from None
    tokens = answer.get("input_tokens") if isinstance(answer, dict) else None
    if not isinstance(tokens, int) or isinstance(tokens, bool) or tokens <= 0:
        raise DenseInputError("count_tokens gave no input_tokens")
    return tokens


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
    count = commands.add_parser("count", help="add Anthropic's count (needs ANTHROPIC_API_KEY)")
    count.add_argument("--out", required=True, help="results file to write (refuses to overwrite)")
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
            key = os.environ.get("ANTHROPIC_API_KEY", "")
            if not key:
                raise DenseInputError("count needs ANTHROPIC_API_KEY")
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
                "counter": f"Anthropic's POST /v1/messages/count_tokens (anthropic-version {ANTHROPIC_VERSION})",
            }]
            for name, body in found:
                tokens = count_tokens(body, key)
                lines += [measure(name, body, encoding, tokens) for encoding in ENCODINGS]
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
