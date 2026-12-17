//! Walking a page on a site Haul has no code for until it leads somewhere
//! Haul knows: a link shortener's captcha, countdowns and "Continue" pages,
//! a mirror index's button, a file page's download. The pass presses what a
//! person would, page after page and site after site, and this decides
//! which button, how often, and whether the page may leave its site.
//!
//! Nothing here knows a site. A button is one of the page's own steps by
//! its words; a page may change site only as a press's doing (soon after
//! one, or along the hops that follow it), so an ad that sends the whole
//! tab away by itself is refused; and a walk that does nothing for a while
//! has nothing left to do.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// A step the page offers, in the page's order.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// What tells it apart on its page: its place among the page's buttons
    /// and its words.
    pub key: String,
    /// Its words, for the log.
    pub text: String,
    /// Where it links, when that is another site.
    pub leads: Option<String>,
    /// A link to another place on its own page: pressed, it scrolls.
    pub scrolls: bool,
}

/// What a walk does next on the page it is on.
#[derive(Debug, PartialEq)]
pub enum Next<'a> {
    /// Press this step.
    Press(&'a Step),
    /// The page's captcha has had its time without an answer: load the page
    /// again, which gives it a new one.
    Reload,
    /// Nothing to do now: a captcha answers itself, a countdown runs, or
    /// the last press is still at work.
    Wait,
    /// The last press led nowhere: go back to this page, which offers a
    /// step not pressed yet.
    Back(String),
    /// Nothing happened for [`Walker::IDLE`]: the walk is over.
    Over,
}

/// A terminal observation without page addresses, labels or browser identifiers.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct WalkEnd {
    pub reason: &'static str,
    pub choices: usize,
    pub presses: u32,
    pub foreign: u32,
    pub credits: u32,
    /// A countdown off the walk's own site was hurried.
    pub hurried: bool,
}

/// A step about to be pressed.
#[derive(Debug)]
struct Proposal {
    step: Step,
    /// It is pressed off the walk's own site.
    foreign: bool,
    /// It is the page's only step.
    single: bool,
    /// The page offers others that were not pressed yet.
    others: bool,
}

/// One pass's walk.
#[derive(Debug)]
pub struct Walker {
    proposal: Option<Proposal>,
    dispatching: Option<Instant>,
    navigated: bool,
    attempted: Option<Instant>,
    /// Presses of each step, by page address and step key.
    pressed: HashMap<(String, String), u32>,
    /// Presses of each step's words, by page address without its fragment:
    /// a step the page put back in another place, or a link that only
    /// scrolled the page, keeps the presses its words already had (issue
    /// #95).
    pressed_words: HashMap<(String, String), u32>,
    presses: u32,
    /// The last press, or the walk's start: what a change of site soon
    /// after is the doing of.
    moved: Instant,
    /// The last thing that happened (a press, a hop, a new page, a captcha
    /// answered), for [`Walker::IDLE`].
    busy: Instant,
    started: Instant,
    last_press: Option<Instant>,
    // A single, different local step replacing the one just pressed.
    previous_label: Option<String>,
    replacement: Option<(String, Instant)>,
    /// The page the walk is on, since when, and since when its captcha
    /// waits.
    page: String,
    page_since: Instant,
    captcha_since: Option<Instant>,
    reloaded: HashMap<String, u32>,
    /// The sites the walk has been on, in the order it reached them: the
    /// first is where it set out. A walk presses on a site it landed on
    /// only [`Walker::MAX_FOREIGN_PRESSES`] times in all (issue #85), and
    /// the browser refuses a site past [`Walker::MAX_SITES`].
    sites: Vec<String>,
    current_site: String,
    foreign_presses: u32,
    /// The page, without its fragment, of the last press counted against
    /// [`Walker::MAX_FOREIGN_PRESSES`], and how many it took: when they took
    /// the walk on to another page they are given back, for
    /// [`Walker::MAX_FOREIGN_PAGES`] pages at most (issue #95).
    foreign_press_on: Option<(String, u32)>,
    foreign_pages: u32,
    /// The last press counts against [`Walker::MAX_FOREIGN_PRESSES`], until
    /// a tab it opened shows that an advert took it.
    counted: bool,
    taken: u32,
    /// The last page left with steps not pressed yet, to go back to.
    fork: Option<String>,
    backs: u32,
    home_told: bool,
    hurried: bool,
}

impl Walker {
    /// Presses of one step on one page, at most: a page whose scripts load
    /// late takes a few, and an ad's layer takes the first.
    pub const AT_MOST: u32 = 6;
    /// Presses in one walk, all steps together.
    pub const IN_ALL: u32 = 80;
    /// Between two presses: the page's next step (a countdown, a page
    /// loading) comes first.
    pub const EVERY: Duration = Duration::from_secs(3);
    /// On the page a press led to, the next press waits only this long:
    /// the press did its work, and three seconds a page add up over a walk
    /// of ten pages.
    pub const SETTLE: Duration = Duration::from_secs(1);
    /// A page that changes site this long after a press, or after the hop
    /// before it, goes where the press sent it.
    pub const AFTER_PRESS: Duration = Duration::from_secs(15);
    /// A captcha that answers itself has by now, or will not: its page is
    /// loaded again, [`Walker::RELOADS`] times at most.
    pub const CAPTCHA_FOR: Duration = Duration::from_secs(20);
    pub const RELOADS: u32 = 2;
    /// A walk with nothing pressed, no new page and no captcha at work for
    /// this long is over.
    pub const IDLE: Duration = Duration::from_secs(45);
    /// A walk ends this long after it started, whatever it is doing: a page
    /// that keeps it busy for ever (a dialog that comes back, hops that
    /// never end) holds up the pages passed after it.
    pub const LONGEST: Duration = Duration::from_secs(300);
    /// Presses on sites other than the one the walk set out from (a site
    /// Haul knows, where the walk ends, does not count): a shortener's
    /// hops between its own pages are same-site, and the press that lands
    /// somewhere new is spent there. Without a bound, a press that sent
    /// the page to an advertiser's article walks that article for as long
    /// as it has buttons (issue #85). A link that only scrolls its page
    /// ([`Step::scrolls`]) leads nowhere and is not counted.
    pub const MAX_FOREIGN_PRESSES: u32 = 3;
    /// Pages off the walk's own site whose presses took it on to another
    /// page, and so do not count against [`Walker::MAX_FOREIGN_PRESSES`]: a
    /// shortener's chain of blog pages, each with its own countdown and up
    /// to three steps (issue #95). Past this, presses count for good.
    pub const MAX_FOREIGN_PAGES: u32 = 4;
    /// Presses given back because an advert's tab took them: a button whose
    /// first clicks only open adverts works on a later one.
    pub const MAX_TAKEN: u32 = 8;
    /// Times a walk goes back from where a press led nowhere to the page
    /// before, for a step not pressed there yet: a fake button above the
    /// real one.
    pub const MAX_BACKS: u32 = 2;
    /// Off its own site, with a page to go back to, a walk idles this long:
    /// a countdown there has ended by then.
    pub const LOST: Duration = Duration::from_secs(25);
    /// Distinct sites a walk may be on, its own included: past this the
    /// browser refuses the navigation, as it refuses an unsolicited one.
    pub const MAX_SITES: usize = 4;

    pub fn new(now: Instant) -> Self {
        Self {
            proposal: None,
            dispatching: None,
            navigated: false,
            attempted: None,
            pressed: HashMap::new(),
            pressed_words: HashMap::new(),
            presses: 0,
            moved: now,
            busy: now,
            started: now,
            last_press: None,
            previous_label: None,
            replacement: None,
            page: String::new(),
            page_since: now,
            captcha_since: None,
            reloaded: HashMap::new(),
            sites: Vec::new(),
            current_site: String::new(),
            foreign_presses: 0,
            foreign_press_on: None,
            foreign_pages: 0,
            counted: false,
            taken: 0,
            fork: None,
            backs: 0,
            home_told: false,
            hurried: false,
        }
    }

    /// The site the walk set out from, told once, when its first page is
    /// there: the countdowns of the pages after it may be hurried anywhere
    /// but on that site.
    pub fn hurry_past(&mut self) -> Option<String> {
        if self.home_told {
            return None;
        }
        let home = self.sites.first().cloned();
        self.home_told = home.is_some();
        home
    }

    /// The page the walk is on had a countdown hurried.
    pub fn countdown_hurried(&mut self) {
        self.hurried = true;
    }

    /// The browser asks for the walk's first page at `now`: the hops on the
    /// way there, and the walk's idle time, count from here, however long
    /// the browser took to start asking (a busy machine takes seconds).
    pub fn set_out(&mut self, now: Instant) {
        self.moved = now;
        self.busy = now;
        self.page_since = now;
    }

    /// A click opened a tab at `now`. Right after a press that counts, an
    /// advert took it: the press is given back.
    pub fn tab_opened(&mut self, now: Instant) {
        let just = self
            .last_press
            .is_some_and(|at| now.duration_since(at) <= Self::EVERY);
        if !just || !self.counted || self.taken >= Self::MAX_TAKEN {
            return;
        }
        self.counted = false;
        self.taken += 1;
        self.foreign_presses = self.foreign_presses.saturating_sub(1);
        if let Some((_, took)) = &mut self.foreign_press_on {
            *took = took.saturating_sub(1);
        }
    }

    /// Whether the walk has been on `site`.
    pub fn been_on(&self, site: &str) -> bool {
        self.sites.iter().any(|s| s == site)
    }

    /// The walk is over, or goes back to a page with a step left to press.
    fn give_up<'a>(&mut self, now: Instant) -> Next<'a> {
        let here = without_fragment(&self.page);
        match self.fork.take().filter(|page| page != here) {
            Some(page) if self.backs < Self::MAX_BACKS => {
                self.backs += 1;
                self.foreign_presses = 0;
                self.foreign_press_on = None;
                self.counted = false;
                self.moved = now;
                self.busy = now;
                Next::Back(page)
            }
            _ => Next::Over,
        }
    }

    /// Whether the page may go to another site at `now`: on the way to its
    /// first page, soon after a press, or along the hops after one. Counts
    /// the hop when it may.
    pub fn may_leave(&mut self, now: Instant) -> bool {
        let in_flight = self
            .dispatching
            .is_some_and(|at| now.duration_since(at) <= Self::AFTER_PRESS);
        self.navigated |= in_flight;
        let may = in_flight || now.duration_since(self.moved) <= Self::AFTER_PRESS;
        if may {
            self.moved = now;
            self.busy = now;
        }
        may
    }

    /// The walk's next move on the page at `address`, which offers `steps`
    /// and whose captcha still `waits` for its answer.
    pub fn propose<'a>(
        &mut self,
        address: &str,
        steps: &'a [Step],
        waits: bool,
        now: Instant,
    ) -> Next<'a> {
        self.proposal = None;
        self.dispatching = None;
        self.navigated = false;
        if now.duration_since(self.started) >= Self::LONGEST {
            return Next::Over;
        }
        // The site this page is on, counted once: where the walk set out
        // from is first, and a site Haul knows ends the walk elsewhere
        // ([`crate::hosts::walk_ends_at`]) without spending the budget.
        let site = crate::hosts::site_of(address);
        if !site.is_empty() {
            self.current_site = site.clone();
            if !self.sites.iter().any(|s| s == &site) {
                self.sites.push(site.clone());
            }
        }
        let foreign = !site.is_empty()
            && self.sites.first().is_some_and(|home| home != &site)
            && !crate::hosts::walk_ends_at(address);
        // Preserve the full URL, but a scroll alone cannot restart a wait or retry clock.
        let changed = without_fragment(address) != without_fragment(&self.page);
        if address != self.page {
            self.page = address.to_string();
        }
        if changed {
            // The presses off the walk's site took it on to another page (a
            // fragment only scrolls): all that page took are given back.
            if let Some((_, took)) = self
                .foreign_press_on
                .take_if(|(on, _)| without_fragment(address) != on.as_str())
                && self.foreign_pages < Self::MAX_FOREIGN_PAGES
            {
                self.foreign_pages += 1;
                self.foreign_presses = self.foreign_presses.saturating_sub(took);
            }
            self.attempted = None;
            self.previous_label = None;
            self.replacement = None;
            self.page_since = now;
            self.captcha_since = None;
            self.busy = now;
        }
        if waits {
            self.replacement = None;
            let since = *self.captcha_since.get_or_insert(now);
            if now.duration_since(since) >= Self::CAPTCHA_FOR {
                let tries = self
                    .reloaded
                    .entry(without_fragment(&self.page).to_owned())
                    .or_default();
                if *tries >= Self::RELOADS {
                    // The last full challenge interval has elapsed too.
                    // An additional idle timeout would hold the slot with
                    // no more attempts left before asking for a person.
                    return Next::Over;
                }
                *tries += 1;
                self.captcha_since = None;
                self.busy = now;
                // The page loads again by the walk's doing.
                self.moved = now;
                return Next::Reload;
            }
            // A captcha at work is not idling, until its time is up.
            self.busy = now;
            return Next::Wait;
        }
        if self.captcha_since.take().is_some() {
            self.busy = now;
        }
        // A step can replace itself without navigating. Require a single
        // new local choice across two observations. Keep the retry interval
        // for an unchanged button, competing choices or an external link.
        let advanced = match (steps, self.previous_label.as_deref()) {
            ([one], Some(old)) if one.leads.is_none() && one.text != old => {
                match &self.replacement {
                    Some((key, since)) if key == &one.key => {
                        now.duration_since(*since) >= Duration::from_millis(180)
                    }
                    _ => {
                        self.replacement = Some((one.key.clone(), now));
                        false
                    }
                }
            }
            _ => {
                self.replacement = None;
                false
            }
        };
        // The last press is still at work on the page it was made on; on
        // the page it led to, a moment for the page to show its steps.
        if self.last_press.is_some_and(|at| {
            let moved_on =
                self.page_since > at && now.duration_since(self.page_since) >= Self::SETTLE;
            now.duration_since(at) < Self::EVERY && !moved_on && !advanced
        }) {
            return Next::Wait;
        }
        // The step pressed least, the page's first among equals: one that
        // changed nothing (a link that only scrolls) gives way to the next
        // before it is pressed again. Among equals, one whose words were
        // not pressed on this page yet goes first: a step put back in
        // another place counts as new by its key (issue #95).
        let presses = |s: &Step| {
            self.pressed
                .get(&(self.page.clone(), s.key.clone()))
                .copied()
                .unwrap_or(0)
        };
        let worded = |s: &Step| {
            self.pressed_words
                .get(&(without_fragment(&self.page).to_string(), s.text.clone()))
                .copied()
                .unwrap_or(0)
        };
        // Away from home, a few presses are the hops onward; past them the
        // walk is pressing on someone else's page (issue #85): over, with
        // where it ended told by [`Walker::left_site`].
        // A countdown can leave the article empty, then reveal a final
        // new action. Give that action one press, never another attempt on
        // the same words, even if the page changed their index (#95).
        let last = foreign && self.foreign_presses >= Self::MAX_FOREIGN_PRESSES;
        let final_step = |s: &Step| {
            worded(s) == 0
                && matches!(
                    s.text.to_ascii_lowercase().as_str(),
                    "get link" | "get your link" | "continue next"
                )
        };
        if last {
            if self.foreign_presses == Self::MAX_FOREIGN_PRESSES
                && steps.is_empty()
                && now.duration_since(self.busy) < Self::AFTER_PRESS
            {
                return Next::Wait;
            }
            if self.foreign_presses > Self::MAX_FOREIGN_PRESSES || !steps.iter().any(final_step) {
                return self.give_up(now);
            }
        }
        let Some(step) = steps
            .iter()
            .filter(|s| !last || final_step(s))
            .filter(|s| presses(s) < Self::AT_MOST)
            .min_by_key(|s| (presses(s), worded(s)))
            .filter(|_| self.presses < Self::IN_ALL)
        else {
            let lost = foreign && self.fork.is_some() && self.backs < Self::MAX_BACKS;
            let idle = if lost { Self::LOST } else { Self::IDLE };
            if now.duration_since(self.busy) < idle {
                return Next::Wait;
            }
            return self.give_up(now);
        };
        if let Some(at) = self.attempted {
            if now.duration_since(self.busy) >= Self::IDLE {
                return Next::Over;
            }
            if now.duration_since(at) < Self::EVERY {
                return Next::Wait;
            }
        }
        let others = steps
            .iter()
            .any(|s| s.key != step.key && !s.scrolls && presses(s) == 0);
        self.attempted = Some(now);
        self.proposal = Some(Proposal {
            step: step.clone(),
            foreign,
            single: steps.len() == 1,
            others,
        });
        Next::Press(step)
    }

    /// A redirect can reach Fetch before the input acknowledgement.
    pub fn begin_dispatch(&mut self, step: &Step, now: Instant) -> bool {
        if self.dispatching.is_some() || self.proposal.as_ref().is_none_or(|p| &p.step != step) {
            return false;
        }
        self.dispatching = Some(now);
        true
    }

    /// Charge a proposal once after dispatch. Abandoned proposals only pace retries.
    pub fn finish_dispatch(&mut self, step: &Step, acknowledged: bool) -> bool {
        if self.proposal.as_ref().is_none_or(|p| &p.step != step) {
            return false;
        }
        let Some(now) = self.dispatching.take() else {
            return false;
        };
        if !acknowledged && !self.navigated {
            self.proposal = None;
            return false;
        }
        let Some(Proposal {
            foreign,
            single,
            others,
            ..
        }) = self.proposal.take()
        else {
            return false;
        };
        self.attempted = None;
        let page = without_fragment(&self.page);
        if others {
            self.fork = Some(page.to_string());
        } else if self.fork.as_deref() == Some(page) {
            self.fork = None;
        }
        self.counted = foreign && !step.scrolls;
        if self.counted {
            self.foreign_presses += 1;
            match &mut self.foreign_press_on {
                Some((on, took)) if on == page => *took += 1,
                on => *on = Some((page.to_string(), 1)),
            }
        }
        *self
            .pressed
            .entry((self.page.clone(), step.key.clone()))
            .or_default() += 1;
        *self
            .pressed_words
            .entry((without_fragment(&self.page).to_string(), step.text.clone()))
            .or_default() += 1;
        self.presses += 1;
        self.last_press = Some(now);
        self.previous_label = (single && step.leads.is_none()).then(|| step.text.clone());
        self.replacement = None;
        self.moved = self.moved.max(now);
        self.busy = self.busy.max(now);
        true
    }
    #[cfg(test)]
    fn next<'a>(
        &mut self,
        address: &str,
        steps: &'a [Step],
        waits: bool,
        now: Instant,
    ) -> Next<'a> {
        let next = self.propose(address, steps, waits, now);
        if let Next::Press(step) = next {
            assert!(self.begin_dispatch(step, now));
            assert!(self.finish_dispatch(step, true));
        }
        next
    }
    /// Redacted accounting for a terminal walk observation.
    pub fn end(&self, now: Instant, waits: bool, choices: usize) -> WalkEnd {
        let reason = if now.duration_since(self.started) >= Self::LONGEST {
            "deadline"
        } else if waits {
            "check_wait"
        } else if self.foreign_presses >= Self::MAX_FOREIGN_PRESSES
            && self.left_site().is_some()
            && !crate::hosts::walk_ends_at(&self.page)
        {
            "foreign_press_limit"
        } else if self.presses >= Self::IN_ALL {
            "total_press_limit"
        } else if self.attempted.is_some() {
            "undelivered"
        } else if choices > 0 {
            "step_press_limit"
        } else {
            "no_step"
        };
        WalkEnd {
            reason,
            choices,
            presses: self.presses,
            foreign: self.foreign_presses,
            credits: self.foreign_pages,
            hurried: self.hurried,
        }
    }

    /// Presses so far, all steps together.
    pub fn presses(&self) -> u32 {
        self.presses
    }

    /// The site the walk ended on when it is not the one it set out from:
    /// a detour onto an advertiser's page, told apart from an honest dead
    /// end on its own site (issue #85).
    pub fn left_site(&self) -> Option<&str> {
        self.sites
            .first()
            .filter(|home| !self.current_site.is_empty() && home.as_str() != self.current_site)
            .map(|_| self.current_site.as_str())
    }

    /// Whether the walk has been on `site` already, and how many it has
    /// been on: what the browser asks before letting a navigation take it
    /// to a site past [`Walker::MAX_SITES`].
    pub fn may_visit(&self, site: &str) -> bool {
        self.sites.iter().any(|s| s == site) || self.sites.len() < Self::MAX_SITES
    }
}

/// `address` without its `#fragment`: a link that only scrolls the page
/// leaves it on the same page.
fn without_fragment(address: &str) -> &str {
    address.split_once('#').map_or(address, |(page, _)| page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(keys: &[&str]) -> Vec<Step> {
        keys.iter()
            .map(|k| Step {
                key: (*k).into(),
                text: (*k).into(),
                leads: None,
                scrolls: false,
            })
            .collect()
    }

    const PAGE: &str = "https://short.example/abc123";

    /// A press takes the page to the next site, whose hops follow at once;
    /// a tab sent away long after any press is an ad's doing.
    #[test]
    fn a_page_leaves_its_site_only_as_a_presss_doing() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        assert!(w.may_leave(t + Duration::from_secs(1)), "the first page");
        let page = steps(&["0 Continue"]);
        let late = t + Duration::from_secs(60);
        assert!(!w.may_leave(late), "an ad, a minute after anything");
        assert_eq!(w.next(PAGE, &page, false, late), Next::Press(&page[0]));
        assert!(w.may_leave(late + Duration::from_secs(4)));
        assert!(w.may_leave(late + Duration::from_secs(12)), "the hop after");
        assert!(!w.may_leave(late + Duration::from_secs(40)));
    }

    /// Away from the site it set out from, a walk presses only a few times
    /// (the hops onward), then it is over: an advertiser's article with
    /// buttons is not walked for as long as it has them (issue #85). On
    /// its own site presses are unbounded by this.
    #[test]
    fn a_walk_presses_only_a_few_times_off_its_own_site() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut w = Walker::new(t);
        let home = steps(&["0 Continue"]);
        let away = steps(&["0 Read more", "1 Subscribe"]);
        assert_eq!(w.next(PAGE, &home, false, t), Next::Press(&home[0]));
        assert_eq!(w.left_site(), None, "still home");
        let other = "https://articles.example/story";
        for i in 0..Walker::MAX_FOREIGN_PRESSES {
            let now = at(10 + u64::from(i) * 10);
            assert!(
                matches!(w.next(other, &away, false, now), Next::Press(_)),
                "foreign press {}",
                i + 1
            );
        }
        assert_eq!(
            w.next(other, &away, false, at(100)),
            Next::Over,
            "past the budget the walk is over"
        );
        assert_eq!(w.left_site(), Some("articles.example"), "where it ended");
        assert_eq!(
            w.end(at(100), false, away.len()).reason,
            "foreign_press_limit"
        );
        // Back home, presses are the walk's own again.
        assert!(matches!(
            w.next(PAGE, &home, false, at(200)),
            Next::Press(_)
        ));
    }

    #[test]
    fn a_delayed_final_action_gets_one_press_after_three_article_steps() {
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        let mut w = Walker::new(t);
        let article = "https://articles.example/story";
        let home = steps(&["Continue"]);
        let verify = steps(&["Verify"]);
        let next = steps(&["CONTINUE NEXT"]);
        assert_eq!(w.next(PAGE, &home, false, t), Next::Press(&home[0]));
        for s in [5, 10] {
            assert_eq!(
                w.next(article, &verify, false, at(s)),
                Next::Press(&verify[0])
            );
        }
        assert_eq!(w.next(article, &home, false, at(15)), Next::Press(&home[0]));
        assert_eq!(w.next(article, &[], false, at(19)), Next::Wait);
        assert_eq!(w.next(article, &next, false, at(22)), Next::Press(&next[0]));
        assert_eq!(w.next(article, &next, false, at(26)), Next::Over);
    }

    /// A press off the walk's site that takes it on to another page of
    /// that site does not count against the budget, a few pages at most: a
    /// shortener's chain of blog pages is walked to its end, and presses
    /// that only scroll a page still end the walk (issue #95).
    #[test]
    fn a_press_that_moves_on_to_another_page_is_given_back() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut w = Walker::new(t);
        let home = steps(&["0 Continue"]);
        let away = steps(&["0 Get Link"]);
        assert_eq!(w.next(PAGE, &home, false, t), Next::Press(&home[0]));
        let mut s = 10;
        for page in 1..=Walker::MAX_FOREIGN_PAGES + Walker::MAX_FOREIGN_PRESSES {
            let article = format!("https://articles.example/story{page}");
            assert!(
                matches!(w.next(&article, &away, false, at(s)), Next::Press(_)),
                "article {page}"
            );
            s += 10;
        }
        let last = "https://articles.example/last";
        assert_eq!(
            w.next(last, &away, false, at(s)),
            Next::Over,
            "past the pages given back, the budget ends the walk"
        );
        // All the presses a page took are given back once it leads on: these
        // pages want three each, the second one a press on its scrolled
        // address.
        let mut w = Walker::new(t);
        assert_eq!(w.next(PAGE, &home, false, t), Next::Press(&home[0]));
        let mut s = 10;
        for page in 1..=Walker::MAX_FOREIGN_PAGES + 1 {
            let article = format!("https://articles.example/story{page}");
            let scrolled = format!("{article}#next");
            for (address, words) in [
                (&article, "0 Verify"),
                (&article, "0 Continue"),
                (&scrolled, "0 Continue next"),
            ] {
                assert!(
                    matches!(
                        w.next(address, &steps(&[words]), false, at(s)),
                        Next::Press(_)
                    ),
                    "{words} on article {page}"
                );
                s += 10;
            }
        }
        assert_eq!(w.next(last, &away, false, at(s)), Next::Over);
        // Presses that only scroll the page are not given back.
        let mut w = Walker::new(t);
        assert_eq!(w.next(PAGE, &home, false, t), Next::Press(&home[0]));
        let story = "https://articles.example/story";
        assert!(matches!(
            w.next(story, &away, false, at(10)),
            Next::Press(_)
        ));
        let scrolled = format!("{story}#more");
        assert!(matches!(
            w.next(&scrolled, &away, false, at(20)),
            Next::Press(_)
        ));
        assert!(matches!(
            w.next(story, &away, false, at(30)),
            Next::Press(_)
        ));
        assert_eq!(w.next(story, &away, false, at(40)), Next::Over);
    }

    /// A press whose click opened a tab went to an advert, and is given back,
    /// so a button that works on its third click gets it; adverts without
    /// end still end the walk.
    #[test]
    fn a_press_an_adverts_tab_took_is_given_back() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut w = Walker::new(t);
        let home = steps(&["0 Continue"]);
        assert_eq!(w.next(PAGE, &home, false, t), Next::Press(&home[0]));
        let mut pressed = 0;
        for i in 0..40 {
            // A page with ever new steps, every one of them an advert's.
            let away = steps(&[&format!("{i} Get Link")]);
            let now = at(10 + i * 5);
            if w.next("https://articles.example/story", &away, false, now) == Next::Over {
                break;
            }
            pressed += 1;
            w.tab_opened(now + Duration::from_secs(1));
            // Only once for a press, and not for a tab long after one.
            w.tab_opened(now + Duration::from_secs(1));
            w.tab_opened(now + Duration::from_secs(4));
        }
        assert_eq!(pressed, Walker::MAX_TAKEN + Walker::MAX_FOREIGN_PRESSES);
    }

    /// Where a press led nowhere, the walk goes back to the page before for
    /// the step it has not pressed, and is over when there is none.
    #[test]
    fn a_walk_goes_back_from_a_dead_end_for_a_step_not_pressed() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut w = Walker::new(t);
        let two = steps(&["0 Get Link", "1 Get Link"]);
        assert_eq!(w.next(PAGE, &two, false, t), Next::Press(&two[0]));
        let advert = "https://ads.example/landing";
        assert_eq!(w.next(advert, &[], false, at(5)), Next::Wait);
        assert_eq!(w.next(advert, &[], false, at(29)), Next::Wait);
        assert_eq!(
            w.next(advert, &[], false, at(30)),
            Next::Back(PAGE.to_string())
        );
        assert!(w.may_leave(at(31)), "the way back");
        assert_eq!(w.next(PAGE, &two, false, at(32)), Next::Press(&two[1]));
        // Both were pressed: nothing to go back for.
        assert_eq!(w.next(advert, &[], false, at(40)), Next::Wait);
        assert_eq!(w.next(advert, &[], false, at(84)), Next::Wait);
        assert_eq!(w.next(advert, &[], false, at(85)), Next::Over);
    }

    /// A link to a place on its own page is pressed while a countdown runs,
    /// and leaves the presses for the steps that lead on (issue #95).
    #[test]
    fn a_link_that_only_scrolls_spends_no_press_off_the_walks_site() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut w = Walker::new(t);
        let home = steps(&["0 Continue"]);
        assert_eq!(w.next(PAGE, &home, false, t), Next::Press(&home[0]));
        let story = "https://articles.example/story#next";
        let mut down = steps(&["0 Continue..."]);
        down[0].scrolls = true;
        for i in 0..Walker::AT_MOST {
            assert_eq!(
                w.next(story, &down, false, at(10 + u64::from(i) * 5)),
                Next::Press(&down[0])
            );
        }
        assert_eq!(w.next(story, &down, false, at(50)), Next::Wait);
        let link = steps(&["1 Continue to your link"]);
        assert_eq!(w.next(story, &link, false, at(55)), Next::Press(&link[0]));
    }

    /// Sites past the budget are refused before they are visited; a site
    /// already visited, or a known host's, is not (issue #85).
    #[test]
    fn a_walk_may_be_on_only_so_many_sites() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let page = steps(&["0 Continue"]);
        for (i, url) in [
            "https://one.example/a",
            "https://two.example/b",
            "https://three.example/c",
            "https://four.example/d",
        ]
        .iter()
        .enumerate()
        {
            w.next(url, &page, false, t + Duration::from_secs(i as u64 * 10));
        }
        assert!(w.may_visit("one.example"), "visited");
        assert!(w.may_visit("four.example"), "the last allowed");
        assert!(!w.may_visit("five.example"), "past the budget");
    }

    /// A busy machine's browser asks for the first page long after the
    /// walk began: that page, and the hops on its way, are still the walk's
    /// own (seen on CI, the first page asked for 22 s in and refused).
    #[test]
    fn a_first_page_asked_for_late_is_still_the_walks_own() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let late = t + Duration::from_secs(22);
        w.set_out(late);
        assert!(w.may_leave(late), "the first page");
        assert!(w.may_leave(late + Duration::from_secs(2)), "its redirect");
        assert!(!w.may_leave(late + Duration::from_secs(60)));
    }

    /// Nothing is pressed while the page's captcha waits for its answer; one
    /// that never comes has its page loaded again, twice, and then the walk
    /// ends.
    #[test]
    fn a_captcha_is_waited_for_then_its_page_loaded_again() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let page = steps(&["0 Continue"]);
        let wait = Walker::CAPTCHA_FOR.as_secs();
        let at = |s| t + Duration::from_secs(s);
        assert_eq!(w.next(PAGE, &page, true, t), Next::Wait);
        assert_eq!(w.next(PAGE, &page, true, at(wait - 1)), Next::Wait);
        assert_eq!(w.next(PAGE, &page, true, at(wait)), Next::Reload);
        assert_eq!(w.next(PAGE, &page, true, at(wait + 1)), Next::Wait);
        assert_eq!(w.next(PAGE, &page, true, at(2 * wait + 1)), Next::Reload);
        assert_eq!(w.next(PAGE, &page, true, at(2 * wait + 2)), Next::Wait);
        // Keep the entire last interval, then hand the page over immediately.
        assert_eq!(w.next(PAGE, &page, true, at(3 * wait + 1)), Next::Wait);
        assert_eq!(
            w.next(&format!("{PAGE}#last"), &page, true, at(3 * wait + 2)),
            Next::Over
        );
        // Answered in time, the step is pressed.
        let mut w = Walker::new(t);
        assert_eq!(w.next(PAGE, &page, true, t), Next::Wait);
        assert_eq!(w.next(PAGE, &page, false, at(3)), Next::Press(&page[0]));
    }

    /// A step is pressed a few seconds apart, six times at most on one
    /// page, and anew on the next page; with nothing left the walk ends
    /// after a while.
    #[test]
    fn a_step_is_pressed_a_few_times_and_an_idle_walk_ends() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let page = steps(&["0 Continue"]);
        assert!(matches!(w.next(PAGE, &page, false, t), Next::Press(_)));
        assert_eq!(
            w.next(PAGE, &page, false, t + Duration::from_secs(1)),
            Next::Wait
        );
        for n in 1..Walker::AT_MOST {
            assert!(matches!(
                w.next(PAGE, &page, false, t + Walker::EVERY * n),
                Next::Press(_)
            ));
        }
        let spent = t + Walker::EVERY * Walker::AT_MOST;
        assert_eq!(w.next(PAGE, &page, false, spent), Next::Wait);
        assert_eq!(w.next(PAGE, &page, false, spent + Walker::IDLE), Next::Over);
        let other = "https://short.example/next";
        assert!(matches!(
            w.next(other, &page, false, spent + Walker::IDLE),
            Next::Press(_)
        ));
        assert_eq!(w.presses(), Walker::AT_MOST + 1);
    }

    #[test]
    fn only_a_stable_replacement_shortens_the_retry_interval() {
        let start = Instant::now();
        let mut w = Walker::new(start);
        let mut first = steps(&["Continue"]);
        let next = steps(&["Next"]);
        let tick = |n| start + Duration::from_millis(n);
        assert!(matches!(w.next(PAGE, &first, false, start), Next::Press(_)));
        first[0].key = "different index".into();
        assert_eq!(w.next(PAGE, &first, false, tick(200)), Next::Wait);
        assert_eq!(w.next(PAGE, &first, false, tick(400)), Next::Wait);
        assert_eq!(w.next(PAGE, &next, false, tick(600)), Next::Wait);
        assert_eq!(w.next(PAGE, &next, true, tick(800)), Next::Wait);
        assert_eq!(w.next(PAGE, &next, false, tick(1000)), Next::Wait);
        assert_eq!(
            w.next(PAGE, &next, false, tick(1200)),
            Next::Press(&next[0])
        );
        let many = steps(&["Continue", "Next"]);
        let mut external = steps(&["Download"]);
        external[0].leads = Some("https://ads.example/".into());
        for (i, choices) in [&many, &many, &external, &external].into_iter().enumerate() {
            assert_eq!(
                w.next(PAGE, choices, false, tick(1400 + 200 * i as u64)),
                Next::Wait
            );
        }
    }

    /// A step that changed nothing gives way to the next one before it is
    /// pressed again.
    #[test]
    fn the_step_pressed_least_goes_first() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let page = steps(&["0 Continue", "1 Get Link"]);
        let at = |n: u32| t + Walker::EVERY * n;
        assert_eq!(w.next(PAGE, &page, false, at(1)), Next::Press(&page[0]));
        assert_eq!(w.next(PAGE, &page, false, at(2)), Next::Press(&page[1]));
        assert_eq!(w.next(PAGE, &page, false, at(3)), Next::Press(&page[0]));
    }

    /// A step the page put back in another place after a countdown has a
    /// new key, but its words were pressed already: the step not pressed
    /// yet goes first, though it is further down the page (issue #95).
    #[test]
    fn a_step_put_back_elsewhere_gives_way_to_one_not_pressed() {
        let t = Instant::now();
        let at = |n: u32| t + Walker::EVERY * n;
        let step = |key: &str, text: &str| Step {
            key: key.into(),
            text: text.into(),
            leads: None,
            scrolls: false,
        };
        let mut w = Walker::new(t);
        let before = [step("4 Continue...", "Continue...")];
        assert_eq!(w.next(PAGE, &before, false, at(1)), Next::Press(&before[0]));
        assert_eq!(w.next(PAGE, &before, false, at(2)), Next::Press(&before[0]));
        let after = [
            step("9 Continue...", "Continue..."),
            step("12 Get Link", "Get Link"),
        ];
        let scrolled = format!("{PAGE}#getmylink");
        assert_eq!(
            w.next(&scrolled, &after, false, at(4)),
            Next::Press(&after[1])
        );
    }

    /// On the page a press led to, the next step is pressed after a moment,
    /// not after the wait between two presses on one page.
    #[test]
    fn a_new_page_is_pressed_after_a_moment() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let page = steps(&["0 Continue"]);
        let next = "https://short.example/next";
        assert!(matches!(w.next(PAGE, &page, false, t), Next::Press(_)));
        let arrived = t + Duration::from_millis(500);
        assert_eq!(w.next(next, &page, false, arrived), Next::Wait);
        assert!(matches!(
            w.next(next, &page, false, arrived + Walker::SETTLE),
            Next::Press(_)
        ));
        // On that page again, the full wait.
        assert_eq!(
            w.next(next, &page, false, arrived + Walker::SETTLE * 2),
            Next::Wait
        );
    }

    #[test]
    fn scrolling_does_not_restart_idle_or_challenge_clocks() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let scroll = format!("{PAGE}#section");
        assert_eq!(w.propose(PAGE, &[], false, t), Next::Wait);
        assert_eq!(w.propose(&scroll, &[], false, t + Walker::IDLE), Next::Over);
        assert_eq!(w.page, scroll);
        let mut w = Walker::new(t);
        assert_eq!(w.propose(PAGE, &[], true, t), Next::Wait);
        assert_eq!(
            w.propose(&scroll, &[], true, t + Walker::CAPTCHA_FOR),
            Next::Reload
        );
    }

    #[test]
    fn mismatched_target_cannot_take_a_pending_dispatch() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let page = steps(&["Continue"]);
        let mut changed = page[0].clone();
        changed.leads = Some("https://other.example/".into());
        assert!(matches!(w.propose(PAGE, &page, false, t), Next::Press(_)));
        assert!(!w.begin_dispatch(&changed, t));
        assert!(w.begin_dispatch(&page[0], t));
        assert!(!w.finish_dispatch(&changed, true));
        assert!(w.finish_dispatch(&page[0], true));
        assert_eq!(w.presses(), 1);
    }

    #[test]
    fn dispatch_and_navigation_are_reconciled_once() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let page = steps(&["0 Continue"]);
        let late = t + Duration::from_secs(30);
        assert!(matches!(
            w.propose(PAGE, &page, false, late),
            Next::Press(_)
        ));
        assert!(w.begin_dispatch(&page[0], late));
        assert!(!w.finish_dispatch(&page[0], false));
        assert!(!w.may_leave(late));
        let now = late + Walker::EVERY;
        assert!(matches!(w.propose(PAGE, &page, false, now), Next::Press(_)));
        assert!(w.begin_dispatch(&page[0], now));
        assert!(w.may_leave(now));
        assert!(w.finish_dispatch(&page[0], false));
        assert!(!w.finish_dispatch(&page[0], true));
        assert_eq!(w.presses(), 1);
    }

    #[test]
    fn a_press_a_dialog_took_is_not_counted() {
        let t = Instant::now();
        let mut w = Walker::new(t);
        let page = steps(&["0 Get Link"]);
        for n in 0..15 {
            let now = t + Walker::EVERY * n;
            let Next::Press(_) = w.propose(PAGE, &page, false, now) else {
                panic!("pressed each time");
            };
            if n == 10 {
                assert!(!w.may_leave(now));
            }
        }
        assert_eq!(w.presses(), 0);
        assert_eq!(w.propose(PAGE, &page, false, t + Walker::IDLE), Next::Over);
        assert_eq!(w.next(PAGE, &page, false, t + Walker::LONGEST), Next::Over);
    }

    #[test]
    fn left_site_tracks_current_site_and_dialog_refunds_foreign_budget() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut w = Walker::new(t);
        let home_steps = steps(&["0 Continue"]);
        let away_steps = steps(&["0 Next"]);

        // Blank page before landing must not become home.
        let _ = w.next("about:blank", &[], false, t);
        assert_eq!(w.left_site(), None);

        assert!(matches!(
            w.next(PAGE, &home_steps, false, at(5)),
            Next::Press(_)
        ));
        assert_eq!(w.left_site(), None);

        let other = "https://articles.example/story";
        // A dismissed dialog on a foreign site must refund the foreign budget.
        let Next::Press(_) = w.propose(other, &away_steps, false, at(10)) else {
            panic!("first foreign press");
        };

        assert_eq!(w.left_site(), Some("articles.example"));
        for i in 0..Walker::MAX_FOREIGN_PRESSES {
            assert!(
                matches!(
                    w.next(other, &away_steps, false, at(20 + u64::from(i) * 10)),
                    Next::Press(_)
                ),
                "full foreign budget remains after dialog refund ({i})"
            );
        }

        // Returning home clears left_site.
        assert!(matches!(
            w.next(PAGE, &home_steps, false, at(80)),
            Next::Press(_)
        ));
        assert_eq!(w.left_site(), None);
    }
}
