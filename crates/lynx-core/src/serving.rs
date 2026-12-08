//! Whether the code running now is handling a web request, for what should be
//! stricter there: a command a visitor is waiting for may not run as long as
//! one in the console. Set by the HTTP pipeline for the task that handles the
//! request; a task it spawns is not inside it.

use std::future::Future;

tokio::task_local! {
    static SERVING: ();
}

/// Runs `work` as the handling of a web request.
pub async fn serving<F: Future>(work: F) -> F::Output {
    SERVING.scope((), work).await
}

/// Whether this task is handling a web request.
pub fn in_web_request() -> bool {
    SERVING.try_with(|_| ()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_inside() {
        assert!(!in_web_request());
        assert!(serving(async { in_web_request() }).await);
        assert!(!in_web_request());
    }
}
