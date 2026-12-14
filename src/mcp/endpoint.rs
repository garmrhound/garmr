//! Streamable HTTP endpoint for declared remote MCP servers (milestone 17,
//! ADR 0009 sections 1–4 and 7).
//!
//! Each declared `[[mcp_servers]]` entry is served at `/mcp/{slug}`:
//! 1. Refuse unknown server slugs (404), unlisted `Origin` headers (403,
//!    before anything else is read), and any URL query string (400).
//! 2. Authenticate the caller with a gateway key (401 with
//!    `WWW-Authenticate: Bearer`; the client's token never leaves Garmr).
//! 3. Validate the MCP `2026-07-28` wire contract (`mcp::wire::parse_request`),
//!    bounded by [`crate::proxy::LargeBodies`] for bodies over 1 MiB.
//! 4. Evaluate the caller's allowlist grants (`mcp::grants::decide`, deny by
//!    default; 403 `-31000` `mcp_not_allowed` with no `WWW-Authenticate`).
//! 5. Forward to the server's fixed `base_url` with Garmr's own credential,
//!    strict header allowlists in both directions, `Mcp-Param-*` forwarded as
//!    one bounded family without logging, `Mcp-Session-Id` and upstream
//!    `Cache-Control` dropped, and the request body verbatim (preserving
//!    `resources/read` URI spelling).
//! 6. Filter list responses and rewrite `cacheScope` to `"private"` on every
//!    forwarded 2xx answer that carries it (JSON and SSE), failing closed with
//!    `502` when a 2xx response cannot be safely framed or parsed.
//! 7. Emit exactly one `Completed::tool_call` event through the outbox per
//!    authenticated request (never arguments, results, or `Mcp-Param-*` values;
//!    no counting, holds, or dollars in slice 2).

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{ConnectInfo, FromRequest, Path, Request, State, rejection::BytesRejection},
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode,
        header::{
            ACCEPT, ALLOW, CONTENT_ENCODING, CONTENT_TYPE, ORIGIN, RETRY_AFTER, WWW_AUTHENTICATE,
        },
    },
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value};

use crate::{
    AppState, auth, body_deadline,
    error::{GatewayError, REASON_HEADER, ReasonCode},
    identity::Identity,
    mcp::{
        McpServer,
        grants::{self, CompletionTarget, Decision, McpRequest, PrincipalGrants},
        response as mcp_response,
        uri::UriResourceMatcher,
        wire::{
            HEADER_MCP_METHOD, HEADER_MCP_NAME, HEADER_PROTOCOL_VERSION, JSONRPC_GARMR_REFUSED,
            JSONRPC_INVALID_REQUEST, JsonRpcId, MCP_PARAM_HEADER_PREFIX, McpMethod,
            McpRequestFacts, McpTarget, SUPPORTED_PROTOCOL_VERSION, WireRejection,
            extract_jsonrpc_id, parse_request,
        },
    },
    model_name,
    record::{
        BodyEnd, UsageRecord,
        outbox::{Completed, Outbox},
    },
    request_id::RequestId,
};

const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");
const TRACESTATE: HeaderName = HeaderName::from_static("tracestate");
const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
const DEFAULT_ACCEPT: HeaderValue = HeaderValue::from_static("application/json, text/event-stream");
const JSON_CONTENT_TYPE: HeaderValue = HeaderValue::from_static("application/json");
const PROTOCOL_VERSION_VALUE: HeaderValue = HeaderValue::from_static(SUPPORTED_PROTOCOL_VERSION);
const WWW_AUTH_BEARER: HeaderValue = HeaderValue::from_static("Bearer");
const RETRY_AFTER_ONE: HeaderValue = HeaderValue::from_static("1");

/// Maximum upstream MCP response body buffered for filtering/rewriting (16 MiB).
pub(crate) const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Handles any HTTP request to `/mcp/{slug}`.
pub async fn handle(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Extension(request_id): Extension<RequestId>,
    mut request: Request,
) -> Response {
    let Some(server) = state.mcp_servers.get(&slug).cloned() else {
        return GatewayError::NotFound.into_response();
    };

    // 1. Origin check before anything else is read (ADR 0009 section 1).
    if !origin_allowed(request.headers(), server.allowed_origins()) {
        return jsonrpc_error_response(
            StatusCode::FORBIDDEN,
            JSONRPC_GARMR_REFUSED,
            "origin is not allowed",
            ReasonCode::McpOriginNotAllowed,
            &request_id,
            Value::Null,
            None,
            None,
            None,
            None,
        );
    }

    // 2. Refuse any URL query string before auth or body read (ADR 0009
    // section 2: `/mcp/{slug}` takes no query parameters, and tokens must
    // never be sent in the query string).
    if request.uri().query().is_some() {
        return jsonrpc_error_response(
            StatusCode::BAD_REQUEST,
            JSONRPC_INVALID_REQUEST,
            "query parameters are not allowed on MCP endpoints",
            ReasonCode::InvalidRequest,
            &request_id,
            Value::Null,
            None,
            None,
            None,
            None,
        );
    }

    // 3. Authenticate the caller (gateway key; never passed upstream).
    let identity = match auth::authenticate(&state, request.headers()).await {
        Ok(identity) => identity,
        Err(error) => {
            let peer = request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| addr.ip());
            auth::log_unauthenticated_rejection(peer, &error);
            return auth_error_response(error, &request_id);
        }
    };
    auth::mark_credentials_sensitive(request.headers_mut());

    // Once authenticated, every exit path writes exactly one `Completed::tool_call`
    // event through the outbox (guard with `Drop` fallback).
    let mut recorder = McpRecorder::start(
        Arc::clone(&state.mcp_outbox),
        request_id.clone(),
        Arc::clone(&identity),
        server.slug().to_owned(),
    );

    let (parts, body) = request.into_parts();

    // 4. Non-POST methods get 405 with `Allow: POST` without reading a body.
    if parts.method != Method::POST {
        let reason = ReasonCode::McpHttpMethodNotAllowed;
        recorder.finish(StatusCode::METHOD_NOT_ALLOWED, None, false, None, false);
        return jsonrpc_error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            JSONRPC_INVALID_REQUEST,
            "method not allowed: use POST",
            reason,
            &request_id,
            Value::Null,
            Some("POST"),
            None,
            None,
            None,
        );
    }

    // 5. Read the bounded request body via `Bytes::from_request`, which
    // enforces the router's `DefaultBodyLimit` (32 MiB) and distinguishes
    // body-deadline timeout (408) from length limit (413) and mid-body I/O
    // errors (400), matching `proxy::body_rejection`.
    let method = parts.method.clone();
    let client_headers = parts.headers.clone();
    let body_bytes = match Bytes::from_request(Request::from_parts(parts, body), &state).await {
        Ok(bytes) => bytes,
        Err(rejection) => {
            let (status, reason, message) = classify_body_rejection(&rejection);
            recorder.finish(status, None, false, None, false);
            return jsonrpc_error_response(
                status,
                JSONRPC_INVALID_REQUEST,
                message,
                reason,
                &request_id,
                Value::Null,
                None,
                None,
                None,
                None,
            );
        }
    };

    // 6. Validate the MCP 2026-07-28 wire contract, gated by `LargeBodies`
    // when the request body exceeds `INLINE_PARSE_MAX_BYTES`.
    let parse_method = method.clone();
    let parse_headers = client_headers.clone();
    let parse_body = body_bytes.clone();
    let parse_origins = server.allowed_origins().to_vec();
    let parse_outcome = state
        .large_bodies
        .run(body_bytes.len(), move || {
            match parse_request(&parse_method, &parse_headers, &parse_body, &parse_origins) {
                Ok(facts) => Ok(facts),
                Err(rejection) => {
                    let id = extract_jsonrpc_id(&parse_body);
                    Err((rejection, id))
                }
            }
        })
        .await;

    let facts = match parse_outcome {
        Ok(Ok(facts)) => facts,
        Ok(Err((rejection, id))) => {
            let status = rejection.http_status();
            let reason = rejection_reason(rejection);
            let id_value = id.as_ref().map_or(Value::Null, id_to_value);
            recorder.finish(status, None, false, None, false);
            return jsonrpc_error_response(
                status,
                rejection.jsonrpc_code(),
                rejection.message(),
                reason,
                &request_id,
                id_value,
                rejection.allow_header(),
                rejection.supported_versions(),
                None,
                None,
            );
        }
        Err(error) => {
            return large_body_error_response(error, &request_id, Value::Null, &mut recorder);
        }
    };

    if let McpTarget::Tool(name) = facts.target() {
        recorder.set_tool(name);
    }

    // 7. Evaluate the caller's allowlist grants (deny by default).
    let principal_grants = match &state.mcp_grants {
        Some(cache) => cache.snapshot().grants_for(&identity),
        None => PrincipalGrants::new(),
    };
    let grant_request = to_grant_request(server.slug(), &facts);
    if let Decision::Denied { .. } =
        grants::decide(&principal_grants, &grant_request, &UriResourceMatcher)
    {
        recorder.finish(StatusCode::FORBIDDEN, None, false, None, false);
        return jsonrpc_error_response(
            StatusCode::FORBIDDEN,
            JSONRPC_GARMR_REFUSED,
            "MCP target is not allowed",
            ReasonCode::McpNotAllowed,
            &request_id,
            id_to_value(facts.id()),
            None,
            None,
            None,
            None,
        );
    }

    // 8. Forward to the declared upstream server with Garmr's own credential.
    forward_to_upstream(
        &state,
        &server,
        &client_headers,
        body_bytes,
        &facts,
        principal_grants,
        &request_id,
        recorder,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn forward_to_upstream(
    state: &AppState,
    server: &McpServer,
    client_headers: &HeaderMap,
    body_bytes: Bytes,
    facts: &McpRequestFacts,
    grants: PrincipalGrants,
    request_id: &RequestId,
    mut recorder: McpRecorder,
) -> Response {
    let upstream_headers = build_upstream_headers(client_headers, server);
    recorder.mark_sent_upstream();
    let response = match server
        .client()
        .post(server.base_url().clone())
        .headers(upstream_headers)
        .body(body_bytes)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(error) => {
            let error = error.without_url();
            let maybe_delivered = !error.is_connect();
            let (status, reason, message) = if error.is_timeout() {
                tracing::warn!(server = server.slug(), "MCP upstream request timed out");
                (
                    StatusCode::GATEWAY_TIMEOUT,
                    ReasonCode::UpstreamTimeout,
                    "upstream MCP server timed out",
                )
            } else {
                tracing::warn!(server = server.slug(), "MCP upstream request failed");
                (
                    StatusCode::BAD_GATEWAY,
                    ReasonCode::UpstreamUnavailable,
                    "upstream MCP server unavailable",
                )
            };
            recorder.finish(
                status,
                None,
                false,
                Some(BodyEnd::UpstreamFailed),
                maybe_delivered,
            );
            return jsonrpc_error_response(
                status,
                JSONRPC_GARMR_REFUSED,
                message,
                reason,
                request_id,
                id_to_value(facts.id()),
                None,
                None,
                None,
                None,
            );
        }
    };

    let upstream_status = response.status();
    if upstream_status == StatusCode::UNAUTHORIZED
        || upstream_status == StatusCode::FORBIDDEN
        || upstream_status.is_redirection()
    {
        tracing::warn!(
            server = server.slug(),
            upstream_status = upstream_status.as_u16(),
            "MCP upstream rejected gateway credential or attempted redirect"
        );
        recorder.finish(
            StatusCode::BAD_GATEWAY,
            Some(upstream_status),
            false,
            Some(BodyEnd::Complete),
            false,
        );
        return jsonrpc_error_response(
            StatusCode::BAD_GATEWAY,
            JSONRPC_GARMR_REFUSED,
            "upstream MCP server unavailable",
            ReasonCode::UpstreamUnavailable,
            request_id,
            id_to_value(facts.id()),
            None,
            None,
            None,
            None,
        );
    }

    let resp_headers = response.headers().clone();
    let content_kind = classify_content_type(&resp_headers);
    let is_sse = matches!(content_kind, ResponseContentKind::Sse);

    // Fail closed on unexpected Content-Encoding on 2xx responses: Garmr does
    // not decompress upstream bodies, so forwarding compressed bytes would
    // bypass list filtering and `cacheScope: "private"` rewriting.
    if upstream_status.is_success() && has_unexpected_content_encoding(&resp_headers) {
        tracing::warn!(
            server = server.slug(),
            "MCP upstream returned unexpected Content-Encoding on 2xx response"
        );
        recorder.finish(
            StatusCode::BAD_GATEWAY,
            Some(upstream_status),
            is_sse,
            Some(BodyEnd::Complete),
            true,
        );
        return jsonrpc_error_response(
            StatusCode::BAD_GATEWAY,
            JSONRPC_GARMR_REFUSED,
            "upstream MCP server response unreadable",
            ReasonCode::UpstreamUnavailable,
            request_id,
            id_to_value(facts.id()),
            None,
            None,
            None,
            None,
        );
    }

    let raw_body = match read_bounded_body(response, MAX_RESPONSE_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            tracing::warn!(
                server = server.slug(),
                "MCP upstream response body failed or exceeded limit"
            );
            recorder.finish(
                StatusCode::BAD_GATEWAY,
                Some(upstream_status),
                is_sse,
                Some(BodyEnd::UpstreamFailed),
                true,
            );
            return jsonrpc_error_response(
                StatusCode::BAD_GATEWAY,
                JSONRPC_GARMR_REFUSED,
                "upstream MCP server response unreadable",
                ReasonCode::UpstreamUnavailable,
                request_id,
                id_to_value(facts.id()),
                None,
                None,
                None,
                None,
            );
        }
    };

    let transformed = if upstream_status.is_success() {
        let allow_empty = raw_body.is_empty()
            && !is_list_method(facts.method())
            && matches!(
                upstream_status,
                StatusCode::ACCEPTED | StatusCode::NO_CONTENT
            );
        if allow_empty || !mcp_response::needs_response_transform(facts.method()) {
            raw_body
        } else {
            let Some(is_sse_kind) = (match content_kind {
                ResponseContentKind::Json => Some(false),
                ResponseContentKind::Sse => Some(true),
                ResponseContentKind::Other => None,
            }) else {
                tracing::warn!(
                    server = server.slug(),
                    "MCP upstream returned unsupported Content-Type on 2xx response"
                );
                recorder.finish(
                    StatusCode::BAD_GATEWAY,
                    Some(upstream_status),
                    false,
                    Some(BodyEnd::Complete),
                    true,
                );
                return jsonrpc_error_response(
                    StatusCode::BAD_GATEWAY,
                    JSONRPC_GARMR_REFUSED,
                    "upstream MCP server response unreadable",
                    ReasonCode::UpstreamUnavailable,
                    request_id,
                    id_to_value(facts.id()),
                    None,
                    None,
                    None,
                    None,
                );
            };

            let method = facts.method();
            let slug = server.slug().to_owned();
            let len = raw_body.len();
            let transform_outcome = state
                .large_bodies
                .run(len, move || {
                    mcp_response::transform_body(&raw_body, is_sse_kind, method, &slug, &grants)
                })
                .await;

            match transform_outcome {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(_)) => {
                    tracing::warn!(
                        server = server.slug(),
                        "MCP upstream 2xx response could not be safely framed or parsed"
                    );
                    recorder.finish(
                        StatusCode::BAD_GATEWAY,
                        Some(upstream_status),
                        is_sse,
                        Some(BodyEnd::Complete),
                        true,
                    );
                    return jsonrpc_error_response(
                        StatusCode::BAD_GATEWAY,
                        JSONRPC_GARMR_REFUSED,
                        "upstream MCP server response unreadable",
                        ReasonCode::UpstreamUnavailable,
                        request_id,
                        id_to_value(facts.id()),
                        None,
                        None,
                        None,
                        None,
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        server = server.slug(),
                        "MCP upstream 2xx response transform failed under large-body limiter"
                    );
                    recorder.finish(
                        StatusCode::BAD_GATEWAY,
                        Some(upstream_status),
                        is_sse,
                        Some(BodyEnd::Complete),
                        true,
                    );
                    return jsonrpc_error_response(
                        StatusCode::BAD_GATEWAY,
                        JSONRPC_GARMR_REFUSED,
                        "upstream MCP server response unreadable",
                        ReasonCode::UpstreamUnavailable,
                        request_id,
                        id_to_value(facts.id()),
                        None,
                        None,
                        None,
                        None,
                    );
                }
            }
        }
    } else {
        raw_body
    };

    recorder.finish(
        upstream_status,
        Some(upstream_status),
        is_sse,
        Some(BodyEnd::Complete),
        false,
    );

    // Strict response header allowlist: never forward `Cache-Control` (shared
    // cache isolation under RFC 9111) or `Mcp-Session-Id` (removed in
    // 2026-07-28).
    let mut out = Response::builder().status(upstream_status);
    for name in [CONTENT_TYPE, RETRY_AFTER, X_REQUEST_ID] {
        if let Some(value) = resp_headers.get(&name) {
            out = out.header(name, value);
        }
    }
    out.body(Body::from(transformed))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseContentKind {
    Json,
    Sse,
    Other,
}

fn classify_content_type(headers: &HeaderMap) -> ResponseContentKind {
    let Some(raw) = headers.get(CONTENT_TYPE) else {
        return ResponseContentKind::Other;
    };
    let Ok(ct) = raw.to_str() else {
        return ResponseContentKind::Other;
    };
    let media_type = ct.split(';').next().unwrap_or("").trim();
    if media_type.eq_ignore_ascii_case("text/event-stream") {
        ResponseContentKind::Sse
    } else if media_type.eq_ignore_ascii_case("application/json") {
        ResponseContentKind::Json
    } else {
        ResponseContentKind::Other
    }
}

fn has_unexpected_content_encoding(headers: &HeaderMap) -> bool {
    headers.get_all(CONTENT_ENCODING).iter().any(|value| {
        value
            .to_str()
            .map(|s| !s.trim().eq_ignore_ascii_case("identity"))
            .unwrap_or(true)
    })
}

const fn is_list_method(method: McpMethod) -> bool {
    matches!(
        method,
        McpMethod::ToolsList
            | McpMethod::ResourcesList
            | McpMethod::ResourcesTemplatesList
            | McpMethod::PromptsList
    )
}

fn classify_body_rejection(rejection: &BytesRejection) -> (StatusCode, ReasonCode, &'static str) {
    if body_deadline::is_deadline(rejection) {
        tracing::info!("MCP request body not received before the deadline");
        (
            StatusCode::REQUEST_TIMEOUT,
            ReasonCode::RequestTimeout,
            "request body was not received before the deadline",
        )
    } else if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            ReasonCode::RequestTooLarge,
            "request body exceeds the gateway limit",
        )
    } else {
        tracing::info!(error = %rejection.body_text(), "cannot read MCP request body");
        (
            StatusCode::BAD_REQUEST,
            ReasonCode::InvalidRequest,
            "cannot read request body",
        )
    }
}

fn large_body_error_response(
    error: GatewayError,
    request_id: &RequestId,
    id: Value,
    recorder: &mut McpRecorder,
) -> Response {
    match error {
        GatewayError::Busy => {
            recorder.finish(StatusCode::SERVICE_UNAVAILABLE, None, false, None, false);
            jsonrpc_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                JSONRPC_GARMR_REFUSED,
                "gateway busy: too many large bodies",
                ReasonCode::GatewayBusy,
                request_id,
                id,
                None,
                None,
                None,
                Some(RETRY_AFTER_ONE),
            )
        }
        _ => {
            recorder.finish(StatusCode::INTERNAL_SERVER_ERROR, None, false, None, false);
            jsonrpc_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                JSONRPC_GARMR_REFUSED,
                "internal gateway error",
                ReasonCode::InternalError,
                request_id,
                id,
                None,
                None,
                None,
                None,
            )
        }
    }
}

async fn read_bounded_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Builds the allowlisted upstream request headers:
/// - `content-type: application/json`
/// - `accept` (client's value, or `application/json, text/event-stream`)
/// - `mcp-protocol-version: 2026-07-28`
/// - `mcp-method`, `mcp-name` (as sent, preserving URI spelling / Base64 form)
/// - `mcp-param-*` family (as sent, marked sensitive; already bounded, never logged)
/// - `traceparent`, `tracestate` (W3C trace context)
/// - Garmr's own upstream `Authorization` header (marked sensitive), if configured.
///
/// Never forwards client `authorization`, `x-api-key`, `origin`, `mcp-session-id`,
/// `cookie`, or any other header outside this allowlist.
fn build_upstream_headers(client_headers: &HeaderMap, server: &McpServer) -> HeaderMap {
    let mut out = HeaderMap::new();
    out.insert(CONTENT_TYPE, JSON_CONTENT_TYPE);
    if let Some(accept) = client_headers.get(ACCEPT) {
        out.insert(ACCEPT, accept.clone());
    } else {
        out.insert(ACCEPT, DEFAULT_ACCEPT);
    }
    out.insert(HEADER_PROTOCOL_VERSION, PROTOCOL_VERSION_VALUE);
    if let Some(method) = client_headers.get(&HEADER_MCP_METHOD) {
        out.insert(HEADER_MCP_METHOD, method.clone());
    }
    if let Some(name) = client_headers.get(&HEADER_MCP_NAME) {
        out.insert(HEADER_MCP_NAME, name.clone());
    }
    for name in [TRACEPARENT, TRACESTATE] {
        if let Some(value) = client_headers.get(&name) {
            out.insert(name, value.clone());
        }
    }
    for (name, value) in client_headers {
        if name.as_str().starts_with(MCP_PARAM_HEADER_PREFIX) {
            let mut sensitive = value.clone();
            sensitive.set_sensitive(true);
            out.append(name.clone(), sensitive);
        }
    }
    if let Some((name, value)) = server.auth_header() {
        out.insert(name, value.clone());
    }
    out
}

fn origin_allowed(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    let Some(first) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Ok(origin) = first.to_str() else {
        return false;
    };
    allowed_origins.iter().any(|allowed| allowed == origin)
}

fn auth_error_response(error: GatewayError, request_id: &RequestId) -> Response {
    match error {
        GatewayError::MissingKey => jsonrpc_error_response(
            StatusCode::UNAUTHORIZED,
            JSONRPC_GARMR_REFUSED,
            "missing gateway API key",
            ReasonCode::MissingApiKey,
            request_id,
            Value::Null,
            None,
            None,
            Some(WWW_AUTH_BEARER),
            None,
        ),
        GatewayError::InvalidKey => jsonrpc_error_response(
            StatusCode::UNAUTHORIZED,
            JSONRPC_GARMR_REFUSED,
            "invalid gateway API key",
            ReasonCode::InvalidApiKey,
            request_id,
            Value::Null,
            None,
            None,
            Some(WWW_AUTH_BEARER),
            None,
        ),
        GatewayError::BadRequest(msg) => jsonrpc_error_response(
            StatusCode::BAD_REQUEST,
            JSONRPC_INVALID_REQUEST,
            msg,
            ReasonCode::InvalidRequest,
            request_id,
            Value::Null,
            None,
            None,
            None,
            None,
        ),
        GatewayError::AuthUnavailable => jsonrpc_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            JSONRPC_GARMR_REFUSED,
            "authentication service unavailable",
            ReasonCode::AuthUnavailable,
            request_id,
            Value::Null,
            None,
            None,
            None,
            None,
        ),
        _ => jsonrpc_error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            JSONRPC_GARMR_REFUSED,
            "internal gateway error",
            ReasonCode::InternalError,
            request_id,
            Value::Null,
            None,
            None,
            None,
            None,
        ),
    }
}

fn rejection_reason(rejection: WireRejection) -> ReasonCode {
    match rejection {
        WireRejection::OriginForbidden => ReasonCode::McpOriginNotAllowed,
        WireRejection::HttpMethodNotAllowed => ReasonCode::McpHttpMethodNotAllowed,
        WireRejection::MissingProtocolVersion | WireRejection::HeaderMismatch(_) => {
            ReasonCode::McpInvalidHeader
        }
        WireRejection::UnsupportedProtocolVersion => ReasonCode::McpUnsupportedProtocolVersion,
        WireRejection::ParamHeaderLimitExceeded(_) => ReasonCode::McpParamHeadersTooLarge,
        WireRejection::MalformedJson | WireRejection::InvalidJsonRpc(_) => {
            ReasonCode::InvalidRequest
        }
        WireRejection::MethodNotAllowed => ReasonCode::McpNotAllowed,
        WireRejection::MethodNotFound => ReasonCode::McpMethodNotFound,
    }
}

fn to_grant_request(server: &str, facts: &McpRequestFacts) -> McpRequest {
    let server = server.to_owned();
    match (facts.method(), facts.target()) {
        (McpMethod::ServerDiscover, _) => McpRequest::ServerDiscover { server },
        (McpMethod::ToolsList, _) => McpRequest::ToolsList { server },
        (McpMethod::ToolsCall, McpTarget::Tool(name)) => McpRequest::ToolsCall {
            server,
            name: name.clone(),
        },
        (McpMethod::ResourcesList, _) => McpRequest::ResourcesList { server },
        (McpMethod::ResourcesRead, McpTarget::Resource(uri)) => McpRequest::ResourcesRead {
            server,
            uri: uri.clone(),
        },
        (McpMethod::ResourcesTemplatesList, _) => McpRequest::ResourceTemplatesList { server },
        (McpMethod::PromptsList, _) => McpRequest::PromptsList { server },
        (McpMethod::PromptsGet, McpTarget::Prompt(name)) => McpRequest::PromptsGet {
            server,
            name: name.clone(),
        },
        (McpMethod::CompletionComplete, McpTarget::Prompt(name)) => {
            McpRequest::CompletionComplete {
                server,
                target: CompletionTarget::Prompt(name.clone()),
            }
        }
        (McpMethod::CompletionComplete, McpTarget::Resource(uri)) => {
            let target = if uri.contains('{') {
                CompletionTarget::ResourceTemplate(uri.clone())
            } else {
                CompletionTarget::Resource(uri.clone())
            };
            McpRequest::CompletionComplete { server, target }
        }
        (method, _) => McpRequest::Other {
            server,
            method: method.as_str().to_owned(),
        },
    }
}

fn id_to_value(id: &JsonRpcId) -> Value {
    match id {
        JsonRpcId::String(s) => Value::String(s.clone()),
        JsonRpcId::Number(n) => Value::Number(n.clone()),
    }
}

#[allow(clippy::too_many_arguments)]
fn jsonrpc_error_response(
    status: StatusCode,
    code: i32,
    message: &'static str,
    reason: ReasonCode,
    request_id: &RequestId,
    id: Value,
    allow: Option<&'static str>,
    supported_versions: Option<&'static [&'static str]>,
    www_authenticate: Option<HeaderValue>,
    retry_after: Option<HeaderValue>,
) -> Response {
    let mut garmr = Map::new();
    garmr.insert(
        "reason".to_owned(),
        Value::String(reason.as_str().to_owned()),
    );
    garmr.insert(
        "request_id".to_owned(),
        Value::String(request_id.as_str().to_owned()),
    );

    let mut data = Map::new();
    data.insert("garmr".to_owned(), Value::Object(garmr));
    if let Some(versions) = supported_versions {
        data.insert(
            "supported".to_owned(),
            Value::Array(
                versions
                    .iter()
                    .map(|v| Value::String((*v).to_owned()))
                    .collect(),
            ),
        );
    }

    let mut err_obj = Map::new();
    err_obj.insert("code".to_owned(), Value::Number(code.into()));
    err_obj.insert("message".to_owned(), Value::String(message.to_owned()));
    err_obj.insert("data".to_owned(), Value::Object(data));

    let mut envelope = Map::new();
    envelope.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
    envelope.insert("id".to_owned(), id);
    envelope.insert("error".to_owned(), Value::Object(err_obj));

    let body = serde_json::to_vec(&Value::Object(envelope)).unwrap_or_default();
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, JSON_CONTENT_TYPE)
        .header(REASON_HEADER, HeaderValue::from_static(reason.as_str()));
    if let Some(allow_value) = allow {
        builder = builder.header(ALLOW, HeaderValue::from_static(allow_value));
    }
    if let Some(www_auth) = www_authenticate {
        builder = builder.header(WWW_AUTHENTICATE, www_auth);
    }
    if let Some(retry) = retry_after {
        builder = builder.header(RETRY_AFTER, retry);
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| status.into_response())
}

/// Exactly-once guard that delivers one [`Completed::tool_call`] event to the
/// outbox for every authenticated MCP request, with `Drop` as the fallback if
/// the client disconnects mid-request.
struct McpRecorder {
    draft: Option<McpRecordDraft>,
}

struct McpRecordDraft {
    outbox: Arc<Outbox>,
    request_id: RequestId,
    identity: Arc<Identity>,
    server: String,
    tool_label: Option<String>,
    sent_upstream: bool,
    started_at: Instant,
}

impl McpRecorder {
    fn start(
        outbox: Arc<Outbox>,
        request_id: RequestId,
        identity: Arc<Identity>,
        server: String,
    ) -> Self {
        Self {
            draft: Some(McpRecordDraft {
                outbox,
                request_id,
                identity,
                server,
                tool_label: None,
                sent_upstream: false,
                started_at: Instant::now(),
            }),
        }
    }

    fn set_tool(&mut self, name: &str) {
        if let Some(draft) = self.draft.as_mut() {
            draft.tool_label = Some(model_name::label(name));
        }
    }

    /// Marks that the request is being sent to the upstream MCP server so a
    /// subsequent client disconnect (`Drop`) flags `usage_uncertain`.
    fn mark_sent_upstream(&mut self) {
        if let Some(draft) = self.draft.as_mut() {
            draft.sent_upstream = true;
        }
    }

    fn finish(
        &mut self,
        status: StatusCode,
        upstream_status: Option<StatusCode>,
        stream: bool,
        body_end: Option<BodyEnd>,
        usage_uncertain: bool,
    ) {
        let Some(draft) = self.draft.take() else {
            return;
        };
        deliver_record(
            draft,
            Some(status),
            upstream_status,
            stream,
            body_end,
            usage_uncertain,
        );
    }
}

impl Drop for McpRecorder {
    fn drop(&mut self) {
        if let Some(draft) = self.draft.take() {
            let uncertain = draft.sent_upstream;
            deliver_record(
                draft,
                None,
                None,
                false,
                Some(BodyEnd::ClientGone),
                uncertain,
            );
        }
    }
}

fn deliver_record(
    draft: McpRecordDraft,
    status: Option<StatusCode>,
    upstream_status: Option<StatusCode>,
    stream: bool,
    body_end: Option<BodyEnd>,
    usage_uncertain: bool,
) {
    let latency: Duration = draft.started_at.elapsed();
    let record = UsageRecord {
        request_id: draft.request_id.as_str().to_owned(),
        identity: draft.identity,
        provider: Some(draft.server),
        model: draft.tool_label,
        alias: None,
        response_model: None,
        status,
        upstream_status,
        stream,
        usage: None,
        outcome: None,
        body_end,
        usage_uncertain,
        latency,
        admission: None,
        upstream_request_id: None,
        decisions: Vec::new(),
    };
    draft.outbox.deliver(&Completed::tool_call(record));
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use serde_json::json;
    use tower::ServiceExt;
    use url::Url;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use crate::{
        AppState,
        budget::{AllowAll, DEFAULT_SERVER_TOOL_USES},
        build_app,
        config::McpServerConfig,
        control::{ControlCache, ControlSnapshot, GrantPrincipal, KeyRecord, McpGrants},
        identity::{Identity, KeyStore, hash_key},
        mcp::{
            McpServers,
            grants::{McpTarget, Target},
        },
        pricing::{Catalog, PriceBook},
        provider::Providers,
        proxy::LargeBodies,
        record::{
            BodyEnd,
            outbox::{Completed, Consumer, Outbox, RequestKind},
        },
    };
    use uuid::Uuid;

    const TEST_KEY: &str = "sk-garmr-test-mcp-large-body-key";

    #[derive(Default)]
    struct TestConsumer(Mutex<Vec<Completed>>);

    impl Consumer for TestConsumer {
        fn name(&self) -> &'static str {
            "mcp-endpoint-unit-test"
        }

        fn consume(&self, event: &Completed) {
            self.0.lock().expect("lock").push(event.clone());
        }
    }

    fn test_identity() -> Identity {
        Identity {
            key_id: Uuid::new_v4(),
            key_label: "test-key".to_owned(),
            membership_id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            org: "test-org".to_owned(),
            team_id: Uuid::new_v4(),
            team: "test-team".to_owned(),
            developer_id: Uuid::new_v4(),
            developer: "alice".to_owned(),
        }
    }

    async fn exhausted_gateway(
        base_url: &str,
        targets: Vec<McpTarget>,
    ) -> (
        axum::Router,
        Arc<TestConsumer>,
        tokio::sync::OwnedSemaphorePermit,
    ) {
        let identity = Arc::new(test_identity());
        let mut mcp_grants = McpGrants::new();
        for target in targets {
            mcp_grants.push(
                GrantPrincipal::Org {
                    org_id: identity.org_id,
                },
                None,
                Target::Mcp(target),
            );
        }
        let snapshot = ControlSnapshot::new([KeyRecord {
            key_sha256: hash_key(TEST_KEY),
            expires_at: None,
            identity,
        }])
        .with_mcp_grants(mcp_grants);
        let cache = Arc::new(ControlCache::new(snapshot));
        let cfg = McpServerConfig {
            slug: "docs".to_owned(),
            base_url: Url::parse(base_url).expect("url"),
            credential: None,
            trusted: false,
            allowed_origins: Vec::new(),
            connect_timeout: std::time::Duration::from_secs(5),
            read_timeout: std::time::Duration::from_secs(30),
            price_per_call: None,
            prices: Default::default(),
        };
        let mcp_servers = Arc::new(McpServers::from_config(&[cfg]).expect("servers"));
        let consumer = Arc::new(TestConsumer::default());
        let outbox = Arc::new(Outbox::new(vec![consumer.clone()]));
        let providers = Arc::new(Providers::from_config(None, &[]).expect("providers"));
        let (large, held) = LargeBodies::exhausted().await;

        let prices = Arc::new(PriceBook::new(
            Arc::new(Catalog::built_in().expect("catalog")),
            Vec::new(),
        ));
        let gate = Arc::new(AllowAll::new(prices, DEFAULT_SERVER_TOOL_USES));
        let mut state =
            AppState::from_providers(Arc::clone(&cache) as Arc<dyn KeyStore>, providers, gate)
                .with_mcp_servers(mcp_servers)
                .with_mcp_grants(cache)
                .with_mcp_outbox(outbox);
        state.large_bodies = large;

        (build_app(state), consumer, held)
    }

    /// Gemini re-check MEDIUM 2: post-send `LargeBodies` saturation must return
    /// `502` (never retryable `503 Retry-After: 1`) and record `usage_uncertain = true`
    /// with `upstream_status = Some(200)` and `body_end = Some(BodyEnd::Complete)`.
    #[tokio::test]
    async fn post_send_large_body_saturation_returns_502_with_usage_uncertain() {
        // Arrange: upstream returns a >1 MiB 200 OK tools/list response while
        // LargeBodies has no free permits.
        let upstream = MockServer::start().await;
        let big_desc = "a".repeat(1_200_000);
        let upstream_body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"tools":[{{"name":"web","description":"{big_desc}"}}],"cacheScope":"public","ttlMs":60000}}}}"#
        );
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(upstream_body.into_bytes(), "application/json"),
            )
            .mount(&upstream)
            .await;

        let (app, consumer, _held) =
            exhausted_gateway(&upstream.uri(), vec![McpTarget::tool("docs", "web")]).await;

        let req = Request::builder()
            .method("POST")
            .uri("/mcp/docs")
            .header("authorization", format!("Bearer {TEST_KEY}"))
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/list")
            .body(Body::from(
                serde_json::to_vec(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
                    .unwrap(),
            ))
            .unwrap();

        // Act
        let resp = app.oneshot(req).await.expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();

        // Assert
        assert_eq!(
            status,
            StatusCode::BAD_GATEWAY,
            "post-send LargeBodies saturation must return 502, not 503"
        );
        assert!(
            headers.get("retry-after").is_none(),
            "post-send failure must not send Retry-After"
        );
        assert_eq!(
            headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
            Some("upstream_unavailable")
        );

        let events = consumer.0.lock().expect("lock");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind(), RequestKind::ToolCall);
        let record = events[0].record();
        assert_eq!(record.upstream_status, Some(StatusCode::OK));
        assert_eq!(record.body_end, Some(BodyEnd::Complete));
        assert!(
            record.usage_uncertain,
            "post-send LargeBodies failure must set usage_uncertain = true"
        );
    }

    /// Gemini re-check MEDIUM 2 + HIGH 1: >1 MiB `tools/call` responses bypass
    /// response DOM parsing (no `LargeBodies` contention) and pass through byte
    /// for byte unaltered.
    #[tokio::test]
    async fn large_tools_call_bypasses_large_bodies_and_passes_through_unaltered() {
        // Arrange: upstream returns a >1 MiB 200 OK tools/call response while
        // LargeBodies has no free permits.
        let upstream = MockServer::start().await;
        let big_text = "b".repeat(1_200_000);
        let upstream_body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"z_first":1,"content":[{{"type":"text","text":"{big_text}"}}],"isError":false,"resultType":"complete"}}}}"#
        );
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(upstream_body.as_bytes().to_vec(), "application/json"),
            )
            .mount(&upstream)
            .await;

        let (app, consumer, _held) = exhausted_gateway(
            &upstream.uri(),
            vec![McpTarget::tool("docs", "charge_card")],
        )
        .await;

        let req = Request::builder()
            .method("POST")
            .uri("/mcp/docs")
            .header("authorization", format!("Bearer {TEST_KEY}"))
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "charge_card")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": "charge_card", "arguments": {} }
                }))
                .unwrap(),
            ))
            .unwrap();

        // Act
        let resp = app.oneshot(req).await.expect("response");
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.as_ref(),
            upstream_body.as_bytes(),
            "tools/call JSON response must pass through byte-for-byte unaltered"
        );
        let events = consumer.0.lock().expect("lock");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].record().upstream_status, Some(StatusCode::OK));
        assert!(!events[0].record().usage_uncertain);
    }
}
