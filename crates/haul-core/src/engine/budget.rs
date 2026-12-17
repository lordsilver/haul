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
    /// When it may be asked again: what it asked for, or longer after
    /// several limits in a row.
    cooldown: Option<Instant>,
    /// When the wait it asked for itself ends.
    asked: Option<Instant>,
    /// Limits in a row, with nothing read in between.
    limits: u32,
    retry: Option<Instant>,
    probe: Option<String>,
}

impl Filecrypt {
    /// Ends the current wait, as if it had gone by, and says how long it was.
    #[cfg(test)]
    pub fn pass_wait(&mut self, now: Instant) -> Duration {
        let left = self.cooldown.map_or(Duration::ZERO, |u| u - now);
        self.cooldown = Some(now);
        left
    }

    const COOL: Duration = Duration::from_secs(15 * 60);

    /// The first wait after a limit, doubled by each one that follows, up to
    /// [`Self::LONGEST`]. A longer wait the site asks for is kept.
    const FIRST: Duration = Duration::from_secs(90);
    const LONGEST: Duration = Duration::from_secs(3600);
    /// How long one container has to show whether the address is let in.
    const TURN: Duration = Duration::from_secs(180);

    pub fn cool(&mut self, now: Instant, seconds: u64) {
        // Answers to requests sent together are one limit.
        match self.cooldown {
            Some(until) if until > now => self.limits = self.limits.max(1),
            Some(until) if now > until + Self::LONGEST => self.limits = 1,
            _ => self.limits += 1,
        }
        let grown = (Self::FIRST * (1 << (self.limits - 1).min(6))).min(Self::LONGEST);
        let asked = now + Duration::from_secs(seconds.min(86400));
        self.asked = self.asked.max(Some(asked));
        self.cooldown = self.cooldown.max(Some(asked.max(now + grown)));
    }

    /// The person asks for it now: only the wait the site asked for is left.
    pub fn asked_by_hand(&mut self) {
        self.limits = 0;
        self.cooldown = self.asked;
    }

    pub fn limited(&mut self, now: Instant, seconds: u64) {
        self.cool(now, seconds);
        // The first container asked after the wait may still be refused.
        let until = (now + Self::COOL).max(self.cooldown.unwrap_or(now) + Self::TURN);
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
            self.retry = Some(now + Self::TURN);
        }
    }

    pub fn listed(&mut self, url: &str) {
        if crate::hosts::host_of(url) != "filecrypt.cc" {
            return;
        }
        self.limits = 0;
        if self.retry.is_some() {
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

    #[test]
    fn filecrypt_waits_grow_until_a_container_is_read() {
        let a = "https://filecrypt.cc/Container/AAAAAAAA.html";
        let mut now = Instant::now();
        let mut f = Filecrypt::default();
        for wait in [90, 180, 360, 720, 1440, 2880, 3600, 3600] {
            // Two answers to requests sent together are one limit.
            f.limited(now, 60);
            f.limited(now, 60);
            let until = now + Duration::from_secs(wait);
            assert_eq!(f.held(a, now), Some(until));
            now = until;
        }
        // Still taken for a refusal after the longest wait.
        f.missing(now);
        assert!(f.held(a, now).is_some());
        f.listed(a);
        f.limited(now, 60);
        assert_eq!(f.held(a, now), Some(now + Duration::from_secs(90)));
        // A longer wait it asks for is kept, by hand too.
        let mut f = Filecrypt::default();
        f.limited(now, 7200);
        f.asked_by_hand();
        assert_eq!(f.held(a, now), Some(now + Duration::from_secs(7200)));
        let mut f = Filecrypt::default();
        for _ in 0..4 {
            f.limited(now, 60);
            f.pass_wait(now);
        }
        f.limited(now, 60);
        f.asked_by_hand();
        assert_eq!(f.held(a, now), Some(now + Duration::from_secs(60)));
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
