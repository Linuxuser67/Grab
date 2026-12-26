//! Streaming response-body limits shared by network callers.

/// Why a bounded streaming response read failed.
#[derive(Debug)]
pub(crate) enum BoundedBodyError<E> {
    /// The advertised or received body exceeded the caller's byte limit.
    TooLarge,
    /// The next chunk did not arrive before the request's shared deadline.
    DeadlineExceeded,
    /// The underlying response stream failed.
    Stream(E),
}

impl<E: std::fmt::Display> std::fmt::Display for BoundedBodyError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => formatter.write_str("response body exceeded the byte limit"),
            Self::DeadlineExceeded => {
                formatter.write_str("response body read exceeded the deadline")
            }
            Self::Stream(error) => write!(formatter, "response body stream failed: {error}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for BoundedBodyError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Stream(error) => Some(error),
            Self::TooLarge | Self::DeadlineExceeded => None,
        }
    }
}

/// Read a response stream without buffering beyond its byte cap or deadline.
///
/// The optional Content-Length is checked before polling the stream. The
/// deadline is applied to every poll so a stalled body cannot outlive its
/// caller's operation budget.
pub(crate) async fn read_bounded_stream<S, B, E>(
    mut stream: S,
    content_length: Option<u64>,
    max_bytes: u64,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, BoundedBodyError<E>>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    use futures_util::StreamExt as _;

    if content_length.is_some_and(|length| length > max_bytes) {
        return Err(BoundedBodyError::TooLarge);
    }

    let mut body = Vec::new();
    let mut body_len = 0_u64;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(BoundedBodyError::DeadlineExceeded);
        }
        let next = tokio::time::timeout_at(deadline, stream.next())
            .await
            .map_err(|_| BoundedBodyError::DeadlineExceeded)?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(BoundedBodyError::Stream)?;
        let chunk = chunk.as_ref();
        if chunk.is_empty() {
            // An endless run of empty chunks would spin at full speed until
            // the deadline, so let the runtime schedule other work.
            tokio::task::yield_now().await;
            continue;
        }
        let chunk_len = u64::try_from(chunk.len()).map_err(|_| BoundedBodyError::TooLarge)?;
        body_len = body_len
            .checked_add(chunk_len)
            .filter(|length| *length <= max_bytes)
            .ok_or(BoundedBodyError::TooLarge)?;
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    #[tokio::test]
    async fn reads_multiple_chunks_within_the_limit() {
        let chunks = stream::iter([
            Ok::<_, &'static str>(b"first".to_vec()),
            Ok(b" second".to_vec()),
        ]);
        let body = read_bounded_stream(
            chunks,
            Some(12),
            12,
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
        )
        .await
        .expect("body is within the byte and time limits");

        assert_eq!(body, b"first second");
    }

    #[tokio::test]
    async fn rejects_oversized_content_length_without_reading() {
        let chunks = stream::pending::<Result<Vec<u8>, &'static str>>();
        let error = read_bounded_stream(chunks, Some(13), 12, tokio::time::Instant::now())
            .await
            .expect_err("oversized declared body must be rejected before polling");

        assert!(matches!(error, BoundedBodyError::TooLarge));
    }

    #[tokio::test]
    async fn rejects_a_stream_that_exceeds_the_limit() {
        let chunks = stream::iter([Ok::<_, &'static str>(b"123456".to_vec())]);
        let error = read_bounded_stream(
            chunks,
            None,
            5,
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
        )
        .await
        .expect_err("received bytes must remain within the cap");

        assert!(matches!(error, BoundedBodyError::TooLarge));
    }

    #[tokio::test]
    async fn reports_the_shared_deadline_for_a_stalled_stream() {
        let chunks = stream::pending::<Result<Vec<u8>, &'static str>>();
        let error = read_bounded_stream(chunks, None, 12, tokio::time::Instant::now())
            .await
            .expect_err("a stalled response must not outlive its deadline");

        assert!(matches!(error, BoundedBodyError::DeadlineExceeded));
    }

    #[tokio::test]
    async fn empty_chunks_cannot_keep_a_stream_alive_past_its_deadline() {
        let chunks = stream::unfold((), |_| async {
            tokio::task::yield_now().await;
            Some((Ok::<_, &'static str>(Vec::<u8>::new()), ()))
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(10);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            read_bounded_stream(chunks, None, 12, deadline),
        )
        .await
        .expect("the test guard must bound a broken empty-chunk reader");

        assert!(matches!(result, Err(BoundedBodyError::DeadlineExceeded)));
    }

    #[tokio::test]
    async fn preserves_stream_errors_for_the_caller() {
        let chunks = stream::iter([Err::<Vec<u8>, _>("broken stream")]);
        let error = read_bounded_stream(
            chunks,
            None,
            12,
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
        )
        .await
        .expect_err("stream errors must be surfaced");

        assert!(matches!(error, BoundedBodyError::Stream("broken stream")));
    }
}
