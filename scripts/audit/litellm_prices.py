"""Does LiteLLM price the stub's answers exactly? (Gateway Audit Part Two)

    VENV/bin/python -I scripts/audit/litellm_prices.py

Run with the Python of a virtual environment that installed
scripts/audit/litellm-requirements.txt. No network, no database, no
LiteLLM proxy: for every scenario, format and request variant, it builds
the usage the stub answers with (scripts/stub-upstream.py's own
functions), prices it with the stub's referee (the truth, in exact
fractions) and with LiteLLM's own cost code at the prices
audit_litellm.py gives it (Anthropic usage read through LiteLLM's
Anthropic usage conversion, as its proxy reads an Anthropic answer), and
prints one line per scenario and format.

Exact means LiteLLM's cost, a float in dollars, rounds to the truth's
micro-dollars. A request that isn't is a pricing limit of LiteLLM's,
which the audit reports apart from enforcement (fairness guard 1). OpenAI
cache-heavy is shown but never fails the run: its cache-write field is
Garmr's own reading (guard 2), so that table stays out of the
cross-gateway accuracy. Exit 0 when every other line is exact, 1 if not,
2 if LiteLLM isn't importable.
"""

import importlib.util
import sys
from decimal import Decimal
from fractions import Fraction
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from audit_litellm import (  # noqa: E402
    LITELLM_VERSION,
    PROVIDERS,
    SCENARIOS_FILE,
    catalog_entry,
    load_toml,
    model_info,
)
from audit_targets import FORMATS, STUB  # noqa: E402

MICROS_PER_USD = 1_000_000
# Shown, never a failure (guard 2).
EXCLUDED = {("cache-heavy", "openai_chat")}


def load_stub():
    spec = importlib.util.spec_from_file_location("stub_upstream", STUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def stub_usages(stub, name, document):
    """{format: (model, [(usage, true cost as a Fraction)])} for each of the
    scenario's request variants, as the stub answers and prices them."""
    scenario = stub.Scenario(name, SCENARIOS_FILE, None)
    found = {}
    for fmt in (spec["wire"] for spec in FORMATS.values()):
        rules, table = scenario.rules[fmt], document[name][fmt]
        usage_of = (stub.anthropic_scenario_usage if fmt == "anthropic_messages"
                    else stub.chat_scenario_usage)
        answers = []
        for variant in range(document["variants"]):
            body_bytes = table["body_bytes"] + variant * document["step_bytes"]
            usage = usage_of(rules, body_bytes, table["max_tokens"])
            answers.append((usage, scenario.referee.cost(fmt, rules.model, usage)))
        found[fmt] = (rules.model, answers)
    return found


def litellm_cost(litellm, fmt, model, usage):
    """LiteLLM's cost in dollars (a float) for one answer's usage."""
    provider, _ = PROVIDERS[fmt]
    if fmt == "anthropic_messages":
        from litellm.llms.anthropic.chat.transformation import AnthropicConfig

        read = AnthropicConfig().calculate_usage(usage, None)
    else:
        from litellm.types.utils import Usage

        read = Usage(**usage)
    prompt, completion = litellm.cost_per_token(
        model=f"{provider}/{model}",
        custom_llm_provider=provider,
        prompt_tokens=read.prompt_tokens,
        completion_tokens=read.completion_tokens,
        usage_object=read,
    )
    return prompt + completion


def micros(value):
    """Dollars to micro-dollars, exactly (a float through its decimal text)."""
    return Fraction(Decimal(repr(value)) if isinstance(value, float) else value) * MICROS_PER_USD


def main():
    try:
        import litellm
    except ImportError:
        print("litellm_prices: run with the Python of a venv that installed "
              "scripts/audit/litellm-requirements.txt", file=sys.stderr)
        return 2
    installed = getattr(litellm, "__version__", None) or importlib.metadata.version("litellm")
    stub, document = load_stub(), load_toml(SCENARIOS_FILE)
    registered = set()
    failed = False
    print(f"LiteLLM {installed} (pinned {LITELLM_VERSION}), scenarios {SCENARIOS_FILE.name}")
    for name in (key for key, value in document.items() if isinstance(value, dict)):
        for fmt, (model, answers) in stub_usages(stub, name, document).items():
            provider, _ = PROVIDERS[fmt]
            if (fmt, model) not in registered:
                litellm.register_model({f"{provider}/{model}": {
                    **model_info(fmt, catalog_entry(fmt, model)),
                    "litellm_provider": provider, "mode": "chat"}})
                registered.add((fmt, model))
            exact, worst = 0, Fraction(0)
            for usage, truth in answers:
                difference = micros(litellm_cost(litellm, fmt, model, usage)) - micros(truth)
                worst = max(worst, abs(difference))
                exact += abs(difference) < Fraction(1, 2)
            excluded = (name, fmt) in EXCLUDED
            failed |= exact < len(answers) and not excluded
            print(f"{name} {fmt} {model}: {exact} of {len(answers)} exact, largest difference "
                  f"{float(worst):.6f} micro-USD"
                  + (" (shown, not a criterion: guard 2)" if excluded else ""))
    return 1 if failed else 0


if __name__ == "__main__":
    import importlib.metadata

    sys.exit(main())
