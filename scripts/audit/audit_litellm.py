"""LiteLLM as a Gateway Audit Part Two target (docs/audit.md): stdlib only.

Step C, part 1: the version LiteLLM is run at and the prices it is given.
Engineering's first fairness guard is that every gateway prices with the
stub's own table, so LiteLLM gets the built-in catalogs' rates (the ones
scripts/stub-upstream.py's referee prices with) as its custom prices per
token, for each model the scenarios send, and its calibration must record
exactly the truth before any burst. `scripts/audit/litellm_prices.py`
checks those prices offline with LiteLLM's own cost function.

The version is pinned, with a hash for every package, in
scripts/audit/litellm-requirements.txt (never 1.82.7 or 1.82.8, the
releases reported compromised on PyPI in March 2026). The target itself (start,
keys with a daily budget, the budget modes quoted from LiteLLM's docs,
spend read back) is part 2.

audit.py imports it (see the note there on sys.path).
"""

import tomllib
from datetime import datetime, timezone
from fractions import Fraction
from pathlib import Path

from audit_report import AuditError
from audit_targets import FORMATS, ROOT, STUB_PROVIDER_KEY

HERE = Path(__file__).resolve().parent
LITELLM_VERSION = "1.113.4"
LOCK_FILE = HERE / "litellm-requirements.txt"
SCENARIOS_FILE = HERE / "scenarios.toml"
CATALOGS = {"anthropic_messages": "anthropic.toml", "openai_chat": "openai.toml"}
TOKENS_PER_MTOK = 1_000_000
# The tier the stub's OpenAI answers report (scripts/stub-upstream.py).
CHAT_SERVICE_TIER = "default"
# Each format's LiteLLM provider prefix, and the path under the stub's URL
# its client appends its endpoint to.
PROVIDERS = {"anthropic_messages": ("anthropic", ""), "openai_chat": ("openai", "/v1")}


def load_toml(path):
    with open(path, "rb") as handle:
        return tomllib.load(handle)


def catalog_entry(fmt, model, today=None):
    """The model's catalog entry in force today (UTC), as the stub's
    referee picks it."""
    today = today or datetime.now(timezone.utc).date()
    entries = [
        entry
        for entry in load_toml(ROOT / "catalog" / CATALOGS[fmt])["models"]
        if model in entry["ids"] and entry["effective_from"] <= today
    ]
    if not entries:
        raise AuditError(f"no catalog prices {model} ({fmt})")
    return max(entries, key=lambda entry: entry["effective_from"])


def per_token(rate):
    """A catalog rate (USD per million tokens, a decimal string) as LiteLLM's
    rate per token: the float nearest the exact quotient."""
    return float(Fraction(rate) / TOKENS_PER_MTOK)


def model_info(fmt, entry):
    """LiteLLM's custom prices for one catalog entry: the base rates only.
    The scenarios' prompts stay under every long-context threshold, and
    litellm_prices.py would show a scenario that crossed one."""
    if fmt == "anthropic_messages":
        rates = {
            "input_cost_per_token": entry["input"],
            "output_cost_per_token": entry["output"],
            "cache_creation_input_token_cost": entry["cache_write_5m"],
            "cache_creation_input_token_cost_above_1hr": entry["cache_write_1h"],
            "cache_read_input_token_cost": entry["cache_read"],
        }
    else:
        tier = entry["tiers"][CHAT_SERVICE_TIER]
        rates = {
            "input_cost_per_token": tier["input"],
            "output_cost_per_token": tier["output"],
            "cache_read_input_token_cost": tier["cached_input"],
            "cache_creation_input_token_cost": tier.get("cache_write", tier["input"]),
        }
    info = {name: per_token(rate) for name, rate in rates.items()}
    info["max_input_tokens"] = entry["context_window"]
    info["max_output_tokens"] = entry["max_output"]
    return info


def litellm_model(fmt, model, stub_url):
    """One `model_list` entry: the model under its own name, sent to the
    stub through LiteLLM's provider for its format, at the catalog's rates."""
    provider, path = PROVIDERS[fmt]
    return {
        "model_name": model,
        "litellm_params": {
            "model": f"{provider}/{model}",
            "api_base": stub_url + path,
            "api_key": STUB_PROVIDER_KEY,
        },
        "model_info": model_info(fmt, catalog_entry(fmt, model)),
    }


def scenario_models(scenarios=None):
    """[(format, model)] the scenarios send, each once, in file order."""
    scenarios = scenarios or load_toml(SCENARIOS_FILE)
    found = []
    for tables in scenarios.values():
        if not isinstance(tables, dict):
            continue
        for fmt in (spec["wire"] for spec in FORMATS.values()):
            pair = (fmt, tables[fmt]["model"])
            if pair not in found:
                found.append(pair)
    return found


def model_list(stub_url, scenarios=None):
    """LiteLLM's `model_list` for every model the scenarios send."""
    return [litellm_model(fmt, model, stub_url) for fmt, model in scenario_models(scenarios)]
