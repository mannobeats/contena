//! When a VM that didn't start may be tried again.
//!
//! Every connection to Docker's socket wakes the VM, and a program that retries its requests
//! would have a VM that can't start booted again and again, about once a second. After each
//! failure in a row the engine waits twice as long before it boots again, up to a minute; until
//! then a request is answered at once with the reason it last failed. Someone who asks for a
//! start in so many words, as the app's Start button does, is never kept waiting.

use std::time::{Duration, Instant};

const FIRST_WAIT: Duration = Duration::from_secs(2);
const LONGEST_WAIT: Duration = Duration::from_mins(1);

#[derive(Debug, Default)]
pub(crate) struct Retry {
    failed: Option<Failure>,
}

#[derive(Debug)]
struct Failure {
    in_a_row: u32,
    at: Instant,
    reason: String,
}

impl Retry {
    /// The reason the last start failed, while it is too soon to try again at `now`.
    pub(crate) fn too_soon(&self, now: Instant) -> Option<&str> {
        let failed = self.failed.as_ref()?;
        (now < failed.at + wait_after(failed.in_a_row)).then_some(failed.reason.as_str())
    }

    /// Notes a failed start, and returns how long until the next may be tried.
    pub(crate) fn failed(&mut self, now: Instant, reason: String) -> Duration {
        let in_a_row = self.failed.as_ref().map_or(1, |failed| failed.in_a_row.saturating_add(1));
        self.failed = Some(Failure { in_a_row, at: now, reason });
        wait_after(in_a_row)
    }

    pub(crate) fn started(&mut self) {
        self.failed = None;
    }
}

fn wait_after(in_a_row: u32) -> Duration {
    let doublings = in_a_row.saturating_sub(1).min(16);
    FIRST_WAIT.saturating_mul(1 << doublings).min(LONGEST_WAIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_is_tried_at_once_when_nothing_failed() {
        assert_eq!(Retry::default().too_soon(Instant::now()), None);
    }

    #[test]
    fn after_a_failure_requests_get_its_reason_until_the_wait_is_over() {
        let mut retry = Retry::default();
        let now = Instant::now();
        assert_eq!(retry.failed(now, "no resize2fs".to_owned()), Duration::from_secs(2));
        assert_eq!(retry.too_soon(now + Duration::from_secs(1)), Some("no resize2fs"));
        assert_eq!(retry.too_soon(now + Duration::from_secs(2)), None);
    }

    #[test]
    fn each_failure_in_a_row_doubles_the_wait_up_to_a_minute() {
        let mut retry = Retry::default();
        let now = Instant::now();
        let waits: Vec<u64> = (0..8).map(|_| retry.failed(now, String::new()).as_secs()).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn a_start_that_works_forgets_the_failures() {
        let mut retry = Retry::default();
        let now = Instant::now();
        retry.failed(now, String::new());
        retry.failed(now, String::new());
        retry.started();
        assert_eq!(retry.too_soon(now), None);
        assert_eq!(retry.failed(now, String::new()), Duration::from_secs(2));
    }
}
