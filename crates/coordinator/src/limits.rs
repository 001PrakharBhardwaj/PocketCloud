//! In-memory limits on sign-in attempts, to slow down password guessing.
//!
//! Each key (an account, an IP address, ...) may have a limited number of
//! attempts within a sliding window. Counting happens when an attempt starts,
//! atomically with the check, so parallel guesses can't slip past the limit; a
//! successful attempt is then taken back off the count.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Keys are dropped once their attempts have aged out, so memory stays bounded.
const SWEEP_ABOVE_KEYS: usize = 10_000;

pub struct Limiter {
    window: Duration,
    attempts: Mutex<HashMap<String, VecDeque<Instant>>>,
}

/// An attempt that was let through and counted under `keys`.
#[derive(Debug)]
pub struct Attempt {
    keys: Vec<String>,
    at: Instant,
}

impl Limiter {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            attempts: Mutex::new(HashMap::new()),
        }
    }

    /// Start an attempt counted under each `(key, limit)`. If any key is at its
    /// limit nothing is counted, and the wait until a slot frees up is returned.
    pub fn attempt(&self, keys: &[(String, usize)]) -> Result<Attempt, Duration> {
        let now = Instant::now();
        let mut map = self.attempts.lock().unwrap();
        let mut wait = Duration::ZERO;
        for (key, limit) in keys {
            let limit = &(*limit).max(1);
            if let Some(times) = map.get_mut(key) {
                self.prune(times, now);
                if times.len() >= *limit {
                    // The oldest counted attempt within the window ages out first.
                    let oldest = times[times.len() - limit];
                    wait = wait.max(self.window.saturating_sub(now - oldest));
                }
            }
        }
        if !wait.is_zero() {
            return Err(wait.max(Duration::from_secs(1)));
        }
        for (key, _) in keys {
            map.entry(key.clone()).or_default().push_back(now);
        }
        if map.len() > SWEEP_ABOVE_KEYS {
            map.retain(|_, times| times.back().is_some_and(|t| now - *t < self.window));
        }
        Ok(Attempt {
            keys: keys.iter().map(|(k, _)| k.clone()).collect(),
            at: now,
        })
    }

    /// The attempt succeeded: it no longer counts against any of its keys.
    pub fn succeeded(&self, attempt: Attempt) {
        let mut map = self.attempts.lock().unwrap();
        for key in &attempt.keys {
            if let Some(times) = map.get_mut(key) {
                if let Some(i) = times.iter().position(|t| *t == attempt.at) {
                    times.remove(i);
                }
                if times.is_empty() {
                    map.remove(key);
                }
            }
        }
    }

    /// Forget every attempt under `key` (e.g. after a successful sign-in).
    pub fn reset(&self, key: &str) {
        self.attempts.lock().unwrap().remove(key);
    }

    fn prune(&self, times: &mut VecDeque<Instant>, now: Instant) {
        while times.front().is_some_and(|t| now - *t >= self.window) {
            times.pop_front();
        }
    }
}

/// "3 minutes", "1 minute", "20 seconds": how long to wait, for people.
pub fn human_wait(wait: Duration) -> String {
    let secs = wait.as_secs().max(1);
    if secs < 60 {
        format!("{secs} second{}", if secs == 1 { "" } else { "s" })
    } else {
        let mins = secs.div_ceil(60);
        format!("{mins} minute{}", if mins == 1 { "" } else { "s" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(k: &[(&str, usize)]) -> Vec<(String, usize)> {
        k.iter().map(|(k, n)| (k.to_string(), *n)).collect()
    }

    #[test]
    fn limits_per_key_and_counts_only_failures() {
        let l = Limiter::new(Duration::from_secs(60));
        let both = keys(&[("a", 2), ("ip", 3)]);
        l.attempt(&both).unwrap();
        l.attempt(&both).unwrap();
        // "a" is at its limit; nothing more is counted while refused.
        assert!(l.attempt(&both).is_err());
        assert!(l.attempt(&both).is_err());
        // Another account from the same address still has one try left.
        let other = keys(&[("b", 2), ("ip", 3)]);
        let ok = l.attempt(&other).unwrap();
        assert!(l.attempt(&other).is_err(), "the address is at its limit");
        // A success is taken back off the count.
        l.succeeded(ok);
        l.attempt(&other).unwrap();
        l.reset("a");
        assert!(l.attempt(&keys(&[("a", 2)])).is_ok());
    }

    #[test]
    fn attempts_age_out() {
        let l = Limiter::new(Duration::from_millis(50));
        let k = keys(&[("a", 1)]);
        l.attempt(&k).unwrap();
        let wait = l.attempt(&k).unwrap_err();
        assert!(wait >= Duration::from_secs(1), "waits are rounded up to a second");
        std::thread::sleep(Duration::from_millis(60));
        l.attempt(&k).unwrap();
    }

    #[test]
    fn waits_read_naturally() {
        assert_eq!(human_wait(Duration::from_secs(1)), "1 second");
        assert_eq!(human_wait(Duration::from_secs(20)), "20 seconds");
        assert_eq!(human_wait(Duration::from_secs(60)), "1 minute");
        assert_eq!(human_wait(Duration::from_secs(61)), "2 minutes");
    }
}
