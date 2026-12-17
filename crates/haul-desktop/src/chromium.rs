//! Hosts' pages passed in a full browser Haul drives over DevTools: Obscura
//! stealth when present (`HAUL_OBSCURA` or bundled `browser/obscura`), and a
//! single shared Chromium/Edge daemon (`haul_cdp::BrowserDaemon`) using
//! isolated `Target.createBrowserContext` contexts plus per-site JSON cookie
//! persistence (`haul_cdp::CookieJar`).
//!
//! Each pass runs as a lightweight Tokio task over a single multiplexed async
//! WebSocket (`haul_cdp::CdpSession`) with reader-task `Fetch` navigation and
//! adblock guarding, automatic dialog dismissal, and pure-CDP `DOM.*` probing.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use haul_cdp::{
    CancelSignal, CdpEvent, CdpSession, CheckboxGateState, DaemonConfig, EventInterest,
    FetchAction, OpenError, PassContext, probe,
};
use haul_core::{
    hosts,
    pass_ends::{Closed, Process},
    presser::{Candidate, Presser},
    walker::{Next, Step, WalkEnd, Walker},
};
use serde_json::{Value, json};
use tokio::sync::Notify;

/// Maximum concurrent isolated browser contexts hosted by one Chromium daemon.
const MAX_CONCURRENT_PASSES: usize = 6;

/// The browser to pass pages in first ([`browsers`]).
pub fn find() -> Option<PathBuf> {
    browsers().into_iter().next().map(|b| b.exe)
}

/// A browser to pass pages in.
#[derive(Debug, Clone)]
pub struct Found {
    /// `Bundled`, `Edge` or `Chrome`, or `HAUL_CHROMIUM` for the one it names.
    pub name: &'static str,
    pub exe: PathBuf,
}

/// Looks for a browser bundled alongside Haul's executable (under `browser/`
/// or `resources/browser/`).
fn bundled_browser() -> Option<Found> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    bundled_browser_in(&dir)
}

fn bundled_browser_in(dir: &Path) -> Option<Found> {
    let candidates: &[&str] = if cfg!(windows) {
        &[r"browser\chrome.exe", r"resources\browser\chrome.exe"]
    } else {
        &["browser/chrome", "resources/browser/chrome"]
    };
    candidates
        .iter()
        .map(|rel| dir.join(rel))
        .find(|p| p.is_file())
        .map(|exe| Found {
            name: "Bundled",
            exe,
        })
}

/// The browsers to pass pages in, the first first: `HAUL_CHROMIUM` alone
/// when set (any platform, for trying it out), else a bundled browser next
/// to Haul if present, then on Windows the Edge that comes with it and
/// Chrome, each where it is installed. A pass that keeps closing by itself
/// in the first is tried in the other ([`haul_core::pass_ends`]).
pub fn browsers() -> Vec<Found> {
    if let Some(path) = std::env::var_os("HAUL_CHROMIUM").map(PathBuf::from) {
        return path
            .is_file()
            .then_some(Found {
                name: "HAUL_CHROMIUM",
                exe: path,
            })
            .into_iter()
            .collect();
    }
    let mut found = Vec::new();
    if let Some(bundled) = bundled_browser() {
        found.push(bundled);
    }
    if !cfg!(windows) {
        return found;
    }
    let roots = ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"];
    let names = [
        ("Edge", r"Microsoft\Edge\Application\msedge.exe"),
        ("Chrome", r"Google\Chrome\Application\chrome.exe"),
    ];
    for &(name, exe) in &names {
        if let Some(exe) = roots
            .iter()
            .filter_map(|root| std::env::var_os(root).map(|r| PathBuf::from(r).join(exe)))
            .find(|p| p.is_file())
        {
            found.push(Found { name, exe });
        }
    }
    found
}

/// Lets the app stop a page being passed, and, in debug mode, see and ask
/// what it shows.
#[derive(Clone, Default)]
pub struct Handle {
    pub stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    /// Stopped because its row went or stopped waiting (removed, paused):
    /// nobody is asked about it.
    pub abandoned: Arc<AtomicBool>,
    /// What the pass is about, for debug mode: its page, daemon pid and the
    /// page's last message to Haul.
    pub info: Arc<Mutex<Value>>,
    /// Questions about the page for the pass to answer immediately
    /// ([`Handle::ask`]).
    asks: Arc<Mutex<Vec<Ask>>>,
    ask_notify: Arc<Notify>,
}

/// A question about the page, or a request of it.
struct Ask {
    what: PageAsk,
    reply: std::sync::mpsc::Sender<Result<Value, String>>,
}

/// What debug mode asks of a page being passed.
pub enum PageAsk {
    /// What it shows ([`LOOK`]), with a screenshot.
    Look,
    /// What a script run in it answers.
    Eval(String),
    /// A click, as a person's mouse makes it, in the middle of the first
    /// element a CSS selector finds.
    Click(String),
    /// The browser's cookies for the page, those its scripts cannot read
    /// included, and its user agent.
    Cookies,
}

impl Handle {
    /// Signals the running pass to stop immediately and wakes every stage
    /// awaiting cancellation.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.stop_notify.notify_waiters();
    }

    /// Cooperative cancellation signal shared with `haul-cdp` open/navigation
    /// and pass teardown stages.
    pub fn cancel_signal(&self) -> CancelSignal {
        CancelSignal::from_parts(Arc::clone(&self.stop), Arc::clone(&self.stop_notify))
    }

    /// Asks the pass ([`PageAsk`]), waking it immediately to answer.
    pub fn ask(&self, what: PageAsk) -> Result<Value, String> {
        let (reply, answer) = std::sync::mpsc::channel();
        haul_core::lock::held(&self.asks).push(Ask { what, reply });
        self.ask_notify.notify_one();
        answer
            .recv_timeout(Duration::from_secs(20))
            .map_err(|_| "the pass did not answer (it may have ended)".to_string())?
    }

    fn note(&self, key: &str, value: Value) {
        if let Value::Object(info) = &mut *haul_core::lock::held(&self.info) {
            info.insert(key.into(), value);
        }
    }
}

/// One file the page handed back, with the browser's cookies for its link.
#[derive(Debug)]
pub struct File {
    pub url: String,
    pub name: Option<String>,
    pub size: Option<u64>,
    pub cookie: Option<String>,
    /// What the link holds, when the page's script fetched it.
    pub body: Option<String>,
}

#[derive(Debug)]
pub enum Outcome {
    Named(String),
    WalkEnded(WalkEnd),
    Incomplete(haul_core::pass_ends::PageEnd),
    NoDirectFiles(haul_core::pass_ends::PageEnd),
    Files {
        files: Vec<File>,
        agent: Option<String>,
        /// On a wrapper's page Haul's own code reads, the parts of it that
        /// code reads, which stand in for the files when Haul finds what
        /// the page holds.
        page: Option<String>,
    },
    /// The page said its file is gone.
    Gone(String),
    /// The page says something that may not last: the mirror failed for now,
    /// nobody is asked.
    Failed(String),
    /// The page could not hand out its link this time, and maybe says how
    /// long its host limits this address.
    Later {
        reason: String,
        seconds: Option<u64>,
    },
    /// The browser is past the check in front of the page's site and got
    /// these cookies for it (`Set-Cookie` lines) as user agent `agent`:
    /// Haul reads the page itself with both ([`Pass::hand_clearance`]).
    Cleared {
        cookies: Vec<String>,
        agent: Option<String>,
    },
    /// The walked page went, by its own steps, to a page on a site Haul
    /// has code for (a wrapper, a host, a paste), or offers steps that link
    /// to such pages (a mirror index's hosts): Haul goes on from these
    /// addresses itself ([`Pass::walk`]).
    LedTo(Vec<String>),
    /// The page showed links Haul took ([`Pass::take_links`]).
    Listed,
    /// The page still wants someone after its time (its check asks for a
    /// box to tick): the pass ends, and the person opens the page in Haul.
    WantsPerson(Look),
    /// The page passed every check and showed nothing Haul took
    /// ([`Pass::ends_settled`]).
    Settled,
    /// The pass ended without the page's word: it was stopped, or the
    /// browser went away or closed the page.
    Closed(Closed),
}

pub struct Pass<'a> {
    pub exe: &'a Path,
    /// The row whose page it is, for the signals.
    pub item: &'a str,
    pub url: &'a str,
    /// Root directory for persisted per-site cookie JSON files and shared
    /// daemon browser profiles.
    pub profile_root: PathBuf,
    /// Haul's local SOCKS5 bridge to the proxy, for a proxied host.
    pub proxy: Option<SocketAddr>,
    /// Run in every page before its own scripts.
    pub scripts: &'a [&'a str],
    /// How long the page gets before it is taken to want a person.
    pub show_after: Duration,
    pub handle: Handle,
    pub lookup: bool,
    /// For a page that lists links: offered every address the page shows,
    /// and those written out in its text, as more appear; true once it took
    /// some, which ends the pass.
    pub take_links: Option<TakeLinks<'a>>,
    /// The pass ends as soon as the page settles past its checks without
    /// links Haul takes: on a paste, nothing more is coming.
    pub ends_settled: bool,
    /// How long after the pass starts before Haul's universal download-button
    /// presser may click a download button (`None` on wrappers, pastes, and
    /// link-listing pages; `Some(Duration::ZERO)` on hosts without a recipe;
    /// `Some(grace)` as a fallback on hosts with a recipe).
    pub press_download_after: Option<Duration>,
    /// The page is kept on the site it lands on: a page that is no host's own
    /// (a wrapper's, one behind a check), whose files are read off it rather
    /// than reached by going elsewhere.
    pub keep_to_site: bool,
    /// The pass ends as soon as the browser is past Cloudflare's check in
    /// front of the page's site, with the clearance it got
    /// ([`Outcome::Cleared`]): for a page Haul reads itself once it may.
    pub hand_clearance: bool,
    /// The page is on a site Haul has no code for, walked as a person would
    /// ([`haul_core::walker`]): its captcha waited for, its steps
    /// ("Continue", "Get Link", a download) pressed page after page, and
    /// let to another site only as a press's doing, until it shows links
    /// Haul takes, hands over a file or reaches a site Haul knows.
    pub walk: bool,
    /// Force the off-screen window mode even when headless mode is default
    /// (used to retry a Cloudflare Turnstile page that stalled headless).
    pub force_offscreen: bool,
}

/// Offered a page's addresses; true once it took some.
pub type TakeLinks<'a> = &'a (dyn Fn(&Shown) -> bool + Send + Sync);

/// What a page that lists links shows: every address on it, those written
/// out in its text, and its title.
#[derive(Debug, Default, PartialEq)]
pub struct Shown {
    pub links: Vec<String>,
    pub downloads: Vec<String>,
    pub text: Vec<String>,
    pub title: Option<String>,
}

/// On Windows, off-screen windows keep Cloudflare Turnstile passing by
/// itself while a shared daemon avoids launching a new window per link.
/// Opt into Chromium's windowless mode with `HAUL_BROWSER_MODE=headless`.
pub(super) fn headless() -> bool {
    cfg!(windows) && std::env::var("HAUL_BROWSER_MODE").as_deref() == Ok("headless")
}

/// Closes every shared browser daemon cleanly (called when the desktop app
/// exits or tests finish).
pub fn shutdown_pool() {
    haul_cdp::block_on(haul_cdp::shared_pool().shutdown_all());
}

/// Number of running shared browser daemons currently managed by the pool.
pub fn warm_count() -> usize {
    haul_cdp::shared_pool().running_daemons()
}

/// Synchronous wrapper around [`pass_async`] for tests and non-async callers.
#[cfg(test)]
pub fn pass(p: Pass<'_>) -> Result<Outcome, String> {
    haul_cdp::block_on(pass_async(p))
}

/// Derives a collision-free shared profile folder name for one Chromium binary
/// + headless mode so Edge and Chrome daemons never share a `--user-data-dir`.
fn daemon_profile_dir(root: &Path, exe: &Path, is_headless: bool) -> PathBuf {
    let stem = exe
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("chromium");
    let safe_stem = haul_core::paths::safe(stem).to_ascii_lowercase();
    let mode = if is_headless { "headless" } else { "offscreen" };
    // Stable path discriminator even when two installations share a stem.
    let identity = exe
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
        });
    root.join(format!("daemon-{safe_stem}-{identity:016x}-{mode}"))
}

/// Tries passing `p` via the shared Obscura stealth daemon when supported and
/// not previously flagged in [`haul_cdp::obscura_fallback`]. Returns `None`
/// when the pass should escalate to the Chromium daemon.
async fn try_obscura(
    p: &Pass<'_>,
    obscura_exe: PathBuf,
    site: &str,
    cookies_dir: &Path,
) -> Option<Result<Outcome, String>> {
    if haul_cdp::obscura_fallback().should_skip(site) {
        return None;
    }
    let handled = p.hand_clearance || (p.ends_settled && p.take_links.is_some()) || p.walk;
    if !handled {
        return None;
    }

    let mut cfg = DaemonConfig::obscura(obscura_exe, cookies_dir);
    cfg.proxy = p.proxy;
    let daemon = haul_cdp::shared_pool().get_or_create(cfg).await;
    let cancel = p.handle.cancel_signal();

    if p.hand_clearance {
        let cleared = haul_cdp::pass_clearance_cancellable(
            &daemon,
            site,
            p.url,
            None,
            p.show_after,
            &p.handle.stop,
            Some(&cancel),
        )
        .await;
        if let Ok(Some((cookies, agent))) = cleared {
            return Some(Ok(Outcome::Cleared { cookies, agent }));
        }
        if cancel.is_cancelled() {
            return Some(Ok(Outcome::Closed(Closed::Stopped)));
        }
    } else if p.ends_settled
        && let Some(take_links) = p.take_links
    {
        let home_site = site.to_string();
        let keep = p.keep_to_site;
        let allow_nav = move |nav_url: &str| {
            !keep
                || nav_url == "about:blank"
                || hosts::site_of(nav_url) == home_site
                || hosts::names_a_file(nav_url)
        };
        let on_links = |found: &haul_cdp::PageLinks| {
            take_links(&Shown {
                links: found.links.clone(),
                downloads: found.downloads.clone(),
                text: found.text.clone(),
                title: found.title.clone(),
            })
        };
        let listed = haul_cdp::pass_listing_cancellable(
            &daemon,
            site,
            p.url,
            None,
            p.show_after,
            &p.handle.stop,
            Some(&cancel),
            allow_nav,
            &on_links,
        )
        .await;
        match listed {
            Ok(haul_cdp::ListingOutcome::Listed) => return Some(Ok(Outcome::Listed)),
            Ok(haul_cdp::ListingOutcome::Stopped) => {
                return Some(Ok(Outcome::Closed(Closed::Stopped)));
            }
            _ => {}
        }
    } else if p.walk {
        let seen_sites = Mutex::new(vec![site.to_string()]);
        let allow_nav = move |nav_url: &str| {
            if nav_url == "about:blank"
                || hosts::walk_ends_at(&hosts::real(nav_url))
                || hosts::names_a_file(nav_url)
            {
                return true;
            }
            let s = hosts::site_of(nav_url);
            if s.is_empty() {
                return true;
            }
            let mut sites = haul_core::lock::held(&seen_sites);
            if sites.iter().any(|existing| existing == &s) {
                true
            } else if sites.len() < Walker::MAX_SITES {
                sites.push(s);
                true
            } else {
                false
            }
        };
        let is_target = |u: &str| hosts::walk_ends_at(&hosts::real(u));
        let walked = haul_cdp::pass_walk_cancellable(
            &daemon,
            site,
            p.url,
            None,
            haul_cdp::WalkConfig::default(),
            &p.handle.stop,
            Some(&cancel),
            allow_nav,
            &is_target,
        )
        .await;
        match walked {
            Ok(haul_cdp::WalkOutcome::LedTo(urls)) => return Some(Ok(Outcome::LedTo(urls))),
            Ok(haul_cdp::WalkOutcome::File {
                url,
                name,
                cookies,
                agent,
            }) => {
                let cookie = haul_cdp::cookies::cookie_header_for(&cookies, &url);
                return Some(Ok(Outcome::Files {
                    files: vec![File {
                        url,
                        name,
                        size: None,
                        cookie,
                        body: None,
                    }],
                    agent,
                    page: None,
                }));
            }
            Ok(haul_cdp::WalkOutcome::Stopped) => {
                return Some(Ok(Outcome::Closed(Closed::Stopped)));
            }
            _ => {}
        }
    }

    if !p.handle.stop.load(Ordering::Relaxed) && haul_cdp::obscura_fallback().mark(site) {
        tracing::info!(
            item = %p.item,
            site = %site,
            "Obscura stalled on {site}; subsequent passes escalate straight to Chromium"
        );
        haul_core::debug::emit(
            "pass",
            json!({ "event": "obscura_fallback", "id": p.item, "url": p.url, "site": site }),
        );
    }
    None
}

/// Passes the page asynchronously inside an isolated `Target.createBrowserContext`
/// on a shared browser daemon, restoring and persisting per-site cookies via
/// [`haul_cdp::CookieJar`].
///
/// A walk hurries the countdowns on the pages past the site it set out from
/// (`hurry.js`). One that so comes to nothing is walked again at the pages'
/// own pace, and where that helps, the site's later walks keep to it.
pub async fn pass_async(p: Pass<'_>) -> Result<Outcome, String> {
    let site = hosts::site_of(p.url);
    let hurry = p.walk && !haul_core::lock::held(&UNHURRIED).contains(&site);
    let ended = pass_once(&p, hurry).await;
    if !matches!(&ended, Ok(Outcome::WalkEnded(end)) if end.hurried)
        || p.handle.stop.load(Ordering::Relaxed)
    {
        return ended;
    }
    tracing::info!(item = %p.item, "the walk came to nothing: again, waiting the countdowns out");
    let again = pass_once(&p, false).await;
    if matches!(
        again,
        Ok(Outcome::LedTo(_) | Outcome::Listed | Outcome::Files { .. })
    ) {
        haul_core::lock::held(&UNHURRIED).insert(site);
    }
    again
}

/// Sites whose walks reached their link only with the countdowns waited out.
static UNHURRIED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

const HURRY: &str = include_str!("hurry.js");

async fn pass_once(p: &Pass<'_>, hurry: bool) -> Result<Outcome, String> {
    let site = hosts::site_of(p.url);
    let cookies_dir = p.profile_root.join("cookies");

    if let Some(obscura_exe) = haul_cdp::discover_obscura()
        && let Some(outcome) = try_obscura(p, obscura_exe, &site, &cookies_dir).await
    {
        return outcome;
    }

    let started = Instant::now();
    let is_headless = !p.force_offscreen && headless();
    let shared_profile = daemon_profile_dir(&p.profile_root, p.exe, is_headless);
    let mut cfg = DaemonConfig::chromium(p.exe, &cookies_dir, &shared_profile);
    cfg.headless = is_headless;
    cfg.max_concurrency = MAX_CONCURRENT_PASSES;

    let daemon = haul_cdp::shared_pool().get_or_create(cfg).await;
    let cancel = p.handle.cancel_signal();
    let warm_hit = daemon.is_running();
    let mut pass_ctx = match daemon
        .open_pass_cancellable(&site, p.proxy, Some(&cancel))
        .await
    {
        Ok(ctx) => ctx,
        Err(OpenError::Cancelled) => return Ok(Outcome::Closed(Closed::Stopped)),
        Err(OpenError::Failed(e)) => {
            if cancel.is_cancelled() {
                return Ok(Outcome::Closed(Closed::Stopped));
            }
            return Err(e);
        }
    };
    let pid = daemon.pid().unwrap_or(0);
    if !is_headless && pid != 0 {
        taskbar::hide(pid);
    }
    *haul_core::lock::held(&p.handle.info) = json!({
        "url": p.url,
        "site": site,
        "pid": pid,
        "started": haul_core::debug::now(),
        "show_after_secs": p.show_after.as_secs(),
        "warm": warm_hit,
    });
    haul_core::debug::emit(
        "pass",
        json!({
            "event": "start",
            "headless": is_headless,
            "warm": warm_hit,
            "id": p.item,
            "url": p.url,
            "site": site,
            "pid": pid,
        }),
    );

    let cpu_start = if haul_core::debug::enabled() {
        cancel.race(process_cpu(&pass_ctx)).await.flatten()
    } else {
        None
    };
    let result = match cancel
        .race(drive_pass(
            &mut pass_ctx,
            p,
            &daemon,
            warm_hit,
            started,
            hurry,
        ))
        .await
    {
        Some(res) => res,
        None => Ok(Outcome::Closed(Closed::Stopped)),
    };
    let cpu = if let Some(before) = cpu_start {
        cancel
            .race(process_cpu(&pass_ctx))
            .await
            .flatten()
            .map(|after| cpu_delta(&before, &after))
    } else {
        None
    };
    let closing = Instant::now();
    if cancel.is_cancelled() {
        pass_ctx.dispose().await;
    } else {
        let _ = pass_ctx.finish().await;
    }

    emit_end(p, &result, warm_hit, started, closing, cpu);
    result
}

// Chromium shares processes across concurrent passes. Measure the overlap
// window and label it explicitly instead of attributing other tabs to this row.
async fn process_cpu(ctx: &PassContext) -> Option<Value> {
    let result = tokio::time::timeout(
        Duration::from_millis(250),
        ctx.client().call("SystemInfo.getProcessInfo", json!({})),
    )
    .await
    .ok()?
    .ok()?;
    result.get("processInfo").filter(|v| v.is_array()).cloned()
}

fn cpu_delta(before: &Value, after: &Value) -> Value {
    let total = |kind: &str| {
        let seconds = after
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| {
                p["type"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(kind))
            })
            .filter_map(|p| {
                let prior = before
                    .as_array()?
                    .iter()
                    .find(|prev| prev["id"] == p["id"] && prev["type"] == p["type"])
                    .and_then(|v| v["cpuTime"].as_f64())
                    .unwrap_or_default();
                Some((p["cpuTime"].as_f64()? - prior).max(0.0))
            })
            .sum::<f64>();
        (seconds * 1000.0).round() as u64
    };
    json!({"scope":"shared_browser","renderer_ms":total("renderer"),"gpu_ms":total("GPU")})
}

fn emit_end(
    p: &Pass<'_>,
    result: &Result<Outcome, String>,
    warm_hit: bool,
    started: Instant,
    closing: Instant,
    cpu: Option<Value>,
) {
    let outcome = match result {
        Ok(Outcome::Files { files, .. }) => {
            json!({ "files": files.iter().map(|f| &f.url).collect::<Vec<_>>() })
        }
        Ok(Outcome::Incomplete(end)) => json!({"incomplete":end.reason()}),
        Ok(Outcome::NoDirectFiles(end)) => json!({"no_direct_files":end.reason()}),
        Ok(Outcome::Named(name)) => json!({"named":name}),
        Ok(Outcome::Gone(why)) => json!({ "gone": why }),
        Ok(Outcome::Failed(why)) => json!({ "failed": why }),
        Ok(Outcome::Later { reason, seconds }) => {
            json!({ "later": reason, "seconds": seconds })
        }
        // Their names only, not what they hold.
        Ok(Outcome::Cleared { cookies, agent }) => json!({
            "cleared": cookies.iter().filter_map(|c| c.split('=').next()).collect::<Vec<_>>(),
            "agent": agent,
        }),
        Ok(Outcome::Listed) => json!("listed"),
        Ok(Outcome::LedTo(to)) => json!({ "led_to": to }),
        Ok(Outcome::WantsPerson(look)) => {
            json!({ "wants_person": serde_json::from_str::<Value>(&look.page).unwrap_or(Value::Null) })
        }
        Ok(Outcome::Settled) => json!("settled"),
        Ok(Outcome::WalkEnded(end)) => json!({"walk_end":end}),
        Ok(Outcome::Closed(how)) => {
            if *how != Closed::Stopped {
                tracing::warn!(item = %p.item, "the pass of {} closed: {}", p.url, how.cause());
            }
            json!({ "closed": how.kind(), "cause": how.cause() })
        }
        Err(e) => json!({ "error": e }),
    };
    haul_core::debug::emit(
        "pass",
        json!({
            "event": "end",
            "id": p.item,
            "url": p.url,
            "outcome": outcome,
            "warm": warm_hit,
            "started": haul_core::lock::held(&p.handle.info).get("started").cloned(),
            "elapsed_ms": started.elapsed().as_millis(),
            "close_ms": closing.elapsed().as_millis(),
            "cpu": cpu,
        }),
    );
}

fn daemon_process(daemon: &haul_cdp::BrowserDaemon) -> Process {
    Process {
        exited: (!daemon.is_running()).then(|| "exited".to_string()),
        answers: daemon.browser_name(),
    }
}

/// Evidence scoped to the current main document.
#[derive(Default)]
struct FolderScripts {
    loader: String,
    limited: bool,
    /// When the server lets its scripts be asked for again.
    again_at: Option<Instant>,
    /// Main navigation, including non-folder pages that expose a 429.
    document_loader: String,
    /// The last main document refused with a 429: its loader, and the
    /// `Retry-After` no page script can read.
    refused_page: Option<(String, Option<String>)>,
}

/// How long a script refused without a `Retry-After` is left alone.
pub(crate) const SCRIPT_WAIT: u64 = 5;

/// What a folder page needs after it is loaded again to ask for its folder.
pub(crate) const FOLDER_LOADS: Duration = Duration::from_secs(5);

fn retry_after_of(response: &Value) -> Option<&str> {
    response["headers"]
        .as_object()?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))?
        .1
        .as_str()
}

impl FolderScripts {
    fn navigate(&mut self, frame: &Value) {
        self.limited = false;
        self.again_at = None;
        self.document_loader = frame["loaderId"].as_str().unwrap_or_default().into();
        self.loader.clear();
        if frame["url"]
            .as_str()
            .is_some_and(|url| url.starts_with("https://gofile.io/d/"))
        {
            self.loader
                .push_str(frame["loaderId"].as_str().unwrap_or_default());
        }
    }

    /// When to load the page again: one of its scripts was refused for now,
    /// so it cannot start, and the wait asked for leaves the pass time to
    /// read the folder.
    fn reload_at(&self, deadline: Instant) -> Option<Instant> {
        self.again_at.filter(|at| *at + FOLDER_LOADS <= deadline)
    }

    /// The `Retry-After` of the document now shown, when it was refused.
    fn page_retry_after(&self) -> Option<&str> {
        let (loader, retry_after) = self.refused_page.as_ref()?;
        (*loader == self.document_loader)
            .then_some(retry_after.as_deref())
            .flatten()
    }

    fn observe(&mut self, frame_id: &str, params: &Value, now: Instant) {
        let response = &params["response"];
        if params["type"] == "Document"
            && params["frameId"].as_str() == Some(frame_id)
            && response["status"].as_f64() == Some(429.0)
            && let Some(loader) = params["loaderId"].as_str()
        {
            self.refused_page = Some((
                loader.to_string(),
                retry_after_of(response).map(str::to_string),
            ));
            return;
        }
        // A script response is evidence about that asset only. It cannot
        // establish a folder deletion or an address-wide cooldown.
        if !self.loader.is_empty()
            && params["frameId"].as_str() == Some(frame_id)
            && params["loaderId"].as_str() == Some(&self.loader)
            && params["type"] == "Script"
            && params["response"]["status"].as_f64() == Some(429.0)
            && params["response"]["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("https://gofile.io/"))
        {
            self.limited = true;
            // Whole seconds, rounded by the server: one more to be past it.
            let wait = hosts::page_retry_after(retry_after_of(response), SCRIPT_WAIT) + 1;
            let at = now + Duration::from_secs(wait);
            self.again_at = Some(self.again_at.map_or(at, |before| before.max(at)));
        }
    }
}

/// Shared by the Fetch handler and the asynchronous pass loop.
struct FetchState {
    folder_scripts: FolderScripts,
    frame_id: String,
    page_url: String,
    keep: Option<Keep>,
    walk: Option<Walker>,
    /// What a click opened in a new tab, which is closed.
    opened: Option<String>,
    /// The walk hurries countdowns past its own site (`hurry.js`).
    hurry: bool,
    refused: u32,
    led_to: Option<String>,
    download: Option<Download>,
}

/// A page kept on the site it landed on: its main frame is refused any
/// other site once its first page has loaded there.
struct Keep {
    /// The item whose page it is, for the log.
    item: String,
    /// The site of the last page the main frame was let go to.
    last: Option<String>,
    /// Where its first page loaded: set at the first load.
    site: Option<String>,
    /// The page shows what it has where it is (a wrapper's, a paste's): a
    /// file from another site is no answer of its.
    owns: bool,
}

/// A file the browser would have saved: its final address, past redirects.
#[derive(Debug, PartialEq)]
struct Download {
    url: String,
    name: Option<String>,
}

/// The kinds of requests ad blocking pauses besides pages, in DevTools'
/// names (`Network.ResourceType`).
const BLOCKED_TYPES: [&str; 4] = ["Script", "XHR", "Fetch", "Ping"];

/// Times a pass brings its page back from another site before it lets the
/// page be.
const SEND_BACK_AT_MOST: u32 = 5;

async fn drive_pass(
    pass_ctx: &mut PassContext,
    p: &Pass<'_>,
    daemon: &haul_cdp::BrowserDaemon,
    warm_hit: bool,
    opening: Instant,
    hurry: bool,
) -> Result<Outcome, String> {
    let target_id = pass_ctx.target_id().to_string();
    let bcid = pass_ctx.browser_context_id().to_string();
    let connected = Instant::now();

    pass_ctx.session().set_auto_dismiss_dialogs(true);
    pass_ctx.session().set_event_interest(if p.hand_clearance {
        EventInterest::NavigationAndDownloads
    } else {
        EventInterest::NavigationNetworkAndDownloads
    });

    if let Err(error) = pass_ctx
        .session()
        .call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": "window.__haulDevTools = true;" }),
        )
        .await
    {
        return Ok(Outcome::Closed(Closed::SetUp {
            error,
            process: daemon_process(daemon),
        }));
    }
    for script in p.scripts {
        if let Err(error) = pass_ctx
            .session()
            .call(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": script }),
            )
            .await
        {
            return Ok(Outcome::Closed(Closed::SetUp {
                error,
                process: daemon_process(daemon),
            }));
        }
    }

    let keep_docs = p.keep_to_site || p.walk;
    // Ads are refused here rather than by `Network.setBlockedURLs`, whose
    // failed requests are what pages that hide their steps from an ad
    // blocker look for: a refused one is answered with a stand-in instead.
    let block_subresources = haul_core::adblock::enabled();
    let keep = keep_docs.then(|| {
        let home = (hosts::wraps(p.url) || hosts::is_paste(p.url)).then(|| hosts::site_of(p.url));
        Keep {
            item: p.item.to_string(),
            last: home.clone(),
            owns: home.is_some(),
            site: home,
        }
    });
    let fetch_state = Arc::new(Mutex::new(FetchState {
        folder_scripts: FolderScripts::default(),
        frame_id: target_id.clone(),
        page_url: p.url.to_string(),
        keep,
        walk: p.walk.then(|| Walker::new(Instant::now())),
        opened: None,
        hurry,
        refused: 0,
        led_to: None,
        download: None,
    }));

    if keep_docs || block_subresources {
        let state_for_fetch = Arc::clone(&fetch_state);
        pass_ctx
            .session()
            .set_fetch_handler(move |params| handle_fetch_paused(params, &state_for_fetch));
        let mut patterns = vec![json!({ "resourceType": "Document", "requestStage": "Request" })];
        if block_subresources {
            for rtype in BLOCKED_TYPES {
                patterns.push(json!({ "resourceType": rtype, "requestStage": "Request" }));
            }
        }
        if let Err(error) = pass_ctx
            .session()
            .call("Fetch.enable", json!({ "patterns": patterns }))
            .await
        {
            return Ok(Outcome::Closed(Closed::SetUp {
                error,
                process: daemon_process(daemon),
            }));
        }
    }

    // Have the browser report downloads for this BrowserContext instead of saving them.
    if let Err(e) = pass_ctx.enable_download_events().await {
        tracing::warn!("the browser will not report downloads: {e}");
    }

    let navigation = pass_ctx
        .session()
        .call_timeout(
            "Page.navigate",
            json!({ "url": p.url }),
            Duration::from_secs(30),
        )
        .await;
    if let Err(e) = navigation.and_then(|reply| match probe::navigation_error(&reply) {
        Some(reason) => Err(format!("Page.navigate: {reason}")),
        None => Ok(()),
    }) {
        let error = if e.contains("CDP timeout") {
            "DevTools: no answer to Page.navigate".to_string()
        } else {
            e
        };
        return Ok(Outcome::Closed(Closed::SetUp {
            error,
            process: daemon_process(daemon),
        }));
    }

    let start = Instant::now();
    let is_headless = !p.force_offscreen && headless();
    if !is_headless && let Some(pid) = daemon.pid() {
        taskbar::hide(pid);
    }
    haul_core::debug::emit(
        "pass",
        json!({
            "event": "ready",
            "id": p.item,
            "url": p.url,
            "warm": warm_hit,
            "launch_ms": connected.duration_since(opening).as_millis(),
            "setup_ms": start.duration_since(connected).as_millis(),
        }),
    );

    drive_loop(pass_ctx, p, daemon, &fetch_state, &target_id, &bcid, start).await
}

fn handle_fetch_paused(params: &Value, state_lock: &Mutex<FetchState>) -> FetchAction {
    let mut state = haul_core::lock::held(state_lock);
    let mut rtype = params["resourceType"].as_str().unwrap_or("Document");
    if rtype == "Document"
        && haul_core::adblock::is_loaded()
        && params["frameId"]
            .as_str()
            .is_some_and(|f| f != state.frame_id)
    {
        rtype = "Subdocument";
    }
    if rtype != "Document" {
        let url = params["request"]["url"].as_str().unwrap_or_default();
        let req_method = params["request"]["method"].as_str().unwrap_or("GET");
        let blocked =
            haul_core::adblock::should_block_subresource(url, &state.page_url, rtype, req_method);
        if blocked {
            let (kind, body) = haul_core::adblock::stand_in(url, rtype);
            return FetchAction::Fulfill {
                status: 200,
                content_type: Some(kind),
                cors: true,
                body,
            };
        }
        return FetchAction::Continue;
    }

    let url = params["request"]["url"].as_str().unwrap_or_default();
    let frame = params["frameId"].as_str();
    if state.keep.is_none() {
        if frame == Some(state.frame_id.as_str())
            && (url.starts_with("http://") || url.starts_with("https://"))
        {
            state.page_url = url.to_string();
        }
        return FetchAction::Continue;
    }

    let main = frame == Some(state.frame_id.as_str());
    let site = url.starts_with("http").then(|| hosts::site_of(url));
    let keep_last = state.keep.as_ref().and_then(|k| k.last.clone());
    let keep_site = state.keep.as_ref().and_then(|k| k.site.clone());
    let keep_item = state
        .keep
        .as_ref()
        .map(|k| k.item.clone())
        .unwrap_or_default();
    let elsewhere = main && site.is_some() && site != keep_last;

    let mut led_to = None;
    let refuse = match state.walk.as_mut() {
        Some(walk) if elsewhere => {
            let real = hosts::real(url);
            let now = Instant::now();
            if keep_last.is_none() {
                walk.set_out(now);
            }
            if (site.as_deref().is_some_and(|s| !walk.may_visit(s)) && !hosts::walk_ends_at(&real))
                || !walk.may_leave(now)
            {
                true
            } else if hosts::walk_ends_at(&real) && !hosts::names_a_file(url) {
                tracing::info!(item = %keep_item, url = %real, "the walked page leads to a site Haul knows");
                led_to = Some(real.into_owned());
                true
            } else {
                false
            }
        }
        Some(_) => false,
        None => main && site.is_some() && keep_site.is_some() && site != keep_site,
    };
    if let Some(to) = led_to {
        state.led_to = Some(to);
    }
    if main && !refuse && site.is_some() {
        if let Some(ref mut keep) = state.keep {
            keep.last = site;
        }
        state.page_url = url.to_string();
    }
    if refuse && state.walk.is_none() && hosts::names_a_file(url) {
        tracing::info!(url, "the page went on to a file on another site");
        state.download = Some(Download {
            url: url.to_string(),
            name: hosts::guess_name(url),
        });
    }
    if refuse {
        state.refused += 1;
        haul_core::debug::emit(
            "pass",
            json!({ "event": "refused", "id": keep_item, "url": url }),
        );
        FetchAction::Fulfill {
            status: 204,
            content_type: None,
            cors: false,
            body: "",
        }
    } else {
        FetchAction::Continue
    }
}

async fn terminal_download(
    session: &CdpSession,
    fetch_state: &Mutex<FetchState>,
    pending_download: &mut Option<Download>,
    url: &str,
    last_pressed: Option<&str>,
) -> Option<Outcome> {
    let (led_to, fetch_dl) = {
        let mut st = haul_core::lock::held(fetch_state);
        (st.led_to.take(), st.download.take())
    };
    if let Some(to) = led_to {
        return Some(Outcome::LedTo(vec![to]));
    }
    if let Some(download) = pending_download.take().or(fetch_dl) {
        if let Some(button) = last_pressed {
            remember_winning_button(url, button);
        }
        let agent = probe::user_agent(session).await;
        let cookie = haul_cdp::session_cookie_header_for(session, &download.url).await;
        return Some(Outcome::Files {
            files: vec![File {
                url: download.url,
                name: download.name,
                size: None,
                cookie,
                body: None,
            }],
            agent,
            page: None,
        });
    }

    None
}

async fn process_event(
    ev: CdpEvent,
    session: &mut CdpSession,
    fetch_state: &Mutex<FetchState>,
    heard: &mut cut::Heard,
    download_out: &mut Option<Download>,
    doc_generation: &mut u64,
    deadline: Instant,
) -> bool {
    let mut wake_now = false;
    match ev.method.as_str() {
        "Page.domContentEventFired" => {
            wake_now = true;
        }
        "Page.loadEventFired" => {
            let mut state = haul_core::lock::held(fetch_state);
            if let Some(ref mut keep) = state.keep
                && keep.site.is_none()
            {
                keep.site.clone_from(&keep.last);
            }
        }
        "Page.frameNavigated" if ev.params.pointer("/frame/parentId").is_none() => {
            *doc_generation = doc_generation.wrapping_add(1);
            heard.navigate(&ev.params["frame"]);
            haul_core::lock::held(fetch_state)
                .folder_scripts
                .navigate(&ev.params["frame"]);
            session.reset_isolated_world();
        }
        "Page.windowOpen" if ev.params["userGesture"] == true => {
            let mut state = haul_core::lock::held(fetch_state);
            if let Some(walker) = state.walk.as_mut() {
                walker.tab_opened(Instant::now());
                let url = ev.params["url"].as_str().unwrap_or_default();
                state.opened = url.starts_with("http").then(|| url.to_string());
                haul_core::debug::emit("pass", json!({ "event": "tab", "opens": url }));
            }
        }
        "Page.javascriptDialogOpening" => {
            haul_core::debug::emit(
                "pass",
                json!({
                    "event": "dialog",
                    "said": ev.params["message"],
                    "kind": ev.params["type"],
                }),
            );
        }
        "Browser.downloadWillBegin" => {
            if let Some(dl) = download_in_params(&ev.params) {
                let home = {
                    let state = haul_core::lock::held(fetch_state);
                    state
                        .keep
                        .as_ref()
                        .filter(|k| k.owns)
                        .and_then(|k| k.site.clone())
                };
                if advert_file(home.as_deref(), &dl.url) {
                    tracing::info!(url = %dl.url, "a file from another site than the page's: an advert's, left");
                    haul_core::lock::held(fetch_state).refused += 1;
                    haul_core::debug::emit(
                        "pass",
                        json!({ "event": "refused", "url": dl.url, "why": "a file from another site" }),
                    );
                } else {
                    tracing::info!(url = %dl.url, "the page's site answered with a file");
                    download_out.get_or_insert(dl);
                    wake_now = true;
                }
            }
        }
        "Network.responseReceived" | "Network.loadingFinished" => {
            if ev.method == "Network.responseReceived"
                && matches!(ev.params["type"].as_str(), Some("Script" | "Document"))
                && ev.params["response"]["status"].as_f64() == Some(429.0)
            {
                let mut state = haul_core::lock::held(fetch_state);
                let FetchState {
                    folder_scripts,
                    frame_id,
                    ..
                } = &mut *state;
                folder_scripts.observe(frame_id, &ev.params, Instant::now());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero()
                && let Some(req_id) = heard.finished_event(&ev)
                && let Ok(body_resp) = session
                    .call_timeout(
                        "Network.getResponseBody",
                        json!({ "requestId": req_id }),
                        remaining.min(Duration::from_secs(15)),
                    )
                    .await
                && let Some(body) = body_resp.get("body").and_then(Value::as_str)
            {
                heard.record_body(body);
            }
        }
        _ => {}
    }
    wake_now
}

/// Goes through the events waiting now, not those that come meanwhile.
async fn process_waiting(
    session: &mut CdpSession,
    stop: &AtomicBool,
    fetch_state: &Mutex<FetchState>,
    heard: &mut cut::Heard,
    download_out: &mut Option<Download>,
    doc_generation: &mut u64,
) {
    // No answer is asked for on the way: its event may be long past.
    let cutoff = Instant::now();
    for _ in 0..session.buffered_events() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(event) = session.try_recv_event() else {
            return;
        };
        process_event(
            event,
            session,
            fetch_state,
            heard,
            download_out,
            doc_generation,
            cutoff,
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_loop(
    pass_ctx: &mut PassContext,
    p: &Pass<'_>,
    daemon: &haul_cdp::BrowserDaemon,
    fetch_state: &Arc<Mutex<FetchState>>,
    target_id: &str,
    bcid: &str,
    start: Instant,
) -> Result<Outcome, String> {
    let mut offered = Shown::default();
    let mut presser = Presser::default();
    let mut last_pressed: Option<String> = None;
    let mut cut = cut::Widget::default();
    let mut heard = cut::Heard::default();
    let mut lost = 0u64;
    let mut gate = GateStep::Resting;
    let mut walk_phase: Option<&'static str> = None;
    let mut sent_back = 0u32;
    let mut refused = haul_core::lock::held(fetch_state).refused;
    let mut pending_download: Option<Download> = None;
    let mut doc_generation = 0u64;
    let mut last_turn_gen = 0u64;
    let mut idle_turns = 0u32;
    let mut next_poll = start + Duration::from_millis(200);

    const MAX_EVENTS_PER_TURN: usize = 64;
    const TARGET_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

    loop {
        pass_ctx.session_mut().set_deadline(None);
        if p.handle.stop.load(Ordering::Relaxed) {
            return Ok(Outcome::Closed(Closed::Stopped));
        }

        // Adaptive polling interval: fast (200 ms) right after navigation or
        // interaction, backing off gently to 450 ms while waiting on an
        // unchanged page (countdowns, interstitials).
        // Keep the responsive cadence for active steps and fresh documents.
        // During long countdowns there is no button to measure on every turn.
        let poll_delay = if p.walk && walk_phase == Some("no_step") && idle_turns >= 5 {
            Duration::from_millis(500)
        } else if p.walk || idle_turns < 4 {
            Duration::from_millis(200)
        } else if idle_turns < 10 {
            Duration::from_millis(300)
        } else {
            Duration::from_millis(450)
        };

        // Wait reactively for CDP events, stop notifications, debug asks, or the next poll.
        let limit = if p.walk {
            Walker::LONGEST
        } else {
            p.show_after + cut.takes()
        };
        let deadline = start + limit;
        let wake = next_poll.min(deadline);
        let mut run_turn = false;
        tokio::select! {
            biased;
            _ = p.handle.stop_notify.notified() => {
                if p.handle.stop.load(Ordering::Relaxed) {
                    return Ok(Outcome::Closed(Closed::Stopped));
                }
            }
            _ = p.handle.ask_notify.notified() => {
                answer_asks(pass_ctx.session_mut(), &p.handle).await;
            }
            ev = pass_ctx.session_mut().recv_event() => {
                let Some(ev) = ev else {
                    return Ok(Outcome::Closed(Closed::NoDevTools(daemon_process(daemon))));
                };
                run_turn = process_event(
                    ev,
                    pass_ctx.session_mut(),
                    fetch_state,
                    &mut heard,
                    &mut pending_download,
                    &mut doc_generation,
                    deadline,
                )
                .await;
                for _ in 0..MAX_EVENTS_PER_TURN {
                    if p.handle.stop.load(Ordering::Relaxed) {
                        return Ok(Outcome::Closed(Closed::Stopped));
                    }
                    let Some(more) = pass_ctx.session_mut().try_recv_event() else {
                        break;
                    };
                    run_turn |= process_event(
                        more,
                        pass_ctx.session_mut(),
                        fetch_state,
                        &mut heard,
                        &mut pending_download,
                        &mut doc_generation,
                        deadline,
                    )
                    .await;
                }
            }
            () = tokio::time::sleep_until(wake.into()) => {
                for _ in 0..MAX_EVENTS_PER_TURN {
                    if p.handle.stop.load(Ordering::Relaxed) {
                        return Ok(Outcome::Closed(Closed::Stopped));
                    }
                    let Some(more) = pass_ctx.session_mut().try_recv_event() else {
                        break;
                    };
                    let _ = process_event(
                        more,
                        pass_ctx.session_mut(),
                        fetch_state,
                        &mut heard,
                        &mut pending_download,
                        &mut doc_generation,
                        deadline,
                    )
                    .await;
                }
                run_turn = true;
            }
        }

        if !run_turn && Instant::now() < wake {
            continue;
        }
        if p.handle.stop.load(Ordering::Relaxed) {
            return Ok(Outcome::Closed(Closed::Stopped));
        }

        next_poll = Instant::now() + poll_delay;
        if doc_generation != last_turn_gen {
            last_turn_gen = doc_generation;
            idle_turns = 0;
        } else {
            idle_turns = idle_turns.saturating_add(1);
        }

        // Answer any queued debug asks before running the turn.
        answer_asks(pass_ctx.session_mut(), &p.handle).await;

        // A page that asks its servers for more than the pass could follow:
        // it goes on with what the page shows. Only what was heard of the
        // widget's requests is forgotten, a newer answer being perhaps
        // among the lost; the queue holds what came before them.
        if pass_ctx.session().dropped_events() > lost {
            process_waiting(
                pass_ctx.session_mut(),
                &p.handle.stop,
                fetch_state,
                &mut heard,
                &mut pending_download,
                &mut doc_generation,
            )
            .await;
            lost = pass_ctx.session().dropped_events();
            heard = cut::Heard::default();
            tracing::debug!(lost, "the page's requests outran the pass");
        }

        if let Some(result) = terminal_download(
            pass_ctx.session(),
            fetch_state,
            &mut pending_download,
            p.url,
            last_pressed.as_deref(),
        )
        .await
        {
            return Ok(result);
        }
        let cur_refused = haul_core::lock::held(fetch_state).refused;
        // What the page did is no longer known: what it shows is read once
        // more, and the pass ends.
        let gap = pass_ctx.session().dropped_page_events();
        if gap == 0 && Instant::now() < deadline {
            // One silent command of this turn must not hold the pass past
            // its time; what it hands back at the end is read without this.
            pass_ctx.session_mut().set_deadline(Some(deadline));
            // Close popup tabs opened inside THIS pass's BrowserContext only; uses
            // the daemon-wide target registry (zero per-pass Target.getTargets
            // polling) with periodic single-flight reconciliation.
            let Ok((own_pages, at)) = pass_ctx
                .client()
                .context_pages_fresh(bcid, target_id, TARGET_RECONCILE_INTERVAL)
                .await
            else {
                return Ok(Outcome::Closed(Closed::NoDevTools(daemon_process(daemon))));
            };
            if !own_pages.iter().any(|t| t == target_id) {
                return Ok(Outcome::Closed(Closed::PageGone(daemon_process(daemon))));
            }
            let mut popped = false;
            for other in own_pages.iter().filter(|t| t.as_str() != target_id) {
                popped = true;
                pass_ctx.client().unregister_target(other);
                let _ = pass_ctx
                    .client()
                    .call("Target.closeTarget", json!({ "targetId": other }))
                    .await;
            }
            if popped || cur_refused != refused {
                idle_turns = 0;
            }
            if (popped || cur_refused != refused)
                && let Some(ad) = presser.left(Instant::now())
            {
                haul_core::debug::emit(
                    "pass",
                    json!({ "event": "ad_button", "id": p.item, "url": p.url, "button": ad }),
                );
            }
            refused = cur_refused;

            if p.hand_clearance
                && let Some(cookies) = clearance(pass_ctx.session(), p.url).await
            {
                let agent = probe::user_agent(pass_ctx.session()).await;
                return Ok(Outcome::Cleared { cookies, agent });
            }

            // Off-site redirect recovery on non-walk passes.
            if !p.walk {
                let home = {
                    let st = haul_core::lock::held(fetch_state);
                    st.keep
                        .as_ref()
                        .map(|k| k.site.clone().unwrap_or_else(|| hosts::site_of(p.url)))
                };
                if let Some(home) = home {
                    let href = match at {
                        Some(u) => Some(u),
                        None => probe::current_url(pass_ctx.session()).await.ok(),
                    };
                    if let Some(href) = href
                        && href.starts_with("http")
                        && hosts::site_of(&href) != home
                        && !hosts::names_a_file(&href)
                    {
                        sent_back += 1;
                        haul_core::debug::emit(
                            "pass",
                            json!({ "event": "sent back", "id": p.item, "url": href, "times": sent_back }),
                        );
                        if sent_back <= SEND_BACK_AT_MOST {
                            let _ = pass_ctx
                                .session()
                                .call("Page.navigate", json!({ "url": p.url }))
                                .await;
                            continue;
                        }
                    }
                }
            }

            // Check-quiet: while an interstitial browser check ("Just a moment...")
            // is active, avoid probing DOM steps or widgets.
            let interstitial = probe::is_interstitial_check(pass_ctx.session())
                .await
                .unwrap_or(false);

            if p.lookup && hosts::host_of(p.url) != "gofile.io" && !interstitial && Instant::now() < deadline
                && last_pressed.is_none()
                && haul_core::lock::held(fetch_state).walk.as_ref().is_none_or(|walk| walk.presses()==0)
                && let Ok(info) = pass_ctx.session_mut().evaluate_apart(
                    "document.readyState === 'loading' ? null : [location.href, document.title]"
                ).await
                && let Some(url) = info[0].as_str()
                && hosts::site_of(url) == hosts::site_of(p.url)
                && let Some(name) = info[1].as_str().and_then(hosts::browser_part_name)
            {
                return Ok(Outcome::Named(name));
            }

            if Instant::now() < deadline
                && !interstitial
                && checkbox_gate(pass_ctx.session(), p, &mut gate, doc_generation).await
                    == GateStep::Puzzle
            {
                let mut seen = look(pass_ctx.session_mut()).await;
                seen.puzzle = true;
                return Ok(Outcome::WantsPerson(seen));
            }

            if Instant::now() < deadline
                && !interstitial
                && let Some(did) = cut.step(pass_ctx.session_mut(), &heard).await
            {
                let mut signal =
                    json!({ "event": "gate", "id": p.item, "url": p.url, "gate": "CutCaptcha" });
                if let (Value::Object(signal), Value::Object(did)) = (&mut signal, did) {
                    signal.extend(did);
                }
                haul_core::debug::emit("pass", signal);
            }

            if Instant::now() < deadline
                && !interstitial
                && p.walk
                && !cut.waits()
                && let Some(over) =
                    walk(pass_ctx.session_mut(), fetch_state, &mut walk_phase, p).await
            {
                return Ok(over);
            }

            if Instant::now() < deadline
                && !interstitial
                && let Some(after) = p.press_download_after
                && start.elapsed() >= after
                && !cut.waits()
                && let Some(text) =
                    press_download(pass_ctx.session_mut(), p.url, &mut presser).await
            {
                idle_turns = 0;
                last_pressed = Some(text.clone());
                haul_core::debug::emit(
                    "pass",
                    json!({ "event": "press", "id": p.item, "url": p.url, "button": text }),
                );
            }
        }
        pass_ctx.session_mut().set_deadline(None);
        let final_read = gap > 0 || Instant::now() >= deadline || cut.spent();
        let expression =
            "JSON.stringify(window.__haulHandoff || {folderStage:window.__haulFolderStage})";
        let answer = pass_ctx
            .session()
            .call_timeout(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true }),
                Duration::from_secs(1),
            )
            .await;
        if p.handle.stop.load(Ordering::Relaxed) {
            return Ok(Outcome::Closed(Closed::Stopped));
        }
        let sent = answer
            .ok()
            .and_then(|a| serde_json::from_str::<Value>(a["result"]["value"].as_str()?).ok())
            .unwrap_or_default();
        // A queue gap or deadline can arise during the evaluation itself.
        let final_read = final_read
            || pass_ctx.session().dropped_page_events() > 0
            || Instant::now() >= deadline;
        if final_read {
            // The reader can receive a download during Runtime.evaluate, or
            // beyond the normal turn budget. Drain only the buffered snapshot.
            process_waiting(
                pass_ctx.session_mut(),
                &p.handle.stop,
                fetch_state,
                &mut heard,
                &mut pending_download,
                &mut doc_generation,
            )
            .await;
            if p.handle.stop.load(Ordering::Relaxed) {
                return Ok(Outcome::Closed(Closed::Stopped));
            }
            if let Some(result) = terminal_download(
                pass_ctx.session(),
                fetch_state,
                &mut pending_download,
                p.url,
                last_pressed.as_deref(),
            )
            .await
            {
                return Ok(result);
            }
            tracing::debug!(
                generation = doc_generation,
                observed = !sent.is_null(),
                "final handoff read"
            );
        }
        if sent.is_null()
            || sent
                .as_object()
                .is_some_and(|o| o.is_empty() || o.contains_key("folderStage"))
        {
            if let Some(seconds) = heard.limited
                && hosts::host_of(p.url) == "filecrypt.cc"
                && pass_ctx.session().dropped_events() == 0
            {
                return Ok(Outcome::Later {
                    reason: "CutCaptcha rate limited the proof request (HTTP 429)".into(),
                    seconds: Some(seconds),
                });
            }
            if !final_read {
                // The folder was never asked for: its page lacks a script the
                // server held back for a few seconds.
                let due = sent["folderStage"] == "waiting"
                    && haul_core::lock::held(fetch_state)
                        .folder_scripts
                        .reload_at(deadline)
                        .is_some_and(|at| at <= Instant::now());
                if due {
                    haul_core::lock::held(fetch_state).folder_scripts.again_at = None;
                    haul_core::debug::emit(
                        "pass",
                        json!({ "event": "reload", "id": p.item, "url": p.url, "why": "scripts limited" }),
                    );
                    let _ = pass_ctx.session().call("Page.reload", json!({})).await;
                }
                continue;
            }
            return Ok(ended_pass(
                &cut,
                p.url,
                &sent,
                pass_ctx.session().dropped_events(),
                haul_core::lock::held(fetch_state).folder_scripts.limited,
            ));
        }
        if haul_core::lock::held(&p.handle.info)["page_said"] != sent {
            p.handle.note("page_said", sent.clone());
            haul_core::debug::emit(
                "pass",
                json!({ "event": "page", "id": p.item, "url": p.url, "said": sent }),
            );
        }
        if let Some(site) = sent["answered"]["site"].as_str() {
            let http = sent["answered"]["http"].as_u64().unwrap_or(0) as u16;
            let status = sent["answered"]["status"].as_str().unwrap_or_default();
            let of_page = haul_core::lock::held(fetch_state)
                .folder_scripts
                .page_retry_after()
                .map(str::to_string);
            return Ok(match hosts::page_answer(site, http, status) {
                hosts::PageAnswer::Gone(reason) => Outcome::Gone(reason),
                hosts::PageAnswer::Later { reason, seconds } => Outcome::Later {
                    reason,
                    seconds: Some(hosts::page_retry_after(
                        sent["answered"]["retryAfter"]
                            .as_str()
                            .or(of_page.as_deref()),
                        seconds,
                    )),
                },
                hosts::PageAnswer::Failed(reason) => Outcome::Failed(reason),
            });
        }
        if let Some(reason) = sent["gone"].as_str() {
            return Ok(Outcome::Gone(reason.to_string()));
        }
        if let Some(reason) = sent["failed"].as_str() {
            return Ok(Outcome::Failed(reason.to_string()));
        }
        if let Some(reason) = sent["later"].as_str() {
            return Ok(Outcome::Later {
                reason: reason.to_string(),
                seconds: sent["seconds"].as_u64().map(|fallback| {
                    let st = haul_core::lock::held(fetch_state);
                    hosts::page_retry_after(st.folder_scripts.page_retry_after(), fallback)
                }),
            });
        }
        if let (Some(take), Some(_)) = (p.take_links, sent["links"].as_array()) {
            let strings = |key: &str| -> Vec<String> {
                sent[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| l.as_str().map(str::to_string))
                    .collect()
            };
            let shown = Shown {
                links: strings("links"),
                downloads: strings("downloads"),
                text: strings("shown"),
                title: sent["title"].as_str().map(str::to_string),
            };
            if shown != offered {
                offered = shown;
                if take(&offered) {
                    return Ok(Outcome::Listed);
                }
            }
            if pass_ctx.session().dropped_page_events() == 0
                && p.ends_settled
                && sent["settled"].as_bool() == Some(true)
            {
                if hosts::is_paste(p.url)
                    && let Some(text) = sent["text"].as_str()
                {
                    let length = sent["length"].as_u64().map(|n| n as usize);
                    hosts::keep_shown_text(&hosts::real(p.url), text, length);
                }
                return Ok(Outcome::Settled);
            }
            if final_read {
                return Ok(ended_pass(
                    &cut,
                    p.url,
                    &sent,
                    pass_ctx.session().dropped_events(),
                    haul_core::lock::held(fetch_state).folder_scripts.limited,
                ));
            }
            continue;
        }
        let mut files = Vec::new();
        for f in sent["files"].as_array().into_iter().flatten() {
            let Some(url) = f["url"].as_str().filter(|u| u.starts_with("http")) else {
                continue;
            };
            files.push(File {
                url: url.to_string(),
                name: f["name"]
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .map(str::to_string),
                size: f["size"].as_u64(),
                body: f["body"].as_str().map(str::to_string),
                cookie: haul_cdp::session_cookie_header_for(pass_ctx.session(), url).await,
            });
        }
        if !files.is_empty() {
            if let Some(ref button) = last_pressed {
                remember_winning_button(p.url, button);
            }
            let agent = sent["agent"].as_str().map(str::to_string);
            let page = sent["page"]
                .as_str()
                .filter(|p| !p.is_empty())
                .map(str::to_string);
            return Ok(Outcome::Files { files, agent, page });
        }
        if final_read {
            return Ok(ended_pass(
                &cut,
                p.url,
                &sent,
                pass_ctx.session().dropped_events(),
                haul_core::lock::held(fetch_state).folder_scripts.limited,
            ));
        }
    }
}

/// What a pass that ends without its page's word came to: the captcha that
/// was in its way, or what the page's last read says.
fn ended_pass(
    cut: &cut::Widget,
    url: &str,
    sent: &Value,
    gap: u64,
    script_limited: bool,
) -> Outcome {
    match cut.end().filter(|_| gap == 0) {
        Some(end) => Outcome::Incomplete(end),
        None => expired_pass(url, sent, gap, script_limited),
    }
}

/// What a page that never handed anything over came to, by its last read.
pub(crate) fn expired_pass(url: &str, sent: &Value, gap: u64, script_limited: bool) -> Outcome {
    use haul_core::pass_ends::PageEnd;
    if gap > 0 {
        tracing::warn!(gap, "browser event history incomplete");
        return Outcome::Incomplete(PageEnd::EventGap);
    }
    let end = if hosts::site_of(&hosts::real(url)) == "gofile.io" {
        PageEnd::folder(sent["folderStage"].as_str())
    } else {
        PageEnd::Unknown
    };
    match end {
        PageEnd::Waiting if script_limited => Outcome::Incomplete(PageEnd::ScriptLimited),
        PageEnd::Empty | PageEnd::Nested => Outcome::NoDirectFiles(end),
        _ => Outcome::Incomplete(end),
    }
}

async fn answer_asks(session: &mut CdpSession, handle: &Handle) {
    let asks: Vec<Ask> = std::mem::take(&mut *haul_core::lock::held(&handle.asks));
    for ask in asks {
        let answer = match ask.what {
            PageAsk::Click(selector) => click_selector(session, &selector).await,
            PageAsk::Cookies => match session.call("Network.getCookies", json!({})).await {
                Ok(c) => {
                    let agent = probe::user_agent(session).await;
                    Ok(json!({ "cookies": c["cookies"], "user_agent": agent }))
                }
                Err(e) => Err(e),
            },
            PageAsk::Look => {
                use base64::Engine as _;
                let seen = look(session).await;
                Ok(json!({
                    "page": serde_json::from_str::<Value>(&seen.page).unwrap_or(Value::String(seen.page)),
                    "screenshot_png_base64": seen.shot.map(|png| base64::engine::general_purpose::STANDARD.encode(png)),
                }))
            }
            PageAsk::Eval(script) => session
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": script, "returnByValue": true, "awaitPromise": true }),
                )
                .await
                .map(|a| a["result"]["value"].clone()),
        };
        let _ = ask.reply.send(answer);
    }
}

/// Whether the page is on its site past Cloudflare's check: loaded, and
/// not the check's own page, which answers 403 (or 503) and reloads the
/// page once it passes.
const PAST_CHECK: &str = r#"(() => {
  if (!location.protocol.startsWith('http') || document.readyState === 'loading') return false;
  const status = performance.getEntriesByType('navigation')[0]?.responseStatus;
  return status ? status < 400 : !/^just a moment/i.test(document.title);
})()"#;

/// Once the page is past the check in front of its site, the cookies
/// Cloudflare or AWS WAF set for it, as `Set-Cookie` lines; `None` while
/// the check is still on.
async fn clearance(session: &CdpSession, url: &str) -> Option<Vec<String>> {
    let lines = haul_cdp::session_clearance_lines(session, url).await?;
    let past = session
        .call(
            "Runtime.evaluate",
            json!({ "expression": PAST_CHECK, "returnByValue": true }),
        )
        .await
        .ok()?;
    if past["result"]["value"].as_bool() != Some(true) {
        return None;
    }
    Some(lines)
}

/// The file `Browser.downloadWillBegin` params tell of.
fn download_in_params(params: &Value) -> Option<Download> {
    let dl = haul_cdp::parse_download_will_begin(params)?;
    Some(Download {
        url: dl.url,
        name: dl.suggested_filename,
    })
}

/// Whether the file at `url`, offered on a page whose own site is `home`
/// (a wrapper's or a paste's, which shows what it has where it is), is an
/// advert's: one from any other site.
fn advert_file(home: Option<&str>, url: &str) -> bool {
    home.is_some_and(|home| hosts::site_of(url) != home)
}

/// Hides the single shared off-screen Chromium daemon's window from the
/// Windows taskbar (one-shot, no polling thread).
#[cfg(windows)]
mod taskbar {
    use windows_sys::{
        Win32::{
            Foundation::{GetLastError, HWND, LPARAM, SetLastError},
            UI::WindowsAndMessaging::{
                EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW,
                GetWindowThreadProcessId, IsWindowVisible, SW_HIDE, SW_SHOWNOACTIVATE,
                SetWindowLongPtrW, ShowWindow, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
            },
        },
        core::BOOL,
    };

    fn windows_of(pid: u32) -> Vec<HWND> {
        struct Search {
            pid: u32,
            found: Vec<HWND>,
        }
        unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: `lparam` is the `Search` below, alive for the call.
            let search = unsafe { &mut *(lparam as *mut Search) };
            let mut owner = 0;
            // SAFETY: plain queries on a window handle Windows gave us.
            unsafe {
                GetWindowThreadProcessId(hwnd, &mut owner);
                if owner == search.pid
                    && IsWindowVisible(hwnd) != 0
                    && GetWindow(hwnd, GW_OWNER).is_null()
                {
                    search.found.push(hwnd);
                }
            }
            1
        }
        let mut search = Search {
            pid,
            found: Vec::new(),
        };
        // SAFETY: the callback only touches `search`, which outlives the call.
        unsafe { EnumWindows(Some(each), &mut search as *mut Search as LPARAM) };
        search.found
    }

    fn set_tool(hwnd: HWND, tool: bool) {
        // SAFETY: reading and writing a window's extended style.
        unsafe {
            SetLastError(0);
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if style == 0 && GetLastError() != 0 {
                return;
            }
            let want = if tool {
                (style | WS_EX_TOOLWINDOW) & !WS_EX_APPWINDOW
            } else {
                (style & !WS_EX_TOOLWINDOW) | WS_EX_APPWINDOW
            };
            if want == style {
                return;
            }
            ShowWindow(hwnd, SW_HIDE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want as isize);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }

    pub fn hide(pid: u32) {
        for hwnd in windows_of(pid) {
            set_tool(hwnd, true);
        }
    }
}

#[cfg(not(windows))]
mod taskbar {
    pub fn hide(_pid: u32) {}
}

/// What a page showed when it was given up on, for the log.
#[derive(Debug)]
pub struct Look {
    /// Its title, address, frames, scripts, Turnstile answers, buttons and
    /// first 50 links, as JSON.
    pub page: String,
    /// A PNG of it, when the browser gave one.
    pub shot: Option<Vec<u8>>,
    /// A puzzle stood where the checkbox was pressed: the verdict is a
    /// picture, so the engine does not pass the page again on a timer.
    pub puzzle: bool,
}

const LOOK: &str = r#"JSON.stringify({
  title: document.title,
  url: location.href,
  frames: [...document.querySelectorAll('iframe')].map((f) => f.src.slice(0, 100)),
  scripts: [...document.scripts].map((s) => s.src).filter((s) => /^https?:/.test(s)).map((s) => s.slice(0, 100)).slice(0, 30),
  turnstile: [...document.querySelectorAll('[name="cf-turnstile-response"]')].map((i) => (i.value ? 'answered' : 'empty')),
  buttons: [...document.querySelectorAll('button, input[type=submit]')]
    .filter((b) => b.offsetParent)
    .map((b) => (b.innerText || b.value || '').trim().slice(0, 40)),
  links: [...document.querySelectorAll('a[href]')].map((a) => a.href).filter((h) => /^https?:/.test(h)).slice(0, 50),
})"#;

/// Lists the buttons a person might press to download the file on a host's
/// page, in the page's order (walking the main document, open Shadow DOMs,
/// and same-origin iframes). Evaluated in Haul's isolated world so Cloudflare
/// cannot observe the DOM query; Rust filters off-site `href`s
/// ([`download_href_allowed`]) and picks one ([`Presser`]).
const LIST_DOWNLOADS: &str = r#"(() => {
  if (document.readyState === 'loading') return null;
  const collect = (root, out) => {
    const sel = 'a, button, input[type=submit], input[type=button], [role=button]';
    for (const el of root.querySelectorAll(sel)) out.push({ el, root });
    for (const host of root.querySelectorAll('*')) {
      if (host.shadowRoot) collect(host.shadowRoot, out);
      if (host.tagName === 'IFRAME') {
        try {
          if (host.contentDocument) collect(host.contentDocument, out);
        } catch {}
      }
    }
  };
  for (const field of document.querySelectorAll('[name=cf-turnstile-response], [name=g-recaptcha-response], [name=h-captcha-response], [name=cutcaptcha-response]')) {
    if (!field.value) return [];
  }
  const says = /\b(download|get\s*(the\s*|your\s*)?(link|file)|t[ée]l[ée]charger|herunterladen|descargar|scarica(re)?|baixar)\b|скачать|下载|ダウンロード/i;
  const not = /premium|fast(er)?\s*download|\bvip\b|install|extension|\bapp\b|torrent|manager|browser|register|sign\s*up|log\s*in|creating|generating|please\s+wait|\bwait\b/i;
  const floats = (el) => {
    for (let e = el; e && e.nodeType === 1 && e !== e.ownerDocument.body; e = e.parentElement) {
      if (getComputedStyle(e).position === 'fixed') return true;
    }
    return false;
  };
  const visible = (el) => {
    if (typeof el.checkVisibility === 'function') {
      if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) return false;
    } else if (!el.offsetParent) {
      return false;
    }
    const box = el.getBoundingClientRect();
    return box.width > 0 && box.height > 0;
  };
  const resolveHref = (el) => {
    const href = el.getAttribute('href');
    if (!href || href.startsWith('#') || /^javascript:/i.test(href)) return null;
    try {
      const to = new URL(href, el.ownerDocument.location.href);
      return /^https?:$/.test(to.protocol) ? to.href : 'invalid:';
    } catch {
      return 'invalid:';
    }
  };
  const words = (el) => (el.innerText || el.value || el.getAttribute('aria-label') || '').trim();
  const all = [];
  collect(document, all);
  return all.flatMap(({ el }, at) => {
    const text = words(el);
    if (!says.test(text) || not.test(text) || text.length > 60) return [];
    if (el.closest('[rel~="sponsored" i]')) return [];
    if (el.disabled || el.getAttribute('aria-disabled') === 'true' || /\b(disabled|dk-btn-disabled|dk-btn-blocked)\b/i.test(String(el.className || ''))) return [];
    if (!visible(el) || floats(el)) return [];
    const href = resolveHref(el);
    if (href === 'invalid:') return [];
    return [{ key: `${at} ${text.slice(0, 40)}`, text: text.slice(0, 40), href, download: el.hasAttribute('download') }];
  });
})()"#;

/// Brings the button keyed `KEY` ([`LIST_DOWNLOADS`]) into view, pierces
/// transparent/iframe clickjacking overlays covering its center, and returns
/// its top-level viewport coordinates.
const BUTTON_AT: &str = r#"((key) => {
  const at = parseInt(key, 10);
  const all = [];
  const collect = (root) => {
    const sel = 'a, button, input[type=submit], input[type=button], [role=button]';
    for (const el of root.querySelectorAll(sel)) all.push(el);
    for (const host of root.querySelectorAll('*')) {
      if (host.shadowRoot) collect(host.shadowRoot);
      if (host.tagName === 'IFRAME') {
        try {
          if (host.contentDocument) collect(host.contentDocument);
        } catch {}
      }
    }
  };
  collect(document);
  const el = all[at];
  const text = el && (el.innerText || el.value || el.getAttribute('aria-label') || '').trim().slice(0, 40);
  if (!el || `${at} ${text}` !== key) return null;
  const link = el.closest('a[target]');
  if (link) link.target = '_self';
  el.scrollIntoView({ block: 'center', behavior: 'instant' });
  const box = el.getBoundingClientRect();
  let x = box.x + box.width / 2;
  let y = box.y + box.height / 2;
  let win = el.ownerDocument.defaultView;
  while (win && win !== window && win.frameElement) {
    const f = win.frameElement;
    const fr = f.getBoundingClientRect();
    const cs = win.parent.getComputedStyle(f);
    x += fr.x + f.clientLeft + (parseFloat(cs.paddingLeft) || 0);
    y += fr.y + f.clientTop + (parseFloat(cs.paddingTop) || 0);
    win = win.parent;
  }
  if (el.ownerDocument === document) {
    for (let k = 0; k < 8; k++) {
      const over = document.elementFromPoint(x, y);
      if (!over || over === el || el.contains(over) || over.contains(el)) break;
      const said = (over.innerText || '').trim();
      if (said && over.tagName !== 'IFRAME') break;
      over.style.setProperty('pointer-events', 'none', 'important');
    }
  }
  return { x, y };
})(KEY)"#;

/// Remembers the normalized label of the last download button that produced a
/// file per site, so subsequent passes on the same host click the proven
/// button first instead of probing decoy buttons.
fn winning_buttons() -> &'static Mutex<HashMap<String, String>> {
    static MAP: LazyLock<Mutex<HashMap<String, String>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    &MAP
}

fn remember_winning_button(page_url: &str, text: &str) {
    let site = hosts::site_of(&hosts::real(page_url));
    let label = text.trim().to_ascii_lowercase();
    if !site.is_empty() && !label.is_empty() {
        haul_core::lock::held(winning_buttons()).insert(site, label);
    }
}

fn prioritize_winning_button(page_url: &str, listed: &mut [Candidate]) {
    let site = hosts::site_of(&hosts::real(page_url));
    let Some(winner) = haul_core::lock::held(winning_buttons()).get(&site).cloned() else {
        return;
    };
    listed.sort_by_key(|c| usize::from(c.text.trim().to_ascii_lowercase() != winner));
}

/// Whether a download button's `href` is safe to click from `page_url`.
fn download_href_allowed(page_url: &str, href: Option<&str>, has_download_attr: bool) -> bool {
    let Some(href) = href else {
        return true;
    };
    let real_page = hosts::real(page_url);
    let real_href = hosts::real(href);
    hosts::site_of(&real_href) == hosts::site_of(&real_page)
        || hosts::same_known_host(&real_page, &real_href)
        || (has_download_attr && hosts::names_a_file(&real_href))
}

/// Presses the download button [`Presser`] picks among those the page
/// lists ([`LIST_DOWNLOADS`]), as a person would.
async fn press_download(
    session: &mut CdpSession,
    page_url: &str,
    presser: &mut Presser,
) -> Option<String> {
    let listed = session.evaluate_apart(LIST_DOWNLOADS).await.ok()?;
    let mut listed: Vec<Candidate> = listed
        .as_array()?
        .iter()
        .filter_map(|c| {
            let href = c["href"].as_str();
            let dl = c["download"].as_bool().unwrap_or(false);
            if !download_href_allowed(page_url, href, dl) {
                return None;
            }
            Some(Candidate {
                key: c["key"].as_str()?.to_string(),
                text: c["text"].as_str().unwrap_or_default().to_string(),
            })
        })
        .collect();
    prioritize_winning_button(page_url, &mut listed);
    let next = presser.pick(&listed, Instant::now())?;
    let find = BUTTON_AT.replace("KEY", &serde_json::to_string(&next.key).ok()?);
    let at = session.evaluate_apart(&find).await.ok()?;
    let (Some(x), Some(y)) = (at["x"].as_f64(), at["y"].as_f64()) else {
        return None;
    };
    probe::click_at(session, x, y).await.ok()?;
    Some(next.text.clone())
}

/// The steps a walked page offers ([`haul_core::walker`]), and whether its
/// captcha still waits for its answer.
const WALK_STEPS: &str = r#"(() => {
  if (document.readyState === 'loading') return null;
  if (document.querySelector('.dl-wraps-item[aria-busy="true" i], .download-links[aria-busy="true" i]')) {
    globalThis.listingStarted ??= performance.now();
    if (performance.now() - globalThis.listingStarted < 2400) return null;
  } else {
    delete globalThis.listingStarted;
  }
  const GO = /\b(continue|get\s*(the\s*|your\s*)?link|go\s*to\s*(the\s*|your\s*)?(link|url|download)|skip\s*ad|verify|proceed|click\s*here|unlock|open\s*link|i'?m?\s*(am\s*)?not\s*a\s*robot|generate|show\s*link|visit\s*link|get\s*url|download|weiter|fortfahren|continuer|suivant|continuar|siguiente|continua|avanti|prosegui|t[ée]l[ée]charger|herunterladen|descargar|scarica(re)?|baixar)\b|далее|продолжить|скачать|继续|下一步|下载|ダウンロード/i;
  const ALONE = /^\W*(go|next|link|skip|human|start)\W*$/i;
  const AD = /\b(premium|usenet|vpn|install|sponsor|advert|sign\s*up|register|log\s*in|login|subscribe|notification|allow|app|extension|faster|high.?speed|payment|payout|proof|torrent)\b/i;
  const site = (host) => host.split('.').slice(-2).join('.');
  const shown = (el) => {
    const box = el.getBoundingClientRect();
    if (box.width < 8 || box.height < 8) return false;
    for (let e = el; e && e.nodeType === 1; e = e.parentElement) {
      const s = getComputedStyle(e);
      if (s.display === 'none' || s.visibility === 'hidden' || Number(s.opacity) < 0.1) return false;
    }
    return true;
  };
  const words = (el) => (el.innerText || el.value || el.getAttribute('aria-label') || el.title || '').trim().replace(/\s+/g, ' ');
  const drawn = (el) => {
    if (/btn|button/i.test(`${el.className} ${el.id}`)) return true;
    return [el, ...el.children].some((n) => {
      const s = getComputedStyle(n);
      const filled = s.backgroundColor && !/rgba\(0, 0, 0, 0\)|transparent/.test(s.backgroundColor);
      return filled || (parseFloat(s.borderTopWidth) > 0 && s.borderTopStyle !== 'none');
    });
  };
  const all = [...document.querySelectorAll('button, input[type=submit], input[type=button], a, [role=button], [onclick]')];
  const pending = new Set();
  for (const field of document.querySelectorAll('[name=cf-turnstile-response], [name=g-recaptcha-response], [name=h-captcha-response], [name=cutcaptcha-response]')) {
    if (!field.value) pending.add(field.form || null);
  }
  const targets = new Set();
  const published = new Set();
  const steps = all.flatMap((el, at) => {
    const passive = pending.size && el.tagName === 'A';
    if (pending.size && !passive && (pending.has(null) || !el.form || pending.has(el.form) || el.type !== 'submit')) return [];
    const text = words(el).slice(0, 50);
    if (text.length > 40 || text.split(' ').length > 6 || AD.test(text)) return [];
    if (pending.size && !passive && !/^(?:download(?: file)?|get (?:the |your )?link|scarica(?: file)?)$/i.test(text)) return [];
    if (el.matches(':disabled') || el.getAttribute('aria-disabled') === 'true' || /\bdisabled\b/.test(el.className)) return [];
    if (el.closest('[rel~="sponsored" i]')) return [];
    const named = GO.test(text) || ALONE.test(text);
    const icon = !text && el.matches('button, [role=button]') && el.querySelector('svg, img');
    if ((!named && !icon) || !shown(el)) return [];
    const handler = el.getAttribute('onclick') || '';
    const target = handler.match(/^\s*(?:window\.)?location(?:\.href)?\s*=\s*(['"])(https?:\/\/[^'"\\\s]+)\1\s*;?\s*$/i)
      || handler.match(/^\s*(?:window\.)?(?:open|location\.assign)\(\s*(['"])(https?:\/\/[^'"\\\s]+)\1\s*(?:,\s*['"]_blank['"]\s*)?\)\s*;?\s*$/i);
    if (target && !passive) targets.add(target[2]);
    if (!named) return [];
    let leads = null;
    const href = el.tagName === 'A' ? el.getAttribute('href') || '' : '';
    if (href && !/^(#|javascript:)/i.test(href)) {
      try {
        const to = new URL(href, location.href);
        if (/^https?:$/.test(to.protocol) && site(to.hostname) !== site(location.hostname)) leads = to.href;
      } catch {}
    }
    if (passive) {
      if (leads) published.add(leads);
      return [];
    }
    const plain = el.tagName === 'A' && Boolean(href) && !/^javascript:/i.test(href) && el.getAttribute('role') !== 'button' && !el.hasAttribute('onclick') && !drawn(el);
    const box = el.getBoundingClientRect();
    const rank = (leads ? 2 : 0) + (box.top >= 0 && box.bottom <= innerHeight ? 0 : 1);
    const scrolls = href.length > 1 && href[0] === '#' && !el.hasAttribute('onclick') && Boolean(document.getElementById(href.slice(1)));
    return [{ key: `${at} ${text}`, text, leads, rank, plain, scrolls }];
  });
  steps.sort((a, b) => a.rank - b.rank);
  const waits = pending.size > 0 && !steps.length;
  const pageWide = pending.has(null);
  const hurried = performance.getEntriesByName('hurried', 'mark').length > 0;
  const headings = document.readyState === 'loading' ? [] :
    [document.title, ...Array.from(document.querySelectorAll('h1,h2,h3'), h => h.innerText)];
  return { url: location.href, headings, hurried, waits, steps, targets: [...targets], published: [...published],
    pendingForms: pending.size - Number(pageWide), pageWide };
})()"#;

/// Brings the step keyed `KEY` ([`WALK_STEPS`]) into view, keeps what it
/// opens in this tab, pierces empty overlays or returns a blocking dialog's
/// accept button, and gives the middle of it to click.
const WALK_STEP_AT: &str = r#"((key) => {
  const at = parseInt(key, 10);
  const el = document.querySelectorAll('button, input[type=submit], input[type=button], a, [role=button], [onclick]')[at];
  const words = (e) => (e.innerText || e.value || e.getAttribute('aria-label') || e.title || '').trim().replace(/\s+/g, ' ');
  if (!el || `${at} ${words(el).slice(0, 50)}` !== key) return null;
  const form = el.form || el.closest('form');
  if (form && form.target && form.target !== '_self') form.target = '_self';
  const link = el.closest('a[target]');
  if (link) link.target = '_self';
  el.scrollIntoView({ block: 'center', behavior: 'instant' });
  let best = null;
  for (const n of [el, ...el.querySelectorAll('*')]) {
    const r = n.getBoundingClientRect();
    const area = r.width * r.height;
    if (area > 0 && (!best || area > best.area)) best = { area, r };
  }
  if (!best) return null;
  const x = best.r.x + best.r.width / 2;
  const y = best.r.y + best.r.height / 2;
  const YES = /^(accept|agree|consent|i agree|allow all|accept all|got it|ok|okay|close|no,? thanks|continue|×|x|yes)\b/i;
  for (let k = 0; k < 8; k++) {
    const over = document.elementFromPoint(x, y);
    if (!over || over === el || el.contains(over) || over.contains(el)) break;
    const said = (over.innerText || '').trim();
    if (said && over.tagName !== 'IFRAME') {
      let root = over;
      for (let p = over; p && p !== document.body; p = p.parentElement) {
        const s = getComputedStyle(p);
        if (s.position === 'fixed' || s.position === 'absolute' || p.getAttribute('role') === 'dialog' || p.tagName === 'DIALOG') root = p;
      }
      const yes = [...root.querySelectorAll('button, a, [role=button], input[type=button], input[type=submit]')]
        .map((b) => ({ t: words(b).slice(0, 40), r: b.getBoundingClientRect() }))
        .find((b) => b.t && b.r.width > 4 && YES.test(b.t));
      const blocked = said.replace(/\s+/g, ' ').slice(0, 160);
      return yes ? { blocked, answer: { text: yes.t, x: yes.r.x + yes.r.width / 2, y: yes.r.y + yes.r.height / 2 } } : { blocked };
    }
    over.style.setProperty('pointer-events', 'none', 'important');
  }
  return { x, y };
})(KEY)"#;

/// What a checkbox gate waits for next: pressed once per document load, then
/// its answer watched for, and a puzzle it opens never pressed.
#[derive(Debug, Default, PartialEq, Clone, Copy)]
enum GateStep {
    #[default]
    Resting,
    /// Its checkbox pressed once in document generation `u64`.
    Press(u64),
    /// A puzzle stands where the checkbox was: leave the page to a person.
    Puzzle,
}

/// One turn at a checkbox reCAPTCHA/hCaptcha gate using pure CDP `DOM.*`
/// probing (zero `document.querySelector` in page JS).
async fn checkbox_gate(
    session: &CdpSession,
    p: &Pass<'_>,
    gate: &mut GateStep,
    doc_generation: u64,
) -> GateStep {
    if let GateStep::Press(prev) = *gate
        && prev != doc_generation
    {
        *gate = GateStep::Resting;
    }
    let state = match probe::checkbox_gate_probe(session).await {
        Ok(state) => state,
        Err(_) => return GateStep::Resting,
    };
    match state {
        CheckboxGateState::NoneOrAnswered => {
            *gate = GateStep::Resting;
            GateStep::Resting
        }
        CheckboxGateState::Invisible => GateStep::Resting,
        CheckboxGateState::Puzzle => {
            if *gate != GateStep::Puzzle {
                haul_core::debug::emit(
                    "pass",
                    json!({ "event": "gate", "id": p.item, "url": p.url, "gate": "reCAPTCHA/hCaptcha", "step": "puzzle" }),
                );
            }
            *gate = GateStep::Puzzle;
            GateStep::Puzzle
        }
        CheckboxGateState::Checkbox { x, y } => {
            if matches!(*gate, GateStep::Press(_)) {
                return GateStep::Resting;
            }
            if probe::click_at(session, x, y).await.is_ok() {
                haul_core::debug::emit(
                    "pass",
                    json!({ "event": "gate", "id": p.item, "url": p.url, "gate": "reCAPTCHA/hCaptcha", "step": "checkbox" }),
                );
                *gate = GateStep::Press(doc_generation);
            }
            GateStep::Resting
        }
    }
}

enum WalkDecision {
    Wait,
    Over(Option<String>, WalkEnd),
    Reload,
    Back(String),
    Press(Step),
}

/// One move of the walk ([`Pass::walk`]) on the page as it is now.
async fn walk(
    session: &mut CdpSession,
    fetch_state: &Mutex<FetchState>,
    walk_phase: &mut Option<&'static str>,
    p: &Pass<'_>,
) -> Option<Outcome> {
    let seen = session.evaluate_apart(WALK_STEPS).await.ok()?;
    let address = seen["url"].as_str()?.to_string();
    let steps: Vec<Step> = seen["steps"]
        .as_array()?
        .iter()
        .filter_map(|c| {
            let leads = c["leads"].as_str().map(|l| hosts::real(l).into_owned());
            if c["plain"].as_bool() == Some(true)
                && !leads.as_deref().is_some_and(hosts::walk_ends_at)
            {
                return None;
            }
            Some(Step {
                key: c["key"].as_str()?.to_string(),
                text: c["text"].as_str().unwrap_or_default().to_string(),
                leads,
                scrolls: c["scrolls"].as_bool().unwrap_or(false),
            })
        })
        .collect();
    let waits = seen["waits"].as_bool().unwrap_or(false);

    if !waits {
        let presses = haul_core::lock::held(fetch_state).walk.as_ref()?.presses();
        let headings = seen["headings"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        if let Some(reason) = hosts::walk_removed(p.url, &address, presses, &headings) {
            return Some(Outcome::Gone(reason));
        }
    }

    // The click opened the next page in a new tab, which is closed, and
    // sent this one to an advert: on to that page.
    let next_tab = {
        let mut state = haul_core::lock::held(fetch_state);
        let FetchState { walk, opened, .. } = &mut *state;
        let walker = walk.as_mut()?;
        if seen["hurried"] == true {
            walker.countdown_hurried();
        }
        let lost = !walker.been_on(&hosts::site_of(&address));
        let ours = opened
            .as_ref()
            .is_some_and(|to| walker.been_on(&hosts::site_of(to)));
        opened
            .take_if(|_| lost)
            .filter(|_| ours)
            .inspect(|_| walker.set_out(Instant::now()))
    };
    if let Some(to) = next_tab {
        haul_core::debug::emit(
            "pass",
            json!({ "event": "tab_followed", "id": p.item, "url": p.url, "to": to }),
        );
        let _ = session.call("Page.navigate", json!({ "url": to })).await;
        return None;
    }

    let mut known: Vec<String> = Vec::new();
    // What a press opened in a new tab may be where the walk leads.
    if let Some(to) = haul_core::lock::held(fetch_state)
        .opened
        .take_if(|to| hosts::walk_ends_at(&hosts::real(to)))
        && tauri::Url::parse(&to).is_ok_and(|u| u.path().len() > 1 || u.query().is_some())
    {
        known.push(hosts::real(&to).into_owned());
    }
    if !waits {
        for raw in seen["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let target = hosts::real(raw);
            if hosts::walk_ends_at(&target)
                && tauri::Url::parse(&target)
                    .is_ok_and(|u| u.path().len() > 1 || u.query().is_some())
                && !known.iter().any(|k| k == target.as_ref())
            {
                known.push(target.into_owned());
            }
        }
    }
    let explicit = !known.is_empty();
    let published = seen["published"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for raw in steps
        .iter()
        .filter_map(|s| s.leads.as_deref())
        .chain(published)
    {
        let to = hosts::real(raw);
        if hosts::walk_ends_at(&to) && !known.iter().any(|k| k == to.as_ref()) {
            known.push(to.into_owned());
        }
    }
    if !known.is_empty() && (p.take_links.is_none() || explicit) {
        return Some(Outcome::LedTo(known));
    }

    let (phase, decision) = {
        let mut st = haul_core::lock::held(fetch_state);
        let walker = st.walk.as_mut()?;
        let now = Instant::now();
        let next = walker.propose(&address, &steps, waits, now);
        let phase = match next {
            Next::Wait if waits => "captcha",
            Next::Wait if steps.is_empty() => "no_step",
            Next::Wait => "step_visible",
            Next::Press(_) => "press",
            Next::Reload => "reload",
            Next::Back(_) => "back",
            Next::Over => "over",
        };
        let decision = match next {
            Next::Wait => WalkDecision::Wait,
            Next::Over => WalkDecision::Over(
                walker.left_site().map(str::to_string),
                walker.end(now, waits, steps.len()),
            ),
            Next::Reload => WalkDecision::Reload,
            Next::Back(page) => WalkDecision::Back(page),
            Next::Press(step) => WalkDecision::Press(step.clone()),
        };
        (phase, decision)
    };

    let emit = |event: &str, more: Value| {
        let mut signal = json!({ "event": event, "id": p.item, "url": p.url, "at": address });
        if let (Value::Object(signal), Value::Object(more)) = (&mut signal, more) {
            signal.extend(more);
        }
        haul_core::debug::emit("pass", signal);
    };
    if walk_phase.replace(phase) != Some(phase) {
        let pending_forms = seen["pendingForms"].as_u64().unwrap_or_default();
        let page_wide = seen["pageWide"].as_bool().unwrap_or_default();
        tracing::debug!(item = %p.item, phase, choices = steps.len(), pending_forms, page_wide, "walk phase");
    }

    match decision {
        WalkDecision::Wait => None,
        WalkDecision::Over(left, accounting) => {
            let seen = look(session).await;
            emit(
                "nowhere",
                json!({
                    "captcha": waits,
                    "left_site": left,
                    "accounting": accounting,
                    "showed": serde_json::from_str::<Value>(&seen.page).unwrap_or(Value::Null),
                }),
            );
            Some(if waits {
                Outcome::WantsPerson(seen)
            } else {
                Outcome::WalkEnded(accounting)
            })
        }
        WalkDecision::Reload => {
            emit("reload", json!({}));
            let _ = session.call("Page.reload", json!({})).await;
            None
        }
        WalkDecision::Back(page) => {
            emit("back", json!({ "to": page }));
            let _ = session.call("Page.navigate", json!({ "url": page })).await;
            None
        }
        WalkDecision::Press(step) => {
            // Before the first press leaves the walk's own site.
            let home = {
                let mut state = haul_core::lock::held(fetch_state);
                match state.hurry {
                    true => state.walk.as_mut()?.hurry_past(),
                    false => None,
                }
            };
            if let Some(home) = home {
                let source = HURRY.replace("__HAUL_HOME__", &home);
                let _ = session
                    .call(
                        "Page.addScriptToEvaluateOnNewDocument",
                        json!({ "source": source }),
                    )
                    .await;
            }
            let find = WALK_STEP_AT.replace("KEY", &serde_json::to_string(&step.key).ok()?);
            let at = session.evaluate_apart(&find).await.ok()?;
            let answer = &at["answer"];
            if let (Some(x), Some(y)) = (answer["x"].as_f64(), answer["y"].as_f64()) {
                emit(
                    "dialog",
                    json!({ "said": at["blocked"], "button": answer["text"] }),
                );
                let _ = probe::click_at(session, x, y).await;
                return None;
            }
            if at["blocked"].is_string() {
                emit("dialog", json!({ "said": at["blocked"] }));
                return None;
            }
            let (Some(x), Some(y)) = (at["x"].as_f64(), at["y"].as_f64()) else {
                return None;
            };
            let ack = probe::click_at_checked(session, x, y, || {
                if p.handle.stop.load(Ordering::Relaxed) {
                    return false;
                }
                let mut state = haul_core::lock::held(fetch_state);
                state
                    .walk
                    .as_mut()
                    .is_some_and(|w| w.begin_dispatch(&step, Instant::now()))
            })
            .await
            .is_ok();
            if !haul_core::lock::held(fetch_state)
                .walk
                .as_mut()?
                .finish_dispatch(&step, ack)
            {
                emit("delivery_unknown", json!({}));
                return None;
            }
            emit("press", json!({ "button": step.text, "leads": step.leads }));
            None
        }
    }
}

/// Clicks the middle of the first element matching `selector` purely via CDP
/// `DOM.*` + `Input.dispatchMouseEvent` (zero page-world `document.querySelector`).
async fn click_selector(session: &CdpSession, selector: &str) -> Result<Value, String> {
    let Some(node_id) = probe::query_selector(session, selector).await? else {
        return Err(format!("nothing on the page matches {selector}"));
    };
    let rect = probe::click_node(session, node_id).await?;
    let (x, y) = rect.center();
    Ok(json!({ "clicked": [x, y] }))
}

async fn look(session: &mut CdpSession) -> Look {
    // What a pass ends on is worth reading past its time.
    session.set_deadline(None);
    let page = session
        .evaluate_apart(LOOK)
        .await
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "(the page did not answer)".into());
    let shot = session
        .call("Page.captureScreenshot", json!({ "format": "png" }))
        .await
        .ok()
        .and_then(|a| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD
                .decode(a["data"].as_str()?)
                .ok()
        });
    Look {
        page,
        shot,
        puzzle: false,
    }
}

#[cfg(test)]
mod download_tests {
    use super::*;

    #[test]
    fn separate_installations_do_not_share_profiles() {
        let profile = |exe: &str| {
            super::daemon_profile_dir(
                std::path::Path::new("root"),
                std::path::Path::new(exe),
                true,
            )
        };
        assert_ne!(profile("one/browser.exe"), profile("two/browser.exe"));
    }
    #[test]
    fn cpu_samples_follow_process_ids_and_include_new_renderers() {
        let before = serde_json::json!([{"id":1,"type":"renderer","cpuTime":1.0},{"id":2,"type":"GPU","cpuTime":0.5}]);
        let after = serde_json::json!([{"id":2,"type":"GPU","cpuTime":0.75},{"id":1,"type":"renderer","cpuTime":1.1},{"id":3,"type":"renderer","cpuTime":0.2}]);
        let delta = super::cpu_delta(&before, &after);
        assert_eq!(delta["gpu_ms"], 250);
        assert_eq!(delta["renderer_ms"], 300);
    }

    #[test]
    fn a_stalled_folder_with_no_check_reports_the_last_observed_stage() {
        use haul_core::pass_ends::PageEnd;
        let url = "https://gofile.io/d/abc123";
        assert!(matches!(
            super::expired_pass(url, &serde_json::json!({"folderStage":"waiting"}), 0, false),
            super::Outcome::Incomplete(PageEnd::Waiting)
        ));
    }

    #[test]
    fn script_limit_belongs_to_one_folder_document() {
        use haul_core::pass_ends::PageEnd;
        use serde_json::json;
        let mut scripts = super::FolderScripts::default();
        let url = "https://gofile.io/d/abc123";
        scripts.navigate(&json!({"url":url,"loaderId":"current"}));
        let event = json!({"type":"Script","frameId":"main","loaderId":"current","response":{"status":429,"url":"https://gofile.io/app.js"}});
        let now = std::time::Instant::now();
        scripts.observe("child", &event, now);
        for (key, value) in [("loaderId", "old"), ("type", "Image")] {
            let mut other = event.clone();
            other[key] = json!(value);
            scripts.observe("main", &other, now);
        }
        let mut foreign = event.clone();
        foreign["response"]["url"] = json!("https://ads.example/ad.js");
        scripts.observe("main", &foreign, now);
        assert!(!scripts.limited);
        scripts.observe("main", &event, now);
        assert!(matches!(
            super::expired_pass(url, &json!({"folderStage":"waiting"}), 0, scripts.limited),
            super::Outcome::Incomplete(PageEnd::ScriptLimited)
        ));
        assert!(matches!(
            super::expired_pass(url, &json!({"folderStage":"requested"}), 0, scripts.limited),
            super::Outcome::Incomplete(PageEnd::Requested)
        ));
        scripts.navigate(&json!({"url":url,"loaderId":"next"}));
        scripts.observe("main", &event, now);
        assert!(!scripts.limited);
    }

    #[test]
    fn a_page_whose_scripts_are_limited_loads_again_when_the_server_says() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let deadline = now + Duration::from_secs(30);
        let url = "https://gofile.io/d/abc123";
        let script = |wait: &str| json!({"type":"Script","frameId":"main","loaderId":"first","response":{"status":429,"url":"https://gofile.io/app.js","headers":{"retry-after":wait}}});
        let mut scripts = super::FolderScripts::default();
        scripts.navigate(&json!({"url":url,"loaderId":"first"}));
        assert_eq!(scripts.reload_at(deadline), None);
        // The longest wait of several scripts counts.
        scripts.observe("main", &script("6"), now);
        scripts.observe("main", &script("2"), now);
        assert_eq!(
            scripts.reload_at(deadline),
            Some(now + Duration::from_secs(7))
        );
        // One past the pass's time is not waited for.
        scripts.observe("main", &script("60"), now);
        assert_eq!(scripts.reload_at(deadline), None);
        // The next document starts clean.
        scripts.navigate(&json!({"url":url,"loaderId":"second"}));
        assert_eq!(scripts.again_at, None);

        // A refused page's own wait is its document's alone.
        let page = json!({"type":"Document","frameId":"main","loaderId":"third","response":{"status":429,"url":url,"headers":{"Retry-After":"6"}}});
        scripts.observe("main", &page, now);
        assert_eq!(scripts.page_retry_after(), None);
        scripts.navigate(&json!({"url":url,"loaderId":"third"}));
        assert_eq!(scripts.page_retry_after(), Some("6"));
        scripts.navigate(
            &json!({"url":"https://filecrypt.cc/Container/AAAAAAAA.html","loaderId":"fourth"}),
        );
        assert_eq!(scripts.page_retry_after(), None);
        let mut next = page.clone();
        next["loaderId"] = json!("fourth");
        scripts.observe("main", &next, now);
        assert_eq!(scripts.page_retry_after(), Some("6"));
        assert!(!scripts.limited);
    }

    #[test]
    fn incomplete_history_cannot_confirm_an_empty_folder() {
        use haul_core::pass_ends::PageEnd;
        let url = "https://gofile.io/d/abc123";
        let sent = serde_json::json!({"folderStage":"empty"});
        assert!(matches!(
            super::expired_pass(url, &sent, 1, true),
            super::Outcome::Incomplete(PageEnd::EventGap)
        ));
        assert!(matches!(
            super::expired_pass(url, &sent, 0, true),
            super::Outcome::NoDirectFiles(PageEnd::Empty)
        ));
        assert!(matches!(
            super::expired_pass(url, &serde_json::Value::Null, 0, false),
            super::Outcome::Incomplete(PageEnd::Unknown)
        ));
    }

    #[test]
    fn a_file_the_browser_reports_is_read_from_its_event() {
        let params = json!({
            "url": "https://files.example/abc123/archive.part1.rar",
            "suggestedFilename": "archive.part1.rar",
        });
        assert_eq!(
            download_in_params(&params),
            Some(Download {
                url: "https://files.example/abc123/archive.part1.rar".into(),
                name: Some("archive.part1.rar".into()),
            })
        );
        let unnamed = json!({ "url": "https://files.example/abc123", "suggestedFilename": "" });
        assert_eq!(download_in_params(&unnamed).unwrap().name, None);
    }

    #[test]
    fn a_file_from_another_site_on_a_wrappers_page_is_an_adverts() {
        let home = Some("filecrypt.cc");
        assert!(advert_file(home, "https://downloads.example/setup.exe"));
        assert!(!advert_file(
            home,
            "https://www.filecrypt.cc/DLC/abc123.dlc"
        ));
        assert!(!advert_file(None, "https://cdn.example/archive.part1.rar"));
    }

    #[test]
    fn only_a_file_on_the_web_counts() {
        let blob = json!({ "url": "blob:https://site.example/abc123" });
        assert_eq!(download_in_params(&blob), None);
    }

    #[test]
    fn context_pages_isolates_popups_to_this_browser_context() {
        let targets = json!({
            "targetInfos": [
                { "type": "page", "targetId": "ANCHOR", "browserContextId": "default", "url": "about:blank" },
                { "type": "page", "targetId": "OTHER_PASS", "browserContextId": "ctx-2", "url": "https://other.example" },
                { "type": "page", "targetId": "TAB1", "browserContextId": "ctx-1", "url": "https://site.example/p" },
                { "type": "page", "targetId": "POPUP1", "browserContextId": "ctx-1", "url": "https://ads.example/pop" },
            ]
        });
        let (own, at) = haul_cdp::context_pages_from_value(&targets, "ctx-1", "TAB1");
        assert_eq!(own, vec!["TAB1".to_string(), "POPUP1".to_string()]);
        assert_eq!(at.as_deref(), Some("https://site.example/p"));
    }

    #[test]
    fn download_href_filter_allows_same_site_and_known_host_aliases_only() {
        assert!(download_href_allowed(
            "https://site.example/f/abc123",
            None,
            false
        ));
        assert!(download_href_allowed(
            "https://site.example/f/abc123",
            Some("https://cdn.site.example/d/archive.part1.rar"),
            false
        ));
        assert!(download_href_allowed(
            "https://vik1ngf1le.online/f/abc123",
            Some("https://vikingfile.com/d/abc123"),
            false
        ));
        assert!(!download_href_allowed(
            "https://vik1ngf1le.online/f/abc123",
            Some("https://ads.example/offer"),
            false
        ));
        assert!(download_href_allowed(
            "https://site.example/f/abc123",
            Some("https://files.example/archive.part1.rar"),
            true
        ));
    }

    #[test]
    fn bundled_browser_is_discovered_beside_executable() {
        let dir = std::env::temp_dir().join(format!("haul-bundled-{}", std::process::id()));
        let rel = if cfg!(windows) {
            r"browser\chrome.exe"
        } else {
            "browser/chrome"
        };
        let exe = dir.join(rel);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"stub").unwrap();
        let found = bundled_browser_in(&dir).expect("bundled browser found");
        assert_eq!(found.name, "Bundled");
        assert_eq!(found.exe, exe);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[path = "cut.rs"]
mod cut;

#[cfg(test)]
#[path = "walk_suite.rs"]
mod walk_suite;
