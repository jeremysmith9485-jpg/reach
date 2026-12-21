//! Shared 30-second auto-reconnect backoff policy across Desktop and Android clients.

use std::time::{Duration, Instant};

pub const DEFAULT_RECONNECT_WINDOW: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectKind {
    /// Intentional close, session takeover, authentication required, or explicit host error.
    Terminal,
    /// Network blip, Wi-Fi band switch, sleep/wake, or unexpected connection loss.
    UnexpectedDrop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectStep {
    pub attempt: u32,
    pub delay: Duration,
    pub remaining_secs: u64,
}

#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    window: Duration,
    started_at: Option<Instant>,
    attempt: u32,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new(DEFAULT_RECONNECT_WINDOW)
    }
}

impl ReconnectBackoff {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            started_at: None,
            attempt: 0,
        }
    }

    pub fn reset(&mut self) {
        self.started_at = None;
        self.attempt = 0;
    }

    pub fn remaining_at(&self, now: Instant) -> Duration {
        match self.started_at {
            Some(start) => self.window.saturating_sub(now.saturating_duration_since(start)),
            None => self.window,
        }
    }

    pub fn next_step(&mut self, now: Instant) -> Option<ReconnectStep> {
        let start = *self.started_at.get_or_insert(now);
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= self.window {
            return None;
        }
        let remaining = self.window - elapsed;
        self.attempt = self.attempt.saturating_add(1);
        let base_secs = match self.attempt {
            1 => 1,
            2 => 2,
            3 => 3,
            _ => 5,
        };
        let delay = Duration::from_secs(base_secs).min(remaining);
        Some(ReconnectStep {
            attempt: self.attempt,
            delay,
            remaining_secs: remaining.as_secs().max(1),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_backoff_schedule_window_and_reset() {
        let t0 = Instant::now();
        let mut b = ReconnectBackoff::default();

        let s1 = b.next_step(t0).unwrap();
        assert_eq!((s1.attempt, s1.delay, s1.remaining_secs), (1, Duration::from_secs(1), 30));

        let s2 = b.next_step(t0 + Duration::from_secs(2)).unwrap();
        assert_eq!((s2.attempt, s2.delay, s2.remaining_secs), (2, Duration::from_secs(2), 28));

        let s3 = b.next_step(t0 + Duration::from_secs(5)).unwrap();
        assert_eq!((s3.attempt, s3.delay, s3.remaining_secs), (3, Duration::from_secs(3), 25));

        let s4 = b.next_step(t0 + Duration::from_secs(10)).unwrap();
        assert_eq!((s4.attempt, s4.delay, s4.remaining_secs), (4, Duration::from_secs(5), 20));

        let s5 = b.next_step(t0 + Duration::from_secs(28)).unwrap();
        assert_eq!((s5.attempt, s5.delay, s5.remaining_secs), (5, Duration::from_secs(2), 2));

        assert_eq!(b.next_step(t0 + Duration::from_secs(30)), None);

        b.reset();
        let again = b.next_step(t0 + Duration::from_secs(40)).unwrap();
        assert_eq!((again.attempt, again.delay, again.remaining_secs), (1, Duration::from_secs(1), 30));
    }
}
