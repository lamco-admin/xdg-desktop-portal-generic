//! When each capture's next frame is asked for.
//!
//! A compositor may answer a capture request at once, on a still screen too
//! (COSMIC does for shared memory, wayfire for wlr-screencopy), so the request
//! rate is what limits the frame rate. It comes from what the stream's consumer
//! negotiated, and from the embedder's floor.

use std::time::{Duration, Instant};

use crate::pipewire::PipeWireManager;

/// The shortest time between two of a stream's capture requests: The slower of
/// the embedder's `floor` and the rate the stream's consumer negotiated. A
/// direct channel consumer isn't bound by a PipeWire negotiation.
pub(super) fn frame_interval(
    floor: Duration,
    pipewire: Option<&PipeWireManager>,
    direct_channel: bool,
    node_id: u32,
) -> Duration {
    let negotiated = pipewire
        .filter(|_| !direct_channel)
        .and_then(|pipewire| pipewire.frame_interval(node_id));
    floor.max(negotiated.unwrap_or_default())
}

/// How long to wait before asking again after `failures` captures in a row failed. A
/// compositor refuses a locked or powered-off output at once, so asking again at once spins.
pub(super) fn retry_delay(failures: u32) -> Duration {
    const FIRST: Duration = Duration::from_millis(50);
    const LONGEST: Duration = Duration::from_secs(1);
    FIRST
        .saturating_mul(1 << failures.saturating_sub(1).min(5))
        .min(LONGEST)
}

/// Whether anything takes a capture's frames: The direct channel always does,
/// and a `PipeWire` stream while it's streaming and its consumer hasn't paused
/// or left. A stream that isn't known counts as taken.
pub(super) fn frames_wanted(
    pipewire: Option<&PipeWireManager>,
    direct_channel: bool,
    node_id: u32,
) -> bool {
    direct_channel
        || pipewire.is_none_or(|pipewire| {
            pipewire.is_streaming(node_id) != Some(false)
                && pipewire.is_untaken(node_id) != Some(true)
        })
}

/// One capture's request schedule.
#[derive(Debug, Clone, Copy)]
pub(super) struct Schedule {
    due: Instant,
    /// A request is waiting for `due`.
    deferred: bool,
}

impl Schedule {
    /// A schedule whose first request may go from `due` on.
    pub(super) fn new(due: Instant) -> Self {
        Self {
            due,
            deferred: false,
        }
    }

    /// Whether a request may go at `now`. When it may not, it's noted as
    /// waiting, for [`Self::is_overdue`] to pick up.
    pub(super) fn try_at(&mut self, now: Instant) -> bool {
        self.deferred = now < self.due;
        !self.deferred
    }

    /// A request went at `now`.
    ///
    /// The next one keeps to the schedule when this one was late by less than
    /// `interval`, so lateness doesn't add up and lower the rate. After a longer
    /// pause the schedule starts over, so the pause isn't followed by a burst.
    pub(super) fn issued(&mut self, now: Instant, interval: Duration) {
        let scheduled = self.due + interval;
        self.due = if scheduled > now {
            scheduled
        } else {
            now + interval
        };
        self.deferred = false;
    }

    /// Make the next request wait until `due`.
    pub(super) fn hold(&mut self, due: Instant) {
        self.due = due;
        self.deferred = true;
    }

    /// Whether a waiting request's time has come.
    pub(super) fn is_overdue(&self, now: Instant) -> bool {
        self.deferred && now >= self.due
    }

    /// When the waiting request is due, if one is waiting.
    pub(super) fn wakeup(&self) -> Option<Instant> {
        self.deferred.then_some(self.due)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_millis(100);

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn a_late_request_keeps_to_the_schedule() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.issued(start, INTERVAL);
        // 30 ms late: The next is still due at 200, not 230.
        schedule.issued(after(start, 130), INTERVAL);
        assert!(!schedule.try_at(after(start, 199)));
        assert!(schedule.is_overdue(after(start, 200)));
    }

    #[test]
    fn a_long_pause_starts_the_schedule_over() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.issued(start, INTERVAL);
        schedule.issued(after(start, 5_000), INTERVAL);
        assert!(!schedule.try_at(after(start, 5_099)));
        assert!(schedule.try_at(after(start, 5_100)));
    }

    #[test]
    fn only_a_request_that_had_to_wait_is_picked_up_later() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.issued(start, INTERVAL);
        assert_eq!(schedule.wakeup(), None);
        assert!(!schedule.is_overdue(after(start, 500)));

        assert!(!schedule.try_at(after(start, 10)));
        assert_eq!(schedule.wakeup(), Some(after(start, 100)));
        assert!(schedule.is_overdue(after(start, 100)));
    }

    #[test]
    fn retries_slow_down_to_one_a_second() {
        assert_eq!(retry_delay(1), Duration::from_millis(50));
        assert_eq!(retry_delay(2), Duration::from_millis(100));
        assert_eq!(retry_delay(5), Duration::from_millis(800));
        assert_eq!(retry_delay(6), Duration::from_secs(1));
        assert_eq!(retry_delay(u32::MAX), Duration::from_secs(1));
    }

    #[test]
    fn a_held_request_waits_for_its_time() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.hold(after(start, 100));
        assert_eq!(schedule.wakeup(), Some(after(start, 100)));
        assert!(!schedule.is_overdue(after(start, 99)));
        assert!(schedule.is_overdue(after(start, 100)));
    }

    #[test]
    fn without_an_interval_nothing_waits() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.issued(start, Duration::ZERO);
        assert!(schedule.try_at(after(start, 1)));
        assert_eq!(schedule.wakeup(), None);
    }

    #[test]
    fn a_detached_stream_has_only_the_floor() {
        let detached = PipeWireManager::detached();
        assert_eq!(
            frame_interval(INTERVAL, Some(&detached), false, 1),
            INTERVAL
        );
        assert_eq!(
            frame_interval(Duration::ZERO, None, false, 1),
            Duration::ZERO
        );
    }
}
