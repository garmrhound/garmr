//! A bound on the blocking work a large body causes. A body over
//! [`INLINE_PARSE_MAX_BYTES`] is parsed (and, on `/v1/chat/completions`,
//! rewritten) on tokio's blocking pool, which grows to 512 threads: without
//! a bound, a burst of 32 MiB bodies could have hundreds of parses running
//! at once. [`LargeBodies`] lets [`MAX_CONCURRENT_LARGE_BODIES`] run at
//! once across both routes.
//!
//! **A request that can't get a permit waits up to [`LARGE_BODY_WAIT`],
//! then gets a retryable 503** ([`GatewayError::Busy`]). Waiting a little
//! absorbs a short burst (a parse of the largest body takes well under a
//! second), so an honest client rarely sees the 503; the bound on the wait
//! keeps a flood from piling up requests that hold their bodies in memory.
//!
//! The permit moves into the blocking task, so it is held until the work
//! ends, even if the client leaves and the handler is dropped first.

use std::{sync::Arc, time::Duration};

use tokio::sync::Semaphore;

use crate::{error::GatewayError, provider::INLINE_PARSE_MAX_BYTES};

/// Large bodies parsed or rewritten at once, per gateway.
pub const MAX_CONCURRENT_LARGE_BODIES: usize = 8;
/// The longest a large body waits for its turn before a 503.
pub const LARGE_BODY_WAIT: Duration = Duration::from_secs(1);

/// The permits for large-body work, shared by both routes (in `AppState`).
#[derive(Debug, Clone)]
pub struct LargeBodies {
    permits: Arc<Semaphore>,
}

impl LargeBodies {
    /// `permits` large bodies at once (at least one).
    #[must_use]
    pub fn new(permits: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(permits.max(1))),
        }
    }

    /// Runs `work` on this thread for a body of `len` bytes up to
    /// [`INLINE_PARSE_MAX_BYTES`], else on a blocking thread once a permit
    /// is free.
    ///
    /// # Errors
    /// [`GatewayError::Busy`] if no permit came within [`LARGE_BODY_WAIT`];
    /// [`GatewayError::Internal`] if the blocking task failed.
    pub(crate) async fn run<T, F>(&self, len: usize, work: F) -> Result<T, GatewayError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        if len <= INLINE_PARSE_MAX_BYTES {
            return Ok(work());
        }
        let acquired =
            tokio::time::timeout(LARGE_BODY_WAIT, Arc::clone(&self.permits).acquire_owned()).await;
        let Ok(Ok(permit)) = acquired else {
            tracing::warn!("too many large request bodies at once; refusing with 503");
            return Err(GatewayError::Busy);
        };
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        });
        task.await.map_err(|error| {
            tracing::error!(%error, "large request body task failed");
            GatewayError::Internal
        })
    }
    /// Zero permits: every large body waits [`LARGE_BODY_WAIT`], then fails
    /// with [`GatewayError::Busy`]. Intended for integration tests that
    /// exercise saturation without racing a blocking parse.
    #[doc(hidden)]
    #[must_use]
    pub fn zero_for_test() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(0)),
        }
    }
}

#[cfg(test)]
impl LargeBodies {
    /// One permit, already taken: every large body waits, then gets a 503.
    pub(super) async fn exhausted() -> (Self, tokio::sync::OwnedSemaphorePermit) {
        let large = Self::new(1);
        let held = Arc::clone(&large.permits)
            .acquire_owned()
            .await
            .expect("a permit");
        (large, held)
    }
}

impl Default for LargeBodies {
    fn default() -> Self {
        Self::new(MAX_CONCURRENT_LARGE_BODIES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LARGE: usize = INLINE_PARSE_MAX_BYTES + 1;

    #[tokio::test(start_paused = true)]
    async fn a_large_body_waits_then_is_refused_when_every_permit_is_taken() {
        // Arrange: the only permit is held.
        let large = LargeBodies::new(1);
        let held = Arc::clone(&large.permits).acquire_owned().await.unwrap();

        // Act
        let started = tokio::time::Instant::now();
        let refused = large.run(LARGE, || 1).await;

        // Assert
        assert!(matches!(refused, Err(GatewayError::Busy)));
        assert_eq!(started.elapsed(), LARGE_BODY_WAIT);
        drop(held);
        assert_eq!(large.run(LARGE, || 2).await.ok(), Some(2), "free again");
    }

    #[tokio::test]
    async fn a_small_body_needs_no_permit() {
        // Arrange
        let large = LargeBodies::new(1);
        let _held = Arc::clone(&large.permits).acquire_owned().await.unwrap();

        // Act + Assert
        assert_eq!(large.run(INLINE_PARSE_MAX_BYTES, || 3).await.ok(), Some(3));
    }

    #[tokio::test]
    async fn the_permit_is_held_until_the_blocking_work_ends() {
        // Arrange: work that waits until told to finish.
        let large = LargeBodies::new(1);
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let running = {
            let large = large.clone();
            tokio::spawn(async move { large.run(LARGE, move || finished.recv().is_ok()).await })
        };
        while large.permits.available_permits() == 1 {
            tokio::task::yield_now().await;
        }

        // Act: the handler goes away; the blocking work goes on.
        running.abort();
        let still_held = large.permits.available_permits();
        finish.send(()).unwrap();
        let freed = Arc::clone(&large.permits).acquire_owned().await;

        // Assert
        assert_eq!(still_held, 0);
        assert!(freed.is_ok());
    }
}
