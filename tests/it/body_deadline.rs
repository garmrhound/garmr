//! The whole-body deadline on the gateway's routes (the accept loop, part
//! 2): a body still arriving at `server.body_deadline_ms` is answered 408,
//! `request_timeout`, in the route's error shape, and nothing is sent
//! upstream. Each such request writes exactly one usage record, and the
//! deadline holds through `accept::serve` with hyper's own request body.

use std::time::Duration;

use crate::common::{self, ALICE_KEY};

use axum::{
    body::{Body, Bytes},
    http::{Request, StatusCode, header},
};
use futures_util::{StreamExt, stream};
use garmr::{
    accept::{self, Limits},
    error::REASON_HEADER,
    record::UsageRecord,
};
use http_body_util::BodyExt;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::Instant,
};
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

const DEADLINE: Duration = Duration::from_millis(300);

/// The start of a JSON body, and then nothing more.
fn stalled() -> Body {
    Body::from_stream(
        stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"{\"model\":")) })
            .chain(stream::pending()),
    )
}

/// An upstream that fails the test if anything reaches it.
async fn untouched() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&upstream)
        .await;
    upstream
}

struct Answer {
    status: StatusCode,
    reason: String,
    body: Value,
    records: Vec<UsageRecord>,
}

async fn send(request: Request<Body>, upstream: &MockServer) -> Answer {
    let (app, sink) = common::gateway_with_body_deadline(&upstream.uri(), DEADLINE);
    let response = tokio::time::timeout(Duration::from_secs(5), app.oneshot(request))
        .await
        .expect("answered within 5 s, not left waiting for the body")
        .unwrap();
    let status = response.status();
    let reason = response.headers()[REASON_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        reason,
        body: serde_json::from_slice(&bytes).unwrap(),
        records: sink.reports(),
    }
}

/// The one record a refused request writes: refused before admission, so
/// nothing held, sent or uncertain.
fn assert_one_unsent_record(records: &[UsageRecord], provider: Option<&str>) {
    assert_eq!(records.len(), 1, "exactly one usage record");
    let record = &records[0];
    assert_eq!(record.status, Some(StatusCode::REQUEST_TIMEOUT));
    assert_eq!(record.provider.as_deref(), provider);
    assert_eq!(record.upstream_status, None, "nothing reached upstream");
    assert!(record.admission.is_none(), "nothing was held");
    assert!(record.usage.is_none());
    assert!(!record.usage_uncertain, "no token could have been spent");
}

#[tokio::test]
async fn a_stalled_messages_body_is_a_408_in_anthropics_shape() {
    // Arrange
    let upstream = untouched().await;
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(stalled())
        .unwrap();
    let started = Instant::now();

    // Act
    let Answer {
        status,
        reason,
        body,
        records,
    } = send(request, &upstream).await;

    // Assert
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(reason, "request_timeout");
    assert_one_unsent_record(&records, Some("anthropic"));
    assert_eq!(body["type"], "error", "{body}");
    assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    assert_eq!(body["error"]["garmr"]["reason"], "request_timeout");
    assert!(started.elapsed() >= DEADLINE);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_stalled_chat_body_is_a_408_in_openais_shape() {
    // Arrange
    let upstream = untouched().await;
    let request = Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(stalled())
        .unwrap();

    // Act
    let Answer {
        status,
        reason,
        body,
        records,
    } = send(request, &upstream).await;

    // Assert
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(reason, "request_timeout");
    assert_one_unsent_record(&records, None);
    assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    assert_eq!(body["error"]["code"], "request_timeout", "{body}");
}

#[tokio::test]
async fn a_body_in_time_is_unaffected() {
    // Arrange: a whole body, well inside the deadline; the model is one no
    // provider serves, so the answer comes from routing, after the read.
    let upstream = untouched().await;
    let request = Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"model":"no-such-model","messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();

    // Act
    let Answer {
        status,
        reason,
        records,
        ..
    } = send(request, &upstream).await;

    // Assert
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(reason, "model_not_found");
    assert_eq!(records.len(), 1, "exactly one usage record");
}

/// Whether `read` holds a response's head and its whole fixed-length body.
fn whole_response(read: &[u8]) -> bool {
    let text = String::from_utf8_lossy(read);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    head.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .is_some_and(|length| body.len() >= length)
}

#[tokio::test]
async fn through_the_accept_loop_a_stalled_body_is_a_408_and_one_record() {
    // Arrange: the gateway behind Garmr's own accept loop, so the body is
    // hyper's `Incoming`, read off a real socket, and a client that sends
    // its headers and half its declared body, then nothing.
    let upstream = untouched().await;
    let (app, sink) = common::gateway_with_body_deadline(&upstream.uri(), DEADLINE);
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
    let head = format!(
        "POST /v1/messages HTTP/1.1\r\nhost: x\r\nx-api-key: {ALICE_KEY}\r\n\
         content-type: application/json\r\ncontent-length: 100\r\n\r\n{{\"model\":"
    );
    let started = Instant::now();

    // Act
    client.write_all(head.as_bytes()).await.unwrap();
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    let answered = tokio::time::timeout(Duration::from_secs(5), async {
        while !whole_response(&read) {
            match client.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => read.extend_from_slice(&buffer[..n]),
            }
        }
    })
    .await;
    let elapsed = started.elapsed();
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("serve returns once stopped")
        .unwrap();

    // Assert
    let text = String::from_utf8_lossy(&read);
    assert!(answered.is_ok(), "answered within 5 s: {text}");
    assert!(text.starts_with("HTTP/1.1 408 "), "a 408: {text}");
    assert!(text.contains("\"reason\":\"request_timeout\""), "{text}");
    assert!(elapsed >= DEADLINE, "not before the deadline");
    assert_one_unsent_record(&sink.reports(), Some("anthropic"));
}
