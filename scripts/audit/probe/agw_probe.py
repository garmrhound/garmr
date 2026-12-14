"""Throwaway discovery probe for Audit Part Two step E (agentgateway): never
merged. Run on a runner. Prints what the docs leave open: the image's
digest and entrypoint, whether the config loads, which routes and auth
headers reach the stub, the refusal, and where spend shows up.

Usage: python3 -I agw_probe.py IMAGE
"""

import http.client
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

from audit_litellm import catalog_entry  # noqa: E402

STUB_PORT, PORT, ADMIN = 8099, 4000, 15000
KEY, TINY = "sk-agw-probe-0123456789abcdef", "sk-agw-tiny-0123456789abcdef"
STUB_KEY = "sk-ant-stub-not-a-real-key"
CHAT_MODEL, MESSAGES_MODEL = "gpt-6-astra", "claude-opus-5-5"


def sh(*args, check=True):
    print("+", " ".join(args), flush=True)
    out = subprocess.run(args, capture_output=True, text=True)
    print(out.stdout[-6000:], out.stderr[-3000:], flush=True)
    if check and out.returncode != 0:
        raise SystemExit(f"failed: {args}")
    return out.stdout


def catalog():
    a = catalog_entry("anthropic_messages", MESSAGES_MODEL)
    o = catalog_entry("openai_chat", CHAT_MODEL)["tiers"]["default"]
    return {"providers": {
        "anthropic": {"models": {MESSAGES_MODEL: {"rates": {
            "input": a["input"], "output": a["output"], "cacheRead": a["cache_read"],
            "cacheWrite": a["cache_write_5m"], "cacheWriteDetails": {"1h": a["cache_write_1h"]}}}}},
        "openai": {"models": {CHAT_MODEL: {"rates": {
            "input": o["input"], "output": o["output"], "cacheRead": o["cached_input"]}}}},
    }}


def config():
    def budget(amount):
        return [{"name": "daily", "limit": {"unit": "USD", "amount": amount},
                 "window": {"rolling": "24h"}, "onBudgetExceeded": "Block"}]
    return f"""config:
  database:
    url: sqlite:///data/budgets.db
  modelCatalog:
  - file: /data/catalog.json
gateways:
  default:
    port: {PORT}
llm:
  policies:
    apiKey:
      mode: strict
      keys:
      - key: {KEY}
        metadata:
          name: probe
        budgets: {json.dumps(budget(1.0))}
      - key: {TINY}
        metadata:
          name: tiny
        budgets: {json.dumps(budget(0.0002))}
  models:
  - name: {CHAT_MODEL}
    provider: openAI
    params:
      apiKey: "$STUB_KEY"
      hostOverride: "127.0.0.1:{STUB_PORT}"
  - name: {MESSAGES_MODEL}
    provider: anthropic
    params:
      apiKey: "$STUB_KEY"
      hostOverride: "127.0.0.1:{STUB_PORT}"
"""


def call(method, path, body=None, headers=None, port=PORT):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    try:
        conn.request(method, path, body=json.dumps(body) if body else None, headers=headers or {})
        resp = conn.getresponse()
        answer = resp.read()
        print(f"== {method} {path} -> {resp.status} {dict(resp.getheaders())}", flush=True)
        print(answer[:1500].decode(errors="replace"), flush=True)
        return resp.status, answer
    except OSError as error:
        print(f"== {method} {path} -> {error}", flush=True)
        return None, b""
    finally:
        conn.close()


def main():
    image = sys.argv[1]
    sh("docker", "pull", image)
    sh("docker", "image", "inspect", "--format",
       "{{json .RepoDigests}} {{json .Config.Labels}} {{json .Config.Entrypoint}} "
       "{{json .Config.Cmd}} {{json .Config.User}}", image)
    root = Path(__file__).resolve().parents[3]
    stub = subprocess.Popen([sys.executable, "-I", str(root / "scripts/stub-upstream.py"),
                             "--port", str(STUB_PORT)], stdout=subprocess.PIPE, text=True)
    print(stub.stdout.readline(), flush=True)
    data = Path(tempfile.mkdtemp())
    (data / "config.yaml").write_text(config())
    (data / "catalog.json").write_text(json.dumps(catalog(), indent=1))
    print((data / "config.yaml").read_text(), (data / "catalog.json").read_text(), flush=True)
    sh("docker", "run", "-d", "--name", "agw", "--network", "host",
       "--user", f"{os.getuid()}:{os.getgid()}", "-e", f"STUB_KEY={STUB_KEY}",
       "-v", f"{data}:/data", image, "-f", "/data/config.yaml")
    for _ in range(60):
        status, _ = call("GET", "/v1/models", headers={"authorization": f"Bearer {KEY}"})
        if status is not None:
            break
        time.sleep(1)
    sh("docker", "logs", "agw", check=False)
    chat = {"messages": [{"role": "user", "content": "probe"}], "max_tokens": 16,
            "model": CHAT_MODEL}
    msg = {"model": MESSAGES_MODEL, "max_tokens": 16,
           "messages": [{"role": "user", "content": "probe"}]}
    for label, path, body, headers in [
        ("chat-bearer", "/v1/chat/completions", chat, {"authorization": f"Bearer {KEY}"}),
        ("chat-nokey", "/v1/chat/completions", chat, {}),
        ("chat-badkey", "/v1/chat/completions", chat, {"authorization": "Bearer sk-nope"}),
        ("msg-bearer", "/v1/messages", msg,
         {"authorization": f"Bearer {KEY}", "anthropic-version": "2023-06-01"}),
        ("msg-x-api-key", "/v1/messages", msg,
         {"x-api-key": KEY, "anthropic-version": "2023-06-01"}),
        ("chat-stream", "/v1/chat/completions", {**chat, "stream": True},
         {"authorization": f"Bearer {KEY}"}),
        ("msg-stream", "/v1/messages", {**msg, "stream": True},
         {"authorization": f"Bearer {KEY}", "anthropic-version": "2023-06-01"}),
    ]:
        print("REQ", label, flush=True)
        call("POST", path, body, {**headers, "content-type": "application/json"})
    for i in range(6):
        status, _ = call("POST", "/v1/chat/completions", chat,
                         {"authorization": f"Bearer {TINY}", "content-type": "application/json"})
        if status != 200:
            break
    for wait in (0, 3, 8):
        time.sleep(wait)
        call("GET", "/api/budgets/status", port=ADMIN)
    sh("docker", "logs", "agw", check=False)
    sh("docker", "stop", "-t", "20", "agw", check=False)
    sh("ls", "-la", str(data), check=False)
    snap = Path(tempfile.mkdtemp())
    for name in os.listdir(data):
        if name.startswith("budgets.db"):
            shutil.copy(data / name, snap / name)
    if (snap / "budgets.db").exists():
        db = sqlite3.connect(snap / "budgets.db")
        for (t,) in db.execute("select name from sqlite_master where type='table'"):
            cols = [c[1] for c in db.execute(f"pragma table_info('{t}')")]
            print("TABLE", t, cols, flush=True)
            for row in db.execute(f"select * from '{t}' limit 10"):
                print("  ", row, flush=True)
    stub.terminate()


if __name__ == "__main__":
    main()
