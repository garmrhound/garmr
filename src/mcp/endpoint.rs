//! Streamable HTTP endpoint for declared remote MCP servers (milestone 17,
//! ADR 0009 sections 1–4 and 7).
//!
//! Each declared `[[mcp_servers]]` entry is served at `/mcp/{slug}`:
//! 1. Refuse unknown server slugs (404), unlisted `Origin` headers (403,
//!    before anything else is read), and tokens in the URL query string (400).
//! 2. Authenticate the caller with a gateway key (401 with
//!    `WWW-Authenticate: Bearer`; the client's token never leaves Garmr).
//! 3. Validate the MCP `2026-07-28` wire contract (`mcp::wire::parse_request`).
//! 4. Evaluate the caller's allowlist grants (`mcp::grants::decide`, deny by
//!    default; 403 `-31000` `mcp_not_allowed` with no `WWW-Authenticate`).
//! 5. Forward to the server's fixed `base_url` with Garmr's own credential,
//!    strict header allowlists in both directions, `Mcp-Param-*` forwarded as
//!    one bounded family without logging, `Mcp-Session-Id` dropped, and the
//!    request body verbatim (preserving `resources/read` URI spelling).
//! 6. Filter list responses and rewrite `cacheScope` to `"private"` on every
//!    forwarded answer that carries it (JSON and SSE).
//! 7. Emit exactly one `Completed::tool_call` event through the outbox per
//!    authenticated request (never arguments, results, or `Mcp-Param-*` values;
//!    no counting, holds, or dollars in slice 2).

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Extension,
    body::{Body, Bytes, to_bytes},
    extract::{Path, Request, State},
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode,
        header::{
            ACCEPT, ALLOW, CACHE_CONTROL, CONTENT_TYPE, ORIGIN, RETRY_AFTER, WWW_AUTHENTICATE,
        },
    },
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value};

use crate::{
    AppState, auth,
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
            McpRequestFacts, McpTarget, SUPPORTED_PROTOCOL_VERSION, WireRejection, parse_request,
        },
    },
    model_name,
    proxy::MAX_REQUEST_BODY_BYTES,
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

/// Maximum upstream MCP response body buffered for filtering/rewriting (16 MiB).
const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Query parameter names forbidden because MCP prohibits tokens in the URL
/// query string (ADR 0009 section 2).
const FORBIDDEN_QUERY_TOKEN_KEYS: &[&str] =
    &["access_token", "token", "api_key", "apikey", "bearer"];

/// Handles any HTTP request to `/mcp/{slug}`.
pub async fn handle(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Extension(request_id): Extension<RequestId>,
    request: Request,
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
        );
    }

    // 2. Refuse any token in the URL query string before auth or body read
    // (ADR 0009 section 2).
    if has_query_token(request.uri().query()) {
        return jsonrpc_error_response(
            StatusCode::BAD_REQUEST,
            JSONRPC_INVALID_REQUEST,
            "access tokens must not be sent in the query string",
            ReasonCode::InvalidRequest,
            &request_id,
            Value::Null,
            None,
            None,
            None,
        );
    }

    // 3. Authenticate the caller (gateway key; never passed upstream).
    let identity = match auth::authenticate(&state, request.headers()).await {
        Ok(identity) => identity,
        Err(error) => return auth_error_response(error, &request_id),
    };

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
        );
    }

    // 5. Read the bounded request body.
    let body_bytes = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            recorder.finish(StatusCode::PAYLOAD_TOO_LARGE, None, false, None, false);
            return jsonrpc_error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                JSONRPC_INVALID_REQUEST,
                "request body exceeds the gateway limit",
                ReasonCode::RequestTooLarge,
                &request_id,
                Value::Null,
                None,
                None,
                None,
            );
        }
    };

    // 6. Validate the MCP 2026-07-28 wire contract.
    let facts = match parse_request(
        &parts.method,
        &parts.headers,
        &body_bytes,
        server.allowed_origins(),
    ) {
        Ok(facts) => facts,
        Err(rejection) => {
            let status = rejection.http_status();
            let reason = rejection_reason(rejection);
            let id = extract_jsonrpc_id(&body_bytes);
            recorder.finish(status, None, false, None, false);
            return jsonrpc_error_response(
                status,
                rejection.jsonrpc_code(),
                rejection.message(),
                reason,
                &request_id,
                id,
                rejection.allow_header(),
                rejection.supported_versions(),
                None,
            );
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
        );
    }

    // 8. Forward to the declared upstream server with Garmr's own credential.
    forward_to_upstream(
        &server,
        &parts.headers,
        body_bytes,
        &facts,
        &principal_grants,
        &request_id,
        recorder,
    )
    .await
}

async fn forward_to_upstream(
    server: &McpServer,
    client_headers: &HeaderMap,
    body_bytes: Bytes,
    facts: &McpRequestFacts,
    grants: &PrincipalGrants,
    request_id: &RequestId,
    mut recorder: McpRecorder,
) -> Response {
    let upstream_headers = build_upstream_headers(client_headers, server);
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
            recorder.finish(status, None, false, Some(BodyEnd::UpstreamFailed), true);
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
        );
    }

    let resp_headers = response.headers().clone();
    let is_sse = resp_headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("text/event-stream"));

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
            );
        }
    };

    let transformed = if upstream_status.is_success() {
        mcp_response::transform_body(&raw_body, is_sse, facts.method(), server.slug(), grants)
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

    let mut out = Response::builder().status(upstream_status);
    for name in [CONTENT_TYPE, CACHE_CONTROL, RETRY_AFTER, X_REQUEST_ID] {
        if let Some(value) = resp_headers.get(&name) {
            out = out.header(name, value);
        }
    }
    out.body(Body::from(transformed))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
/// - `mcp-param-*` family (as sent; already bounded, never logged)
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
            out.append(name.clone(), value.clone());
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

fn has_query_token(query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or("");
        FORBIDDEN_QUERY_TOKEN_KEYS
            .iter()
            .any(|forbidden| key.eq_ignore_ascii_case(forbidden))
    })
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

/// Best-effort extraction of top-level JSON-RPC `id` for error responses when
/// `parse_request` rejected the body. Returns `Value::Null` when absent
/// (including client-to-server notifications) or not a valid string/integer.
fn extract_jsonrpc_id(body: &[u8]) -> Value {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) else {
        return Value::Null;
    };
    match map.get("id") {
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Value::Number(n.clone()),
        _ => Value::Null,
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
                started_at: Instant::now(),
            }),
        }
    }

    fn set_tool(&mut self, name: &str) {
        if let Some(draft) = self.draft.as_mut() {
            draft.tool_label = Some(model_name::label(name));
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
            deliver_record(draft, None, None, false, Some(BodyEnd::ClientGone), false);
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
