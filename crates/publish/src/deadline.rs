//! R7 S-a: the time by which the caller of a publish call stops waiting.
//!
//! The runtime cuts every remote call off at its stage deadline. Once a
//! GitHub error status and its headers have arrived, the body (only needed
//! for the diagnostic) is read with a short budget that ends before that
//! deadline, so the status — a refusal, a rate limit and its reset — reaches
//! the caller instead of being dropped with the cancelled call.

use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;

tokio::task_local! {
    static REQUEST_DEADLINE: Instant;
}

/// Longest wait for the body of an error response.
pub(crate) const ERROR_BODY_BUDGET: Duration = Duration::from_secs(5);
/// Time left between the end of an error-body read and the caller's
/// deadline, so the classified status is returned before the call is cut off.
const DEADLINE_MARGIN: Duration = Duration::from_millis(250);

/// Runs `future` (a publish call) with `deadline` as the time its caller
/// stops waiting; error bodies read inside it give up in time (see the
/// module docs).
pub async fn with_request_deadline<F: Future>(deadline: Instant, future: F) -> F::Output {
    REQUEST_DEADLINE.scope(deadline, future).await
}

/// The budget for reading one error body now: [`ERROR_BODY_BUDGET`], or
/// less when the caller's deadline is nearer (minus a margin).
pub(crate) fn error_body_budget() -> Duration {
    REQUEST_DEADLINE
        .try_with(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .saturating_sub(DEADLINE_MARGIN)
        })
        .map_or(ERROR_BODY_BUDGET, |left| left.min(ERROR_BODY_BUDGET))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_budget_is_five_seconds_or_less_before_the_deadline() {
        assert_eq!(error_body_budget(), ERROR_BODY_BUDGET, "no deadline");
        let near = with_request_deadline(Instant::now() + Duration::from_secs(1), async {
            error_body_budget()
        })
        .await;
        assert!(near <= Duration::from_millis(750), "{near:?}");
        let far = with_request_deadline(Instant::now() + Duration::from_secs(60), async {
            error_body_budget()
        })
        .await;
        assert_eq!(far, ERROR_BODY_BUDGET);
        let past = with_request_deadline(Instant::now(), async { error_body_budget() }).await;
        assert_eq!(past, Duration::ZERO);
    }
}
