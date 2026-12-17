//! What the views are sent: the state as one picture, taken under the lock
//! and filled in with what `views.rs` works out from it.

use std::{
    collections::{HashMap, HashSet},
    sync::atomic::Ordering,
    time::Instant,
};

use serde::Serialize;

use super::{
    ArchiveView, BIN, Command, Counts, Engine, Exit, HostStats, PoolSummary, ReconnectView,
    ServicesView, WrapperCard, display_name, unpack,
    views::{self, HostGroup, List, RowState, SiteKind, WrapperState},
};
use crate::{
    config::{Route, Theme},
    hosts,
    item::{Extract, Found, Item, Status, Trouble, Verifying},
};

/// The addresses in use: this machine's line, proxies of the settings and
/// a VPN's servers. One pool; the status bar switches the proxies and the
/// VPN off together, each source also has a switch of its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct PoolView {
    /// Downloads may leave through this machine's own line.
    pub line: bool,
    pub proxies: usize,
    pub vpn: usize,
    /// The status bar's switch (`use_proxy`).
    pub on: bool,
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct Snapshot {
    /// Monotonically increasing structural state revision shared with SSE
    /// `progress` ticks so views discard stale deltas.
    pub rev: u64,
    pub items: Vec<ItemView>,
    /// The archives in parts among the items.
    pub archives: Vec<ArchiveView>,
    pub wrappers: Vec<WrapperView>,
    /// The wrappers as the Wrappers view shows them, one card per set of files.
    pub wrapper_cards: Vec<WrapperCard>,
    pub counts: Counts,
    pub hosts: Vec<HostView>,
    pub paused: bool,
    /// The live connection is on (its setting, or debug mode asked for at
    /// the start): a tool on this computer may follow what Haul does.
    pub live_debug: bool,
    /// Bytes per second over every transfer.
    pub speed: f64,
    pub max_total: usize,
    /// Global cap in bytes per second; 0 means none.
    pub rate: f64,
    pub proxy: bool,
    /// The addresses downloads go out through, for the status bar.
    pub pool: PoolView,
    /// The pool in words, and each source of addresses.
    pub pool_summary: PoolSummary,
    pub theme: Theme,
    pub watch_clipboard: bool,
    /// Removing a finished download moves its file to the [`BIN`].
    pub recycle_on_remove: bool,
    /// Dropped links and files are added at once, without the Add dialog.
    pub skip_add_dialog: bool,
    /// [`BIN`], for the views to name it.
    pub bin: &'static str,
    /// Moves whenever a setting changes, so views can fetch them again.
    pub config_version: u64,
    /// Why the settings file on disk is not in effect.
    pub config_error: Option<String>,
    pub download_dir: String,
    pub data_dir: String,
    /// The settings file, when the engine was started from one.
    pub config_file: Option<String>,
    /// The hosts that take an account, and what each asks for.
    pub accounts: Vec<hosts::AccountForm>,
    /// Getting a new address from the router.
    pub reconnect: ReconnectView,
    /// VPN services whose servers join the proxies.
    pub services: ServicesView,
    /// A newer Haul, when GitHub has one.
    pub update: Option<crate::update::UpdateView>,
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct ItemView {
    pub id: String,
    pub name: String,
    pub package: String,
    pub status: RowState,
    pub error: String,
    pub size: u64,
    pub done: u64,
    pub speed: f64,
    pub host: String,
    /// Host of every mirror.
    pub mirrors: Vec<String>,
    /// The host the user picked to download it from, when they did.
    pub download_from: Option<String>,
    /// A copied page being looked at for links: in no list until it shows
    /// some ([`Engine::add_from_clipboard`]).
    pub tentative: bool,
    /// An anonymous same-wrapper link (or quarantined conflict) attached to a
    /// release's archive rather than shown as a top-level download row.
    pub unassigned: bool,
    /// A wrapper's file nothing named yet, whose page the desktop app opens
    /// out of sight to learn what it is ([`Engine::looks_up`]): in no list,
    /// as a page on trial, until it is named (and joins the same file on
    /// other hosts), found gone (and leaves), or its page told nothing.
    pub looking_up: bool,
    /// Of those, one whose page or host is being asked now, or is due to be:
    /// what the status bar counts as being checked.
    pub looking_now: bool,
    /// Its place among the pages waiting for Haul's browser, while it waits.
    pub queue: Option<InQueue>,
    /// Seconds until a waiting item may try again.
    pub wait: u64,
    /// Seconds until a failed item, or the page of one under Needs you, is
    /// tried again on its own; 0 when never.
    pub retry_in: u64,
    /// Mirrors a person has to open.
    pub open_urls: Vec<String>,
    /// Their hosts, in the same order.
    pub open_hosts: Vec<String>,
    /// Where the finished file was saved.
    pub path: Option<String>,
    /// Finished without downloading: the file was in the download folder.
    pub existing: bool,
    /// Comparing a file on disk with the host's checksum.
    pub verifying: Verifying,
    /// The wrapper it came from.
    pub source: Option<String>,
    /// Other wrappers that list it too.
    pub also_from: Vec<String>,
    /// Unpacking the archive in parts it is one of.
    pub extract: Extract,
    /// Why unpacking it failed.
    pub extract_error: String,
    /// How far unpacking is, between 0 and 1, while it runs.
    pub extract_progress: Option<f32>,
    /// The list it is in beside All downloads; none for a copied page on
    /// trial.
    pub list: Option<List>,
    /// Paused before any byte came: what a wrapper's files are until
    /// started.
    pub not_started: bool,
    /// The host it downloads from, or before it starts the one it would
    /// try first.
    pub shown_host: String,
    /// That host is a preferred one.
    pub preferred_host: bool,
    /// Other hosts that are on and could take over.
    pub other_hosts: usize,
    /// Its error without `shown_host`'s name in front.
    pub error_shown: String,
    /// What the row says after its host: why it failed, waits or wants a
    /// person, or what its host is slowing; empty for none.
    pub reason: String,
    /// Seconds until its page is passed again on its own while it waits for
    /// a person; 0 when never.
    pub again: u64,
    /// The hosts whose link failed for it, or says the file is gone: not among
    /// the hosts that could take over.
    pub failed_hosts: Vec<String>,
    /// Every one of its hosts says the file is no more: not tried again.
    pub gone: bool,
    /// The host limiting its download and why it stays there, for the row to
    /// say instead of a time left that means nothing.
    pub slowed: Option<String>,
    /// What its buttons do.
    pub commands: Vec<Command>,
    /// The key of the archive in parts it is one of.
    pub archive: Option<String>,
    /// The name of the wrapper it came from.
    pub source_name: Option<String>,
}

/// A wrapper link: a page or container of further links, which unwrapping
/// turns into files that wait for the user to start them.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct WrapperView {
    pub id: String,
    /// The link as added.
    pub url: String,
    pub host: String,
    /// The page's own name for what it holds, once unwrapped.
    pub title: Option<String>,
    pub package: String,
    pub status: WrapperState,
    pub error: String,
    /// Seconds until it is tried again.
    pub wait: u64,
    /// Seconds until a failed one, or the page of one waiting for a person,
    /// is tried again on its own; 0 when never.
    pub retry_in: u64,
    /// Pages a person has to open.
    pub open_urls: Vec<String>,
    /// Their hosts, in the same order.
    pub open_hosts: Vec<String>,
    /// What unwrapping found.
    pub found: Option<Found>,
    /// The hosts its links are on.
    pub hosts: Vec<String>,
    /// The wrapper it was found on (a paste a download page links).
    pub source: Option<String>,
    /// A paste that lists no links: on a card with others, a note.
    pub lists_nothing: bool,
    /// Its host says what it stands for is no more: not tried again.
    pub gone: bool,
    /// Its place among the pages waiting for Haul's browser, while it waits.
    pub queue: Option<InQueue>,
    /// Set aside unread: its gate did not pass by itself, and its release is
    /// whole without it.
    pub unread: bool,
}

/// A place in the queue of pages waiting for Haul's browser: 3rd of 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct InQueue {
    pub place: u32,
    pub of: u32,
}

/// A host's daily allowance at full speed, over the addresses it was asked
/// from.
#[derive(Debug, Clone, Serialize, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct QuotaView {
    /// Bytes per address per day at full speed.
    pub limit: u64,
    /// The least used of the addresses: what the next download gets.
    pub used: u64,
    /// Addresses past it, and the speed they get.
    pub slowed: usize,
    pub slowed_to: u64,
    /// Addresses it was asked from.
    pub known: usize,
}

/// Compact per-item transfer/extraction telemetry emitted on 1-second SSE
/// `progress` ticks so active downloads do not rebuild and re-serialize the
/// entire queue snapshot.
#[derive(Debug, Clone, Serialize, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct ItemProgress {
    pub id: String,
    pub done: u64,
    pub speed: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract_progress: Option<f32>,
}

/// Compact per-archive progress derived by the engine for SSE `progress` ticks
/// so the UI never duplicates archive progress calculations.
#[derive(Debug, Clone, Serialize, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct ArchiveProgress {
    pub key: String,
    pub done: u64,
    pub speed: f64,
    pub share: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract_progress: Option<f32>,
}

/// Compact per-host telemetry emitted on SSE `progress` ticks so the Hosts
/// view stays live during long downloads.
#[derive(Debug, Clone, Serialize, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct HostProgress {
    pub name: String,
    pub speed: f64,
    pub bytes: u64,
}

/// Lightweight telemetry tick streamed as SSE `progress` events while only
/// active transfers, extractions, or pass-queue wait times are changing.
#[derive(Debug, Clone, Serialize, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct ProgressTick {
    /// Structural state revision (`Snapshot::rev`) this tick applies to.
    pub rev: u64,
    /// Monotonically increasing sequence number for ordering ticks.
    pub seq: u64,
    pub speed: f64,
    /// Remaining bytes across active downloads (`Counts::left`).
    pub left: u64,
    pub oldest_pass_wait_secs: u64,
    pub items: Vec<ItemProgress>,
    pub archives: Vec<ArchiveProgress>,
    pub hosts: Vec<HostProgress>,
}

/// Cached O(k) basis built once per structural `rev` so 1-second
/// [`Engine::progress_tick`] calls only inspect actively downloading/extracting
/// items, their archives, and their hosts rather than scanning the full queue.
#[derive(Debug, Clone)]
pub(super) struct ProgressBasis {
    rev: u64,
    active_items: Vec<ActiveItemBasis>,
    active_archives: Vec<ActiveArchiveBasis>,
    active_hosts: Vec<String>,
    static_left: u64,
}

#[derive(Debug, Clone)]
struct ActiveItemBasis {
    id: String,
    extracting: bool,
    in_active_list: bool,
}

#[derive(Debug, Clone)]
struct ActiveArchiveBasis {
    key: String,
    first_id: String,
    complete: bool,
    size: u64,
    sized: bool,
    tally_done: usize,
    part_count: usize,
    static_done: u64,
    active_part_ids: Vec<String>,
    static_extract_progress: Option<f32>,
}

fn build_progress_basis(rev: u64, items: &[ItemView], archives: &[ArchiveView]) -> ProgressBasis {
    let mut active_items = Vec::new();
    let mut active_ids = HashSet::new();
    let mut host_seen = HashSet::new();
    let mut active_hosts = Vec::new();
    let mut static_left = 0u64;

    for it in items {
        let downloading = it.status == RowState::Downloading;
        let extracting = it.extract == Extract::Extracting;
        let in_active_list = it.list == Some(List::Active);
        if downloading || extracting {
            active_ids.insert(it.id.as_str());
            active_items.push(ActiveItemBasis {
                id: it.id.clone(),
                extracting,
                in_active_list,
            });
            if downloading && !it.host.is_empty() && host_seen.insert(it.host.as_str()) {
                active_hosts.push(it.host.clone());
            }
        } else if in_active_list {
            static_left = static_left.saturating_add(it.size.saturating_sub(it.done));
        }
    }

    let items_by_id: HashMap<&str, &ItemView> =
        items.iter().map(|it| (it.id.as_str(), it)).collect();
    let mut active_archives = Vec::new();
    for a in archives {
        let mut active_part_ids = Vec::new();
        let mut static_done = 0u64;
        let mut sized = true;
        for id in &a.ids {
            let Some(&part) = items_by_id.get(id.as_str()) else {
                continue;
            };
            if part.size == 0 && part.status != RowState::Done {
                sized = false;
            }
            if active_ids.contains(id.as_str()) {
                active_part_ids.push(id.clone());
            } else {
                let d = if part.status == RowState::Done {
                    part.size
                } else {
                    part.done
                        .min(if part.size > 0 { part.size } else { part.done })
                };
                static_done = static_done.saturating_add(d);
            }
        }
        if !active_part_ids.is_empty() {
            active_archives.push(ActiveArchiveBasis {
                key: a.key.clone(),
                first_id: a.ids.first().cloned().unwrap_or_default(),
                complete: a.complete,
                size: a.size,
                sized,
                tally_done: a.tally.done,
                part_count: a.ids.len(),
                static_done,
                active_part_ids,
                static_extract_progress: a.extract_progress,
            });
        }
    }

    ProgressBasis {
        rev,
        active_items,
        active_archives,
        active_hosts,
        static_left,
    }
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct HostView {
    pub name: String,
    pub active: usize,
    pub speed: f64,
    pub fails: u32,
    pub ok: u32,
    pub bytes: u64,
    /// Answered 403/451 through the proxy, so it may block VPN addresses.
    pub blocked: bool,
    pub route: Route,
    pub cooldown: u64,
    /// Subfolder of the download folder for its files; empty for none.
    pub folder: String,
    /// Where it stands among the preferred hosts, 0 being the first.
    pub preferred: Option<usize>,
    /// Turned off by the user: its links are never tried.
    pub disabled: bool,
    /// Its account isn't set ([`hosts::Known::last_resort`]): its links are
    /// used only when no other host has the file.
    pub needs_account: bool,
    /// Addresses it may be reached from: its slots and its learned limit
    /// count for each.
    pub exits: usize,
    /// What it allows at full speed per address today, when it says.
    pub quota: Option<QuotaView>,
    /// What a free user gets from it, where Haul knows.
    pub free: Option<hosts::Free>,
    /// The user set the account it takes, which may lift that.
    pub account: bool,
    /// For a host that gives no decent download without its account: whether
    /// the user has it used like any other host without one; `null` for
    /// every other host.
    pub accountless: Option<bool>,
    /// The most downloads it takes at once, learned when it refused one more
    /// than it was serving; `None` until it does.
    pub cap: Option<usize>,
    /// What the site is to Haul; a `site` is listed only when the user
    /// starred or switched it off.
    pub kind: SiteKind,
    /// The Hosts view lists it: any but a `site` the user gave no setting.
    pub listed: bool,
    /// The group the Hosts view shows it in: a host's `preferred` or
    /// `other` (on or off alike), or its kind for the others.
    pub group: HostGroup,
    /// It can trade places with another preferred host.
    pub movable: bool,
}

fn quota_view(quotas: impl Iterator<Item = hosts::Allowance>) -> Option<QuotaView> {
    let quotas: Vec<_> = quotas.collect();
    let first = quotas.first()?;
    Some(QuotaView {
        limit: first.limit,
        used: quotas.iter().map(|q| q.used).min().unwrap_or(0),
        slowed: quotas.iter().filter(|q| q.slowed()).count(),
        slowed_to: first.slowed_to,
        known: quotas.len(),
    })
}

/// Where download `it` stands, as the views show it; `passing`: the desktop
/// app passes its page first ([`Engine::passing`]).
fn row_state(it: &Item, passing: bool) -> RowState {
    match it.status {
        Status::Queued if !it.probed => RowState::Checking,
        Status::Captcha if passing => RowState::Passing,
        // Haul's browser failed, or its page has tries of its own left: it
        // waits to try again, nobody's job yet.
        Status::Captcha if matches!(it.trouble, Trouble::Browser(_)) || tries_left(it) => {
            RowState::Waiting
        }
        other => other.into(),
    }
}

/// A page that wanted a person and has tries of its own left: nobody was
/// told, and nobody is asked yet (plan FLOW-01).
fn tries_left(it: &Item) -> bool {
    it.page_wants_person() && !it.told_person && it.retry_at.is_some()
}

fn wrapper_state(it: &Item, passing: bool) -> WrapperState {
    match it.status {
        Status::Queued | Status::Resolving | Status::Downloading => WrapperState::Unwrapping,
        // A page or paste behind Cloudflare's check, say.
        Status::Captcha if passing => WrapperState::Passing,
        Status::Captcha if matches!(it.trouble, Trouble::Browser(_)) || tries_left(it) => {
            WrapperState::Waiting
        }
        Status::Captcha => WrapperState::Captcha,
        Status::Waiting => WrapperState::Waiting,
        Status::Paused => WrapperState::Paused,
        Status::Error => WrapperState::Error,
        Status::Done => WrapperState::Done,
    }
}

/// One row as debug mode's status signals name it ([`Engine::row_changes`]).
#[derive(Debug)]
pub struct RowStatus {
    /// `item` or `wrapper`.
    pub row: &'static str,
    pub id: String,
    pub name: String,
    /// Its state, as the views name it.
    pub state: &'static str,
    pub error: String,
}

/// What [`Engine::row_changes`] found.
#[derive(Debug, Default)]
pub struct RowChanges {
    /// Rows whose state differs from before, with the state they had (none
    /// for a row that is new).
    pub changed: Vec<(RowStatus, Option<&'static str>)>,
    /// Rows taken off the list: id, name and the state they had.
    pub removed: Vec<(String, String, &'static str)>,
}

impl Engine {
    /// The rows whose state differs from `before` (each row's state and name,
    /// by id), with `before` brought up to date. Nothing is copied for a row
    /// that did not change, so this costs little on every state change.
    pub fn row_changes(&self, before: &mut HashMap<String, (&'static str, String)>) -> RowChanges {
        let st = self.lock();
        let now = Instant::now();
        let mut out = RowChanges::default();
        for it in st.items.values() {
            let passing = self.passing(&st, it, now);
            let state = if it.wrapper {
                wrapper_state(it, passing).as_str()
            } else if self.look_up_page(&st, it).is_some() {
                // In no list until its page says what it is.
                "looking_up"
            } else {
                row_state(it, passing).as_str()
            };
            let was = before.get(&it.id).map(|(s, _)| *s);
            if was == Some(state) {
                continue;
            }
            let name = if it.wrapper {
                it.title
                    .clone()
                    .or_else(|| it.mirrors.first().map(|m| m.url.clone()))
                    .unwrap_or_default()
            } else {
                display_name(it)
            };
            before.insert(it.id.clone(), (state, name.clone()));
            out.changed.push((
                RowStatus {
                    row: if it.wrapper { "wrapper" } else { "item" },
                    id: it.id.clone(),
                    name,
                    state,
                    error: it.error.clone(),
                },
                was,
            ));
        }
        // Every row on the list is in `before` now: more there means some went.
        if before.len() > st.items.len() {
            before.retain(|id, (state, name)| {
                let kept = st.items.contains_key(id);
                if !kept {
                    out.removed.push((id.clone(), std::mem::take(name), *state));
                }
                kept
            });
        }
        out
    }

    pub fn snapshot(&self) -> Snapshot {
        let st = self.lock();
        let rev = *self.0.version.borrow();
        let cfg = self.cfg();
        let reconnect = self.reconnect_view_in(&st);
        let services = self.services_view_in(&st);
        let pages = self.pages_pass();
        let pool = {
            let proxies = cfg.proxy_pool().len();
            let vpn = if cfg.use_proxy {
                st.services.proxies.len()
            } else {
                0
            };
            PoolView {
                line: proxies + vpn == 0 || cfg.proxy_with_direct,
                proxies,
                vpn,
                on: cfg.use_proxy,
            }
        };
        let pool_summary = views::pool(
            &cfg,
            pool,
            views::VpnFound {
                servers: services.nordvpn.len(),
                error: services.error.clone(),
            },
        );
        let now = Instant::now();
        let has_proxy = self.clients().proxies().next().is_some();
        let wait = |it: &Item| {
            it.not_before
                .map_or(0, |t| t.saturating_duration_since(now).as_secs())
        };
        let retry_in = |it: &Item| {
            it.retry_at
                .map_or(0, |t| t.saturating_duration_since(now).as_secs().max(1))
        };
        let open_urls = |it: &Item| -> Vec<String> {
            it.mirrors
                .iter()
                .filter(|m| it.manual_urls.contains(m.as_str()))
                .map(|m| m.url.clone())
                .collect()
        };
        let open_hosts = |it: &Item| -> Vec<String> {
            it.mirrors
                .iter()
                .filter(|m| it.manual_urls.contains(m.as_str()))
                .map(|m| m.host.to_string())
                .collect()
        };
        let passing = |it: &Item| self.passing(&st, it, now);
        // A link a source listed that nobody named yet is no row to show:
        // it waits on its set, counted on the card, until a host names it
        // or it is found gone (plan MODEL-09).
        // A file nobody started every link of which is gone is no failed
        // download: a missing part of its archive, or a note on the card
        // when its whole cut is gone (plan LOOK-06).
        let dead = |it: &Item| !it.wrapper && it.unstarted && it.done == 0 && all_gone(it);
        let looking_up = |it: &Item| {
            self.look_up_page(&st, it).is_some()
                || unplaced(it)
                    && it
                        .mirrors
                        .iter()
                        .any(|m| hosts::tells_size(m) || st.passes(m) && self.pages_pass())
        };
        let of = st.pass_queue.len() as u32;
        let queue = |it: &Item| {
            let at = st.pass_queue.iter().position(|(id, _, _)| *id == it.id)?;
            Some(InQueue {
                place: at as u32 + 1,
                of,
            })
        };
        let wrappers: Vec<WrapperView> = st
            .items
            .values()
            .filter(|it| it.wrapper)
            .map(|it| {
                let mut view = WrapperView {
                    id: it.id.clone(),
                    url: it
                        .mirrors
                        .first()
                        .map(|m| m.url.clone())
                        .unwrap_or_default(),
                    host: it
                        .mirrors
                        .first()
                        .map(|m| m.host.to_string())
                        .unwrap_or_default(),
                    title: it.title.clone(),
                    package: it.package.clone(),
                    status: wrapper_state(it, passing(it)),
                    source: it.source.clone(),
                    lists_nothing: it.trouble == Trouble::ListsNothing,
                    gone: all_gone(it),
                    error: it.error.clone(),
                    wait: wait(it),
                    retry_in: retry_in(it),
                    open_urls: open_urls(it),
                    open_hosts: open_hosts(it),
                    found: it.found,
                    hosts: it.found_hosts.clone(),
                    queue: queue(it),
                    unread: it.unread,
                };
                if !it.page_wants_person()
                    && matches!(
                        it.status,
                        Status::Captcha | Status::Queued | Status::Waiting
                    )
                    && let Some(until) = st.filecrypt.held(&view.url, now)
                {
                    view.status = WrapperState::Waiting;
                    if !view.error.contains("429") {
                        view.error =
                            "Filecrypt is temporarily limiting requests from this address.".into();
                    }
                    view.wait = view.wait.max(until.duration_since(now).as_secs().max(1));
                }
                view
            })
            .collect();
        let unpacked = self.unpack_progress();
        let in_sets = unpack::archives(&st.items);
        let unassigned = super::unassigned_archives(&st, &cfg, &in_sets);
        let items: Vec<ItemView> = st
            .items
            .values()
            .filter(|it| !it.wrapper)
            .map(|it| {
                let is_unassigned = unassigned.contains_key(&it.id);
                ItemView {
                    id: it.id.clone(),
                    name: display_name(it),
                    package: it.package.clone(),
                    status: row_state(it, passing(it)),
                    error: it.error.clone(),
                    size: it.size,
                    done: it.done,
                    speed: it.speed,
                    host: it.host.clone(),
                    mirrors: it.mirrors.iter().map(|m| m.host.to_string()).collect(),
                    wait: wait(it),
                    retry_in: retry_in(it),
                    open_urls: open_urls(it),
                    open_hosts: open_hosts(it),
                    path: it.path.clone(),
                    existing: it.existing,
                    verifying: it.verifying,
                    source: it.source.clone(),
                    also_from: it.also_from.clone(),
                    extract: it.extract,
                    extract_error: it.extract_error.clone(),
                    extract_progress: unpacked.filter(|_| it.extract == Extract::Extracting),
                    list: None,
                    not_started: false,
                    shown_host: String::new(),
                    preferred_host: false,
                    other_hosts: 0,
                    error_shown: String::new(),
                    reason: String::new(),
                    again: 0,
                    failed_hosts: it
                        .failed
                        .iter()
                        .chain(&it.gone)
                        .map(|m| hosts::host_of(m))
                        .collect(),
                    gone: all_gone(it),
                    slowed: it.slowed.as_ref().map(|s| {
                        let by = if s.sure { "Slowed by" } else { "Slow from" };
                        format!("{by} {}: {}", s.host, s.why)
                    }),
                    commands: Vec::new(),
                    archive: None,
                    source_name: None,
                    download_from: it.prefer.clone(),
                    tentative: it.tentative
                        || being_read(it)
                        || looking_up(it)
                        || dead(it)
                        || is_unassigned,
                    unassigned: is_unassigned,
                    looking_up: looking_up(it),
                    looking_now: self.look_up_page(&st, it).is_some(),
                    queue: queue(it),
                }
            })
            .collect();
        // Roll up unassigned copies per (archive, host, conflict) so each host
        // appears once under its archive rather than as N top-level URL or
        // Failed rows.
        let mut unassigned_groups: HashMap<(String, String, bool), Vec<&Item>> = HashMap::new();
        for it in st.items.values() {
            if let Some(archive_key) = unassigned.get(&it.id) {
                let host = it
                    .mirrors
                    .first()
                    .map(|m| m.host.to_string())
                    .unwrap_or_default();
                unassigned_groups
                    .entry((archive_key.clone(), host, it.conflict))
                    .or_default()
                    .push(it);
            }
        }
        let mut unassigned_by_archive: HashMap<String, Vec<views::UnassignedHost>> = HashMap::new();
        for ((archive_key, host, is_conflict), group) in unassigned_groups {
            let total = group.len();
            let gone_count = group
                .iter()
                .filter(|it| {
                    all_gone(it)
                        || (it.status == Status::Error
                            && !it.mirrors.is_empty()
                            && it.mirrors.iter().all(|m| it.failed.contains(m.as_str())))
                })
                .count();
            let checking_any = group.iter().any(|it| !it.probed || looking_up(it));
            let gated_any = group
                .iter()
                .any(|it| matches!(it.trouble, Trouble::Needs(_)) || it.status == Status::Captcha);
            let state = if is_conflict {
                views::UnassignedState::Conflict
            } else if gone_count == total {
                views::UnassignedState::Dead
            } else if checking_any {
                views::UnassignedState::Checking
            } else if gated_any {
                views::UnassignedState::Gated
            } else {
                views::UnassignedState::Unidentified
            };
            let first_err = group
                .iter()
                .find(|it| !it.error.is_empty())
                .map(|it| views::without_host(&it.error, &host))
                .unwrap_or_default();
            let reason = match state {
                views::UnassignedState::Conflict
                | views::UnassignedState::Dead
                | views::UnassignedState::Gated => first_err,
                views::UnassignedState::Checking | views::UnassignedState::Unidentified => {
                    if gone_count > 0 {
                        format!("{gone_count} of {total} gone")
                    } else {
                        String::new()
                    }
                }
            };
            unassigned_by_archive
                .entry(archive_key)
                .or_default()
                .push(views::UnassignedHost {
                    host,
                    links: total,
                    ids: group.iter().map(|it| it.id.clone()).collect(),
                    state,
                    reason,
                });
        }
        let state_rank = |s: views::UnassignedState| match s {
            views::UnassignedState::Conflict => 0u8,
            views::UnassignedState::Checking => 1,
            views::UnassignedState::Unidentified => 2,
            views::UnassignedState::Gated => 3,
            views::UnassignedState::Dead => 4,
        };
        for list in unassigned_by_archive.values_mut() {
            list.sort_by(|a, b| {
                state_rank(a.state)
                    .cmp(&state_rank(b.state))
                    .then(a.host.cmp(&b.host))
            });
        }
        let route = |name: &str| {
            st.routes.get(name).copied().unwrap_or(if has_proxy {
                Route::Proxy
            } else {
                Route::Direct
            })
        };
        let unmeasured = HostStats::new();
        let host_view = |name: &str, stats: Option<&HostStats>| {
            let exits = self.exits_for(name, &st);
            let lane = |e: &Exit| st.lanes.get(name, *e);
            let cap = st.lanes_of(name).filter_map(|l| l.cap).min();
            // Waiting only when every address it may use was asked to.
            let cooldown = exits
                .iter()
                .map(|e| {
                    lane(e)
                        .and_then(|l| l.cooldown)
                        .map_or(0, |c| c.saturating_duration_since(now).as_secs())
                })
                .min()
                .unwrap_or(0);
            let h = stats.unwrap_or(&unmeasured);
            HostView {
                name: name.to_string(),
                active: st.lanes_of(name).map(|l| l.active).sum(),
                speed: h.ema,
                fails: h.fails,
                ok: h.ok,
                bytes: h.bytes,
                blocked: h.blocked,
                route: route(name),
                cooldown,
                folder: cfg.folder_for(name).display().to_string(),
                preferred: cfg.preference(name),
                disabled: cfg.is_disabled(name),
                needs_account: hosts::known(name).is_some_and(|k| k.last_resort(&cfg, pages)),
                cap,
                quota: quota_view(exits.iter().filter_map(|e| lane(e).and_then(|l| l.quota))),
                free: hosts::known(name)
                    .map(|k| k.free)
                    .filter(|f| *f != hosts::Free::default()),
                account: hosts::known(name).is_some_and(|k| k.has_account(&cfg)),
                accountless: hosts::known(name)
                    .filter(|k| k.needs_account)
                    .map(|_| cfg.is_accountless(name)),
                exits: exits.len(),
                kind: views::site_kind(name),
                listed: true,
                group: HostGroup::Other,
                movable: false,
            }
        };
        let mut hosts: Vec<HostView> = st
            .hosts
            .iter()
            .map(|(name, h)| host_view(name, Some(h)))
            .collect();
        // A host shows before Haul has reached it when it is preferred or
        // turned off, so the choice can be seen and changed, and when a
        // download or a wrapper has a link on it, so it can be turned off
        // before it is tried.
        let mut shown: HashSet<String> = hosts.iter().map(|h| h.name.clone()).collect();
        let mut more = |name: &str| {
            if !name.is_empty() && !shown.contains(name) {
                shown.insert(name.to_string());
                hosts.push(host_view(name, None));
            }
        };
        for h in cfg.preferred_hosts.iter().chain(&cfg.disabled_hosts) {
            more(&h.to_ascii_lowercase());
        }
        for it in st.items.values() {
            for m in &it.mirrors {
                more(&m.host);
            }
        }
        // Every site Haul knows, so one can be set up before a link is on it.
        for name in hosts::known_sites() {
            more(&name);
        }
        // Any other site (a page, or a host Haul has no code for) is used
        // without a setting of its own, so the Hosts view does not list it:
        // only one the user gave one (a star, the switch, a folder,
        // a route) shows, to be changed back.
        let set = |name: &str| cfg.folders.contains_key(name) || st.routes.contains_key(name);
        for h in &mut hosts {
            h.listed =
                h.kind != SiteKind::Site || h.disabled || h.preferred.is_some() || set(&h.name);
        }
        // File hosts first: the preferred ones in their order, then the rest
        // by name, those used only when no other has the file after them and
        // those turned off last; then the other groups by their names, those
        // turned off last.
        hosts.sort_by(|a, b| {
            let rank = |h: &HostView| h.preferred.unwrap_or(usize::MAX);
            views::group_kind(a)
                .cmp(&views::group_kind(b))
                .then_with(|| rank(a).cmp(&rank(b)))
                .then_with(|| a.disabled.cmp(&b.disabled))
                .then_with(|| a.needs_account.cmp(&b.needs_account))
                .then_with(|| a.name.cmp(&b.name))
        });
        // Each card's notes: a cut of its release every link of which is
        // gone (plan CARD-05), and any dead unassigned host copy rolled up per
        // (release, host), by the card's first wrapper.
        let release_of: HashMap<String, String> = wrappers
            .iter()
            .map(|w| (w.id.clone(), super::friction::release_of(&st.items, &w.id)))
            .collect();
        let archive_root: HashMap<String, String> = in_sets
            .iter()
            .filter_map(|set| {
                let first = set.ids.first()?;
                Some((
                    set.key.clone(),
                    super::friction::release_of(&st.items, first),
                ))
            })
            .collect();
        let roots: HashSet<&String> = release_of.values().collect();
        let mut cards_of: HashMap<String, (Option<views::CardSummary>, Vec<views::HostParts>)> =
            HashMap::new();
        let notes: HashMap<String, Vec<String>> = roots
            .into_iter()
            .map(|root| {
                let root = root.clone();
                let plan = super::release_plan(&st, &cfg, &root);
                let (summary, hosts, only_off) = card_of_release(&st, &cfg, &root, &plan);
                let live_hosts: HashSet<&str> = hosts
                    .iter()
                    .filter(|h| h.alive > 0)
                    .map(|h| h.host.as_str())
                    .collect();
                let mut dead_host_notes: Vec<String> = Vec::new();
                for (archive_key, groups) in &unassigned_by_archive {
                    if archive_root.get(archive_key).map(String::as_str) != Some(root.as_str()) {
                        continue;
                    }
                    for g in groups {
                        if g.state == views::UnassignedState::Dead
                            && !live_hosts.contains(g.host.as_str())
                        {
                            let short = g.host.rsplit_once('.').map_or(g.host.as_str(), |(n, _)| n);
                            let note = if g.links > 1 {
                                format!("{short} copy is gone ({} links)", g.links)
                            } else {
                                format!("{short} copy is gone")
                            };
                            if !dead_host_notes.contains(&note) {
                                dead_host_notes.push(note);
                            }
                        }
                    }
                }
                cards_of.insert(root.clone(), (summary, hosts));
                let mut notes: Vec<String> = Vec::new();
                if only_off {
                    notes.push("only switched-off hosts have these files".into());
                }
                let gone: Vec<String> = plan
                    .dead_splits()
                    .map(|split| {
                        // A host by its name alone, as a person says it.
                        let hosts: Vec<&str> = split
                            .hosts
                            .iter()
                            .map(|h| h.rsplit_once('.').map_or(h.as_str(), |(n, _)| n))
                            .collect();
                        format!(
                            "another copy, {} parts on {}, is gone",
                            split.parts,
                            hosts.join(" and ")
                        )
                    })
                    .collect();
                notes.extend(gone);
                notes.extend(dead_host_notes);
                (root, notes)
            })
            .collect();
        let (paused, max_total) = (st.paused, st.max_total);
        // How long the longest-waiting visible queued pass has waited (issue #83).
        // Background lookups excluded so this matches `Counts.passing.queued`.
        let oldest_pass_wait = st
            .pass_queue
            .iter()
            .filter(|(id, _, _)| {
                st.items
                    .get(id)
                    .is_some_and(|it| it.wrapper || !looking_up(it))
            })
            .map(|(_, _, since)| since.elapsed())
            .max()
            .unwrap_or_default();
        // What follows only reads the views built above.
        drop(st);
        let mut items = items;
        views::hosts(&mut hosts);
        views::items(&mut items, &hosts, &wrappers, cfg.recycle_on_remove);
        let mut archives = views::archives(&mut items, &hosts, in_sets);
        for a in &mut archives {
            if let Some(groups) = unassigned_by_archive.remove(&a.key) {
                a.unassigned = groups;
            }
        }
        let mut wrapper_cards = views::wrapper_cards(&wrappers, &items);
        for card in &mut wrapper_cards {
            let root = card.ids.first().and_then(|id| release_of.get(id));
            card.notes = root.and_then(|r| notes.get(r)).cloned().unwrap_or_default();
            if let Some((summary, hosts)) = root.and_then(|r| cards_of.get(r)) {
                card.summary = summary.clone();
                card.host_parts = hosts.clone();
            }
        }
        let counts = views::counts(&items, &wrappers, &wrapper_cards, paused, oldest_pass_wait);
        let basis = build_progress_basis(rev, &items, &archives);
        if *self.0.version.borrow() == rev {
            *crate::lock::held(&self.0.progress_basis) = Some(basis);
        }
        Snapshot {
            rev,
            speed: items.iter().map(|i| i.speed).sum(),
            items,
            archives,
            wrappers,
            wrapper_cards,
            counts,
            hosts,
            paused,
            live_debug: crate::debug::enabled(),
            max_total,
            rate: self.0.limiter.rate(),
            proxy: has_proxy,
            pool,
            pool_summary,
            theme: cfg.theme,
            watch_clipboard: cfg.watch_clipboard,
            recycle_on_remove: cfg.recycle_on_remove,
            skip_add_dialog: cfg.skip_add_dialog,
            bin: BIN,
            config_version: *self.0.config_version.borrow(),
            config_error: crate::lock::held(&self.0.config_error).clone(),
            download_dir: self.download_dir().display().to_string(),
            data_dir: self.0.data_dir.display().to_string(),
            config_file: self.0.config_path.as_ref().map(|p| p.display().to_string()),
            accounts: hosts::account_forms(&cfg),
            reconnect,
            services,
            update: crate::lock::held(&self.0.update)
                .as_ref()
                .map(crate::update::Update::view),
        }
    }

    /// Lightweight telemetry snapshot of only actively downloading/extracting
    /// items, their affected archives and hosts, remaining bytes, and visible
    /// pass-queue wait time, avoiding a full [`Snapshot`] rebuild and O(N)
    /// queue scan on 1-second progress ticks.
    pub fn progress_tick(&self) -> ProgressTick {
        let mut basis = loop {
            let rev = *self.0.version.borrow();
            let cached = crate::lock::held(&self.0.progress_basis)
                .as_ref()
                .filter(|b| b.rev == rev)
                .cloned();
            if let Some(b) = cached {
                break b;
            }
            let snap = self.snapshot();
            let b = build_progress_basis(snap.rev, &snap.items, &snap.archives);
            if *self.0.version.borrow() == snap.rev {
                break b;
            }
        };

        let st = loop {
            let st = self.lock();
            let rev = *self.0.version.borrow();
            if rev == basis.rev {
                break st;
            }
            drop(st);
            let snap = self.snapshot();
            basis = build_progress_basis(snap.rev, &snap.items, &snap.archives);
        };
        let rev = basis.rev;
        let seq = self.0.progress_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let unpacked = self.unpack_progress();
        let mut items = Vec::with_capacity(basis.active_items.len());
        let mut speed = 0.0;
        let mut left = basis.static_left;
        for ab in &basis.active_items {
            let Some(it) = st.items.get(&ab.id) else {
                continue;
            };
            speed += it.speed;
            if ab.in_active_list {
                left = left.saturating_add(it.size.saturating_sub(it.done));
            }
            items.push(ItemProgress {
                id: it.id.clone(),
                done: it.done,
                speed: it.speed,
                extract_progress: unpacked
                    .filter(|_| ab.extracting && it.extract == Extract::Extracting),
            });
        }

        let mut archives = Vec::with_capacity(basis.active_archives.len());
        for arc in &basis.active_archives {
            let mut done = arc.static_done;
            let mut arc_speed = 0.0;
            for pid in &arc.active_part_ids {
                let Some(it) = st.items.get(pid) else {
                    continue;
                };
                arc_speed += it.speed;
                let part_done = if it.status == Status::Done {
                    it.size
                } else {
                    it.done.min(if it.size > 0 { it.size } else { it.done })
                };
                done = done.saturating_add(part_done);
            }
            let share = if arc.sized && arc.size > 0 {
                done as f64 / arc.size as f64
            } else if arc.part_count > 0 {
                arc.tally_done as f64 / arc.part_count as f64
            } else {
                0.0
            };
            let extract_progress = if arc.complete {
                st.items
                    .get(&arc.first_id)
                    .and_then(|it| unpacked.filter(|_| it.extract == Extract::Extracting))
            } else {
                arc.static_extract_progress
            };
            archives.push(ArchiveProgress {
                key: arc.key.clone(),
                done,
                speed: arc_speed,
                share,
                extract_progress,
            });
        }

        let mut hosts = Vec::with_capacity(basis.active_hosts.len());
        for name in &basis.active_hosts {
            if let Some(h) = st.hosts.get(name) {
                hosts.push(HostProgress {
                    name: name.clone(),
                    speed: h.ema,
                    bytes: h.bytes,
                });
            }
        }

        let looking_up = |it: &Item| {
            self.look_up_page(&st, it).is_some()
                || unplaced(it)
                    && it
                        .mirrors
                        .iter()
                        .any(|m| hosts::tells_size(m) || st.passes(m) && self.pages_pass())
        };
        let oldest_pass_wait_secs = st
            .pass_queue
            .iter()
            .filter(|(id, _, _)| {
                st.items
                    .get(id)
                    .is_some_and(|it| it.wrapper || !looking_up(it))
            })
            .map(|(_, _, since)| since.elapsed().as_secs())
            .max()
            .unwrap_or(0);
        ProgressTick {
            rev,
            seq,
            speed,
            left,
            oldest_pass_wait_secs,
            items,
            archives,
            hosts,
        }
    }
}

/// Whether every link of `it` is gone for good.
fn all_gone(it: &Item) -> bool {
    !it.mirrors.is_empty() && it.mirrors.iter().all(|m| it.gone.contains(m.as_str()))
}

/// Whether `it` is a pasted web page not read yet: it may turn out a wrapper
/// or a file, so it waits in no list, or it would flash through the downloads
/// on its way to the wrappers.
/// What release `root`'s card says of it: its summary, each host's worth,
/// and whether only switched-off hosts have live links to its files.
pub(super) fn card_of_release(
    st: &super::State,
    cfg: &crate::Config,
    root: &str,
    plan: &super::identity::Plan,
) -> (Option<views::CardSummary>, Vec<views::HostParts>, bool) {
    let sets = unpack::archives(&st.items);
    let unassigned = super::unassigned_archives(st, cfg, &sets);
    let rows: Vec<&Item> = st
        .items
        .values()
        .filter(|it| !it.wrapper && !it.tentative && !unassigned.contains_key(&it.id))
        .filter(|it| super::friction::release_of(&st.items, &it.id) == root)
        .filter(|it| !(it.unstarted && it.done == 0 && all_gone(it)))
        .collect();
    // What the sources marked offline, by link.
    let offline: HashSet<&str> = st
        .items
        .values()
        .filter(|w| w.wrapper && super::friction::release_of(&st.items, &w.id) == root)
        .flat_map(|w| &w.listing)
        .filter(|l| l.listed_alive == Some(false))
        .flat_map(|l| l.urls.iter().map(String::as_str))
        .collect();
    let mut hosts: Vec<views::HostParts> = Vec::new();
    for it in &rows {
        for m in &it.mirrors {
            let at = match hosts.iter().position(|h| h.host == *m.host) {
                Some(at) => at,
                None => {
                    hosts.push(views::HostParts {
                        host: m.host.to_string(),
                        alive: 0,
                        gone: 0,
                        listed_offline: 0,
                        off: cfg.is_disabled(&m.host),
                    });
                    hosts.len() - 1
                }
            };
            let h = &mut hosts[at];
            if it.gone.contains(m.as_str()) {
                h.gone += 1;
            } else {
                h.alive += 1;
            }
            if offline.contains(m.as_str()) {
                h.listed_offline += 1;
            }
        }
    }
    let live_on = hosts.iter().filter(|h| !h.off && h.alive > 0).count();
    let only_off = !rows.is_empty() && live_on == 0 && hosts.iter().any(|h| h.off && h.alive > 0);
    if rows.is_empty() {
        return (None, hosts, false);
    }
    let main = plan.main.map_or(plan.sets.first(), |m| plan.sets.get(m));
    let (parts, ids): (u32, Vec<&str>) = match main {
        Some(set) if plan.sets.len() == 1 || plan.main.is_some() => {
            (set.parts, set.ids.iter().map(String::as_str).collect())
        }
        _ => (0, rows.iter().map(|it| it.id.as_str()).collect()),
    };
    let bytes = ids
        .iter()
        .filter_map(|id| st.items.get(*id))
        .map(|it| it.size)
        .fold(0u64, u64::saturating_add);
    let summary = views::CardSummary {
        parts,
        files: ids.len(),
        bytes,
        hosts: live_on,
    };
    (Some(summary), hosts, only_off)
}

/// A wrapper's link not started that nothing has named yet: in no list
/// while a host or its page may still name it.
fn unplaced(it: &Item) -> bool {
    !it.wrapper && it.unstarted && it.name.is_none() && it.source.is_some() && it.done == 0
}

fn being_read(it: &Item) -> bool {
    it.status == Status::Queued
        && !it.probed
        && !it.wrapper
        && it
            .mirrors
            .first()
            .is_some_and(|url| hosts::is_web_page(url) && !hosts::is_download_link(url))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Options};

    #[tokio::test]
    async fn guarded_anonymous_parts_are_matched_by_name_in_reverse_order() {
        use crate::engine::Browsing;
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start(Options {
            data_dir: dir.path().join("data"),
            download_dir: Some(dir.path().join("dl")),
            config: Some(Config::default()),
            recycle_bin: Some(dir.path().join("bin")),
        })
        .await
        .unwrap();
        engine.set_paused(true);
        engine.set_pages_pass(true);
        let idle = Browsing {
            out_of_sight: &[],
            with_person: &|_| false,
            has_page: &|_| false,
        };
        let mut probes = vec![];
        {
            let mut st = engine.lock();
            let mut root = Item::new(["https://site.example/release"], None, String::new());
            root.wrapper = true;
            root.status = Status::Done;
            let source = root.id.clone();
            st.items.insert(source.clone(), root);
            for part in 1..=2 {
                let name = format!("Example.part{part}.rar");
                for (page, label) in [
                    (format!("https://files.example/{name}"), Some(name)),
                    (format!("https://other.example/abc{part}"), None),
                ] {
                    let mut row = Item::new([page], label, String::new());
                    row.source = Some(source.clone());
                    row.unstarted = true;
                    row.status = Status::Paused;
                    row.probed = row.name.is_some();
                    if !row.probed {
                        probes.push((row.id.clone(), row.mirrors[0].clone()));
                    }
                    st.items.insert(row.id.clone(), row);
                }
            }
        }
        for (id, page) in probes {
            let now = Instant::now();
            engine
                .finish_probe(
                    id,
                    Some(page),
                    crate::hosts::Look::Guarded("Check".into()),
                    now,
                    now,
                )
                .await;
        }
        for _ in 0..2 {
            let (id, page) = engine.plan_passes(&idle).start.unwrap();
            let run = engine.begin_page(&id, &page).unwrap();
            assert!(run.is_lookup());
            let part = if page.ends_with('1') { 2 } else { 1 };
            let file = crate::hosts::Entry {
                url: page,
                name: Some(format!("Example.part{part}.rar")),
                ..Default::default()
            };
            assert!(engine.page_files(&run, vec![file]).unwrap());
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while engine.snapshot().items.len() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for row in engine.snapshot().items {
            let other = if row.name == "Example.part1.rar" {
                "abc2"
            } else {
                "abc1"
            };
            assert!(
                engine.lock().items[&row.id]
                    .mirrors
                    .iter()
                    .any(|url| url.ends_with(other))
            );
            assert_eq!(row.done, 0);
        }
        assert!(engine.plan_passes(&idle).start.is_none());
        engine.shutdown().await;
    }

    /// A limit that never lifts: each wait is longer than the last, and after
    /// the row's tries it is the person's, with no pass of its own left.
    #[tokio::test]
    async fn a_lasting_captcha_limit_waits_longer_each_time_then_stops() {
        use crate::engine::{Browsing, PageResult};
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start(Options {
            data_dir: dir.path().join("data"),
            download_dir: Some(dir.path().join("dl")),
            config: Some(Config::default()),
            recycle_bin: Some(dir.path().join("bin")),
        })
        .await
        .unwrap();
        engine.set_paused(true);
        engine.set_pages_pass(true);
        let idle = Browsing {
            out_of_sight: &[],
            with_person: &|_| false,
            has_page: &|_| false,
        };
        let page = "https://filecrypt.cc/Container/AAAAAAAA.html".to_string();
        let row = {
            let mut st = engine.lock();
            let mut row = Item::new([page.clone()], None, String::new());
            row.wrapper = true;
            row.status = Status::Captcha;
            row.manual_urls.insert(page.clone());
            st.guarded.insert(page);
            let id = row.id.clone();
            st.items.insert(id.clone(), row);
            id
        };
        let refuse = |run: &crate::engine::PageRun| {
            engine.finish_page(run, PageResult::Later("CutCaptcha HTTP 429", Some(90)))
        };
        let mut waits = Vec::new();
        let mut told = 0;
        for _ in 0..20 {
            let Some((id, url)) = engine.plan_passes(&idle).start else {
                break;
            };
            let run = engine.begin_page(&id, &url).unwrap();
            told += u32::from(refuse(&run).unwrap());
            assert!(engine.plan_passes(&idle).start.is_none());
            let wait = engine.lock().filecrypt.pass_wait(Instant::now());
            waits.push((wait.as_secs_f64() / 90.0).round() as u64);
        }
        assert_eq!(waits, [1, 2, 4, 8], "in units of 90 seconds");
        assert_eq!(told, 1, "the person hears of it once");
        assert!(engine.lock().items[&row].page_wants_person());

        // Asked by hand, it has its tries again.
        engine.wrappers_action(
            std::slice::from_ref(&row),
            crate::engine::WrapperAction::Retry,
        );
        assert_eq!(engine.lock().items[&row].auto_retries, 0);
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn a_filecrypt_refusal_defers_the_other_browser_passes() {
        use crate::engine::{Browsing, PageResult};
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start(Options {
            data_dir: dir.path().join("data"),
            download_dir: Some(dir.path().join("dl")),
            config: Some(Config::default()),
            recycle_bin: Some(dir.path().join("bin")),
        })
        .await
        .unwrap();
        engine.set_paused(true);
        engine.set_pages_pass(true);
        let idle = Browsing {
            out_of_sight: &[],
            with_person: &|_| false,
            has_page: &|_| false,
        };
        {
            let mut st = engine.lock();
            for key in ["AAAAAAAA", "BBBBBBBB", "CCCCCCCC"] {
                let page = format!("https://filecrypt.cc/Container/{key}.html");
                let mut row = Item::new([page.clone()], None, String::new());
                row.wrapper = true;
                row.status = Status::Captcha;
                row.manual_urls.insert(page.clone());
                st.guarded.insert(page);
                st.items.insert(row.id.clone(), row);
            }
        }
        let (id, url) = engine.plan_passes(&idle).start.unwrap();
        let run = engine.begin_page(&id, &url).unwrap();
        engine
            .finish_page(&run, PageResult::Later("CutCaptcha HTTP 429", Some(60)))
            .unwrap();
        let held = engine.plan_passes(&idle);
        assert!(held.start.is_none());
        assert!(held.recheck_after.is_some());
        assert!(
            engine
                .snapshot()
                .wrappers
                .iter()
                .all(|w| w.status == WrapperState::Waiting && w.wait > 0)
        );
        engine.lock().filecrypt = Default::default();
        let (id, url) = engine.plan_passes(&idle).start.unwrap();
        let run = engine.begin_page(&id, &url).unwrap();
        engine
            .lock()
            .filecrypt
            .limited(Instant::now() - std::time::Duration::from_secs(91), 90);
        engine
            .finish_page(&run, PageResult::Failed("filecrypt.cc: answered Not Found"))
            .unwrap();
        let plan = engine.plan_passes(&idle);
        assert!(plan.start.is_none());
        assert!(plan.recheck_after.is_some());
        assert!(
            engine
                .snapshot()
                .wrappers
                .iter()
                .filter(|w| w.id != id)
                .all(|w| w.status == WrapperState::Waiting && w.wait > 0)
        );
        engine.lock().filecrypt.listed(&url);
        assert!(engine.plan_passes(&idle).start.is_some());
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn progress_tick_shares_rev_computes_archives_hosts_left_and_scales() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start(Options {
            data_dir: dir.path().join("data"),
            download_dir: Some(dir.path().join("dl")),
            config: Some(Config::default()),
            recycle_bin: Some(dir.path().join("bin")),
        })
        .await
        .unwrap();
        engine.set_paused(true);

        // Seed two parts of a multi-part archive plus 1,000 queued items.
        {
            let mut st = engine.lock();
            let mut p1 = Item::new(
                ["https://host.example/archive.part1.rar"],
                Some("archive.part1.rar".into()),
                String::new(),
            );
            p1.id = "p1".into();
            p1.size = 1000;
            p1.done = 200;
            p1.speed = 50.0;
            p1.host = "host.example".into();
            p1.status = Status::Downloading;

            let mut p2 = Item::new(
                ["https://host.example/archive.part2.rar"],
                Some("archive.part2.rar".into()),
                String::new(),
            );
            p2.id = "p2".into();
            p2.size = 1000;
            p2.done = 0;
            p2.status = Status::Queued;

            st.items.insert("p1".into(), p1);
            st.items.insert("p2".into(), p2);

            for i in 0..1000 {
                let id = format!("q-{i}");
                let mut q = Item::new(
                    [format!("https://other.example/file-{i}.bin")],
                    Some(format!("file-{i}.bin")),
                    String::new(),
                );
                q.id = id.clone();
                q.size = 100;
                q.status = Status::Queued;
                st.items.insert(id, q);
            }

            let h = st.host("host.example");
            h.bytes = 200;
            h.ema = 50.0;
            engine.touch(&mut st);
        }

        let snap = engine.snapshot();
        assert_eq!(snap.archives.len(), 1);
        assert_eq!(snap.counts.left, 1800 + 100_000);

        // Advance active transfer and host stats without bumping structural rev.
        {
            let mut st = engine.lock();
            let p1 = st.items.get_mut("p1").unwrap();
            p1.done = 600;
            p1.speed = 120.0;
            let h = st.host("host.example");
            h.bytes = 600;
            h.ema = 120.0;
        }

        let t1 = engine.progress_tick();
        assert_eq!(t1.rev, snap.rev);
        assert!(t1.seq >= 1);
        assert_eq!(t1.items.len(), 1);
        assert_eq!(t1.items[0].id, "p1");
        assert_eq!(t1.items[0].done, 600);
        assert_eq!(t1.items[0].speed, 120.0);
        assert_eq!(t1.archives.len(), 1);
        assert_eq!(t1.archives[0].done, 600);
        assert_eq!(t1.archives[0].speed, 120.0);
        assert!((t1.archives[0].share - 0.3).abs() < 1e-9);
        assert_eq!(t1.hosts.len(), 1);
        assert_eq!(t1.hosts[0].name, "host.example");
        assert_eq!(t1.hosts[0].bytes, 600);
        assert_eq!(t1.hosts[0].speed, 120.0);
        assert_eq!(t1.left, 1400 + 100_000);

        // Next tick has strictly higher seq.
        let t2 = engine.progress_tick();
        assert_eq!(t2.rev, snap.rev);
        assert!(t2.seq > t1.seq);

        // Structural transition (completing p1) advances rev so old ticks are rejected.
        {
            let mut st = engine.lock();
            let p1 = st.items.get_mut("p1").unwrap();
            p1.status = Status::Done;
            p1.done = 1000;
            p1.speed = 0.0;
            engine.touch(&mut st);
        }
        let snap2 = engine.snapshot();
        assert!(snap2.rev > snap.rev);
        assert!(snap2.rev > t2.rev);
        assert_eq!(snap2.counts.left, 1000 + 100_000);

        engine.shutdown().await;
    }
}
