//! A connection's writes must make progress: [`StallGuard`] wraps a
//! connection's I/O and fails a write or flush that has made no progress for
//! [`super::Limits::write_stall_timeout`].
//!
//! hyper's header-read timeout runs only while a connection waits for a
//! request's head. A client that pipelines requests and never reads the
//! answers stops hyper there: the kernel's send buffer fills, the response
//! write stays pending, hyper reads no further head, and the header timer
//! never starts. Without this guard such a connection held its slot (one of
//! `max_connections`) for as long as TCP kept it alive, so 512 of them, no key
//! needed, locked new clients out. A stream whose client stops reading is the
//! same case.
//!
//! The clock starts when a write first returns pending and is cleared by any
//! write that completes, so it measures a client reading nothing at all, never
//! a slow upstream (no write is pending while Garmr waits for upstream) or a
//! client that reads slowly but steadily.

use std::{
    future::Future,
    io::{self, IoSlice},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::{Sleep, sleep},
};

/// A connection's I/O whose writes fail once they have made no progress for
/// the limit. Reads pass through untouched.
pub(super) struct StallGuard<Io> {
    io: Io,
    limit: Duration,
    /// Running while a write is pending; `None` once one completes.
    ///
    /// Only a completed write clears it. A clock left by a write hyper
    /// abandoned would carry over to the next one, but on a live connection
    /// hyper polls a pending write again until it completes or fails, and it
    /// abandons one only as the connection closes, when no later write
    /// comes. A read's progress deliberately doesn't clear it: a client that
    /// keeps sending while it reads nothing must still run out of time
    /// (#95's review, LOW 1).
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<Io> StallGuard<Io> {
    pub(super) fn new(io: Io, limit: Duration) -> Self {
        Self {
            io,
            limit,
            stalled: None,
        }
    }

    /// Clears the clock on progress; on a pending write, starts it (once) and
    /// fails the write when it runs out.
    fn watch<T>(
        &mut self,
        cx: &mut Context<'_>,
        polled: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        match polled {
            Poll::Ready(result) => {
                self.stalled = None;
                Poll::Ready(result)
            }
            Poll::Pending => {
                let limit = self.limit;
                let stalled = self.stalled.get_or_insert_with(|| Box::pin(sleep(limit)));
                match stalled.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the client read nothing within the write stall timeout",
                    ))),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }
}

impl<Io: AsyncRead + Unpin> AsyncRead for StallGuard<Io> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<Io: AsyncWrite + Unpin> AsyncWrite for StallGuard<Io> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.io).poll_write(cx, buf);
        this.watch(cx, polled)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
        this.watch(cx, polled)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.io).poll_flush(cx);
        this.watch(cx, polled)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.io).poll_shutdown(cx);
        this.watch(cx, polled)
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, duplex},
        time::{Instant, timeout},
    };

    use super::*;

    #[tokio::test]
    async fn a_write_nobody_reads_fails_at_the_limit() {
        // Arrange: a 64-byte pipe whose far end never reads.
        let (near, _far) = duplex(64);
        let mut guarded = StallGuard::new(near, Duration::from_millis(100));
        let started = Instant::now();

        // Act
        let written = timeout(Duration::from_secs(5), guarded.write_all(&[0; 1024])).await;

        // Assert
        let error = written
            .expect("the write fails rather than waiting for ever")
            .expect_err("an error");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[tokio::test]
    async fn a_reader_that_keeps_reading_resets_the_clock() {
        // Arrange: a reader taking 16 bytes every 30 ms, so the whole write
        // takes far longer than the 100 ms limit but never stalls that long.
        let (near, mut far) = duplex(16);
        let mut guarded = StallGuard::new(near, Duration::from_millis(100));
        let reader = tokio::spawn(async move {
            let mut read = 0;
            let mut buffer = [0_u8; 16];
            while read < 512 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                read += far.read(&mut buffer).await.unwrap();
            }
            read
        });

        // Act
        let written = guarded.write_all(&[0; 512]).await;

        // Assert
        assert!(written.is_ok(), "{written:?}");
        assert_eq!(reader.await.unwrap(), 512);
    }

    #[tokio::test]
    async fn reads_pass_through() {
        // Arrange
        let (near, mut far) = duplex(64);
        let mut guarded = StallGuard::new(near, Duration::from_millis(100));
        far.write_all(b"hello").await.unwrap();

        // Act
        let mut read = [0_u8; 5];
        guarded.read_exact(&mut read).await.unwrap();

        // Assert
        assert_eq!(&read, b"hello");
    }
}
