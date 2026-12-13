# Platforms

Garmr runs on any platform that runs a container. A few platform settings break it in ways that are easy to miss. Check these before you deploy. The container itself is described in the [README](../README.md#container) and [operations](operations.md#deployment-topology).

## Keep the CPU allocated between requests

Garmr does work outside requests: the writer records each request's real cost after the response, the refresher reloads keys, and a `LISTEN` connection picks up key and budget changes within a second. A platform that throttles the CPU between requests stalls all three until the next request arrives: spend is counted late, and key changes, revocations included, can take effect late.

- **Cloud Run:** use instance-based billing (`gcloud run deploy --no-cpu-throttling`). The default, request-based billing, allocates CPU only while a request is being processed.
- Other platforms with a similar mode: turn it off, or give Garmr a platform that keeps it running.

## Keep at least one instance running

Scale-to-zero means a cold start on the next request: Garmr connects to Postgres, loads every key, rule and current spend, and only then opens its port. In [ephemeral mode](../README.md#without-a-database-ephemeral-mode) it is worse: scaling to zero loses every key, budget and spend, and a generated dev key changes. Set a minimum of one instance (on Cloud Run, minimum instances).

## Run one instance per budget, for now

Each instance keeps its own in-memory counters. In durable mode several instances share budgets through Postgres, but their memory differs during an outage (see [running more than one instance](operations.md#running-more-than-one-instance)); in ephemeral mode each instance enforces the whole cap on its own, so two allow twice the budget. Leases and tested scale-out come in milestone 7. Until then, set the platform's maximum instances to one in ephemeral mode, and use `on_store_unavailable = block` with more than one durable instance.

## Don't put a transaction-mode pooler in front of Postgres

Garmr uses one `DATABASE_URL` for everything, including its change listener (`LISTEN` needs a session of its own) and the migration lock. A pooler in transaction mode, such as PgBouncer with `pool_mode = transaction` or a managed pooler's transaction port, breaks both. Connect directly, or through a session-mode pooler (which saves no connections). The Cloud SQL Auth Proxy is a tunnel, not a pooler, and works ([Google Cloud SQL](operations.md#google-cloud-sql)).

## Give shutdown more than 9 seconds

On `SIGTERM`, Garmr drains open requests for up to 6 seconds, then writes their settlements, and is gone within 9 seconds. A platform that kills it sooner loses the settlements still queued and the log lines that record them as lost.

- **Docker:** `--stop-timeout 10`, or `stop_grace_period: 10s` in Compose. Docker Desktop was seen killing after about 3 seconds without it.
- **Kubernetes:** the default `terminationGracePeriodSeconds` of 30 is enough.
- **Cloud Run:** sends `SIGKILL` 10 seconds after `SIGTERM`, a second after Garmr's 9 second deadline.

See [graceful shutdown](operations.md#graceful-shutdown).

## One port, a platform's `PORT`, and probes

- **`PORT`:** the image listens on `0.0.0.0:8080`; a platform's `PORT` changes only the port.
- **One routed port:** the admin API and metrics have listeners of their own. On a platform that routes one port, set `server.single_port = true` ([single-port mode](operations.md#single-port-mode)), and block `/admin/` at the proxy if the gateway is reachable from the internet.
- **Probes:** point liveness at `GET /healthz` and readiness at `GET /readyz`. The image has no shell, so use HTTP probes.

## TLS and timeouts come from the platform

Garmr speaks plain HTTP/1.1. Its own limits are per listener (10 s for headers, 60 s for a body, 30 s for a client that reads nothing, 512 connections), not per client. Put it behind the platform's load balancer or a reverse proxy that terminates TLS and limits connections per client, and keep the balancer's idle timeout for its connections to Garmr below `server.header_read_timeout_ms` ([operations](operations.md#deployment-topology), [limitations](limitations.md)). A managed platform's front end (Cloud Run's, for example) terminates TLS for you; check what it does about slow clients.
