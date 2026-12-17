//! How fast Haul asks one host about files before any download (plan §4.3,
//! LOOK-01): a lookup through its API or a page opened to learn what a link
//! is. Each host gets a burst, then one lookup per spacing. A rate limit
//! doubles the spacing, and a run of clean answers eases it back toward the
//! start, so no number has to be exactly right: a measured one only improves
//! where it starts.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// A host's starting pace: lookups at once, then one per `spacing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pace {
    pub burst: u32,
    pub spacing: Duration,
}

/// The pace a host starts at. Known hosts by what they were seen to take
/// (docs/hosts.md); every other host a careful default.
pub(crate) fn start(host: &str) -> Pace {
    let pace = |burst, millis| Pace {
        burst,
        spacing: Duration::from_millis(millis),
    };
    match host {
        // An API made for it, which answers a wrapper's parts at once.
        "pixeldrain.com" | "1fichier.com" => pace(30, 100),
        // Turns a burst away with 429 (vikingfile's check-file) or locks
        // the address after about 50 requests in 2 minutes (buzzheavier).
        "vikingfile.com" | "buzzheavier.com" => pace(1, 2_500),
        // Its folder pages answer "Too many requests" to every fifth.
        "gofile.io" => pace(2, 3_000),
        _ => pace(4, 1_000),
    }
}

/// The longest spacing a rate limit brings a host to.
const SLOWEST: Duration = Duration::from_secs(120);
/// Clean answers in a row before the spacing eases back by half.
const EASE_AFTER: u32 = 10;

/// One host's lookups.
#[derive(Debug, Clone)]
pub(crate) struct Budget {
    start: Pace,
    spacing: Duration,
    /// Lookups that may go at once now.
    tokens: f64,
    at: Instant,
    clean: u32,
}

impl Budget {
    pub fn new(start: Pace, now: Instant) -> Self {
        Self {
            start,
            spacing: start.spacing,
            tokens: f64::from(start.burst),
            at: now,
            clean: 0,
        }
    }

    fn refill(&mut self, now: Instant) {
        let gained = now.saturating_duration_since(self.at).as_secs_f64()
            / self.spacing.as_secs_f64().max(0.001);
        self.tokens = (self.tokens + gained).min(f64::from(self.start.burst));
        self.at = now;
    }

    /// Takes a lookup's turn: how long it waits from `now` first.
    pub fn take(&mut self, now: Instant) -> Duration {
        self.refill(now);
        self.tokens -= 1.0;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            self.spacing.mul_f64(-self.tokens)
        }
    }

    /// Whether a lookup may go at `now` without waiting.
    pub fn ready(&self, now: Instant) -> bool {
        let gained = now.saturating_duration_since(self.at).as_secs_f64()
            / self.spacing.as_secs_f64().max(0.001);
        (self.tokens + gained).min(f64::from(self.start.burst)) >= 1.0
    }

    /// The host turned a lookup away for asking too often.
    pub fn limited(&mut self, now: Instant) {
        self.refill(now);
        self.spacing = (self.spacing * 2).min(SLOWEST);
        self.tokens = self.tokens.min(0.0);
        self.clean = 0;
    }

    /// A lookup the host answered.
    pub fn answered(&mut self) {
        self.clean += 1;
        if self.clean >= EASE_AFTER {
            self.clean = 0;
            self.spacing = (self.spacing / 2).max(self.start.spacing);
        }
    }

    #[cfg(test)]
    pub fn spacing(&self) -> Duration {
        self.spacing
    }
}

/// Every host's budget.
#[derive(Debug, Default)]
pub(crate) struct Budgets(HashMap<String, Budget>);

impl Budgets {
    /// Whether a lookup on `host` may go at `now` without waiting.
    pub fn ready(&self, host: &str, now: Instant) -> bool {
        self.0.get(host).is_none_or(|b| b.ready(now))
    }

    #[cfg(feature = "test-hooks")]
    pub fn any_waiting(&self, now: Instant) -> bool {
        self.0.values().any(|b| !b.ready(now))
    }

    pub fn of(&mut self, host: &str, now: Instant) -> &mut Budget {
        self.0
            .entry(host.to_string())
            .or_insert_with(|| Budget::new(start(host), now))
    }
}

/// Filecrypt uses the same 404 for a deleted container and a refused address.
/// A recent 429 is required before one such answer affects other containers.
#[derive(Default)]
pub(super) struct Filecrypt {
    limited_until: Option<Instant>,
    cooldown: Option<Instant>,
    retry: Option<Instant>,
    probe: Option<String>,
}

impl Filecrypt {
    const COOL: Duration = Duration::from_secs(15 * 60);

    pub fn cool(&mut self, until: Instant) {
        self.cooldown = self.cooldown.max(Some(until));
    }

    pub fn limited(&mut self, now: Instant, seconds: u64) {
        self.cool(now + Duration::from_secs(seconds.min(86400)));
        let until = now + Duration::from_secs(seconds.min(86400)).max(Self::COOL);
        self.limited_until = Some(until);
        if self.retry.is_some() {
            self.retry = Some(until);
            self.probe = None;
        }
    }

    pub fn missing(&mut self, now: Instant) {
        if self.retry.is_some() || self.limited_until.is_some_and(|until| until > now) {
            self.retry = Some((now + Self::COOL).max(self.limited_until.unwrap_or(now)));
            self.probe = None;
            tracing::info!(
                "Filecrypt may be refusing this address. Waiting before trying one container."
            );
        }
    }

    pub fn held(&self, url: &str, now: Instant) -> Option<Instant> {
        let hold = self.retry.filter(|_| self.probe.as_deref() != Some(url));
        hold.max(self.cooldown)
            .filter(|until| *until > now && crate::hosts::host_of(url) == "filecrypt.cc")
    }

    /// The HTTP read and browser pass for the same container share a turn.
    /// A cancelled or abandoned turn expires so another row can take over.
    pub fn claim(&mut self, url: &str, now: Instant) {
        if self.retry.is_some_and(|until| until <= now)
            && crate::hosts::host_of(url) == "filecrypt.cc"
        {
            self.probe = Some(url.to_owned());
            self.retry = Some(now + Duration::from_secs(180));
        }
    }

    pub fn listed(&mut self, url: &str) {
        if self.retry.is_some() && crate::hosts::host_of(url) == "filecrypt.cc" {
            self.probe = None;
            self.retry = None;
            self.limited_until = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_limit_then_a_missing_container_holds_the_other_rows() {
        let t = Instant::now();
        let a = "https://filecrypt.cc/Container/AAAAAAAA.html";
        let b = "https://filecrypt.co/Container/BBBBBBBB.html";
        let mut f = Filecrypt::default();
        f.missing(t);
        assert!(f.held(a, t).is_none());
        f.limited(t, 90);
        assert_eq!(f.held(a, t), Some(t + Duration::from_secs(90)));
        assert!(f.held(a, t + Duration::from_secs(90)).is_none());
        f.missing(t);
        assert_eq!(f.held(b, t), Some(t + Filecrypt::COOL));
        assert!(f.held("https://site.example/page", t).is_none());
        let next = t + Filecrypt::COOL;
        f.claim(a, next);
        assert!(f.held(a, next).is_none());
        assert!(f.held(b, next).is_some());
        f.missing(next);
        assert!(f.held(a, next).is_some());
        f.claim(b, next + Filecrypt::COOL);
        f.listed(b);
        assert!(f.held(a, next + Filecrypt::COOL).is_none());
        f.limited(t, 90);
        f.missing(next);
        assert!(f.held(b, next).is_none());
    }

    /// Ten lookups on one host: a burst, then one per spacing.
    #[test]
    fn lookups_on_one_host_are_spaced() {
        let t = Instant::now();
        let mut b = Budget::new(
            Pace {
                burst: 2,
                spacing: Duration::from_secs(3),
            },
            t,
        );
        let waits: Vec<u64> = (0..10).map(|_| b.take(t).as_secs()).collect();
        assert_eq!(waits, [0, 0, 3, 6, 9, 12, 15, 18, 21, 24]);
    }

    /// A rate limit doubles the spacing and empties the burst; clean
    /// answers ease it back, never below where it started.
    #[test]
    fn a_rate_limit_slows_the_host_and_clean_answers_ease_it() {
        let t = Instant::now();
        let mut b = Budget::new(
            Pace {
                burst: 4,
                spacing: Duration::from_secs(1),
            },
            t,
        );
        b.limited(t);
        assert_eq!(b.spacing(), Duration::from_secs(2));
        assert!(!b.ready(t), "the lane cools down");
        assert_eq!(b.take(t), Duration::from_secs(2));
        b.limited(t);
        assert_eq!(b.spacing(), Duration::from_secs(4));
        for _ in 0..EASE_AFTER {
            b.answered();
        }
        assert_eq!(b.spacing(), Duration::from_secs(2));
        for _ in 0..EASE_AFTER * 3 {
            b.answered();
        }
        assert_eq!(b.spacing(), Duration::from_secs(1));
    }
}
