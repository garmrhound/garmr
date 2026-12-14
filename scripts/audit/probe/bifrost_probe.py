"""Throwaway discovery probe for Audit Part Two step D (Bifrost): never
merged. Run on a runner by the probe branch's workflow. Prints what the
docs leave open: the image's digest and version, whether config.json's
pricing overrides and budgets load, the routes and model names that reach
the stub, and what Bifrost reports as a key's usage. Bodies printed are the
stub's (counts only), never a prompt beyond a fixed test string.

Usage: python3 -I bifrost_probe.py IMAGE
"""

import http.client
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

from audit_litellm import catalog_entry, model_info  # noqa: E402

STUB_PORT = 8099
BIFROST_PORT = 8080
VK = "sk-bf-probe-0123456789abcdef"
STUB_KEY = "sk-ant-stub-not-a-real-key"
CHAT_MODEL = "gpt-6-astra"
MESSAGES_MODEL = "claude-opus-5-5"


def sh(*args, check=True):
    print("+", " ".join(args), flush=True)
    out = subprocess.run(args, capture_output=True, text=True)
    print(out.stdout[-4000:], out.stderr[-2000:], flush=True)
    if check and out.returncode != 0:
        raise SystemExit(f"failed: {args}")
    return out.stdout


def patch(fmt, model):
    info = model_info(fmt, catalog_entry(fmt, model))
    return {k: v for k, v in info.items() if k.endswith("cost") or "cost_per" in k}


def config():
    overrides = []
    for i, (fmt, model) in enumerate(
        [("openai_chat", CHAT_MODEL), ("anthropic_messages", MESSAGES_MODEL)]
    ):
        overrides.append({
            "id": f"price-{i}",
            "name": f"stub prices {model}",
            "scope_kind": "global",
            "match_type": "exact",
            "pattern": model,
            "request_types": ["chat_completion", "text_completion", "responses"],
            "pricing_patch": json.dumps(patch(fmt, model)),
        })
    stub = f"http://127.0.0.1:{STUB_PORT}"
    provider = lambda path: {  # noqa: E731
        "keys": [{"name": "stub", "value": "env.STUB_KEY", "models": ["*"], "weight": 1.0}],
        "network_config": {"base_url": stub + path, "allow_private_network": True},
    }
    return {
        "client": {"enforce_auth_on_inference": True, "drop_excess_requests": False},
        "providers": {"openai": provider(""), "anthropic": provider("")},
        "governance": {
            "virtual_keys": [{
                "id": "vk-probe",
                "name": "probe",
                "value": VK,
                "provider_configs": [
                    {"provider": "openai", "allowed_models": ["*"], "key_ids": ["*"]},
                    {"provider": "anthropic", "allowed_models": ["*"], "key_ids": ["*"]},
                ],
            }],
            "budgets": [{
                "id": "budget-probe", "max_limit": 1.0, "reset_duration": "1d",
                "virtual_key_id": "vk-probe",
            }],
            "pricing_overrides": overrides,
        },
    }


def call(method, path, body=None, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", BIFROST_PORT, timeout=30)
    try:
        conn.request(method, path, body=json.dumps(body) if body else None,
                     headers=headers or {})
        resp = conn.getresponse()
        data = resp.read()
        print(f"== {method} {path} -> {resp.status}", flush=True)
        print({k: v for k, v in resp.getheaders()}, flush=True)
        print(data[:3000].decode(errors="replace"), flush=True)
        return resp.status, data
    except OSError as error:
        print(f"== {method} {path} -> {error}", flush=True)
        return None, b""
    finally:
        conn.close()


def main():
    image = sys.argv[1]
    sh("docker", "pull", image)
    sh("docker", "image", "inspect", "--format",
       "{{json .RepoDigests}} {{json .Config.Labels}} {{json .Config.Entrypoint}} {{json .Config.Cmd}} {{json .Config.Env}}",
       image)
    root = Path(__file__).resolve().parents[3]
    stub = subprocess.Popen(
        [sys.executable, "-I", str(root / "scripts/stub-upstream.py"), "--port", str(STUB_PORT)],
        stdout=subprocess.PIPE, text=True)
    print(stub.stdout.readline(), flush=True)
    data = Path(tempfile.mkdtemp())
    data.chmod(0o777)
    (data / "config.json").write_text(json.dumps(config(), indent=1))
    print((data / "config.json").read_text(), flush=True)
    sh("docker", "run", "-d", "--name", "bifrost", "--network", "host",
       "-e", f"STUB_KEY={STUB_KEY}", "-v", f"{data}:/app/data", image)
    for _ in range(60):
        status, _ = call("GET", "/health")
        if status == 200:
            break
        time.sleep(2)
    sh("docker", "logs", "bifrost", check=False)
    vk = {"x-bf-vk": VK, "content-type": "application/json"}
    chat = {"messages": [{"role": "user", "content": "probe"}], "max_tokens": 16}
    for model in (f"openai/{CHAT_MODEL}", CHAT_MODEL):
        call("POST", "/v1/chat/completions", {**chat, "model": model}, vk)
    call("POST", "/v1/chat/completions", {**chat, "model": f"openai/{CHAT_MODEL}"},
         {"content-type": "application/json"})
    msg = {"model": MESSAGES_MODEL, "max_tokens": 16,
           "messages": [{"role": "user", "content": "probe"}]}
    for path in ("/anthropic/v1/messages", "/v1/messages"):
        call("POST", path, msg, {**vk, "anthropic-version": "2023-06-01"})
    call("POST", "/v1/chat/completions",
         {**chat, "model": f"anthropic/{MESSAGES_MODEL}"}, vk)
    time.sleep(5)
    for path in ("/api/governance/virtual-keys", "/api/governance/budgets",
                 "/api/governance/pricing-overrides", "/api/version", "/version"):
        call("GET", path)
    sh("docker", "logs", "bifrost", check=False)
    sh("ls", "-la", str(data), check=False)
    stub.terminate()


if __name__ == "__main__":
    main()
