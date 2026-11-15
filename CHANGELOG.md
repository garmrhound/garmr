# Changelog

All notable changes to Garmr are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed

- **Breaking:** a remote `DATABASE_URL` without `sslmode=verify-full` or `verify-ca` is now refused at startup, and by `garmr check` (exit 1), with a message that never repeats the URL. Set `[database] allow_insecure_tls = true` in the config file to keep the old behaviour: Garmr then starts and warns once, as before. Remote means anything but a loopback address, `localhost` or a Unix socket, so a local Postgres or the Cloud SQL Auth Proxy on loopback needs nothing. There is no environment variable for the opt-out, because configuration from the environment alone is for ephemeral mode. A durable setup that is only `DATABASE_URL`, with no config file, and reaches a remote server without verified TLS must now add a config file with the opt-out, or use `sslmode=verify-full`. The bundled `config/gateway.compose.toml` sets the opt-out for the compose Postgres, which has no TLS; never copy that line to a deployment. See [database TLS](docs/operations.md#database-tls).
- **Breaking:** each entry of `GET /admin/v1/audit` now names who made the change as `changed_by`; the `actor` key is gone. The values (`seed`, `bootstrap-admin`, `admin-key:<name>`) are unchanged, and the stored `admin_audit.actor` column keeps its name. It is output only, so nothing reads `actor` as an alias. "Actor" is kept for the request's actor type (milestone 6a). See [deprecations](docs/deprecations.md).

### Fixed

- A `/v1/messages` stream with an event over 64 KiB that carries no usage (a large `content_block_start` from a web search or fetch, say) is no longer marked `usage_uncertain`. It used to settle at its admission estimate; it now settles at its real usage. An oversized line in an event that matters, or one that passed the cap before its `event:` line, is still reported as before. OpenAI Chat streams were not affected.
