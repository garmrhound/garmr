//! Request framing at the accept loop: a declared body over the gateway's
//! limit is refused from its headers, and a request whose length is given
//! two ways (`transfer-encoding` and `content-length`, RFC 9112 section
//! 6.3) is read by transfer-encoding and its connection closed after the
//! answer.

use std::time::Duration;

use garmr::accept::{self, Limits};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

use crate::common::{self, ALICE_KEY};

/// A body deadline no test reaches, so only the check under test answers.
const NO_DEADLINE: Duration = Duration::from_secs(60);

async fn untouched() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    server
}

/// Sends `head` (and whatever body bytes it carries) to the gateway behind
/// Garmr's accept loop, and returns what came back within 3 s.
async fn exchange(head: &str) -> String {
    let upstream = untouched().await;
    let (app, _sink) = common::gateway_with_body_deadline(&upstream.uri(), NO_DEADLINE);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(accept::serve(
        listener,
        app,
        Limits::default(),
        async move {
            let _ = stopped.await;
        },
    ));
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(head.as_bytes()).await.unwrap();
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    read.extend_from_slice(&buffer[..n]);
                    if read.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
    })
    .await;
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    upstream.verify().await;
    String::from_utf8_lossy(&read).into_owned()
}

/// As [`exchange`], reading until the server closes the connection (or
/// 3 s pass): what came back, and whether it closed.
async fn exchange_to_close(head: &str) -> (String, bool) {
    let upstream = untouched().await;
    let (app, _sink) = common::gateway_with_body_deadline(&upstream.uri(), NO_DEADLINE);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(accept::serve(
        listener,
        app,
        Limits::default(),
        async move {
            let _ = stopped.await;
        },
    ));
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(head.as_bytes()).await.unwrap();
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client.read(&mut buffer).await {
                Ok(0) | Err(_) => return true,
                Ok(n) => read.extend_from_slice(&buffer[..n]),
            }
        }
    })
    .await
    .unwrap_or(false);
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    upstream.verify().await;
    (String::from_utf8_lossy(&read).into_owned(), closed)
}

#[tokio::test]
async fn a_declared_body_over_the_limit_is_a_413_before_it_arrives() {
    // Arrange: 40 MiB declared, a few bytes sent, then nothing.
    let head = format!(
        "POST /v1/messages HTTP/1.1\r\nhost: x\r\nx-api-key: {ALICE_KEY}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\r\n{{\"model\":",
        40 * 1024 * 1024
    );

    // Act
    let answer = exchange(&head).await;

    // Assert
    assert!(
        answer.starts_with("HTTP/1.1 413 "),
        "a 413 from the headers: {answer}"
    );
}

#[tokio::test]
async fn both_transfer_encoding_and_content_length_close_the_connection_after_the_answer() {
    // Arrange: a complete chunked body, a content-length that disagrees,
    // and a key that is refused, so nothing goes upstream. Hyper reads such
    // a request by transfer-encoding alone and closes the connection after
    // answering (RFC 9112 section 6.3), so nothing after it on the same
    // connection can be read as a second request.
    let body = r#"{"model":"claude-haiku-5-5","max_tokens":1,"messages":[]}"#;
    let head = format!(
        "POST /v1/messages HTTP/1.1\r\nhost: x\r\nx-api-key: sk-garmr-wrong\r\n\
         content-type: application/json\r\ntransfer-encoding: chunked\r\n\
         content-length: 4\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
        body.len()
    );

    // Act
    let (answer, closed) = exchange_to_close(&head).await;

    // Assert: one answer, then the connection closed.
    assert!(answer.starts_with("HTTP/1.1 401 "), "{answer}");
    assert_eq!(answer.matches("HTTP/1.1 ").count(), 1, "{answer}");
    assert!(closed, "the connection stayed open: {answer}");
}

/// Sends a request that declares a body over the limit and carries none,
/// straight to the router: the framing check answers from the headers.
async fn declared_over_the_limit(
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
) -> (u16, Option<String>, serde_json::Value) {
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let upstream = untouched().await;
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("content-length", (40 * 1024 * 1024).to_string());
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = common::gateway(&upstream.uri(), "")
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let reason = response
        .headers()
        .get("x-garmr-reason")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    upstream.verify().await;
    (status, reason, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn a_declared_chat_body_over_the_limit_is_an_openai_shaped_413() {
    // Act: no key at all, so only the framing check can answer 413.
    let (status, reason, body) = declared_over_the_limit("POST", "/v1/chat/completions", &[]).await;

    // Assert
    assert_eq!(status, 413);
    assert_eq!(reason.as_deref(), Some("request_too_large"));
    assert_eq!(body["error"]["code"], "request_too_large", "{body}");
    assert!(
        body["error"].get("param").is_some(),
        "OpenAI's shape: {body}"
    );
    assert!(body.get("type").is_none(), "not Anthropic's shape: {body}");
}

#[tokio::test]
async fn a_declared_models_body_over_the_limit_takes_the_client_s_shape() {
    // Act: the same refusal, once as an OpenAI client and once with
    // `anthropic-version`.
    let (openai_status, _, openai) = declared_over_the_limit("GET", "/v1/models", &[]).await;
    let (anthropic_status, reason, anthropic) =
        declared_over_the_limit("GET", "/v1/models", &[("anthropic-version", "2023-06-01")]).await;

    // Assert
    assert_eq!((openai_status, anthropic_status), (413, 413));
    assert_eq!(reason.as_deref(), Some("request_too_large"));
    assert_eq!(openai["error"]["code"], "request_too_large", "{openai}");
    assert_eq!(anthropic["type"], "error", "{anthropic}");
    assert_eq!(
        anthropic["error"]["type"], "request_too_large",
        "{anthropic}"
    );
}
