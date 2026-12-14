use std::time::{Duration, Instant};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::*;

const SECRET: &str = "a-signing-secret-of-thirty-two-bytes!!";

fn client(url: &str, timeout_ms: u64, secret: Option<&str>) -> CalloutClient {
    CalloutClient::new(
        Url::parse(url).unwrap(),
        Duration::from_millis(timeout_ms),
        secret.map(Secret::new),
    )
    .unwrap()
}

async fn answering(template: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/check"))
        .respond_with(template)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn an_allow_answer_is_read_as_allow() {
    // Arrange
    let server =
        answering(ResponseTemplate::new(200).set_body_string(r#"{"decision": "allow"}"#)).await;
    let client = client(&format!("{}/check", server.uri()), 1_000, None);

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Allow);
}

#[tokio::test]
async fn the_call_carries_the_body_as_sent_and_only_the_three_headers() {
    // Arrange
    let server = answering(
        ResponseTemplate::new(200).set_body_string(r#"{"decision": "deny", "reason": "x"}"#),
    )
    .await;
    let client = client(&format!("{}/check", server.uri()), 1_000, Some(SECRET));
    let body = br#"{"version":"garmr-callout/v1"}"#.to_vec();

    // Act
    let reading = client.call(body.clone()).await;

    // Assert
    assert_eq!(
        reading,
        Reading::Deny {
            reason: "x".to_owned(),
            valid: true
        }
    );
    let requests = server.received_requests().await.unwrap();
    let [request] = requests.as_slice() else {
        panic!("one call, got {}", requests.len())
    };
    assert_eq!(request.body, body);
    let mut names: Vec<&str> = request.headers.keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    // reqwest adds the transport's own: accept, host and content-length.
    assert_eq!(
        names,
        [
            "accept",
            "content-length",
            "content-type",
            "garmr-signature",
            "host",
            "user-agent"
        ]
    );
    let sent = request.headers["garmr-signature"].to_str().unwrap();
    let t: u64 = sent
        .strip_prefix("t=")
        .and_then(|rest| rest.split(',').next())
        .and_then(|t| t.parse().ok())
        .unwrap();
    let expected = signature(SECRET.as_bytes(), t, &body).unwrap();
    assert_eq!(sent, expected.to_str().unwrap());
}

#[tokio::test]
async fn an_unsigned_entry_sends_no_signature() {
    // Arrange
    let server =
        answering(ResponseTemplate::new(200).set_body_string(r#"{"decision": "allow"}"#)).await;
    let client = client(&format!("{}/check", server.uri()), 1_000, None);

    // Act
    client.call(b"{}".to_vec()).await;

    // Assert
    let requests = server.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("garmr-signature"));
}

#[tokio::test]
async fn a_slow_answer_is_a_timeout_within_the_entrys_bound() {
    // Arrange
    let server = answering(
        ResponseTemplate::new(200)
            .set_body_string(r#"{"decision": "allow"}"#)
            .set_delay(Duration::from_secs(5)),
    )
    .await;
    let client = client(&format!("{}/check", server.uri()), 100, None);
    let started = Instant::now();

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::TimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_redirect_is_a_status_failure_and_is_never_followed() {
    // Arrange
    let server = MockServer::start().await;
    Mock::given(path("/check"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/elsewhere"))
        .mount(&server)
        .await;
    Mock::given(path("/elsewhere"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"decision": "allow"}"#))
        .mount(&server)
        .await;
    let client = client(&format!("{}/check", server.uri()), 1_000, None);

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::Status));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_declared_answer_over_the_cap_is_too_large() {
    // Arrange
    let server =
        answering(ResponseTemplate::new(200).set_body_string(" ".repeat(MAX_ANSWER_BYTES + 1)))
            .await;
    let client = client(&format!("{}/check", server.uri()), 1_000, None);

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::TooLarge));
}

/// A server that answers one request with a chunked 200 (no declared
/// length) of `total` bytes of spaces. The task's result is how many bytes
/// of body it wrote before the client went away (or all of them).
async fn chunked_server(total: usize) -> (String, tokio::task::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
            .await;
        let chunk = vec![b' '; 4096];
        let mut sent = 0;
        while sent < total {
            let size = (total - sent).min(chunk.len());
            let head = format!("{size:x}\r\n");
            if socket.write_all(head.as_bytes()).await.is_err()
                || socket.write_all(&chunk[..size]).await.is_err()
                || socket.write_all(b"\r\n").await.is_err()
            {
                return sent;
            }
            sent += size;
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
        sent
    });
    (format!("http://{address}/check"), task)
}

#[tokio::test]
async fn a_streamed_answer_past_the_cap_is_too_large_and_stops_reading() {
    // Arrange: 256 MiB, far past the cap, with no declared length.
    let total = 256 * 1024 * 1024;
    let (url, server) = chunked_server(total).await;
    let client = client(&url, 5_000, None);

    // Act
    let reading = client.call(b"{}".to_vec()).await;
    drop(client);
    let written = tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("the server stops once the client goes away")
        .unwrap();

    // Assert: the client stopped at the cap, so the server could write no
    // more than the cap plus what the sockets' buffers hold.
    assert_eq!(reading, Reading::Failure(Failure::TooLarge));
    assert!(
        written < total / 4,
        "the client read on: {written} bytes written"
    );
}

#[tokio::test]
async fn a_closed_port_is_unreachable() {
    // Arrange
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let client = client(&format!("http://{address}/check"), 1_000, None);

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::Unreachable));
}

#[tokio::test]
async fn a_body_that_drips_in_slowly_still_times_out_within_the_bound() {
    // Arrange: headers at once, then one byte every 50 ms, for far longer
    // than the entry's 200 ms.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\n")
            .await;
        for _ in 0..1000 {
            if socket.write_all(b" ").await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let client = client(&format!("http://{address}/check"), 200, None);
    let started = Instant::now();

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::TimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn debug_shows_the_host_but_never_the_path_query_or_secret() {
    // Arrange
    let client = client(
        "https://policy.internal:8443/hooks/T0KEN?sig=abc123",
        100,
        Some(SECRET),
    );

    // Act
    let shown = format!("{client:?}");

    // Assert
    assert!(shown.contains("policy.internal"), "{shown}");
    for hidden in ["T0KEN", "abc123", SECRET] {
        assert!(!shown.contains(hidden), "{shown}");
    }
}

#[tokio::test]
async fn a_declared_length_over_the_cap_is_too_large_before_any_byte_arrives() {
    // Arrange: Rosa's LOW 3 on #137. The server declares ten million bytes,
    // sends none and holds the connection open, so only the declared-length
    // check can answer TooLarge; without it the call would time out.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10000000\r\n\r\n")
            .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(socket);
    });
    let client = client(&format!("http://{address}/check"), 500, None);

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::TooLarge));
}
