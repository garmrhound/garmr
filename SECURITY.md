# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately. Do not open a public issue, pull request or discussion.

1. Go to the repository's [Security tab](https://github.com/garmrhound/garmr/security).
2. Choose **Report a vulnerability**. This opens a private advisory that only you and the maintainers can see.
3. Describe the problem, the version or commit, and how to reproduce it. A proof of concept helps, but is not required.

Never put a real provider key, gateway key or admin token in a report. Use a made-up or revoked one.

If you cannot use GitHub's private reporting, open a public issue that says only that you have something to report privately, with no details. The maintainer will reply with a way to send it.

## Supported versions

Only the latest release gets security fixes. Before the first release, that means the `main` branch. Fixes are not backported to older releases.

## What's in scope

Anything in this repository:

- the gateway (`/v1/messages`, `/v1/chat/completions`, `/garmr/v1/budget`), the admin API and the metrics listener;
- the container image built from the `Dockerfile`, and the release artefacts once releases exist;
- the CI workflows under `.github/`.

Examples of what we want to hear about:

- getting through without a valid key, or acting as another key, member, team or org;
- an admin action without a valid admin token or admin key;
- a key, token, prompt or response appearing in logs, usage records, metrics or error bodies;
- a request getting past a hard cap, or spend that is undercounted. Budget enforcement is the product, so an accounting bug that lets spend escape a budget is a security issue;
- headers or bodies crossing the gateway that the allowlists should stop;
- SQL injection, request smuggling, or a parser that a crafted body can crash or exhaust;
- a dependency that is exploitable through how Garmr uses it.

## What's out of scope

- Vulnerabilities in the providers Garmr forwards to (Anthropic, OpenAI and others). Report those to the provider.
- A vulnerability in a dependency that Garmr's use doesn't expose. Report it upstream. We update dependencies, and `cargo deny` checks them.
- The known gaps listed in [docs/limitations.md](docs/limitations.md), such as the lack of rate limiting. Those are documented limits, not hidden flaws. A way to make one of them worse than documented is in scope.
- Deployments that go against the documentation, such as an admin port open to the internet or cleartext HTTP to a remote provider with `allow_cleartext` set.
- Slow or numerous connections to a gateway that has no reverse proxy in front. Garmr has no header-read timeout, no total deadline on reading a request body on the gateway listener (the admin API bounds each request to 10 s, body included) and no cap on connections or requests in flight beyond the limits [docs/limitations.md](docs/limitations.md) lists, and its listeners also accept cleartext HTTP/2 under hyper's default settings. It expects a reverse proxy or load balancer that terminates TLS, enforces header and body timeouts and limits connections. These are fixed before 1.0, with an accept loop of Garmr's own. A crafted request that exhausts a gateway behind such a proxy is in scope.
- Denial of service that needs only a large volume of traffic.

## What happens next

Garmr has one maintainer, who works on it in their own time. These are targets, not guarantees:

- an acknowledgement within 7 days;
- a first assessment (whether it's a vulnerability, and how serious) within 14 days;
- for a serious issue, a fix or a mitigation as soon as we can, aiming for 30 days.

If a target slips, the maintainer will say so in the advisory rather than go quiet.

We fix the issue in private, release the fix, then publish the advisory. We ask you to keep the details private until then, or for 90 days from your report, whichever comes first. If a fix needs longer, we will agree a date with you. With your permission, the advisory credits you.

There is no bug bounty.
