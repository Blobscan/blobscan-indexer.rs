use std::{future::Future, time::Duration};

use tracing::debug;

/// Retries an async operation that returns `Ok(None)` when the resource is not yet available.
/// Useful for handling race conditions where data is expected but may not be immediately queryable.
pub async fn retry_on_none<F, Fut, T, E>(
    fetch: F,
    max_attempts: u32,
    retry_delay: Duration,
) -> Result<Option<T>, E>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Option<T>, E>>,
{
    let retries = max_attempts.saturating_sub(1) as usize;

    retry_on_none_with_delays(fetch, std::iter::repeat_n(retry_delay, retries)).await
}

/// Like `retry_on_none`, with one attempt more than `delays` and each delay before the next
/// attempt: growing delays try soon and still wait long in total.
pub async fn retry_on_none_with_delays<F, Fut, T, E>(
    fetch: F,
    delays: impl IntoIterator<Item = Duration>,
) -> Result<Option<T>, E>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Option<T>, E>>,
{
    let mut delays = delays.into_iter();
    let mut attempt = 1;

    loop {
        if let Some(value) = fetch().await? {
            return Ok(Some(value));
        }

        let Some(delay) = delays.next() else {
            return Ok(None);
        };

        debug!(
            attempt,
            "Resource not yet available, retrying in {}ms…",
            delay.as_millis()
        );

        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn waits_each_delay_and_tries_once_more_than_the_delays() {
        let calls = AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let delays = [Duration::from_millis(250), Duration::from_secs(1)];

        let result = retry_on_none_with_delays(
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok::<Option<()>, ()>(None)
            },
            delays,
        )
        .await;

        assert_eq!(result, Ok(None));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(started.elapsed(), Duration::from_millis(1250));
    }

    #[tokio::test(start_paused = true)]
    async fn retry_on_none_keeps_its_number_of_attempts() {
        let calls = AtomicU32::new(0);

        let result = retry_on_none(
            || async {
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                Ok::<_, ()>((call == 5).then_some(call))
            },
            5,
            Duration::from_millis(500),
        )
        .await;

        assert_eq!(result, Ok(Some(5)));
    }
}
