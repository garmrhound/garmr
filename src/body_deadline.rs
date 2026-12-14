//! The whole-body deadline on the gateway's routes (`server.body_deadline_ms`,
//! [`crate::accept::BODY_DEADLINE`] by default).
//!
//! [`enforce`] wraps each request's body as its headers arrive, so the body
//! must be complete by then plus the deadline, however its bytes are spaced.
//! A body still arriving at the deadline fails with [`DeadlineExceeded`],
//! which the proxy's body reader turns into a 408 (`request_timeout`) in the
//! route's error shape ([`is_deadline`]). The clock covers only receiving the
//! body: once it has arrived, the deadline no longer applies, so a long
//! upstream call or stream is never cut by it.
//!
//! The admin API has its own bound (10 s per request, body included), and
//! the metrics listener reads no bodies.

use std::{
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{Request, State, rejection::BytesRejection},
    middleware::Next,
    response::Response,
};
use hyper::body::Frame;
use tokio::time::{Instant, Sleep};

/// A request body that didn't arrive before its deadline.
#[derive(Debug, thiserror::Error)]
#[error("the request body was not received before the deadline")]
pub struct DeadlineExceeded;

/// Middleware: the body must be complete within `deadline` of now.
pub async fn enforce(State(deadline): State<Duration>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let body = Body::new(DeadlineBody::new(body, Instant::now() + deadline));
    next.run(Request::from_parts(parts, body)).await
}

/// Whether `rejection` came from a body that missed its deadline.
#[must_use]
pub fn is_deadline(rejection: &BytesRejection) -> bool {
    is_deadline_error(rejection)
}

/// Whether `error` (or any error in its `source` chain) is [`DeadlineExceeded`].
#[must_use]
pub fn is_deadline_error(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if current.is::<DeadlineExceeded>() {
            return true;
        }
        source = current.source();
    }
    false
}

/// A body that fails with [`DeadlineExceeded`] once `deadline` passes while
/// it is still being read.
struct DeadlineBody {
    inner: Body,
    deadline: Pin<Box<Sleep>>,
}

impl DeadlineBody {
    fn new(inner: Body, deadline: Instant) -> Self {
        Self {
            inner,
            deadline: Box::pin(tokio::time::sleep_until(deadline)),
        }
    }
}

impl HttpBody for DeadlineBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if let Poll::Ready(frame) = Pin::new(&mut self.inner).poll_frame(cx) {
            return Poll::Ready(frame);
        }
        if self.deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Some(Err(axum::Error::new(DeadlineExceeded))));
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Router, extract::rejection::BytesRejection, http::StatusCode,
        middleware::from_fn_with_state, routing::post,
    };
    use futures_util::stream;
    use tower::ServiceExt;

    use super::*;

    /// Echoes whether the body was read, or why not.
    async fn reader(body: Result<Bytes, BytesRejection>) -> (StatusCode, String) {
        match body {
            Ok(body) => (StatusCode::OK, format!("{} bytes", body.len())),
            Err(rejection) if is_deadline(&rejection) => {
                (StatusCode::REQUEST_TIMEOUT, "deadline".into())
            }
            Err(rejection) => (rejection.status(), rejection.body_text()),
        }
    }

    fn app(deadline: Duration) -> Router {
        Router::new()
            .route("/", post(reader))
            .layer(from_fn_with_state(deadline, enforce))
    }

    /// A body of `chunks` bytes, one every `gap`.
    fn trickled(chunks: usize, gap: Duration) -> Body {
        let chunks = stream::unfold(0, move |sent| async move {
            if sent == chunks {
                return None;
            }
            tokio::time::sleep(gap).await;
            Some((Ok::<_, std::io::Error>(Bytes::from_static(b"x")), sent + 1))
        });
        Body::from_stream(chunks)
    }

    async fn send(app: Router, body: Body) -> (StatusCode, String) {
        let response = app
            .oneshot(Request::post("/").body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_arrives_in_time_is_read() {
        // Arrange
        let body = trickled(10, Duration::from_secs(1));

        // Act
        let (status, text) = send(app(Duration::from_secs(60)), body).await;

        // Assert
        assert_eq!((status, text.as_str()), (StatusCode::OK, "10 bytes"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_trickled_past_the_deadline_fails_as_a_deadline() {
        // Arrange: a byte every second, each well inside any per-read
        // timeout, for 120 s in all.
        let body = trickled(120, Duration::from_secs(1));
        let started = Instant::now();

        // Act
        let (status, text) = send(app(Duration::from_secs(60)), body).await;

        // Assert
        assert_eq!(
            (status, text.as_str()),
            (StatusCode::REQUEST_TIMEOUT, "deadline")
        );
        assert_eq!(started.elapsed(), Duration::from_secs(60));
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_stalls_fails_at_the_deadline() {
        // Arrange: one byte, then nothing.
        let body = Body::from_stream(
            stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"x")) })
                .chain(stream::pending()),
        );

        // Act
        let (status, _) = send(app(Duration::from_secs(5)), body).await;

        // Assert
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn other_body_errors_are_not_deadlines() {
        // Arrange: the client's connection fails mid-body.
        let body = Body::from_stream(stream::iter([
            Ok(Bytes::from_static(b"x")),
            Err(std::io::Error::other("connection reset")),
        ]));

        // Act
        let (status, text) = send(app(Duration::from_secs(60)), body).await;

        // Assert
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_ne!(text, "deadline");
    }

    use futures_util::StreamExt;
}
