use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CRASHES: usize = 3;
const WITHIN: Duration = Duration::from_secs(60);
const OPEN_FOR: Duration = Duration::from_secs(5 * 60);

// Counts abnormal sidecar exits per profile fingerprint, so a crash loop stops respawning.
#[derive(Debug, Default)]
pub(crate) struct Breaker {
    exits: Mutex<HashMap<u64, VecDeque<Instant>>>,
}

impl Breaker {
    pub fn record(&self, fingerprint: u64, at: Instant) {
        let mut exits = self.exits.lock().unwrap_or_else(|e| e.into_inner());
        let times = exits.entry(fingerprint).or_default();
        times.push_back(at);
        if times.len() > CRASHES {
            times.pop_front();
        }
    }

    // Open for OPEN_FOR after the CRASHES-th exit inside WITHIN; the next trip needs fresh crashes.
    pub fn is_open(&self, fingerprint: u64, now: Instant) -> bool {
        let exits = self.exits.lock().unwrap_or_else(|e| e.into_inner());
        match exits.get(&fingerprint) {
            Some(times) if times.len() == CRASHES => {
                let (first, last) = (times[0], times[CRASHES - 1]);
                last.duration_since(first) <= WITHIN && now.duration_since(last) < OPEN_FOR
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(start: Instant, s: u64) -> Instant {
        start + Duration::from_secs(s)
    }

    #[test]
    fn three_exits_in_a_minute_open_it_for_five_minutes() {
        let b = Breaker::default();
        let t = Instant::now();
        b.record(1, secs(t, 0));
        b.record(1, secs(t, 10));
        assert!(!b.is_open(1, secs(t, 11)), "two exits are not a loop");
        b.record(1, secs(t, 20));
        assert!(b.is_open(1, secs(t, 21)));
        assert!(b.is_open(1, secs(t, 20 + 299)));
        assert!(
            !b.is_open(1, secs(t, 20 + 300)),
            "it closes after five minutes"
        );
        assert!(!b.is_open(2, secs(t, 21)), "another profile is unaffected");
    }

    #[test]
    fn exits_spread_over_more_than_a_minute_do_not_trip_it() {
        let b = Breaker::default();
        let t = Instant::now();
        for s in [0, 40, 80] {
            b.record(7, secs(t, s));
        }
        assert!(!b.is_open(7, secs(t, 81)));
    }

    #[test]
    fn after_it_closes_one_more_exit_does_not_reopen_it() {
        let b = Breaker::default();
        let t = Instant::now();
        for s in [0, 1, 2] {
            b.record(3, secs(t, s));
        }
        b.record(3, secs(t, 400));
        assert!(!b.is_open(3, secs(t, 401)));
    }
}
