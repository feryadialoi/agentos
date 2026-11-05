//! Byte-stream idle deadlines for SSE model streams.
//!
//! Model requests only enforce a connect timeout: once the connection is
//! up, a provider that stops sending bytes would hang the run forever.
//! [`ByteStream`] bounds the wait between chunks instead, turning a
//! stalled stream into a `Network` error.

use std::pin::Pin;
use std::time::Duration;

use agentos_core::provider::ProviderError;
use bytes::Bytes;
use futures::{Stream, StreamExt};

/// Why a chunk read failed.
#[derive(Debug)]
pub enum ByteFail {
    Read(reqwest::Error),
    /// No chunk arrived within the idle window.
    Idle(Duration),
}

/// Byte stream with an inter-chunk (idle) deadline.
pub struct ByteStream {
    inner: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
    idle: Option<Duration>,
}

impl ByteStream {
    /// Wraps `inner`; a zero `idle` disables the deadline.
    pub fn new(
        inner: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
        idle: Duration,
    ) -> Self {
        Self {
            inner,
            idle: (!idle.is_zero()).then_some(idle),
        }
    }

    pub async fn next(&mut self) -> Option<Result<Bytes, ByteFail>> {
        let Some(idle) = self.idle else {
            return self
                .inner
                .next()
                .await
                .map(|result| result.map_err(ByteFail::Read));
        };
        match tokio::time::timeout(idle, self.inner.next()).await {
            Ok(item) => item.map(|result| result.map_err(ByteFail::Read)),
            Err(_) => Some(Err(ByteFail::Idle(idle))),
        }
    }
}

/// Bounds the wait for response headers by the same liveness window as the
/// stream body: a provider that accepts a request and never answers becomes a
/// retryable `Network` error instead of a hang. Zero disables the deadline.
pub async fn send_within(
    idle: Duration,
    send: impl std::future::Future<Output = Result<reqwest::Response, ProviderError>>,
) -> Result<reqwest::Response, ProviderError> {
    if idle.is_zero() {
        return send.await;
    }
    tokio::time::timeout(idle, send).await.unwrap_or_else(|_| {
        Err(ProviderError::Network(format!(
            "no response within {idle:?}; the provider accepted the request but never answered"
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::time::Instant;

    #[tokio::test]
    async fn unanswered_request_becomes_a_retryable_network_error() {
        let silent = futures::future::pending::<Result<reqwest::Response, ProviderError>>();
        let error = send_within(Duration::from_millis(50), silent)
            .await
            .expect_err("a silent provider must not hang");
        assert!(error.is_retryable(), "got {error:?}");
    }

    #[tokio::test]
    async fn idle_deadline_fires_on_silent_stream() {
        let mut stream = ByteStream::new(
            Box::pin(futures::stream::pending()),
            Duration::from_millis(50),
        );
        let start = Instant::now();
        match stream.next().await {
            Some(Err(ByteFail::Idle(window))) => {
                assert_eq!(window, Duration::from_millis(50));
            }
            other => panic!("expected idle failure, got {other:?}"),
        }
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn zero_deadline_disables_the_wait() {
        let inner = Box::pin(
            futures::stream::once(async { Ok(Bytes::from("a")) }).chain(futures::stream::pending()),
        );
        let mut stream = ByteStream::new(inner, Duration::from_millis(0));
        assert!(matches!(stream.next().await, Some(Ok(_))));
    }

    #[tokio::test]
    async fn chunks_within_the_window_flow_through() {
        let chunks: Vec<reqwest::Result<Bytes>> = vec![Ok(Bytes::from("a")), Ok(Bytes::from("b"))];
        let mut stream = ByteStream::new(
            Box::pin(futures::stream::iter(chunks)),
            Duration::from_secs(30),
        );
        assert!(matches!(stream.next().await, Some(Ok(_))));
        assert!(matches!(stream.next().await, Some(Ok(_))));
        assert!(stream.next().await.is_none());
    }
}
