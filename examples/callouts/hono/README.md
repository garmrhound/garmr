# Hono callout template (`garmr-callout/v1`)

A minimal Node.js callout service for Garmr's `policy` slot built with Hono, implementing an office-hours policy (weekdays 09:00–17:00 UTC by default).

## What it demonstrates

- Verifying `garmr-signature` (`t=<unix>,v1=<hex HMAC-SHA256>`) over the exact raw request bytes in constant time (`crypto.timingSafeEqual`), refusing timestamps more than 300 seconds away.
- Enforcing the 1 MiB request body limit while streaming (`413 Payload Too Large`).
- Typed `garmr-callout/v1` request/answer shapes (`types.d.ts`) that ignore unknown future fields.
- Returning exact schema answers (`{"decision": "allow"}` or `{"decision": "deny", "reason": "outside_office_hours"}`).

## Run locally

```sh
npm ci

export CALLOUT_SIGNING_SECRET="$(openssl rand -hex 32)"
PORT=8082 npm start
```

Test it with `garmr callout test`:

```sh
garmr callout test http://127.0.0.1:8082/v1/check --secret-env CALLOUT_SIGNING_SECRET
```

## Garmr configuration

```toml
[[extensions]]
name = "office-hours"
slot = "policy"
url = "https://policy.internal:8443/v1/check"
timeout_ms = 50
on_failure = "deny"
data_classification = "identity"
capabilities = ["read_identity"]
signing_secret_env = "CALLOUT_SIGNING_SECRET"
```

Set `OFFICE_HOURS_START` (default `9`) and `OFFICE_HOURS_END` (default `17`) in UTC to change the allowed window.
