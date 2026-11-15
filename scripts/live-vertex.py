#!/usr/bin/env python3
"""Manual live check of Vertex AI models: tiny real calls, costs about a cent.

Evidence for milestone 8 (the Vertex AI provider): for each model, one plain
and one streamed call, printing the status, the reported model, the usage
block and the stream's event types. It never prints the token, and cuts any
response text to 120 characters.

    VERTEX_PROJECT=my-project GOOGLE_APPLICATION_CREDENTIALS=~/.config/garmr/sa-key.json \
        python3 -I scripts/live-vertex.py gemini gpt-oss claude haiku

VERTEX_LOCATION defaults to `global` (regional endpoints may have no quota:
429). Use `name:location` for one model elsewhere, e.g. `claude:us-east5`.
The token comes from VERTEX_TOKEN if set. Otherwise it is minted from the
key file in GOOGLE_APPLICATION_CREDENTIALS with gcloud, in a temporary
gcloud profile that is deleted afterwards, so your own gcloud login is
never touched. The service account needs roles/aiplatform.user.

Gemini and gpt-oss go through Vertex's OpenAI-compatible endpoint, Claude
through rawPredict and streamRawPredict.

    python3 -I scripts/live-vertex.py --token-file PATH

only writes a token to PATH (mode 600, never printed) and calls no model:
the smoke test and live-openai-compatible.sh use it to give the gateway
its Vertex key.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HOST = "https://aiplatform.googleapis.com/v1"
PROMPT = "Reply with one word: ok"
MAX_TOKENS = 16
TIMEOUT_SECS = 60
CONTENT_CHARS = 120
KEPT_HEADERS = ("content-type", "x-request-id", "request-id")
SCOPE = "https://www.googleapis.com/auth/cloud-platform"
PROFILE_REMOVE_TRIES = 5
PROFILE_REMOVE_WAIT_SECS = 0.5
MODELS = {
    "gemini": ("openai", "google/gemini-2.5-flash"),
    "gpt-oss": ("openai", "openai/gpt-oss-120b-maas"),
    "claude": ("anthropic", "claude-opus-5-5"),
    "haiku": ("anthropic", "claude-haiku-5-5"),
}


def fail(message):
    print(f"live-vertex: {message}", file=sys.stderr)
    sys.exit(1)


def mint_token():
    """A short-lived token from the key file, in a throwaway gcloud profile."""
    key_file = os.environ.get("GOOGLE_APPLICATION_CREDENTIALS")
    if not key_file:
        fail("set VERTEX_TOKEN, or GOOGLE_APPLICATION_CREDENTIALS to a service-account key file")
    if shutil.which("gcloud") is None:
        fail("gcloud is needed to mint a token from the key file (or set VERTEX_TOKEN)")
    profile = tempfile.mkdtemp(prefix="live-vertex-gcloud-")
    # gcloud's background update check and usage reporting can recreate the
    # profile after it is deleted, so both are off for this one.
    # No CLOUDSDK_* setting of the caller's (an account, a project) may
    # change which credentials gcloud uses here.
    env = {
        **{name: value for name, value in os.environ.items() if not name.startswith("CLOUDSDK_")},
        "CLOUDSDK_CONFIG": profile,
        "CLOUDSDK_COMPONENT_MANAGER_DISABLE_UPDATE_CHECK": "true",
        "CLOUDSDK_CORE_DISABLE_USAGE_REPORTING": "true",
        "CLOUDSDK_CORE_DISABLE_PROMPTS": "1",
    }
    try:
        subprocess.run(
            ["gcloud", "auth", "activate-service-account", f"--key-file={os.path.expanduser(key_file)}", "--quiet"],
            env=env, check=True, capture_output=True,
        )
        result = subprocess.run(
            ["gcloud", "auth", "print-access-token", f"--scopes={SCOPE}"],
            env=env, check=True, capture_output=True, text=True,
        )
        return result.stdout.strip()
    except subprocess.CalledProcessError:
        fail("gcloud could not mint a token from the key file (its error is not shown, as it may quote the file)")
    finally:
        remove_profile(profile)


def remove_profile(profile):
    """Deletes the throwaway profile (it held the key's credentials), retrying
    briefly in case a gcloud process still writes to it."""
    for _ in range(PROFILE_REMOVE_TRIES):
        shutil.rmtree(profile, ignore_errors=True)
        if not os.path.exists(profile):
            return
        time.sleep(PROFILE_REMOVE_WAIT_SECS)
    print(f"live-vertex: WARNING: could not delete the temporary gcloud profile {profile}: delete it by hand", file=sys.stderr)


def call(url, body, token):
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={"authorization": f"Bearer {token}", "content-type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=TIMEOUT_SECS) as resp:
            return resp.status, dict(resp.headers.items()), resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as err:
        return err.code, dict(err.headers.items()), err.read().decode("utf-8", "replace")
    except urllib.error.URLError as err:
        return None, {}, str(err.reason)


def show(label, result, stream):
    status, headers, raw = result
    kept = {k.lower(): v for k, v in headers.items() if k.lower() in KEPT_HEADERS}
    print(f"\n## {label}: HTTP {status}  {kept}")
    if status != 200:
        print("   error:", raw[:400].replace("\n", " "))
        return status
    if not stream:
        body = json.loads(raw)
        if "choices" in body:
            text = body["choices"][0].get("message", {}).get("content")
        else:
            text = [part.get("text") for part in body.get("content", [])]
        print("   model:", body.get("model"), "| usage:", json.dumps(body.get("usage")))
        print("   content:", json.dumps(text)[:CONTENT_CHARS])
        return status
    lines = raw.splitlines()
    data = [line[5:].strip() for line in lines if line.startswith("data:")]
    kinds = sorted({line[6:].strip() for line in lines if line.startswith("event:")})
    print(f"   {len(data)} data lines; event types: {kinds or 'none'}; last is [DONE]: {data[-1:] == ['[DONE]']}")
    for item in data:
        if item == "[DONE]":
            continue
        try:
            obj = json.loads(item)
        except json.JSONDecodeError:
            print("   unparsable event:", item[:CONTENT_CHARS])
            continue
        message = obj.get("message") or {}
        usage = obj.get("usage") or message.get("usage")
        if usage:
            print(f"   usage in {obj.get('type', 'chunk')} (model {obj.get('model') or message.get('model')}):", json.dumps(usage))
    return status


def probe(project, kind, model, location, token):
    msg = [{"role": "user", "content": PROMPT}]
    if kind == "openai":
        url = f"{HOST}/projects/{project}/locations/{location}/endpoints/openapi/chat/completions"
        plain = {"model": model, "messages": msg, "max_tokens": MAX_TOKENS}
        streamed = {**plain, "stream": True, "stream_options": {"include_usage": True}}
        return [
            show(f"{model} @ {location}, plain", call(url, plain, token), False),
            show(f"{model} @ {location}, stream with include_usage", call(url, streamed, token), True),
        ]
    base = f"{HOST}/projects/{project}/locations/{location}/publishers/anthropic/models/{model}"
    body = {"anthropic_version": "vertex-2023-10-16", "max_tokens": MAX_TOKENS, "messages": msg}
    return [
        show(f"{model} @ {location}, rawPredict", call(base + ":rawPredict", body, token), False),
        show(f"{model} @ {location}, streamRawPredict", call(base + ":streamRawPredict", {**body, "stream": True}, token), True),
    ]


def write_token(path):
    """Writes a token to a new file only the owner can read, and nothing else."""
    token = os.environ.get("VERTEX_TOKEN") or mint_token()
    if not token:
        fail("no token was produced")
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    except OSError as err:
        fail(f"cannot create the token file {path}: {err.strerror}")
    with os.fdopen(fd, "w") as out:
        out.write(token)
    return 0


def main(args):
    if args[:1] == ["--token-file"]:
        if len(args) != 2:
            fail("usage: live-vertex.py --token-file PATH")
        return write_token(args[1])
    project = os.environ.get("VERTEX_PROJECT")
    if not project:
        fail("set VERTEX_PROJECT to the Google Cloud project ID")
    names = args or list(MODELS)
    unknown = [arg for arg in names if arg.partition(":")[0] not in MODELS]
    if unknown:
        fail(f"unknown model {unknown[0]!r}: choose from {', '.join(MODELS)}")
    token = os.environ.get("VERTEX_TOKEN") or mint_token()
    location_default = os.environ.get("VERTEX_LOCATION", "global")
    statuses = []
    for arg in names:
        name, _, location = arg.partition(":")
        kind, model = MODELS[name]
        statuses += probe(project, kind, model, location or location_default, token)
    failed = sum(1 for status in statuses if status != 200)
    print(f"\n{len(statuses) - failed} of {len(statuses)} calls returned 200")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
