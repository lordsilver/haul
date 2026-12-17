//! Hosts' pages, as the desktop app's browser passes them: which pages it
//! passes, and what became of one, whether it handed back a link or a
//! folder's files, listed links, said its file is gone, or wants a person.

use std::sync::{Arc, Mutex, MutexGuard};
use std::{
    collections::BTreeMap,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use super::{AUTO_RETRIES, Engine, State};
use crate::{
    hosts::{self, Entry},
    item::{Fate, Item, Mirror, PageTurn, Status, Trouble},
};

#[derive(Default)]
struct BrowserListing {
    links: indexmap::IndexSet<String>,
    shown: Option<hosts::Unwrapped>,
}

/// Terminal outcomes that do not hand back files or links.
pub enum PageResult<'a> {
    Gone(&'a str),
    Failed(&'a str),
    Later(&'a str, Option<u64>),
    BrowserFailure(&'a str),
    Incomplete(crate::pass_ends::PageEnd),
    Person,
    Challenge {
        gate: Option<hosts::gates::Gate>,
        puzzle: bool,
    },
    NeedsClick,
}

/// One browser operation. Cloned callbacks share identity and observed links.
#[derive(Clone)]
pub struct PageRun {
    id: String,
    page: String,
    lookup: bool,
    owner: Arc<()>,
    listing: Arc<Mutex<BrowserListing>>,
}

impl PageRun {
    pub fn is_lookup(&self) -> bool {
        self.lookup
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn page(&self) -> &str {
        &self.page
    }
}

impl Engine {
    /// Start a replacement only if the requested page is still selected.
    pub fn begin_page(&self, id: &str, page: &str) -> Option<PageRun> {
        let mut st = self.lock();
        if self.page_for_locked(&st, id).as_deref() != Some(page) {
            return None;
        }
        let lookup = self.look_up_page(&st, st.items.get(id)?).is_some();
        let owner = Arc::new(());
        st.items.get_mut(id)?.browser_run = Arc::downgrade(&owner);
        Some(PageRun {
            id: id.into(),
            page: page.into(),
            owner,
            lookup,
            listing: Default::default(),
        })
    }

    fn owns_page(&self, st: &State, run: &PageRun) -> bool {
        let Some(it) = st
            .items
            .get(run.id())
            .filter(|it| it.browser_run.ptr_eq(&Arc::downgrade(&run.owner)))
        else {
            return false;
        };
        if run.lookup {
            return self.looks_up(it) && self.may_look_up(st, it, run.page());
        }
        // The host may have been put on hold since, which makes another page
        // the row's next. What this one hands back still counts.
        self.look_up_page(st, it).is_none()
            && (self.may_pass(st, it, run.page())
                || self.page_for_locked(st, run.id()).as_deref() == Some(run.page()))
    }

    // A listing wins over a late terminal result. Further listing batches
    // can still contribute new links while this operation owns the row.
    fn awaiting_result(&self, st: &State, run: &PageRun) -> bool {
        if !self.owns_page(st, run) {
            return false;
        }
        let listing = crate::lock::held(&run.listing);
        listing.links.is_empty() && listing.shown.is_none()
    }

    pub fn page_current(&self, run: &PageRun) -> bool {
        self.awaiting_result(&self.lock(), run)
    }

    /// Claim one terminal result. None means a newer run or a listing won.
    /// The boolean indicates whether assistance or a browser notice was requested.
    pub fn finish_page(&self, run: &PageRun, result: PageResult<'_>) -> Option<bool> {
        let mut st = self.lock();
        if !self.awaiting_result(&st, run) {
            return None;
        }
        let id = run.id();
        st.items.get_mut(id)?.browser_run = Default::default();
        if hosts::host_of(run.page()) == "filecrypt.cc" {
            match result {
                PageResult::Failed(reason) if reason.contains("answered Not Found") => {
                    st.filecrypt.missing(Instant::now())
                }
                PageResult::Later(reason, Some(seconds)) => {
                    let now = Instant::now();
                    if reason.starts_with("filecrypt.cc: 429") {
                        st.filecrypt.limited(now, seconds);
                    } else {
                        st.filecrypt.cool(now, seconds);
                    }
                }
                _ => {}
            }
        }
        Some(match result {
            PageResult::Gone(why) | PageResult::Failed(why) => {
                self.page_ended(st, run, why, matches!(result, PageResult::Gone(_)));
                false
            }
            PageResult::Later(why, seconds) => self.later_locked(st, run, why, seconds),
            PageResult::BrowserFailure(why) => self.not_passed_locked(st, run, why),
            PageResult::Incomplete(end) => self.incomplete_locked(st, run, end),
            PageResult::Challenge { gate, puzzle } => {
                if let Some(gate) = gate {
                    Self::update_gate(&mut st, id, run.page(), gate);
                }
                if puzzle {
                    self.puzzle_locked(st, run)
                } else {
                    self.person_locked(st, run)
                }
            }
            PageResult::NeedsClick => self.click_locked(st, run),
            PageResult::Person => self.person_locked(st, run),
        })
    }

    /// The visible window remains the owner while the person works.
    pub fn request_page_help(&self, run: &PageRun) -> Option<bool> {
        let st = self.lock();
        if !self.awaiting_result(&st, run) {
            return None;
        }
        Some(self.person_locked(st, run))
    }

    fn accept_listing(
        &self,
        mut st: std::sync::MutexGuard<'_, State>,
        run: &PageRun,
        found: hosts::Unwrapped,
        redirect: bool,
    ) {
        let (id, page) = (run.id(), run.page());
        let started = st
            .items
            .get(id)
            .is_some_and(|it| !it.wrapper && !it.unstarted && it.status != Status::Paused);
        let event = super::listing(id, page, &found);
        let probe = self.unwrapped(&mut st, id, page, found);
        if redirect {
            self.fold_redirect(&mut st, id, page, started);
        }
        drop(st);
        crate::debug::emit("listing", event);
        self.settle_parts();
        self.spawn_probes(probe);
        if redirect {
            self.0.wake.notify_one();
        }
    }
}

/// How long a file waits before its host's page is passed again, after the
/// page could not hand out its link.
const PAGE_LATER: Duration = Duration::from_secs(90);

/// The longest wait a page's own word brings: a wrong number on a page stops
/// a host for a day at worst.
const PAGE_LIMIT_AT_MOST: Duration = Duration::from_secs(24 * 3600);

/// What a paste came to ([`Engine::paste`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Pasted {
    /// The download that took the link.
    pub used_for: Option<String>,
    pub name: Option<String>,
    /// The text, for the Add dialog.
    pub open_add: Option<String>,
}

impl Engine {
    /// Says the desktop app passes the pages of hosts that allow it out of
    /// sight ([`hosts::Known::page_passes`]).
    pub fn set_pages_pass(&self, on: bool) {
        self.0.pages_pass.store(on, Ordering::Relaxed);
        self.publish(self.lock());
    }

    pub(crate) fn pages_pass(&self) -> bool {
        self.0.pages_pass.load(Ordering::Relaxed)
    }

    /// Whether row `it` is a wrapper's file, not started, that nothing named
    /// (its host tells nothing without its account, as gofile's): the
    /// desktop app opens its page out of sight to learn its name and size,
    /// so it joins the same file on other hosts, or that it is gone
    /// ([`Engine::look_up_page`]). It stays as it is meanwhile, and a pass
    /// for it asks nobody.
    pub(crate) fn looks_up(&self, it: &Item) -> bool {
        self.pages_pass()
            && !it.wrapper
            && !it.tentative
            && it.status == Status::Paused
            && !it.running()
            && it.done == 0
            && it.probed
            && it.name.is_none()
            && it.source.is_some()
    }

    /// The page the desktop app opens to look row `it` up
    /// ([`Engine::looks_up`]): its first one the browser passes, not yet
    /// looked at and not failed.
    pub(super) fn look_up_page<'a>(&self, st: &State, it: &'a Item) -> Option<&'a str> {
        if !self.looks_up(it) {
            return None;
        }
        it.mirrors
            .iter()
            .map(|m| m.as_str())
            .find(|page| self.may_look_up(st, it, page))
    }

    /// Whether `page` is still one row `it` may be looked up on.
    fn may_look_up(&self, st: &State, it: &Item, page: &str) -> bool {
        it.mirrors.iter().any(|m| m.as_str() == page)
            && st.passes(page)
            && !it.failed.contains(page)
            && !it.looked.contains(page)
            && it
                .fates
                .get(page)
                .is_none_or(|f| f.due(crate::logging::unix_now()))
            && !self.cfg().is_disabled(&hosts::host_of(page))
    }

    /// The page did not finish loading, which says nothing of its other
    /// mirrors. A lookup stays paused.
    fn incomplete_locked(
        &self,
        mut st: MutexGuard<'_, State>,
        run: &PageRun,
        end: crate::pass_ends::PageEnd,
    ) -> bool {
        let (id, page) = (run.id(), run.page());
        if run.lookup {
            let Some(it) = st.items.get_mut(id) else {
                return false;
            };
            let now = crate::logging::unix_now();
            if let Fate::ToldNothing { tries, next } =
                Fate::told_nothing(it.fates.get(page).copied(), now)
            {
                it.fates
                    .insert(page.to_string(), Fate::Incomplete { tries, next });
                tracing::info!(?end, tries, next, "incomplete lookup");
            }
        } else {
            let now = Instant::now();
            let Some(row) = st.items.get(id) else {
                return false;
            };
            if !self.may_pass(&st, row, page) {
                return false;
            }
            let alternate = row.mirrors.iter().any(|m| {
                m.as_str() != page
                    && row.manual_urls.contains(m.as_str())
                    && !row.page_tried.contains(m.as_str())
                    && !row.failed.contains(m.as_str())
                    && !row.page_puzzles.contains(m.as_str())
                    && st.passes(m)
                    && !self.cfg().is_disabled(&m.host)
                    && self.pass_held_for(&st, row, m, now).is_none()
            });
            let Some(it) = st.items.get_mut(id) else {
                return false;
            };
            if it.status != Status::Captcha
                || it.task.is_some()
                || !it.manual_urls.iter().any(|url| url == page)
            {
                return false;
            }
            it.set_error(end.reason(), Trouble::Other);
            if alternate {
                it.page_tried.insert(page.to_string());
                self.publish(st);
                return false;
            }
            if !it.incomplete_pages.insert(page.to_string()) {
                return self.offer_assistance(st, run, false);
            }
            it.status = Status::Waiting;
            it.not_before = Some(Instant::now() + PAGE_LATER);
        }
        self.publish(st);
        false
    }

    /// The page looked up told nothing this time: it is not opened for that
    /// again before its wait is over, and the row stays as it was. False when
    /// the pass was not a lookup.
    fn looked_up_nothing(&self, st: &mut State, run: &PageRun) -> bool {
        if !run.lookup {
            return false;
        }
        let (id, page) = (run.id(), run.page());
        tracing::info!(item = %id, "{page} told nothing of its file");
        if let Some(it) = st.items.get_mut(id) {
            let fate = Fate::told_nothing(it.fates.get(page).copied(), crate::logging::unix_now());
            it.fates.insert(page.to_string(), fate);
        }

        true
    }

    /// What the page looked up for a row handed back: one file names the
    /// row, which then joins the same file on other hosts or is found on
    /// disk; a folder of several becomes a row each, not started either.
    /// Their links stay the page, passed again when they start. The files
    /// are resolved again when the row starts.
    fn looked_up(&self, mut st: MutexGuard<'_, State>, run: &PageRun, files: Vec<Entry>) {
        let (id, page) = (run.id(), run.page().to_string());
        let named: Vec<hosts::Probed> = files
            .into_iter()
            .filter_map(|f| {
                Some(hosts::Probed {
                    name: f.file_name()?,
                    size: f.size,
                    checksum: f.checksum,
                })
            })
            .collect();
        let Some(it) = st.items.get_mut(id) else {
            return;
        };
        it.browser_run = Default::default();
        it.looked.insert(page.clone());
        if named.is_empty() {
            let fate = Fate::told_nothing(it.fates.get(&page).copied(), crate::logging::unix_now());
            it.fates.insert(page.clone(), fate);
            tracing::info!(item = %id, "{page} named no file");
            self.publish(st);
            return;
        }
        tracing::info!(item = %id, "{page} holds {} file(s)", named.len());
        // Each row can subsequently be retried or replaced independently.
        let owner = Arc::new(());
        it.browser_run = Arc::downgrade(&owner);
        let mut rows = vec![(id.to_string(), named[0].clone(), owner)];
        if named.len() > 1 {
            let after = st.items.get_index_of(id).map_or(st.items.len(), |i| i + 1);
            for (at, found) in (after..).zip(&named[1..]) {
                let it = &st.items[id];
                let mut row = Item::new(it.mirrors.clone(), None, it.package.clone());
                row.status = Status::Paused;
                row.unstarted = it.unstarted;
                row.probed = true;
                row.source.clone_from(&it.source);
                row.also_from.clone_from(&it.also_from);
                row.extract_password.clone_from(&it.extract_password);
                row.looked.insert(page.clone());
                let owner = Arc::new(());
                row.browser_run = Arc::downgrade(&owner);
                rows.push((row.id.clone(), found.clone(), owner));
                let at_most = st.items.len();
                st.items.shift_insert(at.min(at_most), row.id.clone(), row);
            }
        }
        self.touch(&mut st);
        drop(st);
        for (row, found, owner) in rows {
            let engine = self.clone();
            self.0
                .runtime
                .spawn(async move { engine.take_found(&row, Some(found), Some(owner)).await });
        }
    }

    /// The page looked up for a row says its file is gone: that link is
    /// dead, and a row left with no other goes, never having been started.
    /// False when the pass was not a lookup.
    fn looked_up_gone(&self, st: &mut State, run: &PageRun, reason: &str) -> bool {
        if !run.lookup {
            return false;
        }
        let (id, page) = (run.id(), run.page());
        let Some(it) = st.items.get_mut(id) else {
            return true;
        };
        tracing::info!(item = %id, "{page}: {reason}");
        it.gone.insert(page.to_string());
        it.failed.insert(page.to_string());
        // Its copy of the release may be gone as a whole, as for a link
        // that fails on its turn.
        super::release_host_dead(st, id, &hosts::host_of(page));
        let Some(it) = st.items.get(id) else {
            return true;
        };
        if it.mirrors.iter().all(|m| it.gone.contains(m.as_str())) {
            tracing::info!(item = %id, "every link of this file is gone: it leaves the list");
            st.items.shift_remove(id);
            super::drop_spent_wrappers(&mut st.items);
        }

        true
    }

    /// What a host's page handed back: its file's link, or a folder's files,
    /// each row with its own. One file keeps the row and its other mirrors
    /// ([`Engine::set_direct`]); several take its place.
    ///
    /// Returns false for a superseded or already completed browser pass.
    /// Invalid input leaves the window able to hand back a corrected result.
    pub fn page_files(&self, run: &PageRun, files: Vec<Entry>) -> Result<bool, String> {
        let st = self.lock();
        if !self.awaiting_result(&st, run) {
            return Ok(false);
        }
        self.set_files_locked(st, run, files)?;
        Ok(true)
    }

    fn set_files_locked(
        &self,
        mut st: MutexGuard<'_, State>,
        run: &PageRun,
        files: Vec<Entry>,
    ) -> Result<(), String> {
        if run.lookup {
            self.looked_up(st, run, files);
            return Ok(());
        }
        let (id, page) = (run.id(), run.page());
        match files.len() {
            0 => Err("the page handed back no file".into()),
            1 => {
                let file = files.into_iter().next().expect("one");
                let it = st.items.get_mut(id).ok_or("no such item")?;
                if let Some(reason) = it.mirror_conflict(file.file_name().as_deref(), file.size) {
                    it.browser_run = Default::default();
                    if self.quarantine_conflict(&mut st, id, page, reason.clone()) {
                        self.publish(st);
                    } else {
                        self.page_ended(st, run, &reason, false);
                    }
                    return Ok(());
                }
                self.set_direct_locked(st, id, Some(page), file)
            }
            _ => {
                if files.iter().any(|f| !hosts::is_http(&f.url)) {
                    return Err("not an http(s) link".into());
                }
                self.expand_locked(st, id, page, files);
                self.0.wake.notify_one();
                Ok(())
            }
        }
    }

    /// Whether item `id` is a copied page still on trial, so the desktop
    /// app ends its pass as soon as the page settles.
    pub fn is_tentative(&self, id: &str) -> bool {
        self.lock().items.get(id).is_some_and(|it| it.tentative)
    }

    /// The page wants a person after all ([`PageResult::Person`]): the
    /// item shows as needing one, its page passed again on the failed
    /// downloads' timer ([`Engine::auto_retry`]) until one comes or its tries
    /// run out. False when nobody is to be told: a copied page, which goes
    /// instead, or a try of its own, the person having been told before.
    fn person_locked(&self, mut st: MutexGuard<'_, State>, run: &PageRun) -> bool {
        if self.looked_up_nothing(&mut st, run)
            || super::drop_tentative_row(&mut st, run.id(), "wants a person")
        {
            self.publish(st);
            return false;
        }
        self.offer_assistance(st, run, false)
    }

    fn offer_assistance(
        &self,
        mut st: MutexGuard<'_, State>,
        run: &PageRun,
        no_retry: bool,
    ) -> bool {
        let id = run.id();
        let now = Instant::now();
        if no_retry && let Some(it) = st.items.get_mut(id) {
            it.retry_at = None;
        }
        if self.page_was_tried(&mut st, run, now) {
            self.publish(st);
            return false;
        }
        let mut tell = true;
        if let Some(it) = st.items.get(id) {
            // Nobody hears of it while its page has tries of its own left;
            // once they are spent, the person is told, once.
            let left = self.page_retry_at(&st, it, now).is_some();
            tell = !left && !it.told_person;
            // A source its release does without: set aside, unread, and
            // tried again quietly once a day (plan FLOW-02).
            if tell && it.wrapper && !self.release_needs(&st, id) {
                tracing::info!(item = %id, "its release is whole without it: set aside unread, nobody asked");
                let it = st.items.get_mut(id).expect("looked up above");
                it.unread = true;
                it.page = PageTurn::WithPerson;
                it.retry_at = (!no_retry).then(|| Instant::now() + UNREAD_RETRY);
                self.publish(st);
                return false;
            }
            if tell {
                self.ask_in(&mut st, id);
                if let Some(it) = st.items.get_mut(id) {
                    it.told_person = true;
                }
            }
            let Some(it) = st.items.get_mut(id) else {
                return tell;
            };
            it.page = if it.page_retrying() {
                PageTurn::WithPersonAgain
            } else {
                PageTurn::WithPerson
            };
            if it.status == Status::Captcha && it.task.is_none() {
                // Held for that page: its other mirrors may go now, which
                // plans the next try if they come to nothing. A wrapper has
                // none and waits for the person from now on, downloads paused
                // or not, and a try of its own had nothing else left either.
                if it.wrapper || it.page_retrying() {
                    let at = self.page_retry_at(&st, &st.items[id], Instant::now());
                    if let Some(it) = st.items.get_mut(id) {
                        it.retry_at = if no_retry { None } else { at };
                    }
                } else {
                    it.status = Status::Queued;
                }
            }
        }
        self.publish(st);
        tell
    }

    /// The page had its turn, if it is one the browser passes by itself.
    /// Whether another of the row's pages can have one now.
    fn page_was_tried(&self, st: &mut State, run: &PageRun, now: Instant) -> bool {
        let Some(it) = st.items.get(run.id()) else {
            return false;
        };
        if self.may_pass(st, it, run.page())
            && let Some(it) = st.items.get_mut(run.id())
        {
            it.page_tried.insert(run.page().to_string());
        }
        let it = &st.items[run.id()];
        self.next_pass_page(st, it, now).is_some()
    }

    /// The desktop app's browser found `gate` on item `id`'s page at `url`:
    /// a row that says it waits at a gate names that one, since what the
    /// browser loaded is surer than what Haul read in the page's code.
    fn update_gate(st: &mut State, id: &str, url: &str, gate: hosts::gates::Gate) {
        if let Some(it) = st.items.get_mut(id)
            && it.trouble == Trouble::Needs(hosts::Need::Gate)
        {
            let said = hosts::gate_message(url, Some(gate));
            it.set_error(said, Trouble::Needs(hosts::Need::Gate));
        }
    }

    /// As [`PageResult::Person`], for a pass whose browser could not show
    /// the page at all (`why`): the row says so, not what stopped Haul
    /// reading the page before, since the page itself was never seen.
    fn not_passed_locked(&self, mut st: MutexGuard<'_, State>, run: &PageRun, why: &str) -> bool {
        let id = run.id();
        if self.looked_up_nothing(&mut st, run)
            || super::drop_tentative_row(&mut st, id, "was not passed")
        {
            self.publish(st);
            return false;
        }
        let kind = crate::pass_ends::BrowserFailure::of(why);
        let Some(it) = st.items.get_mut(id) else {
            return false;
        };
        // Haul's own failure: its own state, none of the page's tries used,
        // tried again by itself (plan BROWSER-03).
        tracing::info!(item = %id, "the browser did not show its page: {why}");
        it.set_error(format!("{} ({why})", kind.says()), Trouble::Browser(kind));
        it.page = PageTurn::WithPerson;
        it.retry_at = Some(Instant::now() + BROWSER_RETRY);
        let tell = !std::mem::replace(&mut st.browser_told, true);
        self.publish(st);
        if tell {
            self.emit([super::Event::Notice {
                title: "Haul's browser did not start".into(),
                body: format!("{}. Haul tries again by itself.", capitalize(kind.says())),
            }]);
        }
        tell
    }

    /// Whether a page title or file name conflicts with the archive part its
    /// row expects, so a mismatched mirror is dropped instead of retried.
    pub fn page_part_conflict(&self, run: &PageRun, reported: &str) -> Option<String> {
        self.lock()
            .items
            .get(run.id())
            .and_then(|it| it.part_conflict(reported))
    }

    /// As [`PageResult::Person`], for a page past its checks that shows all
    /// it will: only a click from the person leads on, so it is not passed
    /// again on a timer.
    fn click_locked(&self, mut st: MutexGuard<'_, State>, run: &PageRun) -> bool {
        let id = run.id();
        if self.looked_up_nothing(&mut st, run)
            || super::drop_tentative_row(&mut st, id, "wants a person")
        {
            self.publish(st);
            return false;
        }
        if let Some(it) = st.items.get_mut(id) {
            it.auto_retries = AUTO_RETRIES;
            it.page_tried.extend(it.manual_urls.iter().cloned());
        }
        self.offer_assistance(st, run, true)
    }

    /// As [`PageResult::Person`], for a pass that found a puzzle where the
    /// checkbox was pressed: its answer is a picture, so that page asked again
    /// on a timer shows the same puzzle. Only that mirror is marked
    /// puzzle-blocked so any other passable mirror still gets its turn; when no
    /// non-puzzle passable mirror remains, the person is told at once with no
    /// timer retry (the puzzle is forgotten with the retries,
    /// [`Item::reset_retries`]).
    fn puzzle_locked(&self, mut st: MutexGuard<'_, State>, run: &PageRun) -> bool {
        if self.looked_up_nothing(&mut st, run) {
            self.publish(st);
            return false;
        }
        if let Some(it) = st.items.get_mut(run.id()) {
            it.page_puzzles.insert(run.page().to_string());
            it.page_tried.insert(run.page().to_string());
            if self
                .next_pass_page(&st, &st.items[run.id()], Instant::now())
                .is_some()
            {
                self.publish(st);
                return false;
            }
        }
        self.person_locked(st, run)
    }

    /// A person has item `id`'s page open in Haul's window, which is theirs
    /// to finish: the next try of its own starts counting again from now,
    /// and one just come due goes back to them without using up a try.
    pub fn page_with_person(&self, id: &str) {
        let mut st = self.lock();
        // Without one coming due, the desktop app asks again every few
        // seconds: nothing for the views to redraw.
        if self.with_person(&mut st, id) {
            self.touch(&mut st);
        }
    }

    /// [`Engine::page_with_person`] under the lock; whether a try of its own
    /// had come due.
    pub(super) fn with_person(&self, st: &mut State, id: &str) -> bool {
        let Some(it) = st.items.get(id) else {
            return false;
        };
        let came_due = it.page_retrying()
            && !it.page_wants_person()
            && it.status == Status::Captcha
            && it.task.is_none();
        if !came_due && it.retry_at.is_none() {
            return false;
        }
        if came_due && let Some(it) = st.items.get_mut(id) {
            tracing::info!(item = %id, "its page is open with a person: its try on its own waits");
            it.page = PageTurn::WithPersonAgain;
            it.auto_retries = it.auto_retries.saturating_sub(1);
        }
        let at = self.page_retry_at(st, &st.items[id], Instant::now());
        if let Some(it) = st.items.get_mut(id) {
            it.retry_at = at;
        }
        came_due
    }

    /// A host's page passed out of sight could not hand out its link this
    /// time (a rate limit, an error it shows, no answer): the item waits a
    /// while and the page is passed again, asking nobody. With `seconds`, page
    /// `page` said how long, which is its host's limit on this address rather
    /// than this file's ([`Engine::hold_passes`]). True when the person is to
    /// be told, as [`Engine::finish_page`] answers.
    fn later_locked(
        &self,
        mut st: MutexGuard<'_, State>,
        run: &PageRun,
        reason: &str,
        seconds: Option<u64>,
    ) -> bool {
        let (id, page) = (run.id(), run.page());
        // A host's limit on the address is a wait, for a lookup too: its
        // page is passed again once the host's cooldown is over, not left
        // as one that told nothing.
        let limited_lookup = seconds.is_some() && run.lookup;
        let looked_up = limited_lookup || self.looked_up_nothing(&mut st, run);
        let now = Instant::now();
        let said = seconds.map(|s| Duration::from_secs(s).min(PAGE_LIMIT_AT_MOST));
        if limited_lookup {
            tracing::info!(item = %id, "page later, looked up again after the host's wait: {reason}");
            st.budgets.of(&hosts::host_of(page), now).limited(now);
            let until = crate::logging::unix_now().saturating_add(said.map_or(0, |d| d.as_secs()));
            if let Some(it) = st.items.get_mut(id) {
                it.fates.insert(page.to_string(), Fate::Limited { until });
            }
            st.tried
                .retain(|(row, passed, _)| !(row == id && passed == page));
        }
        if let Some(wait) = said {
            let host = hosts::host_of(page);
            // Container passes run even while downloads are paused. Moving
            // these rows to the transfer queue would strand them there.
            if host == "filecrypt.cc"
                && !run.lookup
                && st.items.get(id).is_some_and(|it| it.wrapper)
            {
                st.tried
                    .retain(|(row, passed, _)| !(row == id && passed == page));
                // Each pass works a check, so a limit that lasts may not
                // have it passed for ever: it counts as a try of the row's.
                let mut spent = false;
                if let Some(it) = st.items.get_mut(id) {
                    it.set_error(reason, Trouble::Other);
                    spent = it.auto_retries >= AUTO_RETRIES;
                    it.auto_retries = AUTO_RETRIES.min(it.auto_retries + 1);
                    tracing::info!(item = %id, spent, "page later: {reason}");
                }
                if spent {
                    return self.person_locked(st, run);
                }
                self.publish(st);
                return false;
            }
            // The way out the page's pass took, and the next one's.
            if let Some(&exit) = self.exits_for(&host, &st).first() {
                st.lane(&host, exit).asked_to_wait(now + wait);
            }
        }
        if let Some(it) = st.items.get_mut(id).filter(|_| !looked_up) {
            tracing::info!(item = %id, "page later: {reason}");
            it.set_error(reason, Trouble::Other);
            if it.status == Status::Captcha && it.task.is_none() {
                if said.is_some() {
                    it.status = Status::Queued;
                } else {
                    it.status = Status::Waiting;
                    it.not_before = Some(now + PAGE_LATER);
                }
            }
        }
        if said.is_some() {
            self.hold_passes(&mut st, now);
        }
        self.publish(st);
        false
    }

    /// Until when page `url` is not to be passed: a wait its host asked of
    /// the address its pass goes out from, the first of the host's, as
    /// [`Engine::proxy_for`] gives it.
    pub(super) fn pass_held_until(&self, st: &State, url: &str, now: Instant) -> Option<Instant> {
        st.filecrypt
            .held(url, now)
            .or_else(|| self.pass_lane(st, url)?.cooldown)
            .filter(|until| now < *until)
    }

    /// Page `url`'s host as its pass reaches it: through the first of the
    /// host's exits.
    fn pass_lane<'a>(&self, st: &'a State, url: &str) -> Option<&'a super::Lane> {
        let host = hosts::host_of(url);
        let exit = *self.exits_for(&host, st).first()?;
        st.lanes.get(&host, exit)
    }

    /// As [`Engine::pass_held_until`], for page `url` of row `it`: a host that
    /// only slows the address still serves it, so its cooldown holds the page
    /// back only while the row has somewhere else to go. A wait a host asked
    /// for always holds.
    pub(super) fn pass_held_for(
        &self,
        st: &State,
        it: &Item,
        url: &str,
        now: Instant,
    ) -> Option<Instant> {
        let until = self.pass_held_until(st, url, now)?;
        if st.filecrypt.held(url, now).is_some() {
            return Some(until);
        }
        let slowing = self.pass_lane(st, url).is_some_and(|l| l.slowing);
        (!slowing || self.has_another_way(st, it, url, now)).then_some(until)
    }

    /// When every page row `it` waits for is one the desktop app passes and
    /// is on hold: when the first of them may go. A row with a page for a
    /// person is theirs to take on, with no need to wait.
    pub(super) fn pages_held_until(&self, st: &State, it: &Item, now: Instant) -> Option<Instant> {
        if !self.pages_pass() {
            return None;
        }
        let cfg = self.cfg();
        it.manual_urls
            .iter()
            .filter(|m| !cfg.is_disabled(&hosts::host_of(m)))
            .map(|m| {
                st.passes(m)
                    .then(|| self.pass_held_for(st, it, m, now))
                    .flatten()
            })
            .collect::<Option<Vec<Instant>>>()?
            .into_iter()
            .min()
    }

    /// A host asked an address to wait: rows waiting on a page that is now
    /// on hold, a pass's turn or a person, take their next turn in the queue,
    /// which sends them to their other mirrors or has them wait it out, one
    /// wait over the host's cooldown rather than one for each row.
    pub(super) fn hold_passes(&self, st: &mut State, now: Instant) {
        let held: Vec<String> = st
            .items
            .values()
            .filter(|it| it.status == Status::Captcha && it.task.is_none())
            .filter(|it| self.pages_held_until(st, it, now).is_some())
            .map(|it| it.id.clone())
            .collect();
        for id in held {
            if let Some(it) = st.items.get_mut(&id) {
                tracing::info!(item = %id, "its page's host asked this address to wait");
                it.status = Status::Queued;
            }
        }
    }

    /// Whether the desktop app, passing page `url` out of sight, hands Haul
    /// the clearance once the browser is past the check in front of its
    /// site ([`Engine::page_cleared`]): for a page Haul's own code reads
    /// ([`hosts::reads_past_check`]), unless a clearance was handed for it
    /// before and Haul was turned away all the same.
    pub fn takes_clearance(&self, url: &str) -> bool {
        takes_clearance(&self.lock(), url)
    }

    /// The browser passed the check in front of item `id`'s page (its
    /// site's Cloudflare check) and got `cookies` (`Set-Cookie` lines) for
    /// it as `user_agent`: Haul's own requests to the site carry them, and
    /// that user agent, from now on, so that page and the site's other pages
    /// waiting for a pass are read by Haul again, as before the site put the
    /// check in front of them. Called within the async runtime: a wrapper's
    /// unwrapping starts as a task.
    pub fn page_cleared(&self, run: &PageRun, cookies: &[String], user_agent: Option<&str>) {
        let mut st = self.lock();
        if !self.awaiting_result(&st, run) {
            return;
        }
        let (id, page) = (run.id(), run.page.clone());
        st.items.get_mut(id).unwrap().browser_run = Default::default();
        let site = hosts::site_of(&page);
        self.http_for(&hosts::host_of(&page), &st)
            .add_clearance(&page, cookies, user_agent);
        let waiting: Vec<String> = st
            .guarded
            .iter()
            .filter(|u| hosts::site_of(u) == site && !st.cleared.contains(*u))
            .cloned()
            .collect();
        let mut again = Vec::new();
        for it in st.items.values_mut() {
            let cleared: Vec<String> = it
                .manual_urls
                .iter()
                .filter(|m| waiting.contains(m))
                .cloned()
                .collect();
            if cleared.is_empty() {
                continue;
            }
            tracing::info!(item = %it.id, "{site} passed its browser check: Haul reads its page again");
            for m in &cleared {
                it.manual_urls.remove(m);
            }
            if it.trouble.is_guarded() {
                it.clear_error();
            }
            if it.status == Status::Captcha && it.task.is_none() {
                it.status = Status::Queued;
                // A wrapper is unwrapped again at once, as when it was
                // added, through the route the clearance is for.
                if it.wrapper {
                    it.probed = false;
                    again.push(it.id.clone());
                }
            }
        }
        st.cleared.extend(waiting);
        self.touch(&mut st);
        drop(st);
        for id in again {
            self.spawn_probe(id);
        }
        self.0.wake.notify_one();
    }

    /// A page opened for item `id` in the desktop app's browser (out of
    /// sight or by a person, past a check that kept Haul out) shows links to
    /// hosts Haul knows, wrappers or pastes: the row becomes a wrapper of
    /// them, named `title`, as a page Haul reads itself does. `links` is
    /// every address the page shows, the rest left out as for such a page;
    /// `shown` are those written out in its text, which on a paste are its
    /// list and count on any host. Returns how many it took; with none the
    /// row stays as it is.
    pub fn page_listed(
        &self,
        run: &PageRun,
        links: &[String],
        shown: &[String],
        downloads: &[String],
        title: Option<&str>,
    ) -> usize {
        let (id, page) = (run.id(), run.page());

        let mut known = hosts::listed_links(&links.join("\n"), page, downloads);
        for link in hosts::pasted_links(shown, page) {
            if !known.contains(&link) {
                known.push(link);
            }
        }
        if known.is_empty() {
            return 0;
        }
        let st = self.lock();
        if !self.owns_page(&st, run) || !self.page_lists_locked(&st, id, page) {
            return 0;
        }
        let mut listing = crate::lock::held(&run.listing);
        let links = &mut listing.links;
        let before = links.len();
        links.extend(known);
        let count = links.len() - before;
        if count == 0 {
            return 0;
        }
        let known = links.iter().cloned().collect();
        drop(listing);
        tracing::info!(item = %id, "{page} links {count} files and wrappers, in its window");
        let title = title
            .and_then(hosts::short_title)
            .or_else(|| st.items.get(id)?.title.clone());
        self.accept_listing(st, run, hosts::listed(title, known), false);
        count
    }

    /// The page opened for row `id` (on a site Haul has no code for) led,
    /// walked out of sight, to the addresses `to` on sites Haul knows: a
    /// link shortener's destination (the container or file behind its
    /// pages), or the hosts a mirror index offers. The row becomes a wrapper
    /// of those links, as a page that lists them does, whatever the row
    /// came from: a page that goes to a known site by its own steps is no
    /// file's page. Returns false when the row is gone or `to` holds only
    /// the row's own page. Called within the async runtime: the links'
    /// lookups start as tasks.
    pub fn page_led_to(&self, run: &PageRun, to: &[String]) -> bool {
        let (id, page) = (run.id(), run.page());
        let own = hosts::wrapper_key(page);
        let links: Vec<String> = to
            .iter()
            .filter(|l| hosts::wrapper_key(l) != own)
            .cloned()
            .collect();
        if links.is_empty() {
            return false;
        }
        tracing::info!(item = %id, "{page} leads to {}", links.join(", "));
        let st = self.lock();
        if !self.awaiting_result(&st, run) {
            return false;
        }
        self.accept_listing(st, run, hosts::listed(None, links), true);
        true
    }

    /// Row `id`, whose page at `page` only led elsewhere (a link shortener,
    /// a mirror index), is no source of its own: the rows it led to take
    /// its place under whatever it came from, and it leaves the list. So
    /// containers reached through shorteners sit on one card by their
    /// title, as when a release page links them, and no card or host is
    /// shown for a link that held nothing. A file it led to goes on as the
    /// row did: queued when the person had `started` it. A row that led
    /// only to what the list holds already just goes, as a duplicate does.
    fn fold_redirect(&self, st: &mut State, id: &str, page: &str, started: bool) {
        let Some(row) = st.items.get(id) else {
            return;
        };
        let (source, also) = (row.source.clone(), row.also_from.clone());
        let led: Vec<String> = st
            .items
            .iter()
            .filter(|(_, it)| {
                it.source.as_deref() == Some(id) || it.also_from.iter().any(|w| w == id)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in &led {
            let Some(it) = st.items.get_mut(key) else {
                continue;
            };
            it.also_from.retain(|w| w != id);
            if it.source.as_deref() == Some(id) {
                it.source.clone_from(&source);
                it.merge_wrappers(None, &also);
            } else {
                it.merge_wrappers(source.as_ref(), &also);
            }
            if started && !it.wrapper && it.unstarted {
                it.queue_if_idle();
                it.reset_retries();
            }
        }
        st.items.shift_remove(id);
        // Its site served no file and lists nothing: no host to show.
        let host = hosts::host_of(page);
        let linked = st
            .items
            .values()
            .any(|it| it.mirrors.iter().any(|m| hosts::host_of(&m.url) == host));
        if !linked {
            st.hosts.shift_remove(&host);
        }
        self.touch(st);
    }

    /// Whether the links page `url` shows may stand in for row `id`
    /// ([`Engine::page_listed`]): the row is that page, a wrapper or a link
    /// added on its own that turned out to be a page, on a site Haul has no
    /// code for. A download's host page is passed for its file, whatever
    /// links it shows besides (its ads, its other files): a part of an
    /// archive stays that part, and so does a link whose path names a file.
    pub fn page_lists(&self, id: &str, url: &str) -> bool {
        self.page_lists_locked(&self.lock(), id, url)
    }
    fn page_lists_locked(&self, st: &State, id: &str, url: &str) -> bool {
        let Some(it) = st.items.get(id) else {
            return false;
        };
        let added_page = it.mirrors == [url]
            && it.source.is_none()
            && it.size == 0
            && hosts::guess_name(url).is_none();
        hosts::may_list_links(url) && (it.wrapper || it.tentative || added_page)
    }

    /// Wrapper `id`'s page as the desktop app's browser shows it (`html`,
    /// the parts of it Haul reads), past a gate Haul cannot answer itself
    /// (filecrypt.cc's picture puzzle): the row unwraps to what it holds, as
    /// when Haul reads the page itself ([`hosts::shown`]). Returns how many
    /// files it took; with none the row stays as it is. Called within the
    /// async runtime: the files' lookups start as tasks.
    pub fn page_shown(&self, run: &PageRun, html: &str) -> usize {
        let (id, page) = (run.id(), run.page());
        let Some(found) = hosts::shown(page, html) else {
            return 0;
        };
        let count = found.files.len();
        tracing::info!(item = %id, "{page} shows {count} files, in its window");
        let st = self.lock();
        if !self.owns_page(&st, run) {
            return 0;
        }
        let mut listing = crate::lock::held(&run.listing);
        if listing.shown.as_ref() == Some(&found) {
            return 0;
        }
        listing.shown = Some(found.clone());
        drop(listing);
        self.accept_listing(st, run, found, false);
        count
    }

    /// A host's page, passed out of sight, said its file is gone
    /// (`for_good`), or something that may not last (a site answering "Not
    /// Found" to an address it refuses): that mirror failed like any other,
    /// and the item goes on to the next one, or fails with `reason` when none
    /// is left, asking nobody. It stays due for its automatic retries unless
    /// the file is gone.
    fn page_ended(
        &self,
        mut st: MutexGuard<'_, State>,
        run: &PageRun,
        reason: &str,
        for_good: bool,
    ) {
        let (id, page) = (run.id(), run.page());
        let looked_up = match for_good {
            true => self.looked_up_gone(&mut st, run, reason),
            false => self.looked_up_nothing(&mut st, run),
        };
        if looked_up || super::drop_tentative_row(&mut st, id, reason) {
            self.publish(st);
            return;
        }
        if let Some(it) = st.items.get_mut(id) {
            tracing::info!(item = %id, "{page}: {reason}");
            it.manual_urls.remove(page);
            it.page_tried.remove(page);
            if for_good {
                it.gone.insert(page.to_string());
            }
            // A paste the pass found empty is a note beside a card's others.
            let trouble = if for_good && hosts::is_paste(page) {
                Trouble::ListsNothing
            } else {
                Trouble::Other
            };
            it.failed.insert(page.to_string());
            it.set_error(reason, trouble);
            if it.status == Status::Captcha {
                it.status = Status::Queued;
            }
        }
        self.publish(st);
    }

    /// A paste outside any field: one link while one download waits for a
    /// person is that download's link, handed back; anything else is text
    /// for the Add dialog.
    pub fn paste(&self, text: &str) -> Result<Pasted, String> {
        let link = text.trim();
        if hosts::is_http(link) && !link.chars().any(char::is_whitespace) {
            let waiting: Vec<(String, String)> = self
                .snapshot()
                .items
                .into_iter()
                .filter(|i| i.list == Some(super::List::Attention))
                .map(|i| (i.id, i.name))
                .collect();
            if let [(id, name)] = waiting.as_slice() {
                self.set_direct(id, link, BTreeMap::new(), None)?;
                super::friction::clicked(&mut self.lock(), id);
                return Ok(Pasted {
                    used_for: Some(id.clone()),
                    name: Some(name.clone()),
                    open_add: None,
                });
            }
        }
        Ok(Pasted {
            used_for: None,
            name: None,
            open_add: Some(text.to_string()),
        })
    }

    /// Uses a direct link the user supplied (pasted, or caught from the
    /// in-app browser) for this item.
    pub fn set_direct(
        &self,
        id: &str,
        url: &str,
        headers: BTreeMap<String, String>,
        name_hint: Option<String>,
    ) -> Result<(), String> {
        let file = Entry {
            url: url.into(),
            name: name_hint,
            headers,
            ..Entry::default()
        };
        self.set_direct_locked(self.lock(), id, None, file)
    }

    fn set_direct_locked(
        &self,
        mut st: MutexGuard<'_, State>,
        id: &str,
        page: Option<&str>,
        file: Entry,
    ) -> Result<(), String> {
        let Entry {
            url,
            name: name_hint,
            headers,
            body,
            ..
        } = file;
        let url = url.as_str();
        if !hosts::is_http(url) {
            return Err("not an http(s) link".into());
        }

        if let Some(page) = page
            && body.as_ref().is_some_and(|body| !body.is_empty())
        {
            st.filecrypt.listed(page);
        }
        let handed_for = self.handed_for(&st, id, page, url);
        let it = st.items.get_mut(id).ok_or("no such item")?;
        if it.status == Status::Done {
            // Another mirror may have finished it while the user was busy.
            return Err("it is downloaded already".into());
        }
        it.browser_run = Default::default();
        // A wrapper link (the `.dlc` a gate hands out) is further links, not
        // the file: the row unpacks it on its next turn and becomes its
        // files. The row's own links stay, so one that fails asks for the page
        // again like any link handed back, and it names nothing.
        let deferred = hosts::wraps(url);
        if it.wrapper && !deferred {
            // A file's own link, found on a wrapper's page: one more of the
            // wrapper's files, not started, with what the browser sent.
            let package = it.package.clone();
            let name = hosts::name_for(url, name_hint);
            let mut file = Item::new(vec![url.to_string()], name.clone(), package);
            file.status = Status::Paused;
            file.unstarted = true;
            file.source = Some(id.to_string());
            file.probed = true;
            if !headers.is_empty() {
                file.pre = Some(Entry {
                    url: url.into(),
                    name,
                    headers,
                    ..Entry::default()
                });
                file.manual = true;
            }
            let at = st.items.get_index_of(id).map_or(st.items.len(), |i| i + 1);
            self.insert_row(&mut st, at, file);
            self.touch(&mut st);
            drop(st);
            self.settle_parts();
            return Ok(());
        }
        if it.name.is_none() && !deferred {
            it.name = hosts::name_for(url, name_hint).map(|n| hosts::tidy_name(&n));
        }
        it.pre = Some(Entry {
            url: url.into(),
            name: if deferred { None } else { it.name.clone() },
            headers,
            body: body.filter(|_| deferred),
            deferred,
            ..Entry::default()
        });
        it.pre_for = handed_for;
        it.manual = true;
        it.probed = true;
        // A copied page that hands back a file is a download.
        it.tentative = false;
        it.queue_if_idle();
        // A page hands back a link; whether the link is any good shows only
        // once something came of it. Starting the counts over here let a page
        // whose links were refused each time be opened without end.
        let hand_backs = match page {
            Some(_) => it.hand_backs + 1,
            None => 0,
        };
        let tries = it.auto_retries;
        it.reset_retries();
        it.hand_backs = hand_backs;
        it.not_before = None;
        it.manual_urls.clear();
        it.page_tried.clear();
        if let Some(page) = page.filter(|_| hand_backs >= HAND_BACKS) {
            it.auto_retries = tries;
            it.page_tried.insert(page.to_string());
        }
        // A copy reported deleted stays out, whatever else was handed back.
        let gone = it.gone.clone();
        it.failed.retain(|m| gone.contains(m));
        if let Some(m) = it.pre_for.clone() {
            it.failed.remove(&m);
            it.gone.remove(&m);
        }
        self.publish(st);
        Ok(())
    }

    /// The mirror of row `id` a link handed back belongs to, whichever domain
    /// the link itself is on (a host's files are often on a CDN of its own):
    /// one on the link's own host, or `page`, which handed it back, or the page
    /// that was being passed, or the page a person was sent to. The row is then shown under that host, and
    /// what the transfer shows of the host counts for it.
    fn handed_for(&self, st: &State, id: &str, page: Option<&str>, url: &str) -> Option<String> {
        let it = st.items.get(id)?;
        let now = Instant::now();
        let host = hosts::host_of(url);
        let open = || {
            it.mirrors
                .iter()
                .filter(|m| it.manual_urls.contains(m.as_str()))
        };
        let on_host = |m: &&Mirror| *m.host == *host;
        let passed = || {
            (!it.page_wants_person())
                .then(|| {
                    self.next_pass_page(st, it, now)
                        .and_then(|u| it.mirrors.iter().find(|m| m.as_str() == u))
                })
                .flatten()
        };
        open()
            .find(on_host)
            .or_else(|| it.mirrors.iter().find(on_host))
            .or_else(|| it.mirrors.iter().find(|m| Some(m.as_str()) == page))
            .or_else(passed)
            .or_else(|| open().find(|m| self.pass_held_for(st, it, m, now).is_none()))
            .or_else(|| open().next())
            .or_else(|| it.mirrors.first())
            .map(|m| m.url.clone())
    }

    /// Whether the desktop app passes page `url` by itself, out of sight, now:
    /// a host's whose page does ([`hosts::page_passes`]), or one that answered
    /// with a browser check a browser usually passes, unless its host asked
    /// the address to wait, or a new address is about to make what it hands
    /// out useless. A host only slowing the address holds it back unless a row
    /// has nowhere else to go.
    pub fn page_passes(&self, url: &str) -> bool {
        self.passes_now(&self.lock(), url, Instant::now())
    }

    /// [`Engine::page_passes`] under the lock.
    pub(super) fn passes_now(&self, st: &State, url: &str, now: Instant) -> bool {
        self.passes_now_among(st, url, now, st.items.values())
    }

    /// [`Engine::passes_now`], asking only `rows` (those that wait on page
    /// `url`, when the caller knows them) whether one is free to go.
    pub(super) fn passes_now_among<'a>(
        &self,
        st: &State,
        url: &str,
        now: Instant,
        mut rows: impl Iterator<Item = &'a Item>,
    ) -> bool {
        let mut free = || {
            self.pass_held_until(st, url, now).is_none()
                || rows.any(|it| {
                    it.manual_urls.contains(url) && self.pass_held_for(st, it, url, now).is_none()
                })
        };
        st.draining.is_none() && st.passes(url) && free()
    }

    /// The next untried passable mirror in `manual_urls` for row `it`.
    pub(super) fn next_pass_page<'a>(
        &self,
        st: &State,
        it: &'a Item,
        now: Instant,
    ) -> Option<&'a str> {
        if !self.pages_pass() {
            return None;
        }
        it.mirrors
            .iter()
            .map(|m| m.as_str())
            .find(|m| self.may_pass(st, it, m) && self.pass_held_for(st, it, m, now).is_none())
    }

    /// Whether `page` is one the browser may still pass for row `it`, once
    /// its host is not on hold.
    fn may_pass(&self, st: &State, it: &Item, page: &str) -> bool {
        self.pages_pass()
            && it.mirrors.iter().any(|m| m.as_str() == page)
            && it.manual_urls.contains(page)
            && !it.page_tried.contains(page)
            && !it.page_puzzles.contains(page)
            && !it.failed.contains(page)
            && st.passes(page)
            && !self.cfg().is_disabled(&hosts::host_of(page))
    }

    /// Whether row `it`, waiting for a person, has the desktop app pass one
    /// of its pages by itself, in turn, first: nothing for the person yet.
    pub(super) fn passing(&self, st: &State, it: &Item, now: Instant) -> bool {
        !it.page_wants_person() && self.next_pass_page(st, it, now).is_some()
    }

    /// The page a person should open for this item (or the mirror currently
    /// being passed out of sight): prefers the active untried pass mirror,
    /// then any mirror whose host did not ask the address to wait.
    pub fn page_for(&self, id: &str) -> Option<String> {
        self.page_for_locked(&self.lock(), id)
    }
    fn page_for_locked(&self, st: &State, id: &str) -> Option<String> {
        let it = st.items.get(id)?;
        // Match the scheduler even when the first mirror has already been checked.
        if let Some(page) = self.look_up_page(st, it) {
            return Some(page.to_owned());
        }
        let now = Instant::now();
        if self.passing(st, it, now)
            && let Some(page) = self.next_pass_page(st, it, now)
        {
            return Some(page.to_string());
        }
        let open = || {
            it.mirrors
                .iter()
                .filter(|m| it.manual_urls.contains(m.as_str()))
        };
        open()
            .find(|m| self.pass_held_for(st, it, m, now).is_none())
            .or_else(|| open().next())
            .or_else(|| it.mirrors.first())
            .map(|m| m.url.clone())
    }
}

/// How long a page Haul's browser could not show waits before it is
/// passed again ([`PageResult::BrowserFailure`]).
/// How many links in a row a page may hand back with nothing coming of them
/// before it waits for the row's timer like a page that failed.
pub(super) const HAND_BACKS: u32 = 3;

const BROWSER_RETRY: Duration = Duration::from_secs(120);

/// `s` with its first letter upper-case.
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// How long a source set aside unread waits before it is tried again,
/// quietly ([`PageResult::Person`]).
const UNREAD_RETRY: Duration = Duration::from_secs(24 * 3600);

/// Whether the desktop app, passing page `url`, hands Haul the clearance
/// ([`Engine::takes_clearance`]).
pub(super) fn takes_clearance(st: &State, url: &str) -> bool {
    hosts::reads_past_check(url) && !st.cleared.contains(url)
}
