//! How a page's pass in the desktop app's browser ended when its page said
//! nothing, and what comes next.
//!
//! A pass that ends "closed" without anyone stopping it is the browser's
//! doing, not the page's: nobody is asked about it. It is tried again at
//! once, [`AGAIN`] times, then once in the second browser the desktop app
//! found (Chrome, after Edge) when there is one, and only then fails, as the browser
//! failing, with its reason. A pass Haul stopped (its row went or stopped
//! waiting, or a person opened the page) is not tried again.

/// Evidence at the final read. No variant implies a host limit or a puzzle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageEnd {
    Unknown,
    CutCaptcha,
    Jigsaw,
    Waiting,
    ScriptLimited,
    Requested,
    Rejected,
    Response,
    Malformed,
    Empty,
    Nested,
    EventGap,
}

impl PageEnd {
    pub fn folder(stage: Option<&str>) -> Self {
        match stage {
            Some("waiting") => Self::Waiting,
            Some("requested") => Self::Requested,
            Some("rejected") => Self::Rejected,
            Some("response") => Self::Response,
            Some("malformed") => Self::Malformed,
            Some("empty") => Self::Empty,
            Some("nested") => Self::Nested,
            _ => Self::Unknown,
        }
    }
    pub fn reason(self) -> &'static str {
        match self {
            Self::ScriptLimited => {
                "Folder script returned HTTP 429 before a folder request was observed"
            }
            Self::Waiting => "No folder request observed",
            Self::Requested => "Folder request pending",
            Self::Rejected => "Folder request failed",
            Self::Response => "Folder response pending decode",
            Self::Malformed => "Invalid folder response",
            Self::Empty => "Empty folder listing",
            Self::Nested => "Folder listing contains only subfolders",
            Self::CutCaptcha => "CutCaptcha checkbox pressed but the page did not advance",
            Self::Jigsaw => "CutCaptcha jigsaw not solved",
            Self::Unknown => "Page did not finish loading",
            Self::EventGap => "Browser event history incomplete",
        }
    }
}

/// How many times a pass that closed by itself is tried again at once in the
/// same browser, before the other one.
pub const AGAIN: u32 = 3;

/// Why a pass ended without the page's word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closed {
    /// Haul stopped it.
    Stopped,
    /// The browser's DevTools no longer answers.
    NoDevTools(Process),
    /// DevTools answers, but no longer has the pass's page.
    PageGone(Process),
    /// DevTools answered, then failed while Haul set up the page (attached
    /// to it, added its scripts, sent it to its address): the browser went
    /// away, or would not take the page.
    SetUp { error: String, process: Process },
    /// The browser never opened DevTools: it exited at start, or took too
    /// long.
    NotStarted(String),
}

/// What became of the process Haul started, and what answers on the port it
/// was told to open DevTools on, when the pass ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Process {
    /// How it exited (`exit code: 0`), or `None` while it runs.
    pub exited: Option<String>,
    /// What answers on DevTools' port: the browser's name and version
    /// (`/json/version`), or `None` for nothing.
    pub answers: Option<String>,
}

impl Closed {
    /// What ended the pass, in words for the log and the row.
    pub fn cause(&self) -> String {
        let process = |p: &Process| {
            let exited = match &p.exited {
                Some(how) => format!("the browser Haul started exited ({how})"),
                None => "the browser Haul started still runs".into(),
            };
            let answers = match &p.answers {
                Some(what) => format!("{what} answers on its DevTools port"),
                None => "nothing answers on its DevTools port".into(),
            };
            format!("{exited}; {answers}")
        };
        match self {
            Closed::Stopped => "Haul stopped it".into(),
            Closed::NoDevTools(p) => format!("its DevTools stopped answering: {}", process(p)),
            Closed::PageGone(p) => format!("its page was closed: {}", process(p)),
            Closed::SetUp { error, process: p } => {
                format!(
                    "it failed while Haul set up its page ({error}): {}",
                    process(p)
                )
            }
            Closed::NotStarted(why) => why.clone(),
        }
    }

    /// A short name of the cause, for the signals.
    pub fn kind(&self) -> &'static str {
        match self {
            Closed::Stopped => "stopped",
            Closed::NoDevTools(_) => "devtools",
            Closed::PageGone(_) => "page",
            Closed::SetUp { .. } => "setup",
            Closed::NotStarted(_) => "not_started",
        }
    }
}

crate::names::named! {
    /// Why Haul's browser could not show a page: its own failure, not the
    /// page's (plan BROWSER-03). Serialized as `not_found`, `profile_held`,
    /// `exited_at_start`, `no_devtools`, `crashed` and `other`.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub enum BrowserFailure {
        /// No Edge or Chrome to pass pages in.
        NotFound = "not_found",
        /// Another browser holds the pass profile.
        ProfileHeld = "profile_held",
        /// The browser exited as it started.
        ExitedAtStart = "exited_at_start",
        /// Its DevTools port never opened.
        NoDevTools = "no_devtools",
        /// It went away while it had the page.
        Crashed = "crashed",
        #[default]
        Other = "other",
    }
}

impl BrowserFailure {
    /// The kind of failure the desktop app's words `why` describe.
    pub fn of(why: &str) -> Self {
        let why = why.to_ascii_lowercase();
        if why.contains("no edge")
            || why.contains("no browser")
            || why.contains("not found") && why.contains("browser")
        {
            Self::NotFound
        } else if why.contains("holds") && why.contains("profile") || why.contains("profile held") {
            Self::ProfileHeld
        } else if why.contains("exited at start") {
            Self::ExitedAtStart
        } else if why.contains("devtools")
            && (why.contains("never")
                || why.contains("did not open")
                || why.contains("took too long"))
        {
            Self::NoDevTools
        } else if why.contains("closed")
            || why.contains("stopped answering")
            || why.contains("went away")
        {
            Self::Crashed
        } else {
            Self::Other
        }
    }

    /// What the row says of it.
    pub fn says(self) -> &'static str {
        match self {
            Self::NotFound => "no Edge or Chrome was found to open its page",
            Self::ProfileHeld => "another browser holds Haul's browser profile",
            Self::ExitedAtStart => "Haul's browser exited as it started",
            Self::NoDevTools => "Haul's browser did not open its DevTools port",
            Self::Crashed => "Haul's browser went away with the page",
            Self::Other => "Haul's browser did not open the page",
        }
    }
}

/// What the desktop app does after a pass ended ([`Tries::ended`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Nothing, and nobody is asked: Haul stopped the pass.
    Stop,
    /// Passes the page again at once, in browser number `browser` of those
    /// [`Tries::new`] was given.
    Again { browser: usize },
    /// The first try's browser never opened DevTools: told as such a pass
    /// is today, with its reason.
    NotStarted(String),
    /// Gives up, as the browser failing rather than the page wanting a
    /// person: the page fails with this reason.
    Fail(String),
    /// The page's site did not answer the browser at all (its navigation
    /// never came back): no other try now; the host waits a while, as a
    /// rate limit would have it, and the page is passed again after.
    Unreachable(String),
}

/// How long a site that did not answer the browser is left alone before
/// its pages are passed again.
pub const UNREACHABLE_WAIT_SECS: u64 = 600;

/// A page's tries in the browsers the desktop app found, in their order:
/// the first, then the other.
#[derive(Debug, Clone)]
pub struct Tries {
    browsers: Vec<String>,
    browser: usize,
    /// Tries ended so far, in each browser.
    ended: Vec<u32>,
    last: Option<Closed>,
}

impl Tries {
    /// For the browsers found, named (`Edge`, `Chrome`), first first. At
    /// least one is needed for a pass at all; any past the second are not
    /// tried.
    pub fn new(browsers: Vec<String>) -> Self {
        let ended = vec![0; browsers.len()];
        Self {
            browsers,
            browser: 0,
            ended,
            last: None,
        }
    }

    /// The browser the next try runs in, by its number.
    pub fn browser(&self) -> usize {
        self.browser
    }

    /// The try that is next, from 1.
    pub fn number(&self) -> u32 {
        self.ended.iter().sum::<u32>() + 1
    }

    /// The pass ended `how`: what to do next.
    pub fn ended(&mut self, how: Closed) -> Next {
        if how == Closed::Stopped {
            return Next::Stop;
        }
        if let Closed::NotStarted(why) = &how
            && self.number() == 1
        {
            return Next::NotStarted(why.clone());
        }
        if let Closed::SetUp { error, .. } = &how
            && error.contains("no answer to Page.navigate")
        {
            return Next::Unreachable("the site did not answer the browser".into());
        }
        if let Some(n) = self.ended.get_mut(self.browser) {
            *n += 1;
        }
        self.last = Some(how);
        if self.browser == 0 && self.ended.first().copied().unwrap_or(u32::MAX) <= AGAIN {
            return Next::Again { browser: 0 };
        }
        if self.browser == 0 && self.browsers.len() > 1 {
            self.browser = 1;
            return Next::Again { browser: 1 };
        }
        Next::Fail(self.reason())
    }

    /// Why the page failed, once every try is used up.
    fn reason(&self) -> String {
        let times = |n: u32| match n {
            1 => "once".to_string(),
            2 => "twice".to_string(),
            n => format!("{n} times"),
        };
        let tried: Vec<String> = self
            .browsers
            .iter()
            .zip(&self.ended)
            .filter(|(_, n)| **n > 0)
            .map(|(name, n)| format!("{} in {name}", times(*n)))
            .collect();
        let cause = self.last.as_ref().map(Closed::cause).unwrap_or_default();
        format!(
            "Haul's browser closed the page by itself, {}; the last time {cause}",
            tried.join(" and ")
        )
    }
}

#[cfg(test)]
mod unreachable_tests {
    use super::{Closed, Next, Process, Tries};

    /// A site that never answers the browser's navigation is not tried
    /// over and over: one try, and the host waits.
    #[test]
    fn a_site_that_does_not_answer_is_left_to_wait() {
        let mut tries = Tries::new(vec!["Edge".into(), "Chrome".into()]);
        let how = Closed::SetUp {
            error: "DevTools: no answer to Page.navigate".into(),
            process: Process::default(),
        };
        assert!(matches!(tries.ended(how), Next::Unreachable(_)));
    }
}

#[cfg(test)]
mod failure_tests {
    use super::BrowserFailure;

    #[test]
    fn a_browsers_failure_is_named_by_its_kind() {
        assert_eq!(
            BrowserFailure::of("the browser exited at start (exit code: 0)"),
            BrowserFailure::ExitedAtStart
        );
        assert_eq!(
            BrowserFailure::of("a browser (pid 1234) holds the profile, and Haul cannot end it"),
            BrowserFailure::ProfileHeld
        );
        assert_eq!(
            BrowserFailure::of("no Edge or Chrome found"),
            BrowserFailure::NotFound
        );
        assert_eq!(BrowserFailure::of("something else"), BrowserFailure::Other);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gone() -> Closed {
        Closed::NoDevTools(Process {
            exited: Some("exit code: 0".into()),
            answers: None,
        })
    }

    fn both() -> Tries {
        Tries::new(vec!["Edge".into(), "Chrome".into()])
    }

    #[test]
    fn a_pass_that_closes_is_tried_again_three_times_then_in_the_other_browser() {
        let mut t = both();
        for n in 1..=AGAIN {
            assert_eq!(t.ended(gone()), Next::Again { browser: 0 }, "try {n}");
        }
        assert_eq!(t.number(), AGAIN + 1);
        assert_eq!(t.ended(gone()), Next::Again { browser: 1 });
        assert_eq!(t.browser(), 1);
        let Next::Fail(why) = t.ended(gone()) else {
            panic!("fails after the second browser");
        };
        assert_eq!(
            why,
            "Haul's browser closed the page by itself, 4 times in Edge and once in Chrome; \
             the last time its DevTools stopped answering: the browser Haul started exited \
             (exit code: 0); nothing answers on its DevTools port"
        );
    }

    #[test]
    fn with_one_browser_it_fails_after_its_tries() {
        let mut t = Tries::new(vec!["Chrome".into()]);
        for _ in 0..AGAIN {
            assert_eq!(t.ended(gone()), Next::Again { browser: 0 });
        }
        let Next::Fail(why) = t.ended(gone()) else {
            panic!("fails once its tries are used up");
        };
        assert!(why.contains("4 times in Chrome;"), "{why}");
    }

    #[test]
    fn a_pass_haul_stopped_is_not_tried_again() {
        let mut t = both();
        assert_eq!(t.ended(Closed::Stopped), Next::Stop);
        assert_eq!(t.ended(gone()), Next::Again { browser: 0 });
        assert_eq!(t.ended(Closed::Stopped), Next::Stop);
    }

    #[test]
    fn a_first_try_that_never_started_is_told_as_before() {
        let mut t = both();
        let why = "the browser exited at start (exit code: 0)";
        assert_eq!(
            t.ended(Closed::NotStarted(why.into())),
            Next::NotStarted(why.into())
        );
    }

    #[test]
    fn a_first_try_whose_browser_went_during_set_up_is_tried_again() {
        let mut t = both();
        let set_up = Closed::SetUp {
            error: "DevTools: Connection reset without closing handshake".into(),
            process: Process::default(),
        };
        assert_eq!(set_up.kind(), "setup");
        assert_eq!(t.ended(set_up), Next::Again { browser: 0 });
    }

    #[test]
    fn a_later_try_that_never_started_counts_as_a_try() {
        let mut t = both();
        assert_eq!(t.ended(gone()), Next::Again { browser: 0 });
        let not_started = || Closed::NotStarted("the browser did not open DevTools in time".into());
        for _ in 1..AGAIN {
            assert_eq!(t.ended(not_started()), Next::Again { browser: 0 });
        }
        assert_eq!(t.ended(not_started()), Next::Again { browser: 1 });
        let Next::Fail(why) = t.ended(not_started()) else {
            panic!("fails after the second browser");
        };
        assert!(
            why.ends_with("the last time the browser did not open DevTools in time"),
            "{why}"
        );
    }

    #[test]
    fn each_cause_is_told_apart() {
        let page = Closed::PageGone(Process {
            exited: None,
            answers: Some("Edg/157.0".into()),
        });
        assert_eq!(
            page.cause(),
            "its page was closed: the browser Haul started still runs; Edg/157.0 answers on its DevTools port"
        );
        assert_eq!(page.kind(), "page");
        assert_eq!(Closed::Stopped.kind(), "stopped");
        assert_eq!(gone().kind(), "devtools");
    }
}
