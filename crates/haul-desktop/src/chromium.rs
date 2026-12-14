//! Hosts' pages passed in a full browser Haul drives over DevTools: on
//! Windows, the Edge that comes with it (or Chrome). Cloudflare Turnstile
//! asks for its box in an embedded WebView2 every time, and passes by itself
//! in Edge, Chrome and WebKitGTK alike (docs/decisions.md has the
//! measurements), so Windows passes such pages here; Linux keeps its webview.
//!
//! On Windows background passes run off screen by default and keep one warm
//! browser per site profile across passes (creating and closing a fresh tab
//! per pass), so the off-screen window is hidden once instead of flashing per
//! link while Cloudflare Turnstile still passes by itself. Each site keeps
//! its own browser profile.
//! Haul only adds its two page scripts (`overlays.js`, `handoff.js`), reads
//! what the hand-off leaves in the page and closes the tabs ads open; a page
//! that still wants a person after its time ends the pass, and the person
//! opens it in Haul's own window. It never turns on the DevTools domains
//! automation is told apart by (`Runtime.enable`).

use std::{
    collections::{HashMap, HashSet},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use haul_core::{
    hosts,
    pass_ends::{Closed, Process},
    presser::{Candidate, Presser},
    walker::{Next, Step, Walker},
};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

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
    /// Stopped because its row went or stopped waiting (removed, paused):
    /// nobody is asked about it.
    pub abandoned: Arc<AtomicBool>,
    /// What the pass is about, for debug mode: its page, profile, browser
    /// process and the page's last message to Haul.
    pub info: Arc<Mutex<Value>>,
    /// Questions about the page for the pass to answer between its looks
    /// ([`Handle::ask`]).
    asks: Arc<Mutex<Vec<Ask>>>,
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
    /// Asks the pass ([`PageAsk`]), which answers between its looks at the
    /// page, within a second or so.
    pub fn ask(&self, what: PageAsk) -> Result<Value, String> {
        let (reply, answer) = std::sync::mpsc::channel();
        haul_core::lock::held(&self.asks).push(Ask { what, reply });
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
}

#[derive(Debug)]
pub enum Outcome {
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
    /// The site's own folder, kept for its next pages.
    pub profile: PathBuf,
    /// Haul's local bridge to the proxy, for a proxied host.
    pub proxy: Option<SocketAddr>,
    /// Run in every page before its own scripts.
    pub scripts: &'a [&'a str],
    /// How long the page gets before it is taken to want a person.
    pub show_after: Duration,
    pub handle: Handle,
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
    /// The page is kept on the site it lands on ([`Cdp::keep_to_site`]): a
    /// page that is no host's own (a wrapper's, one behind a check), whose
    /// files are read off it rather than reached by going elsewhere.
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
pub type TakeLinks<'a> = &'a dyn Fn(&Shown) -> bool;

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
/// itself while a warm browser pool avoids launching a new window per link.
/// Opt into Chromium's windowless mode with `HAUL_BROWSER_MODE=headless`.
pub(super) fn headless() -> bool {
    cfg!(windows) && std::env::var("HAUL_BROWSER_MODE").as_deref() == Ok("headless")
}

/// How long an idle warm browser stays parked for the next pass on the same
/// site before being closed gently.
const WARM_IDLE: Duration = Duration::from_secs(120);

/// Maximum number of idle warm browsers kept parked across sites at once:
/// one per pass lane ([`haul_core::Engine::plan_passes`]'s bound), so a
/// burst does not cold-launch what six lanes could keep warm (issue #83).
const MAX_WARM_BROWSERS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PoolKey {
    exe: PathBuf,
    profile: PathBuf,
    proxy: Option<SocketAddr>,
    headless: bool,
}

/// DevTools ports currently reserved by live or starting warm browsers,
/// preventing concurrent `launch_warm` calls from handing out the same port.
static USED_PORTS: LazyLock<Mutex<HashSet<u16>>> = LazyLock::new(Mutex::default);

fn reserve_devtools_port() -> Result<u16, String> {
    for _ in 0..16 {
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| format!("a port for DevTools: {e}"))?
            .port();
        if haul_core::lock::held(&USED_PORTS).insert(port) {
            return Ok(port);
        }
    }
    Err("a port for DevTools: could not reserve an unused port".into())
}

struct HideState {
    running: bool,
    active: bool,
}

struct WarmGuard {
    port: u16,
    hide: Arc<(Mutex<HideState>, Condvar)>,
}

impl WarmGuard {
    fn set_active(&self, active: bool) {
        let mut st = haul_core::lock::held(&self.hide.0);
        st.active = active;
        self.hide.1.notify_all();
    }

    fn stop_hiding(&self) {
        let mut st = haul_core::lock::held(&self.hide.0);
        st.running = false;
        self.hide.1.notify_all();
    }
}

impl Drop for WarmGuard {
    fn drop(&mut self) {
        self.stop_hiding();
        haul_core::lock::held(&USED_PORTS).remove(&self.port);
    }
}

struct WarmBrowser {
    key: PoolKey,
    browser: Browser,
    port: u16,
    /// Idle `about:blank` anchor tab kept open so closing a pass's tab does
    /// not exit the browser process.
    anchor: Option<String>,
    guard: WarmGuard,
    last_used: Instant,
}

impl WarmBrowser {
    fn is_alive(&self) -> bool {
        version_with_timeout(self.port, Duration::from_millis(150))
            .as_ref()
            .and_then(|v| v["webSocketDebuggerUrl"].as_str())
            .is_some()
    }

    fn close(mut self, item: &str, url: &str) {
        // Check whether the child already exited on its own (handed the profile
        // off to a stray instance) before we ask it to close.
        let handed_over = self.browser.child.try_wait().ok().flatten().is_some();
        close_gently(&mut self.browser, self.port);
        self.guard.stop_hiding();
        let profile = self.key.profile.clone();
        drop(self.browser);
        #[cfg(windows)]
        if handed_over {
            end_stray_profile(&profile, item, url, "after");
        }
        #[cfg(not(windows))]
        let _ = (handed_over, profile, item, url);
    }
}

struct Pool {
    /// One mutex per profile path so two passes never open the same Chromium
    /// `--user-data-dir` concurrently. Lock ordering: never acquire `slots`
    /// while holding a per-profile mutex.
    slots: Mutex<HashMap<PathBuf, Arc<Mutex<Option<WarmBrowser>>>>>,
    reaper_started: AtomicBool,
}

impl Pool {
    fn new() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            reaper_started: AtomicBool::new(false),
        }
    }

    fn slot(&self, profile: &Path) -> Arc<Mutex<Option<WarmBrowser>>> {
        let mut slots = haul_core::lock::held(&self.slots);
        slots
            .entry(profile.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }

    fn snapshot_slots(&self) -> Vec<(PathBuf, Arc<Mutex<Option<WarmBrowser>>>)> {
        haul_core::lock::held(&self.slots)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn ensure_reaper(&self) {
        if self.reaper_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("haul-browser-reaper".into())
            .spawn(|| {
                loop {
                    std::thread::sleep(Duration::from_secs(15));
                    for (_, slot) in pool().snapshot_slots() {
                        let expired = {
                            let Ok(mut guard) = slot.try_lock() else {
                                continue;
                            };
                            if guard
                                .as_ref()
                                .is_some_and(|w| w.last_used.elapsed() >= WARM_IDLE)
                            {
                                guard.take()
                            } else {
                                None
                            }
                        };
                        if let Some(warm) = expired {
                            warm.close("reaper", "");
                        }
                    }
                }
            });
    }

    fn evict_excess(&self, keep_profile: &Path) {
        let mut idle: Vec<(Instant, Arc<Mutex<Option<WarmBrowser>>>)> = Vec::new();
        let mut total_idle = 1usize; // includes keep_profile
        for (path, slot) in self.snapshot_slots() {
            if path == keep_profile {
                continue;
            }
            if let Ok(guard) = slot.try_lock()
                && let Some(warm) = guard.as_ref()
            {
                total_idle += 1;
                idle.push((warm.last_used, slot.clone()));
            }
        }
        if total_idle <= MAX_WARM_BROWSERS {
            return;
        }
        idle.sort_by_key(|(used, _)| *used);
        let to_evict = total_idle - MAX_WARM_BROWSERS;
        let mut evicted = Vec::new();
        for (_, slot) in idle.into_iter().take(to_evict) {
            if let Ok(mut guard) = slot.try_lock()
                && let Some(warm) = guard.take()
            {
                evicted.push(warm);
            }
        }
        if !evicted.is_empty() {
            std::thread::spawn(move || {
                for warm in evicted {
                    warm.close("evict", "");
                }
            });
        }
    }
}

fn pool() -> &'static Pool {
    static POOL: LazyLock<Pool> = LazyLock::new(Pool::new);
    &POOL
}

/// Closes every parked warm browser cleanly (called when the desktop app
/// exits or tests finish). Uses bounded `try_lock` retries so a slot held by
/// an active pass cannot block app exit or updates indefinitely.
pub fn shutdown_pool() {
    let mut pending: Vec<Arc<Mutex<Option<WarmBrowser>>>> = {
        let mut slots = haul_core::lock::held(&pool().slots);
        slots.drain().map(|(_, v)| v).collect()
    };
    let mut parked = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut busy = Vec::new();
        for slot in pending {
            let taken = match slot.try_lock() {
                Ok(mut guard) => Some(guard.take()),
                Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner().take()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            match taken {
                Some(Some(warm)) => parked.push(warm),
                Some(None) => {}
                None => busy.push(slot),
            }
        }
        if busy.is_empty() || Instant::now() >= deadline {
            break;
        }
        pending = busy;
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::scope(|scope| {
        for warm in parked {
            scope.spawn(move || warm.close("shutdown", ""));
        }
    });
    haul_cdp::block_on(haul_cdp::shared_pool().shutdown_all());
}

/// Number of idle warm browsers currently parked in the pool.
pub fn warm_count() -> usize {
    pool()
        .snapshot_slots()
        .into_iter()
        .filter(|(_, slot)| slot.try_lock().is_ok_and(|g| g.is_some()))
        .count()
}

fn should_keep_warm(result: &Result<Outcome, String>) -> bool {
    result
        .as_ref()
        .is_ok_and(|out| !matches!(out, Outcome::Closed(how) if *how != Closed::Stopped))
}

fn launch_warm(p: &Pass<'_>, key: PoolKey) -> Result<WarmBrowser, String> {
    std::fs::create_dir_all(&p.profile).map_err(|e| format!("{}: {e}", p.profile.display()))?;
    #[cfg(windows)]
    end_stray_profile(&p.profile, p.item, p.url, "before");
    mark_closed_cleanly(&p.profile);
    // A port of our own choosing: with `--remote-debugging-port=0` (the
    // browser picks one) Turnstile asked for its box every time, with a
    // port named it passed (docs/decisions.md).
    let port = reserve_devtools_port()?;
    let hide = Arc::new((
        Mutex::new(HideState {
            running: !key.headless,
            active: !key.headless,
        }),
        Condvar::new(),
    ));
    let guard = WarmGuard {
        port,
        hide: hide.clone(),
    };
    let mut args = vec![
        format!("--remote-debugging-port={port}"),
        format!("--user-data-dir={}", p.profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-search-engine-choice-screen".into(),
        "--disable-blink-features=AutomationControlled".into(),
        "--window-position=-20000,-20000".into(),
        // Off screen, Windows counts the window as covered and Chrome hides
        // its page (`visibilityState` "hidden"): it stops drawing, mouse
        // input never reaches it, and checks see a page no person looks
        // at. These keep it a visible page.
        // Prerendering lets an ad's page be swapped in without a navigation
        // the keep-to-site guard could refuse. Keep all disabled features in
        // a single flag because Chromium ignores earlier duplicates.
        "--disable-features=CalculateNativeWinOcclusion,Prerender2,NoStatePrefetch,OptimizationHints,MediaRouter,DialMediaRouteProvider,AutofillServerCommunication".into(),
        "--disable-backgrounding-occluded-windows".into(),
        "--window-size=1100,800".into(),
        // A pass browser Haul had to end (an update, a crash) leaves no
        // "Restore pages" bubble behind for the next one.
        "--hide-crash-restore-bubble".into(),
    ];
    if key.headless {
        args.push("--headless=new".into());
    }
    if let Some(addr) = key.proxy {
        args.push(format!("--proxy-server=socks5://{addr}"));
        // WebRTC could otherwise reveal the real address to the page.
        args.push("--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into());
    }
    args.push("about:blank".into());
    let mut command = Command::new(&key.exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let child = command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", key.exe.display()))?;
    let browser = Browser {
        #[cfg(windows)]
        _job: Job::holding(&child),
        hide: Arc::new(AtomicU32::new(child.id())),
        child,
    };
    if !key.headless {
        let (hide, pid) = (hide.clone(), browser.hide.clone());
        std::thread::spawn(move || {
            let mut fast = 60u32;
            loop {
                let mut st = haul_core::lock::held(&hide.0);
                while st.running && !st.active {
                    st = hide.1.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if !st.running {
                    return;
                }
                drop(st);
                taskbar::hide(pid.load(Ordering::Relaxed));
                let pause = if fast > 0 {
                    fast -= 1;
                    Duration::from_millis(50)
                } else {
                    Duration::from_millis(500)
                };
                let st = haul_core::lock::held(&hide.0);
                if !st.running {
                    return;
                }
                let _ = hide.1.wait_timeout(st, pause);
            }
        });
    }
    Ok(WarmBrowser {
        key,
        browser,
        port,
        anchor: None,
        guard,
        last_used: Instant::now(),
    })
}

/// Closes the pass's tab on a warm browser while ensuring an `about:blank`
/// anchor tab remains open so the browser process stays alive for the next
/// pass. Returns `false` if DevTools no longer answers.
fn finish_warm_tab(
    cdp: Option<Cdp>,
    port: u16,
    tab_target: Option<&str>,
    anchor: &mut Option<String>,
) -> bool {
    let mut cdp = match cdp {
        Some(cdp) => cdp,
        None => {
            let Some(endpoint) = version_with_timeout(port, Duration::from_millis(300))
                .as_ref()
                .and_then(|v| v["webSocketDebuggerUrl"].as_str())
                .map(str::to_string)
            else {
                return false;
            };
            let Ok(cdp) = Cdp::connect(&endpoint) else {
                return false;
            };
            cdp
        }
    };
    let Ok(targets) = cdp.call("Target.getTargets", json!({}), None) else {
        return false;
    };
    let open = pages(&targets);
    // Ensure we keep an anchor tab separate from `tab_target`.
    let anchor_alive = anchor
        .as_ref()
        .is_some_and(|a| Some(a.as_str()) != tab_target && open.contains(a));
    if !anchor_alive {
        let created = cdp
            .call("Target.createTarget", json!({ "url": "about:blank" }), None)
            .ok()
            .and_then(|v| v["targetId"].as_str().map(str::to_string));
        match created {
            Some(id) => *anchor = Some(id),
            None => return false,
        }
    }
    let Some(keep_anchor) = anchor.as_deref() else {
        return false;
    };
    let mut ok = true;
    for other in open.iter().filter(|t| t.as_str() != keep_anchor) {
        if cdp
            .call("Target.closeTarget", json!({ "targetId": other }), None)
            .is_err()
        {
            ok = false;
        }
    }
    ok
}

/// Passes the page; blocks until it hands something back, says its file is
/// gone, wants a person, or is stopped. The browser never comes on screen or
/// onto the taskbar. Its profile (`p.profile`, one per site) is kept, and a
/// healthy browser process stays warm in the pool for the site's next pass,
/// so Cloudflare clearance cookies and the already-hidden browser window are
/// reused with a fresh tab per pass.
pub fn pass(p: Pass<'_>) -> Result<Outcome, String> {
    if let Some(obscura_exe) = haul_cdp::discover_obscura() {
        let site = hosts::site_of(p.url);
        let cookies_dir = p
            .profile
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("cookies");
        if p.hand_clearance {
            let mut cfg = haul_cdp::DaemonConfig::obscura(obscura_exe, cookies_dir);
            cfg.proxy = p.proxy;
            let stop = p.handle.stop.clone();
            let url = p.url.to_string();
            let timeout = p.show_after;
            let cleared = haul_cdp::block_on(async move {
                let daemon = haul_cdp::shared_pool().get_or_create(cfg).await;
                haul_cdp::pass_clearance(&daemon, &site, &url, None, timeout, &stop).await
            });
            if let Ok(Some((cookies, agent))) = cleared {
                return Ok(Outcome::Cleared { cookies, agent });
            }
            if p.handle.stop.load(Ordering::Relaxed) {
                return Ok(Outcome::Closed(Closed::Stopped));
            }
        } else if p.ends_settled
            && let Some(take_links) = p.take_links
        {
            let mut cfg = haul_cdp::DaemonConfig::obscura(obscura_exe, cookies_dir);
            cfg.proxy = p.proxy;
            let home_site = site.clone();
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
            let listed = haul_cdp::block_on(async {
                let daemon = haul_cdp::shared_pool().get_or_create(cfg).await;
                haul_cdp::pass_listing(
                    &daemon,
                    &site,
                    p.url,
                    None,
                    p.show_after,
                    &p.handle.stop,
                    allow_nav,
                    &on_links,
                )
                .await
            });
            match listed {
                Ok(haul_cdp::ListingOutcome::Listed) => return Ok(Outcome::Listed),
                Ok(haul_cdp::ListingOutcome::Stopped) => {
                    return Ok(Outcome::Closed(Closed::Stopped));
                }
                _ => {}
            }
        } else if p.walk {
            let mut cfg = haul_cdp::DaemonConfig::obscura(obscura_exe, cookies_dir);
            cfg.proxy = p.proxy;
            let seen_sites = Mutex::new(vec![site.clone()]);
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
            let walked = haul_cdp::block_on(async {
                let daemon = haul_cdp::shared_pool().get_or_create(cfg).await;
                haul_cdp::pass_walk(
                    &daemon,
                    &site,
                    p.url,
                    None,
                    haul_cdp::WalkConfig::default(),
                    &p.handle.stop,
                    allow_nav,
                    &is_target,
                )
                .await
            });
            match walked {
                Ok(haul_cdp::WalkOutcome::LedTo(urls)) => return Ok(Outcome::LedTo(urls)),
                Ok(haul_cdp::WalkOutcome::File {
                    url,
                    name,
                    cookies,
                    agent,
                }) => {
                    let cookie = haul_cdp::cookies::cookie_header_for(&cookies, &url);
                    return Ok(Outcome::Files {
                        files: vec![File {
                            url,
                            name,
                            size: None,
                            cookie,
                        }],
                        agent,
                        page: None,
                    });
                }
                Ok(haul_cdp::WalkOutcome::Stopped) => {
                    return Ok(Outcome::Closed(Closed::Stopped));
                }
                _ => {}
            }
        }
    }
    let started = Instant::now();
    let headless = !p.force_offscreen && headless();
    let key = PoolKey {
        exe: p.exe.to_path_buf(),
        profile: p.profile.clone(),
        proxy: p.proxy,
        headless,
    };
    let slot = pool().slot(&p.profile);
    let mut guard = haul_core::lock::held(&slot);
    let mut warm_hit = false;
    let mut warm = match guard.take() {
        Some(existing) if existing.key == key && existing.is_alive() => {
            warm_hit = true;
            existing.guard.set_active(true);
            existing
        }
        Some(stale) => {
            stale.close(p.item, p.url);
            launch_warm(&p, key)?
        }
        None => launch_warm(&p, key)?,
    };
    *haul_core::lock::held(&p.handle.info) = json!({
        "url": p.url,
        "profile": p.profile.display().to_string(),
        "pid": warm.browser.child.id(),
        "started": haul_core::debug::now(),
        "show_after_secs": p.show_after.as_secs(),
        "warm": warm_hit,
    });
    haul_core::debug::emit(
        "pass",
        json!({ "event": "start", "headless": headless, "warm": warm_hit, "id": p.item, "url": p.url, "profile": p.profile.display().to_string(), "pid": warm.browser.child.id() }),
    );
    let mut anchor = warm.anchor.clone();
    let (result, tab_target, cdp_after) = drive_tab(
        &mut warm.browser,
        warm.port,
        &p,
        true,
        &mut anchor,
        warm_hit,
    );
    warm.anchor = anchor;
    let closing = Instant::now();
    let handed_over = warm.browser.child.try_wait().ok().flatten().is_some();
    let keep_warm = should_keep_warm(&result) && !handed_over && warm.anchor.is_some();
    if keep_warm {
        let closed_tab = finish_warm_tab(
            cdp_after,
            warm.port,
            tab_target.as_deref(),
            &mut warm.anchor,
        );
        if closed_tab {
            warm.guard.set_active(false);
            warm.last_used = Instant::now();
            *guard = Some(warm);
            drop(guard);
            pool().ensure_reaper();
            pool().evict_excess(&p.profile);
        } else {
            drop(guard);
            warm.close(p.item, p.url);
        }
    } else {
        drop(cdp_after);
        drop(guard);
        warm.close(p.item, p.url);
    }
    {
        // The outcome without the cookies a file carries: to the log too,
        // debug mode or not.
        let outcome = match &result {
            Ok(Outcome::Files { files, .. }) => {
                json!({ "files": files.iter().map(|f| &f.url).collect::<Vec<_>>() })
            }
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
                "event": "end", "id": p.item, "url": p.url, "outcome": outcome,
                "warm": warm_hit,
                "started": haul_core::lock::held(&p.handle.info).get("started").cloned(),
                "elapsed_ms": started.elapsed().as_millis(),
                "close_ms": closing.elapsed().as_millis(),
            }),
        );
    }
    result
}

/// The browser process, ended when dropped.
struct Browser {
    child: Child,
    /// The browser process whose windows are kept off the taskbar: the one
    /// Haul started, or the one answering for it once it exited.
    hide: Arc<AtomicU32>,
    /// Ends the browser and every process it started when Haul ends,
    /// however it ends (a crash, the task manager), not only when this drops.
    #[cfg(windows)]
    _job: Option<Job>,
}

/// A Windows job whose processes end when its handle closes, which the
/// system does for a process that ended without closing it.
#[cfg(windows)]
struct Job(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: A Windows Job Object handle is an opaque kernel handle that may be
// moved between threads and closed from any thread via `CloseHandle`.
#[cfg(windows)]
unsafe impl Send for Job {}

#[cfg(windows)]
impl Job {
    /// A job holding `child`, and what it starts from now on.
    fn holding(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: no attributes and no name, as the call allows.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            tracing::warn!(
                "CreateJobObjectW failed: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        let job = Job(handle);
        // SAFETY: a plain C struct; all zeroes is its empty value.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` is the struct this information class takes, and
        // lives through the call.
        let set = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        // SAFETY: both handles are open: the job's here, the child's while
        // `child` lives.
        let assigned = set != 0
            && unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle().cast()) } != 0;
        if !assigned {
            tracing::warn!(
                "the pass browser is not tied to Haul: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        Some(job)
    }
}

/// Ends a browser still running on `p`'s profile. A browser started on a
/// profile another one holds hands its page to that one and exits at once
/// (exit code 0, its DevTools never open), so every pass of the site would
/// fail. Only passes start browsers on these profiles, one at a time, so one
/// found here is a stray: Edge registers its command line with Windows'
/// restart manager, which starts it again after a reboot, outside any job of
/// Haul's, and it keeps the profile from then on.
///
/// Chromium finds the browser holding a profile by a message-only window of
/// class `Chrome_MessageWindow` titled with the profile's path; so does this.
///
/// After a pass (`when` is `after`, else `before`) it ends the browser that
/// answered for one Haul started that exited, which may be outside Haul's
/// job: every browser on the pass's profile ends with the pass. Those in
/// the job get [`STRAY_AFTER`] to go first, so none is told as left over.
#[cfg(windows)]
fn end_stray_profile(profile: &Path, item: &str, url: &str, when: &str) {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
            WaitForSingleObject,
        },
        UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId, HWND_MESSAGE},
    };

    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let class = wide("Chrome_MessageWindow".as_ref());
    let title = wide(profile.as_os_str());
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let holder = || unsafe {
        FindWindowExW(
            HWND_MESSAGE,
            std::ptr::null_mut(),
            class.as_ptr(),
            title.as_ptr(),
        )
    };
    // After a pass, the browsers in Haul's job are on their way out, the job
    // closed: only one still holding the profile after a while is a
    // leftover.
    if when == "after" {
        let until = Instant::now() + STRAY_AFTER;
        while !holder().is_null() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // Once more should one start just as the last ends.
    for _ in 0..3 {
        let window = holder();
        if window.is_null() {
            return;
        }
        let mut pid = 0;
        // SAFETY: `window` is a window handle, `pid` a place for its process.
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        if pid == 0 {
            tracing::warn!(
                item = %item,
                "a browser holds {}, and Haul could not read its pid: {}",
                profile.display(),
                std::io::Error::last_os_error()
            );
            return;
        }
        // SAFETY: no handle is inherited; the result is checked.
        let process = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            tracing::warn!(
                item = %item,
                "a browser (pid {pid}) holds {}, and Haul cannot end it: {}",
                profile.display(),
                std::io::Error::last_os_error()
            );
            return;
        }
        // SAFETY: `process` is open with the rights these take, and closed
        // once, here.
        let ended = unsafe {
            let ended = TerminateProcess(process, 1) != 0;
            WaitForSingleObject(process, 5_000);
            CloseHandle(process);
            ended
        };
        tracing::warn!(
            item = %item,
            "a browser left over (pid {pid}) held {} {when} the pass; ended: {ended}",
            profile.display()
        );
        haul_core::debug::emit(
            "pass",
            json!({ "event": "stray", "id": item, "url": url, "profile": profile.display().to_string(), "pid": pid, "ended": ended, "when": when }),
        );
        if !ended {
            return;
        }
    }
}

/// How long a browser in Haul's job gets to go after a pass before one
/// still holding the pass's profile counts as left over ([`end_stray`]).
#[cfg(windows)]
const STRAY_AFTER: Duration = Duration::from_secs(3);

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle is the job's, closed once, here.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
fn drive(browser: &mut Browser, port: u16, p: &Pass<'_>) -> Result<Outcome, String> {
    let mut anchor = None;
    drive_tab(browser, port, p, false, &mut anchor, false).0
}

fn drive_tab(
    browser: &mut Browser,
    port: u16,
    p: &Pass<'_>,
    create_tab: bool,
    anchor: &mut Option<String>,
    warm_hit: bool,
) -> (Result<Outcome, String>, Option<String>, Option<Cdp>) {
    let opening = Instant::now();
    let endpoint = match wait_for_endpoint(browser, port) {
        Ok(endpoint) => endpoint,
        Err(e) => return (Err(e), None, None),
    };
    let connected = Instant::now();
    let (mut cdp, target, session) = match set_up(&endpoint, p, create_tab, anchor) {
        Ok(set) => set,
        // DevTools answered, then the browser went away or would not take
        // the page: a close like any other, tried again.
        Err(error) => {
            return (
                Ok(Outcome::Closed(Closed::SetUp {
                    error,
                    process: process(browser, port),
                })),
                None,
                None,
            );
        }
    };
    let s = Some(session.as_str());
    let start = Instant::now();
    haul_core::debug::emit(
        "pass",
        json!({
            "event": "ready", "id": p.item, "url": p.url, "warm": warm_hit,
            "launch_ms": connected.duration_since(opening).as_millis(),
            "setup_ms": start.duration_since(connected).as_millis(),
            "slow_calls": std::mem::take(&mut cdp.slow),
        }),
    );
    let outcome = drive_loop(
        browser,
        port,
        p,
        &mut cdp,
        &target,
        anchor.as_deref(),
        s,
        start,
    );
    (outcome, Some(target), Some(cdp))
}

#[allow(clippy::too_many_arguments)]
fn drive_loop(
    browser: &mut Browser,
    port: u16,
    p: &Pass<'_>,
    cdp: &mut Cdp,
    target: &str,
    anchor: Option<&str>,
    s: Option<&str>,
    start: Instant,
) -> Result<Outcome, String> {
    // The addresses the page last offered: a new page with as many (a
    // paste's list after its gate) is offered too.
    let mut offered = Shown::default();
    // Download buttons pressed, and those found to be ads'.
    let mut presser = Presser::default();
    let mut last_pressed: Option<String> = None;
    // The CutCaptcha widget on the page, when it has one.
    let mut cut = cut::Widget::default();
    // A checkbox reCAPTCHA or hCaptcha on the page, pressed once.
    let mut gate = GateStep::Resting;
    // Times the page was brought back from another site.
    let mut sent_back = 0;
    let mut refused = cdp.refused;
    // A browser is alive while its DevTools answers, whatever became of the
    // process Haul started: a starter, or a browser that hands over to
    // another (one updating itself), exits while the page goes on.
    let mut exited = false;
    loop {
        if p.handle.stop.load(Ordering::Relaxed) {
            return Ok(Outcome::Closed(Closed::Stopped));
        }
        if !exited && let Some(status) = browser.child.try_wait().ok().flatten() {
            exited = true;
            answered_for(cdp, browser, port, p, &status);
        }
        // Waiting, but answering the page's paused navigations meanwhile.
        if !cdp.document_ready && cdp.download.is_none() && cdp.led_to.is_none() {
            cdp.pump(Duration::from_millis(200));
        }
        cdp.document_ready = false;
        if let Some(to) = cdp.led_to.take() {
            return Ok(Outcome::LedTo(vec![to]));
        }
        if let Some(download) = cdp.download.take() {
            if let Some(ref button) = last_pressed {
                remember_winning_button(p.url, button);
            }
            let agent = cdp
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": "navigator.userAgent", "returnByValue": true }),
                    s,
                )
                .ok()
                .and_then(|a| a["result"]["value"].as_str().map(str::to_string));
            let cookie = cookies_for(cdp, &download.url, s);
            return Ok(Outcome::Files {
                files: vec![File {
                    url: download.url,
                    name: download.name,
                    size: None,
                    cookie,
                }],
                agent,
                page: None,
            });
        }
        // Tabs an ad opened go; without the page's own, the window is closed.
        let Ok(targets) = cdp.call("Target.getTargets", json!({}), None) else {
            return Ok(Outcome::Closed(Closed::NoDevTools(process(browser, port))));
        };
        let open = pages(&targets);
        // Where the browser says the page is: what it shows, however it got
        // there (a navigation, or a page swapped in without one).
        let at = targets["targetInfos"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["targetId"] == target)
            .and_then(|t| t["url"].as_str())
            .map(str::to_string);
        if !open.iter().any(|t| t == target) {
            return Ok(Outcome::Closed(Closed::PageGone(process(browser, port))));
        }
        let mut popped = false;
        for other in open
            .iter()
            .filter(|t| t.as_str() != target && Some(t.as_str()) != anchor)
        {
            popped = true;
            let _ = cdp.call("Target.closeTarget", json!({ "targetId": other }), None);
        }
        // A press that sent the page off its site, or opened a tab, was an
        // ad's: that button is not pressed again.
        if (popped || cdp.refused != refused)
            && let Some(ad) = presser.left(Instant::now())
        {
            haul_core::debug::emit(
                "pass",
                json!({ "event": "ad_button", "id": p.item, "url": p.url, "button": ad }),
            );
        }
        refused = cdp.refused;
        // Debug mode's questions about the page, between looks.
        let asks: Vec<Ask> = std::mem::take(&mut *haul_core::lock::held(&p.handle.asks));
        for ask in asks {
            let answer = match ask.what {
                PageAsk::Click(selector) => click(cdp, s, &selector),
                PageAsk::Cookies => cdp.call("Network.getCookies", json!({}), s).and_then(|c| {
                    let agent = cdp.call(
                        "Runtime.evaluate",
                        json!({ "expression": "navigator.userAgent", "returnByValue": true }),
                        s,
                    )?;
                    Ok(json!({ "cookies": c["cookies"], "user_agent": agent["result"]["value"] }))
                }),
                PageAsk::Look => {
                    use base64::Engine as _;
                    let seen = look(cdp, s);
                    Ok(json!({
                        "page": serde_json::from_str::<Value>(&seen.page).unwrap_or(Value::String(seen.page)),
                        "screenshot_png_base64": seen.shot.map(|png| base64::engine::general_purpose::STANDARD.encode(png)),
                    }))
                }
                PageAsk::Eval(script) => cdp
                    .call(
                        "Runtime.evaluate",
                        json!({ "expression": script, "returnByValue": true, "awaitPromise": true }),
                        s,
                    )
                    .map(|a| a["result"]["value"].clone()),
            };
            let _ = ask.reply.send(answer);
        }
        if p.hand_clearance
            && let Some(cookies) = clearance(cdp, p.url, s)
        {
            // Cloudflare lets the clearance through only with the user agent
            // it was given to.
            let agent = cdp
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": "navigator.userAgent", "returnByValue": true }),
                    s,
                )
                .ok()
                .and_then(|a| a["result"]["value"].as_str().map(str::to_string));
            return Ok(Outcome::Cleared { cookies, agent });
        }
        // An ad that got the page off its site past the guard (a pop-under
        // that moves the tab, a redirect the guard did not see): the page
        // is sent back to where it belongs, a few times at most, rather than
        // the pass ending on the ad as if the site wanted a person.
        // Home is where the page loaded first, or, before it has, the site
        // of its own address: an ad can move it before its first load ends.
        // A walked page has no home: it leaves by its own steps, and its
        // walk refuses what no press sent it to.
        if !p.walk
            && let Some(home) = cdp
                .keep
                .as_ref()
                .map(|k| k.site.clone().unwrap_or_else(|| hosts::site_of(p.url)))
            && let Some(href) = at.clone().or_else(|| current_address(cdp, s))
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
                let _ = cdp.call("Page.navigate", json!({ "url": p.url }), s);
                continue;
            }
        }
        // A checkbox gate is pressed once, and left alone after: a
        // puzzle it opens is for a person, never pressed again. The
        // puzzle is diagnosed at the press, so reloading to ask again
        // only spends the walk's clock on the same picture (issue #86):
        // the pass ends here, and the engine does not retry it on a timer.
        if checkbox_gate(cdp, s, p, &mut gate) == GateStep::Puzzle {
            let mut seen = look(cdp, s);
            seen.puzzle = true;
            return Ok(Outcome::WantsPerson(seen));
        }
        // A CutCaptcha widget that does not pass by itself is ticked, and
        // its jigsaw solved, here.
        if let Some(did) = cut.step(cdp, s) {
            let mut signal =
                json!({ "event": "gate", "id": p.item, "url": p.url, "gate": "CutCaptcha" });
            if let (Value::Object(signal), Value::Object(did)) = (&mut signal, did) {
                signal.extend(did);
            }
            haul_core::debug::emit("pass", signal);
        }
        // A walk ends by its own clock ([`haul_core::walker`]), and by its
        // longest here when the page never let it look (still loading). A
        // widget being answered gets the time that takes.
        let limit = if p.walk {
            Walker::LONGEST
        } else {
            p.show_after + cut.takes()
        };
        if start.elapsed() >= limit {
            return Ok(Outcome::WantsPerson(look(cdp, s)));
        }
        // A walk leaves the page alone while its widget is being answered.
        if p.walk
            && !cut.waits()
            && let Some(over) = walk(cdp, s, p)
        {
            return Ok(over);
        }
        if let Some(after) = p.press_download_after
            && start.elapsed() >= after
            && !cut.waits()
            && let Some(text) = press_download(cdp, s, p.url, &mut presser)
        {
            last_pressed = Some(text.clone());
            haul_core::debug::emit(
                "pass",
                json!({ "event": "press", "id": p.item, "url": p.url, "button": text }),
            );
        }
        let answer = match cdp.call(
            "Runtime.evaluate",
            json!({ "expression": "JSON.stringify(window.__haulHandoff || null)", "returnByValue": true }),
            s,
        ) {
            Ok(answer) => answer,
            // Between pages, or busy: ask again.
            Err(_) => continue,
        };
        let Some(sent) = answer["result"]["value"]
            .as_str()
            .and_then(|v| serde_json::from_str::<Value>(v).ok())
            .filter(|v| !v.is_null())
        else {
            continue;
        };
        // Each new message from the page, for debug mode and the detailed
        // log.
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
            return Ok(match hosts::page_answer(site, http, status) {
                hosts::PageAnswer::Gone(reason) => Outcome::Gone(reason),
                hosts::PageAnswer::Later { reason, seconds } => Outcome::Later {
                    reason,
                    seconds: Some(seconds),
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
                seconds: sent["seconds"].as_u64(),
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
            if p.ends_settled && sent["settled"].as_bool() == Some(true) {
                // A paste that lists nothing: what it showed, for the
                // report's log.
                if hosts::is_paste(p.url)
                    && let Some(text) = sent["text"].as_str()
                {
                    let length = sent["length"].as_u64().map(|n| n as usize);
                    hosts::keep_shown_text(&hosts::real(p.url), text, length);
                }
                return Ok(Outcome::Settled);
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
                cookie: cookies_for(cdp, url, s),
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
    }
}

/// Connects to the browser's DevTools at `endpoint`, attaches to a clean page
/// target (creating a fresh tab when `create_tab` is true so warm browsers
/// keep their idle `anchor` tab and never accumulate injected scripts), adds
/// the pass's scripts and sends the page to `p.url`.
fn set_up(
    endpoint: &str,
    p: &Pass<'_>,
    create_tab: bool,
    anchor: &mut Option<String>,
) -> Result<(Cdp, String, String), String> {
    let mut cdp = Cdp::connect(endpoint)?;
    let target = if create_tab {
        let targets = cdp.call("Target.getTargets", json!({}), None)?;
        let open = pages(&targets);
        if !anchor.as_ref().is_some_and(|a| open.contains(a)) {
            *anchor = open.first().cloned();
        }
        if anchor.is_some()
            && let Some(created) = cdp
                .call("Target.createTarget", json!({ "url": "about:blank" }), None)
                .ok()
                .and_then(|v| v["targetId"].as_str().map(str::to_string))
        {
            created
        } else {
            // Fall back to the initial tab (and disable warm reuse for this run).
            anchor
                .take()
                .or_else(|| open.first().cloned())
                .ok_or("the browser opened no page")?
        }
    } else {
        let targets = cdp.call("Target.getTargets", json!({}), None)?;
        pages(&targets)
            .first()
            .cloned()
            .ok_or("the browser opened no page")?
    };
    let attached = cdp.call(
        "Target.attachToTarget",
        json!({ "targetId": target, "flatten": true }),
        None,
    )?;
    let session = attached["sessionId"]
        .as_str()
        .ok_or("no DevTools session")?
        .to_string();
    let s = Some(session.as_str());
    cdp.frame = Some(target.clone());
    cdp.page_url = p.url.to_string();
    // Scripts for new documents run only with the page domain on (unlike
    // the runtime domain, it tells no automation apart).
    cdp.call("Page.enable", json!({}), s)?;
    // What the page loads is listened to, for a captcha's service's word
    // on the visit ([`cut::Heard`]); a browser that will not tell passes
    // its page all the same.
    let _ = cdp.call("Network.enable", json!({}), s);
    // Drop well-known ad, pop-under, and tracker networks directly inside
    // Chromium's network stack (zero DevTools round-trips).
    if haul_core::adblock::enabled() && !haul_core::adblock::quiet() {
        let _ = cdp.call(
            "Network.setBlockedURLs",
            json!({ "urls": haul_core::adblock::BLOCKED_URL_PATTERNS }),
            s,
        );
    }
    cdp.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": "window.__haulDevTools = true;" }),
        s,
    )?;
    for script in p.scripts {
        cdp.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": script }),
            s,
        )?;
    }
    // A walk decides where the page may go, which takes its navigations;
    // when the EasyList/EasyPrivacy filter engine is loaded, Fetch also
    // filters third-party ad/pop-under subresources before they execute.
    let keep_docs = p.keep_to_site || p.walk;
    let block_subresources = haul_core::adblock::is_loaded();
    if keep_docs {
        // A wrapper's or a paste's page belongs to its own site from the
        // start; another page may first move to its real site, which then
        // becomes its home.
        let home = (hosts::wraps(p.url) || hosts::is_paste(p.url)).then(|| hosts::site_of(p.url));
        cdp.keep = Some(Keep {
            item: p.item.to_string(),
            frame: target.clone(),
            last: home.clone(),
            owns: home.is_some(),
            site: home,
        });
    }
    if keep_docs || block_subresources {
        cdp.enable_fetch(keep_docs, block_subresources, s)?;
    }
    if p.walk {
        cdp.walk = Some(Walker::new(Instant::now()));
    }
    if let Err(e) = cdp.take_downloads() {
        tracing::warn!("the browser will not report downloads: {e}");
    }
    cdp.call("Page.navigate", json!({ "url": p.url }), s)?;
    Ok((cdp, target, session))
}

/// A DevTools call this long (ms) or longer is told in the pass's `ready`
/// signal.
const SLOW_CALL_MS: u128 = 250;

/// The kinds of requests ad blocking pauses besides pages, in DevTools'
/// names (`Network.ResourceType`).
const BLOCKED_TYPES: [&str; 4] = ["Script", "XHR", "Fetch", "Ping"];

/// How long DevTools' port is still watched after the process Haul started
/// exited before it opened: a starter, or a browser handing over to another,
/// exits while the browser it started opens DevTools (Edge takes about half
/// a second).
const EXITED_AT_START: Duration = Duration::from_secs(5);

/// The browser's DevTools WebSocket, from its `/json/version` once it
/// listens. (`DevToolsActivePort` in the profile is written only when the
/// browser picks the port itself.)
/// Times a pass brings its page back from another site before it lets the
/// page be.
const SEND_BACK_AT_MOST: u32 = 5;

/// The address the page's main frame is at, as it says.
fn current_address(cdp: &mut Cdp, s: Option<&str>) -> Option<String> {
    cdp.call(
        "Runtime.evaluate",
        json!({ "expression": "location.href", "returnByValue": true }),
        s,
    )
    .ok()?["result"]["value"]
        .as_str()
        .map(str::to_string)
}

/// Asks the browser on DevTools' `port` to close, and waits a little for the
/// process Haul started to exit; what is left is killed as before.
fn close_gently(browser: &mut Browser, port: u16) {
    if browser.child.try_wait().ok().flatten().is_some() {
        return;
    }
    let Some(endpoint) = version(port)
        .as_ref()
        .and_then(|v| v["webSocketDebuggerUrl"].as_str())
        .map(str::to_string)
    else {
        return;
    };
    if let Ok(mut cdp) = Cdp::connect(&endpoint) {
        let _ = cdp.call("Browser.close", json!({}), None);
    }
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        if browser.child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Marks the profile at `profile` as closed cleanly, whatever ended its last
/// browser (Haul, an update, a crash): Edge then shows no "Restore pages"
/// bubble. A profile with no preferences yet is left alone.
pub(crate) fn mark_closed_cleanly(profile: &std::path::Path) {
    let file = profile.join("Default").join("Preferences");
    let Ok(text) = std::fs::read_to_string(&file) else {
        return;
    };
    let Ok(mut prefs) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    if prefs["profile"]["exit_type"] == "Normal" && prefs["profile"]["exited_cleanly"] == true {
        return;
    }
    if !prefs["profile"].is_object() {
        prefs["profile"] = json!({});
    }
    prefs["profile"]["exit_type"] = json!("Normal");
    prefs["profile"]["exited_cleanly"] = json!(true);
    if let Ok(text) = serde_json::to_string(&prefs) {
        let _ = std::fs::write(&file, text);
    }
}

fn wait_for_endpoint(browser: &mut Browser, port: u16) -> Result<String, String> {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(20);
    let mut exited = None;
    while Instant::now() < deadline {
        if exited.is_none()
            && let Some(status) = browser.child.try_wait().ok().flatten()
        {
            exited = Some((status, Instant::now()));
        }
        // A blocking connect made just before the local listener opens
        // can take half a second on Windows. Retry only the initial local
        // connection promptly. Keep normal reads and the overall deadline.
        if let Some(url) = version_with_timeout(port, Duration::from_millis(40))
            .as_ref()
            .and_then(|v| v["webSocketDebuggerUrl"].as_str())
        {
            return Ok(url.to_string());
        }
        if let Some((status, at)) = exited
            && at.elapsed() >= EXITED_AT_START
        {
            return Err(format!(
                "the browser exited at start ({status}), and nothing opened DevTools on its port"
            ));
        }
        let pause = if started.elapsed() < Duration::from_secs(1) {
            20
        } else {
            150
        };
        std::thread::sleep(Duration::from_millis(pause));
    }
    Err("the browser did not open DevTools in time".into())
}

/// What answers on DevTools' port: the browser's name and version.
fn answers(port: u16) -> Option<String> {
    let v = version(port)?;
    Some(v["Browser"].as_str().unwrap_or("a DevTools").to_string())
}

/// What became of the process Haul started, and what answers on DevTools'
/// port, as a pass ends.
fn process(browser: &mut Browser, port: u16) -> Process {
    // A browser that went drops its DevTools connection before Windows has
    // it gone (a killed Edge took about 0.3 s): it gets a moment to be, so
    // one that died is not told as running.
    let until = Instant::now() + PROCESS_GOING;
    let exited = loop {
        match browser.child.try_wait() {
            Ok(Some(status)) => break Some(status.to_string()),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            _ => break None,
        }
    };
    Process {
        exited,
        answers: answers(port),
    }
}

/// How long the process Haul started gets to be gone once DevTools stopped
/// answering or lost the page, before it is told as still running.
const PROCESS_GOING: Duration = Duration::from_secs(1);

/// The process Haul started exited (`status`) while DevTools answers: says
/// so, with what answers and its process, whose windows are kept off the
/// taskbar from now on.
fn answered_for(
    cdp: &mut Cdp,
    browser: &Browser,
    port: u16,
    p: &Pass<'_>,
    status: &std::process::ExitStatus,
) {
    let pid = cdp
        .call("SystemInfo.getProcessInfo", json!({}), None)
        .ok()
        .and_then(|info| {
            info["processInfo"]
                .as_array()?
                .iter()
                .find(|p| p["type"] == "browser")?["id"]
                .as_u64()
        })
        .and_then(|pid| u32::try_from(pid).ok());
    if let Some(pid) = pid {
        browser.hide.store(pid, Ordering::Relaxed);
    }
    let answers = answers(port);
    tracing::warn!(
        item = %p.item,
        "the browser Haul started (pid {}) exited ({status}); DevTools still answers: {} (pid {})",
        browser.child.id(),
        answers.as_deref().unwrap_or("nothing"),
        pid.map_or("unknown".into(), |pid| pid.to_string()),
    );
    haul_core::debug::emit(
        "pass",
        json!({ "event": "exited", "id": p.item, "url": p.url, "pid": browser.child.id(), "exit": status.to_string(), "answers": answers, "answering_pid": pid }),
    );
}

/// `GET /json/version`, in plain HTTP/1.1: the browser's name
/// (`Browser`) and its `webSocketDebuggerUrl`.
fn version(port: u16) -> Option<Value> {
    version_with_timeout(port, Duration::from_secs(2))
}

fn version_with_timeout(port: u16, connect_timeout: Duration) -> Option<Value> {
    use std::io::{Read, Write};
    const MAX_VERSION_BYTES: usize = 64 * 1024;
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, connect_timeout).ok()?;
    let io_timeout = connect_timeout.max(Duration::from_secs(2));
    stream.set_read_timeout(Some(io_timeout)).ok()?;
    stream.set_write_timeout(Some(io_timeout)).ok()?;
    write!(
        stream,
        "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    // The browser keeps the connection open: read up to the body's length.
    let mut answer = Vec::new();
    let mut chunk = [0u8; 4096];
    let body = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            let sep = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
            break String::from_utf8_lossy(&answer[sep + 4..]).into_owned();
        }
        if answer.len().saturating_add(n) > MAX_VERSION_BYTES {
            return None;
        }
        answer.extend_from_slice(&chunk[..n]);
        if let Some(sep) = answer.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&answer[..sep]);
            let body_bytes = &answer[sep + 4..];
            let length = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().ok())
                })
                .flatten();
            if let Some(len) = length
                && body_bytes.len() >= len
            {
                break String::from_utf8_lossy(&body_bytes[..len]).into_owned();
            }
        }
    };
    serde_json::from_str(body.trim()).ok()
}

/// The ids of the browser's pages (tabs), in its order.
fn pages(targets: &Value) -> Vec<String> {
    targets["targetInfos"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "page")
        .filter_map(|t| t["targetId"].as_str().map(str::to_string))
        .collect()
}

/// The browser's cookies for `url`, as a `Cookie` header.
fn cookies_for(cdp: &mut Cdp, url: &str, session: Option<&str>) -> Option<String> {
    let got = cdp
        .call("Network.getCookies", json!({ "urls": [url] }), session)
        .ok()?;
    let pairs: Vec<String> = got["cookies"]
        .as_array()?
        .iter()
        .filter_map(|c| Some(format!("{}={}", c["name"].as_str()?, c["value"].as_str()?)))
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

/// Whether the page is on its site past Cloudflare's check: loaded, and
/// not the check's own page, which answers 403 (or 503) and reloads the
/// page once it passes. The check's scripts and title tell nothing: the
/// page past it may keep `_cf_chl_opt` (filecrypt.cc's does), and the
/// title is in the browser's language.
const PAST_CHECK: &str = r#"(() => {
  if (!location.protocol.startsWith('http') || document.readyState === 'loading') return false;
  const status = performance.getEntriesByType('navigation')[0]?.responseStatus;
  return status ? status < 400 : !/^just a moment/i.test(document.title);
})()"#;

/// Once the page is past the check in front of its site, the cookies
/// Cloudflare set for it (its clearance among them), as `Set-Cookie` lines;
/// `None` while the check is still on.
fn clearance(cdp: &mut Cdp, url: &str, session: Option<&str>) -> Option<Vec<String>> {
    let got = cdp
        .call("Network.getCookies", json!({ "urls": [url] }), session)
        .ok()?;
    let theirs: Vec<&Value> = got["cookies"]
        .as_array()?
        .iter()
        .filter(|c| {
            c["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("cf_") || n.starts_with("__cf"))
        })
        .collect();
    if !theirs.iter().any(|c| c["name"] == "cf_clearance") {
        return None;
    }
    let past = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": PAST_CHECK, "returnByValue": true }),
            session,
        )
        .ok()?;
    if past["result"]["value"].as_bool() != Some(true) {
        return None;
    }
    let lines = theirs
        .iter()
        .filter_map(|c| {
            let mut line = format!(
                "{}={}; Domain={}; Path={}",
                c["name"].as_str()?,
                c["value"].as_str()?,
                c["domain"].as_str()?,
                c["path"].as_str().unwrap_or("/"),
            );
            if c["secure"].as_bool() == Some(true) {
                line.push_str("; Secure");
            }
            if c["httpOnly"].as_bool() == Some(true) {
                line.push_str("; HttpOnly");
            }
            Some(line)
        })
        .collect();
    Some(lines)
}

/// A DevTools connection to the browser.
struct Cdp {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    next: u64,
    /// A newly parsed document may already have handed off its links.
    document_ready: bool,
    /// Keeps the page on its site ([`Cdp::keep_to_site`]).
    keep: Option<Keep>,
    /// The file the page's site answered with instead of a page, which the
    /// browser was told not to save ([`Cdp::take_downloads`]).
    download: Option<Download>,
    /// Navigations of the page refused so far ([`Cdp::keep_to_site`]).
    refused: u32,
    /// The walk of a page on a site Haul has no code for ([`Pass::walk`]),
    /// which decides where its main frame may go.
    walk: Option<Walker>,
    walk_phase: Option<&'static str>,
    /// Where the walked page went on a site Haul has code for, refused so
    /// Haul goes on from there itself ([`Outcome::LedTo`]).
    led_to: Option<String>,
    /// The page's main frame (its target's id), and Haul's own world in its
    /// document once made ([`Cdp::evaluate_apart`]).
    frame: Option<String>,
    /// The top-level URL of this pass, for first-party subresource adblock checks.
    page_url: String,
    /// DevTools calls that took a while, and how long (ms), for the pass's
    /// `ready` signal: what a slow setup waited on.
    slow: Vec<(String, u128)>,
    world: Option<i64>,
    /// What a CutCaptcha widget's service said of the page's visit.
    heard: cut::Heard,
}

/// A file the browser would have saved: its final address, past redirects.
#[derive(Debug, PartialEq)]
struct Download {
    url: String,
    name: Option<String>,
}

/// The file `Browser.downloadWillBegin` tells of.
fn download_in(event: &Value) -> Option<Download> {
    if event["method"].as_str() != Some("Browser.downloadWillBegin") {
        return None;
    }
    let url = event["params"]["url"].as_str()?;
    Some(Download {
        url: url.starts_with("http").then(|| url.to_string())?,
        name: event["params"]["suggestedFilename"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_string),
    })
}

/// Whether the file at `url`, offered on a page whose own site is `home`
/// (a wrapper's or a paste's, which shows what it has where it is), is an
/// advert's: one from any other site.
fn advert_file(home: Option<&str>, url: &str) -> bool {
    home.is_some_and(|home| hosts::site_of(url) != home)
}

/// A page kept on the site it landed on: its main frame is refused any
/// other site once its first page has loaded there.
struct Keep {
    /// The item whose page it is, for the log.
    item: String,
    /// The page's main frame (the target's id).
    frame: String,
    /// The site of the last page the main frame was let go to.
    last: Option<String>,
    /// Where its first page loaded: set at the first load.
    site: Option<String>,
    /// The page shows what it has where it is (a wrapper's, a paste's): a
    /// file from another site is no answer of its.
    owns: bool,
}

impl Cdp {
    fn connect(endpoint: &str) -> Result<Self, String> {
        use std::net::ToSocketAddrs;
        let url = tauri::Url::parse(endpoint).map_err(|e| format!("DevTools URL: {e}"))?;
        let host = url.host_str().unwrap_or("127.0.0.1");
        let port = url
            .port_or_known_default()
            .ok_or_else(|| "DevTools URL has no port".to_string())?;
        let addr = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("DevTools: {e}"))?
            .next()
            .ok_or_else(|| "DevTools: no address".to_string())?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|e| format!("DevTools: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let (ws, _) = tungstenite::client(endpoint, MaybeTlsStream::Plain(stream))
            .map_err(|e| format!("DevTools: {e}"))?;
        if let MaybeTlsStream::Plain(stream) = ws.get_ref() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        }
        Ok(Self {
            ws,
            next: 0,
            document_ready: false,
            keep: None,
            download: None,
            refused: 0,
            walk: None,
            walk_phase: None,
            led_to: None,
            frame: None,
            page_url: String::new(),
            slow: Vec::new(),
            world: None,
            heard: cut::Heard::default(),
        })
    }

    /// Has the browser report files instead of saving them. A site that
    /// answers a form with the file (ddownload.com does) would have it go to
    /// the person's Downloads folder, out of sight, with Haul none the wiser:
    /// reported, Haul downloads it itself, and can resume it.
    fn take_downloads(&mut self) -> Result<(), String> {
        self.call(
            "Browser.setDownloadBehavior",
            json!({ "behavior": "deny", "eventsEnabled": true }),
            None,
        )
        .map(|_| ())
    }

    /// Enables `Fetch.enable` for top-level document navigation guarding
    /// (`keep_docs`) and/or third-party ad/pop-under subresource filtering
    /// (`block_subresources`).
    fn enable_fetch(
        &mut self,
        keep_docs: bool,
        block_subresources: bool,
        session: Option<&str>,
    ) -> Result<(), String> {
        let mut patterns = Vec::new();
        if keep_docs {
            patterns.push(json!({ "resourceType": "Document", "requestStage": "Request" }));
        }
        if block_subresources {
            // DevTools' own type names (`Network.ResourceType`): it refuses
            // the whole list for one it does not know. A frame's page is a
            // `Document`, told apart from the main one by its frame.
            if !keep_docs {
                patterns.push(json!({ "resourceType": "Document", "requestStage": "Request" }));
            }
            for rtype in BLOCKED_TYPES {
                patterns.push(json!({ "resourceType": rtype, "requestStage": "Request" }));
            }
        }
        self.call("Fetch.enable", json!({ "patterns": patterns }), session)
            .map(|_| ())
    }

    /// Answers an event that waits for one: a paused navigation or
    /// subresource request, let go or refused; and notes the first page's load.
    fn on_event(&mut self, event: &Value) {
        if event["method"] == "Page.domContentEventFired" {
            self.document_ready = true;
            return;
        }
        // A dialog a page's script opens (an advert's alert, an "are you
        // sure" on leaving) freezes the page until it is answered, and every
        // question to the page with it: answered at once.
        if event["method"].as_str() == Some("Page.javascriptDialogOpening") {
            haul_core::debug::emit(
                "pass",
                json!({ "event": "dialog", "said": event["params"]["message"], "kind": event["params"]["type"] }),
            );
            self.next += 1;
            let mut message = json!({ "id": self.next, "method": "Page.handleJavaScriptDialog", "params": { "accept": true } });
            if let Some(session) = event["sessionId"].as_str() {
                message["sessionId"] = json!(session);
            }
            let _ = self.ws.send(Message::text(message.to_string()));
            return;
        }
        // A CutCaptcha widget's service answered it: what it said is asked
        // for, and read when DevTools answers ([`Cdp::answered`]).
        if let Some(request) = self.heard.finished(event) {
            self.next += 1;
            let mut message = json!({ "id": self.next, "method": "Network.getResponseBody", "params": { "requestId": request } });
            if let Some(session) = event["sessionId"].as_str() {
                message["sessionId"] = json!(session);
            }
            if self.ws.send(Message::text(message.to_string())).is_ok() {
                self.heard.asked(self.next);
            }
            return;
        }
        if let Some(download) = download_in(event) {
            // On a wrapper's or a paste's page a file from another site is
            // an advert's (an installer its click set off), never what the
            // page holds.
            let home = self
                .keep
                .as_ref()
                .filter(|k| k.owns)
                .and_then(|k| k.site.as_deref());
            if advert_file(home, &download.url) {
                tracing::info!(url = %download.url, "a file from another site than the page's: an advert's, left");
                self.refused += 1;
                haul_core::debug::emit(
                    "pass",
                    json!({ "event": "refused", "url": download.url, "why": "a file from another site" }),
                );
                return;
            }
            tracing::info!(url = %download.url, "the page's site answered with a file");
            self.download = Some(download);
            return;
        }
        if event["method"].as_str() == Some("Fetch.requestPaused") {
            let p = &event["params"];
            let mut rtype = p["resourceType"].as_str().unwrap_or("Document");
            if rtype == "Document"
                && haul_core::adblock::is_loaded()
                && p["frameId"]
                    .as_str()
                    .is_some_and(|f| Some(f) != self.frame.as_deref())
            {
                rtype = "Subdocument";
            }
            if rtype != "Document" {
                let url = p["request"]["url"].as_str().unwrap_or_default();
                let req_method = p["request"]["method"].as_str().unwrap_or("GET");
                let blocked = haul_core::adblock::should_block_subresource(
                    url,
                    &self.page_url,
                    rtype,
                    req_method,
                );
                let (method, params) = if blocked && haul_core::adblock::quiet() {
                    // Answered, empty, rather than failed: a page that
                    // checks whether its ads loaded finds they did.
                    let kind = match rtype {
                        "Script" => "application/javascript",
                        "Subdocument" => "text/html",
                        _ => "text/plain",
                    };
                    (
                        "Fetch.fulfillRequest",
                        json!({
                            "requestId": p["requestId"],
                            "responseCode": 200,
                            "responseHeaders": [
                                { "name": "Content-Type", "value": kind },
                                { "name": "Access-Control-Allow-Origin", "value": "*" },
                            ],
                            "body": "",
                        }),
                    )
                } else if blocked {
                    (
                        "Fetch.failRequest",
                        json!({ "requestId": p["requestId"], "errorReason": "BlockedByClient" }),
                    )
                } else {
                    (
                        "Fetch.continueRequest",
                        json!({ "requestId": p["requestId"] }),
                    )
                };
                self.next += 1;
                let mut message = json!({ "id": self.next, "method": method, "params": params });
                if let Some(session) = event["sessionId"].as_str() {
                    message["sessionId"] = json!(session);
                }
                let _ = self.ws.send(Message::text(message.to_string()));
                return;
            }
            if self.keep.is_none() {
                if p["frameId"].as_str() == self.frame.as_deref() {
                    let url = p["request"]["url"].as_str().unwrap_or_default();
                    if url.starts_with("http://") || url.starts_with("https://") {
                        self.page_url = url.to_string();
                    }
                }
                self.next += 1;
                let mut message = json!({
                    "id": self.next,
                    "method": "Fetch.continueRequest",
                    "params": { "requestId": p["requestId"] },
                });
                if let Some(session) = event["sessionId"].as_str() {
                    message["sessionId"] = json!(session);
                }
                let _ = self.ws.send(Message::text(message.to_string()));
                return;
            }
        }
        let Some(keep) = self.keep.as_mut() else {
            return;
        };
        match event["method"].as_str() {
            Some("Page.loadEventFired") => {
                if keep.site.is_none() {
                    keep.site.clone_from(&keep.last);
                }
            }
            Some("Fetch.requestPaused") => {
                let p = &event["params"];
                let url = p["request"]["url"].as_str().unwrap_or_default();
                let main = p["frameId"].as_str() == Some(keep.frame.as_str());
                let site = url.starts_with("http").then(|| hosts::site_of(url));
                let elsewhere = main && site.is_some() && site != keep.last;
                let refuse = match self.walk.as_mut() {
                    // A walked page goes to another site only as a press's
                    // doing, and not onto a site Haul has code for, where
                    // Haul goes on itself.
                    Some(walk) if elsewhere => {
                        let real = hosts::real(url);
                        let now = Instant::now();
                        // The page's own address, the first the tab goes
                        // to, is where the walk sets out from: a browser
                        // slow to ask for it does not make it an ad's move.
                        if keep.last.is_none() {
                            walk.set_out(now);
                        }
                        if !walk.may_leave(now) {
                            // A late unsolicited navigation is still an ad
                            // candidate if it imitates a file or a known host.
                            true
                        } else if site.as_deref().is_some_and(|s| !walk.may_visit(s))
                            && !hosts::walk_ends_at(&real)
                        {
                            // Past the sites a walk may be on (issue #85):
                            // the page stays where the walk can still end
                            // it honestly, as an unsolicited move is refused.
                            true
                        } else if hosts::walk_ends_at(&real) && !hosts::names_a_file(url) {
                            tracing::info!(item = %keep.item, url = %real, "the walked page leads to a site Haul knows");
                            self.led_to = Some(real.into_owned());
                            true
                        } else {
                            false
                        }
                    }
                    Some(_) => false,
                    None => main && site.is_some() && keep.site.is_some() && site != keep.site,
                };
                if main && !refuse && site.is_some() {
                    keep.last = site.clone();
                    self.page_url = url.to_string();
                }
                // Going to another site for a file (a host's download server,
                // a CDN) is the file, whichever site the page is on: Haul
                // takes it, and the page stays where it is.
                if refuse && self.walk.is_none() && hosts::names_a_file(url) {
                    tracing::info!(url, "the page went on to a file on another site");
                    self.download = Some(Download {
                        url: url.to_string(),
                        name: hosts::guess_name(url),
                    });
                }
                let (method, params) = if refuse {
                    self.refused += 1;
                    haul_core::debug::emit(
                        "pass",
                        json!({ "event": "refused", "id": keep.item, "url": url }),
                    );
                    (
                        // A navigation answered with no content goes nowhere:
                        // the page stays (failing it shows an error page).
                        "Fetch.fulfillRequest",
                        json!({ "requestId": p["requestId"], "responseCode": 204 }),
                    )
                } else {
                    (
                        "Fetch.continueRequest",
                        json!({ "requestId": p["requestId"] }),
                    )
                };
                self.next += 1;
                let mut message = json!({ "id": self.next, "method": method, "params": params });
                if let Some(session) = event["sessionId"].as_str() {
                    message["sessionId"] = json!(session);
                }
                let _ = self.ws.send(Message::text(message.to_string()));
            }
            _ => {}
        }
    }

    /// Reads what comes for up to `wait`, answering events that wait.
    fn pump(&mut self, wait: Duration) {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    if let Ok(event) = serde_json::from_str::<Value>(text.as_str()) {
                        if event.get("method").is_some() {
                            self.on_event(&event);
                            if self.document_ready
                                || self.download.is_some()
                                || self.led_to.is_some()
                            {
                                return;
                            }
                        } else {
                            self.heard.answer(&event);
                        }
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return,
            }
        }
    }

    /// Calls `method` (on the page when `session` names it) and waits for
    /// its answer, passing over the events that come meanwhile.
    fn call(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value, String> {
        let began = Instant::now();
        let answer = self.call_timed(method, params, session);
        let took = began.elapsed().as_millis();
        if took >= SLOW_CALL_MS && self.slow.len() < 32 {
            self.slow.push((method.to_string(), took));
        }
        answer
    }

    fn call_timed(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value, String> {
        self.next += 1;
        let id = self.next;
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        self.ws
            .send(Message::text(message.to_string()))
            .map_err(|e| format!("DevTools: {e}"))?;
        let timeout = if method == "Page.navigate" {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(15)
        };
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() > deadline {
                return Err(format!("DevTools: no answer to {method}"));
            }
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    let Ok(answer) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    if answer.get("method").is_some() {
                        self.on_event(&answer);
                        continue;
                    }
                    if answer["id"].as_u64() != Some(id) {
                        // The answer to a question an event asked.
                        self.heard.answer(&answer);
                        continue;
                    }
                    if let Some(error) = answer.get("error") {
                        return Err(format!("DevTools {method}: {error}"));
                    }
                    return Ok(answer["result"].clone());
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(format!("DevTools: {e}")),
            }
        }
    }

    /// Evaluates `expression` on the page in a world of Haul's own, which
    /// sees the page's document but not its scripts' globals or what they
    /// made of the DOM's functions, and gives its value. Cloudflare's check
    /// page ("Just a moment...") watches what is looked up in its own world:
    /// a captcha's field or frame looked up there by any other script, and
    /// it hands out its clearance, loads the page again and checks again,
    /// for ever. The world goes with its document, and is made again for
    /// the next.
    fn evaluate_apart(&mut self, expression: &str, s: Option<&str>) -> Result<Value, String> {
        let mut failed = String::new();
        for _ in 0..2 {
            let context = match self.world {
                Some(context) => context,
                None => {
                    let frame = self.frame.clone().ok_or("no page to evaluate in")?;
                    let made = self.call(
                        "Page.createIsolatedWorld",
                        json!({ "frameId": frame, "worldName": "haul" }),
                        s,
                    )?;
                    let context = made["executionContextId"]
                        .as_i64()
                        .ok_or("the browser made no world")?;
                    self.world = Some(context);
                    context
                }
            };
            match self.call(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true, "contextId": context }),
                s,
            ) {
                Ok(answer) => return Ok(answer["result"]["value"].clone()),
                // Its document is gone (a new page): a world in the next.
                Err(e) => {
                    self.world = None;
                    failed = e;
                }
            }
        }
        Err(failed)
    }
}

/// The taskbar buttons of the browser's windows. A page passed out of sight
/// shows nowhere, but each browser window still gets a button, and a queue
/// of pages had Edge buttons come and go one after another.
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

    /// The visible top-level windows of process `pid` that own no other.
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

    /// Sets or clears the tool-window style, which keeps a window off the
    /// taskbar; the change shows once the window is hidden and shown again.
    fn set_tool(hwnd: HWND, tool: bool) {
        // SAFETY: reading and writing a window's extended style; clearing
        // thread-local last error lets us distinguish a legitimate 0 style
        // from a failed query (e.g. a window closed concurrently).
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
/// and same-origin iframes): shown, enabled, no captcha waiting, saying
/// "download" (or an equivalent in other languages, excluding paid tiers,
/// apps, and countdowns), in the page itself rather than a floating ad layer.
/// Evaluated in Haul's isolated world so Cloudflare cannot observe the DOM
/// query; Rust filters off-site `href`s ([`download_href_allowed`]) and picks
/// one ([`Presser`]).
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

/// Brings the button keyed `KEY` ([`LIST_DOWNLOADS`]) into view (including
/// inside open Shadow DOM or same-origin iframes), pierces transparent/iframe
/// ad overlays covering its center via `elementFromPoint`, and returns its
/// top-level viewport coordinates; `null` when the page changed under it.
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
  // Translate nested same-origin iframe coordinates into top-level viewport coordinates.
  let win = el.ownerDocument.defaultView;
  while (win && win !== window && win.frameElement) {
    const f = win.frameElement;
    const fr = f.getBoundingClientRect();
    const cs = win.parent.getComputedStyle(f);
    x += fr.x + f.clientLeft + (parseFloat(cs.paddingLeft) || 0);
    y += fr.y + f.clientTop + (parseFloat(cs.paddingTop) || 0);
    win = win.parent;
  }
  // Pierce transparent or iframe clickjacking overlays covering the button.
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

/// Whether a download button's `href` is safe to click from `page_url`:
/// buttons with no external URL, links on the same site, links on another
/// domain of the same known host (e.g. `vik1ngf1le.online` -> `vikingfile.com`),
/// or links explicitly marked `download` pointing at a file name.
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
/// lists ([`LIST_DOWNLOADS`]), as a person would; the button's words, when
/// one was pressed.
fn press_download(
    cdp: &mut Cdp,
    s: Option<&str>,
    page_url: &str,
    presser: &mut Presser,
) -> Option<String> {
    let listed = cdp.evaluate_apart(LIST_DOWNLOADS, s).ok()?;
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
    let at = cdp.evaluate_apart(&find, s).ok()?;
    let (Some(x), Some(y)) = (at["x"].as_f64(), at["y"].as_f64()) else {
        return None;
    };
    click_at(cdp, s, x, y).ok()?;
    Some(next.text.clone())
}

/// Clicks at `x`, `y` with the mouse events a person's click makes.
fn click_at(cdp: &mut Cdp, s: Option<&str>, x: f64, y: f64) -> Result<(), String> {
    for (kind, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
        cdp.call(
            "Input.dispatchMouseEvent",
            json!({ "type": kind, "x": x, "y": y, "button": "left", "buttons": buttons, "clickCount": 1 }),
            s,
        )?;
    }
    Ok(())
}

/// The steps a walked page offers ([`haul_core::walker`]), and whether its
/// captcha still waits for its answer: what a person would press to go on
/// (shown, enabled, a label of a few words that says go on, get the link,
/// verify or download, and not a paid tier's, an app's or a sign-up's; a
/// link to another page only when it is drawn as a button, since an
/// article's own links use the same words), those in view and on the page's
/// own site first. Each is keyed by its place among the
/// page's buttons and its words, and says where it links when that is
/// another site. `null` while the page loads.
const WALK_STEPS: &str = r#"(() => {
  if (document.readyState === 'loading') return null;
  // Do not immediately click the first button of an unfinished listing.
  // This world belongs to the pass and is reset on navigation.
  if (document.querySelector('.dl-wraps-item[aria-busy="true" i], .download-links[aria-busy="true" i]')) {
    globalThis.listingStarted ??= performance.now();
    if (performance.now() - globalThis.listingStarted < 2400) return null;
  } else {
    delete globalThis.listingStarted;
  }
  const GO = /\b(continue|get\s*(the\s*|your\s*)?link|go\s*to\s*(the\s*|your\s*)?(link|url|download)|skip\s*ad|verify|proceed|click\s*here|unlock|open\s*link|i'?m?\s*(am\s*)?not\s*a\s*robot|generate|show\s*link|visit\s*link|get\s*url|download|weiter|fortfahren|continuer|suivant|continuar|siguiente|continua|avanti|prosegui|t[ée]l[ée]charger|herunterladen|descargar|scarica(re)?|baixar)\b|далее|продолжить|скачать|继续|下一步|下载|ダウンロード/i;
  // Words that are a step only as the whole label.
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
  // A link drawn as a button: by its class, or a filled or framed box of
  // its own or of what it holds.
  const drawn = (el) => {
    if (/btn|button/i.test(`${el.className} ${el.id}`)) return true;
    return [el, ...el.children].some((n) => {
      const s = getComputedStyle(n);
      const filled = s.backgroundColor && !/rgba\(0, 0, 0, 0\)|transparent/.test(s.backgroundColor);
      return filled || (parseFloat(s.borderTopWidth) > 0 && s.borderTopStyle !== 'none');
    });
  };
  const all = [...document.querySelectorAll('button, input[type=submit], input[type=button], a, [role=button], [onclick]')];
  // A comment form can have a permanently empty response even when a
  // separate form is ready to download. Only trust an explicit download
  // submitter with a distinct native form owner, including form="...".
  // A page-wide challenge or an ambiguous button still has to wait.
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
    // Read a single literal destination, without executing the handler.
    // Extra statements, concatenation and unrelated picture buttons give
    // no evidence. Rust checks the destination host before taking it.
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
    // Keep an already published destination readable without making
    // the anchor a click candidate while a challenge is pending.
    if (passive) {
      if (leads) published.add(leads);
      return [];
    }
    // A link in the page's text that goes to another page is the page's
    // own (an article's title, "Continue reading"), whatever its words.
    const plain = el.tagName === 'A' && Boolean(href) && !/^javascript:/i.test(href) && el.getAttribute('role') !== 'button' && !el.hasAttribute('onclick') && !drawn(el);
    const box = el.getBoundingClientRect();
    const rank = (leads ? 2 : 0) + (box.top >= 0 && box.bottom <= innerHeight ? 0 : 1);
    return [{ key: `${at} ${text}`, text, leads, rank, plain }];
  });
  steps.sort((a, b) => a.rank - b.rank);
  const waits = pending.size > 0 && !steps.length;
  const pageWide = pending.has(null);
  return { url: location.href, waits, steps, targets: [...targets], published: [...published],
    pendingForms: pending.size - Number(pageWide), pageWide };
})()"#;

/// Brings the step keyed `KEY` ([`WALK_STEPS`]) into view, keeps what it
/// opens in this tab, and gives the middle of it to click. What lies over
/// it there is seen to first: an empty layer or an ad's frame stops taking
/// clicks; a layer with words is a dialog (a cookie banner), answered with
/// its accept or close button when it has one (`answer`), or told of
/// (`blocked`). `null` when the page changed under it.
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

/// A checkbox reCAPTCHA or hCaptcha still waiting for its answer: its
/// widget, its response field and whether the field is filled. A
/// puzzle the widget opened in place (its frame grown past the
/// checkbox's, or a visible challenge frame beside the widget) is no
/// checkbox to press.
const CHECKBOX_GATE: &str = r#"(() => {
  const field = document.querySelector('[name=g-recaptcha-response], [name=h-captcha-response]');
  if (!field) return null;
  const widget = document.querySelector('.g-recaptcha, .h-captcha') ||
    document.querySelector('iframe[src*="recaptcha"], iframe[src*="hcaptcha"]');
  if (!widget) return null;
  // Isolated-world token unique to this document load: a navigation or reload
  // gets a fresh world and resets the one-press guard automatically.
  const doc = globalThis.__haulGateDoc || (globalThis.__haulGateDoc = Math.random().toString(36).slice(2));
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0 || r.bottom <= 0 || r.top >= innerHeight || r.right <= 0 || r.left >= innerWidth) {
      return false;
    }
    for (let p = el; p && p.nodeType === 1; p = p.parentElement) {
      const s = getComputedStyle(p);
      if (s.display === 'none' || s.visibility === 'hidden' || parseFloat(s.opacity) === 0) return false;
    }
    return true;
  };
  let box = widget.getBoundingClientRect();
  // Off the page's viewport a press is lost: bring the widget into view,
  // as a person scrolls to it, and read its place again before checking
  // whether a puzzle is already visible.
  if (box.top < 0 || box.bottom > innerHeight) {
    widget.scrollIntoView({ block: 'center', behavior: 'instant' });
    box = widget.getBoundingClientRect();
  }
  const at = (b) => {
    const el = widget.querySelector('.recaptcha-checkbox, [role="checkbox"]');
    if (el) { const r = el.getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2, w: b.width, h: b.height }; }
    return { x: b.x + 24, y: b.y + b.height / 2, w: b.width, h: b.height };
  };
  const grown = box.width > 400 || box.height > 400 ||
    [...document.querySelectorAll('iframe[src*="recaptcha"], iframe[src*="hcaptcha"]')]
      .some((f) => f !== widget && visible(f) && f.getBoundingClientRect().height > 340);
  const a = at(box);
  return { doc, answered: Boolean(field.value), puzzle: grown && !field.value, x: a.x, y: a.y, w: a.w, h: a.h };
})()"#;

/// What a checkbox gate waits for next: pressed once per document load, then
/// its answer watched for, and a puzzle it opens never pressed.
#[derive(Debug, Default, PartialEq, Clone)]
enum GateStep {
    /// Nothing: no gate, its answer in, or its press already made and
    /// its answer still coming.
    #[default]
    Resting,
    /// Its checkbox pressed once in the document identified by `doc`.
    Press(String),
    /// A puzzle stands where the checkbox was: leave the page to a
    /// person.
    Puzzle,
}

/// One turn at a checkbox gate on the page, in a walk or a download press
/// alike: press it once, then wait for its answer, which the pending
/// captcha of [`WALK_STEPS`] and [`LIST_DOWNLOADS`] already wait for.
/// What was done, for the signals.
fn checkbox_gate(cdp: &mut Cdp, s: Option<&str>, p: &Pass<'_>, gate: &mut GateStep) -> GateStep {
    let seen = match cdp.evaluate_apart(CHECKBOX_GATE, s) {
        Ok(seen) => seen,
        Err(_) => return GateStep::Resting,
    };
    if seen["answered"].as_bool() == Some(true) || seen.is_null() {
        *gate = GateStep::Resting;
        return GateStep::Resting;
    }
    let doc = seen["doc"].as_str().unwrap_or_default();
    if let GateStep::Press(prev) = gate
        && prev != doc
    {
        *gate = GateStep::Resting;
    }
    if seen["puzzle"].as_bool() == Some(true) {
        let now = GateStep::Puzzle;
        if *gate != now {
            haul_core::debug::emit(
                "pass",
                json!({ "event": "gate", "id": p.item, "url": p.url, "gate": "reCAPTCHA/hCaptcha", "step": "puzzle" }),
            );
        }
        *gate = now.clone();
        return now;
    }
    if matches!(gate, GateStep::Press(_)) {
        // Pressed once; its answer comes in its own time, and a puzzle
        // opens over the checkbox without another press.
        return GateStep::Resting;
    }
    let (Some(x), Some(y)) = (seen["x"].as_f64(), seen["y"].as_f64()) else {
        return GateStep::Resting;
    };
    // An invisible widget has no box to press: its form's submit (the
    // walk's own step) carries the challenge, as a person's would.
    let pressed =
        if seen["w"].as_f64().unwrap_or(0.0) > 4.0 && seen["h"].as_f64().unwrap_or(0.0) > 4.0 {
            click_at(cdp, s, x, y).is_ok()
        } else {
            false
        };
    if pressed {
        haul_core::debug::emit(
            "pass",
            json!({ "event": "gate", "id": p.item, "url": p.url, "gate": "reCAPTCHA/hCaptcha", "step": "checkbox" }),
        );
        *gate = GateStep::Press(doc.to_string());
    }
    GateStep::Resting
}

/// One move of the walk ([`Pass::walk`]) on the page as it is now: a step
/// pressed, the page loaded again for a new captcha, or nothing yet. Once
/// the walk is over, the pass's outcome: the page wants a person while its
/// captcha never answered itself, and has shown all it will otherwise.
fn walk(cdp: &mut Cdp, s: Option<&str>, p: &Pass<'_>) -> Option<Outcome> {
    let seen = cdp.evaluate_apart(WALK_STEPS, s).ok()?;
    let address = seen["url"].as_str()?.to_string();
    let steps: Vec<Step> = seen["steps"]
        .as_array()?
        .iter()
        .filter_map(|c| {
            let leads = c["leads"].as_str().map(|l| hosts::real(l).into_owned());
            // A plain link is a step only as the way to a site Haul knows.
            if c["plain"].as_bool() == Some(true)
                && !leads.as_deref().is_some_and(hosts::walk_ends_at)
            {
                return None;
            }
            Some(Step {
                key: c["key"].as_str()?.to_string(),
                text: c["text"].as_str().unwrap_or_default().to_string(),
                leads,
            })
        })
        .collect();
    let waits = seen["waits"].as_bool().unwrap_or(false);
    // Steps that link to pages on sites Haul has code for are where the
    // walk was going: all of them, since a mirror index offers one per
    // host and any of them may be gone. A page read for its links hands
    // over every link it shows instead ([`Pass::take_links`]).
    let mut known: Vec<String> = Vec::new();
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
    let next = cdp
        .walk
        .as_mut()?
        .next(&address, &steps, waits, Instant::now());
    let emit = |event: &str, more: Value| {
        let mut signal = json!({ "event": event, "id": p.item, "url": p.url, "at": address });
        if let (Value::Object(signal), Value::Object(more)) = (&mut signal, more) {
            signal.extend(more);
        }
        haul_core::debug::emit("pass", signal);
    };
    // Emit transitions only. The interval until the next event is an
    // estimate from browser observations, not a site's advertised timer.
    let phase = match next {
        Next::Wait if waits => "captcha",
        Next::Wait if steps.is_empty() => "no_step",
        Next::Wait => "step_visible",
        Next::Press(_) => "press",
        Next::Reload => "reload",
        Next::Over => "over",
    };
    if cdp.walk_phase.replace(phase) != Some(phase) {
        let pending_forms = seen["pendingForms"].as_u64().unwrap_or_default();
        let page_wide = seen["pageWide"].as_bool().unwrap_or_default();
        tracing::debug!(item = %p.item, phase, choices = steps.len(), pending_forms, page_wide, "walk phase");
    }
    match next {
        Next::Wait => None,
        Next::Over => {
            // Where it ended, for whoever reads why (an error page, an ad's,
            // a step no words told of). A walk that ended on another site
            // than it set out from says so (issue #85).
            let seen = look(cdp, s);
            let left = cdp
                .walk
                .as_ref()
                .and_then(|w| w.left_site().map(str::to_string));
            emit(
                "nowhere",
                json!({ "captcha": waits, "left_site": left, "showed": serde_json::from_str::<Value>(&seen.page).unwrap_or(Value::Null) }),
            );
            Some(if waits {
                Outcome::WantsPerson(seen)
            } else {
                Outcome::Settled
            })
        }
        Next::Reload => {
            emit("reload", json!({}));
            let _ = cdp.call("Page.reload", json!({}), s);
            None
        }
        Next::Press(step) => {
            let step = step.clone();
            let find = WALK_STEP_AT.replace("KEY", &serde_json::to_string(&step.key).ok()?);
            let at = cdp.evaluate_apart(&find, s).ok()?;
            let answer = &at["answer"];
            if let (Some(x), Some(y)) = (answer["x"].as_f64(), answer["y"].as_f64()) {
                // The dialog took the press: answered, and the step is
                // pressed next time as if for the first.
                emit(
                    "dialog",
                    json!({ "said": at["blocked"], "button": answer["text"] }),
                );
                let _ = click_at(cdp, s, x, y);
                cdp.walk.as_mut()?.not_pressed(&step);
                return None;
            }
            if at["blocked"].is_string() {
                emit("dialog", json!({ "said": at["blocked"] }));
                return None;
            }
            let (Some(x), Some(y)) = (at["x"].as_f64(), at["y"].as_f64()) else {
                // The page changed under it.
                cdp.walk.as_mut()?.not_pressed(&step);
                return None;
            };
            click_at(cdp, s, x, y).ok()?;
            emit("press", json!({ "button": step.text, "leads": step.leads }));
            None
        }
    }
}

/// Clicks the middle of the first element `selector` finds, with the
/// mouse events a person's click makes (DevTools' input, which the page
/// cannot tell from a person's).
fn click(cdp: &mut Cdp, s: Option<&str>, selector: &str) -> Result<Value, String> {
    let find = format!(
        "(() => {{ const e = document.querySelector({}); if (!e) return null; const r = e.getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; }})()",
        serde_json::to_string(selector).unwrap_or_default()
    );
    let at = cdp.call(
        "Runtime.evaluate",
        json!({ "expression": find, "returnByValue": true }),
        s,
    )?["result"]["value"]
        .clone();
    let (Some(x), Some(y)) = (at[0].as_f64(), at[1].as_f64()) else {
        return Err(format!("nothing on the page matches {selector}"));
    };
    click_at(cdp, s, x, y)?;
    Ok(json!({ "clicked": [x, y] }))
}

fn look(cdp: &mut Cdp, s: Option<&str>) -> Look {
    let page = cdp
        .evaluate_apart(LOOK, s)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "(the page did not answer)".into());
    let shot = cdp
        .call("Page.captureScreenshot", json!({ "format": "png" }), s)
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

    /// A profile whose last browser was ended reads as closed cleanly
    /// afterwards, and its other preferences stay.
    #[test]
    fn a_killed_profile_is_marked_closed_cleanly() {
        let dir = std::env::temp_dir().join(format!("haul-prefs-{}", std::process::id()));
        let prefs = dir.join("Default");
        std::fs::create_dir_all(&prefs).unwrap();
        std::fs::write(
            prefs.join("Preferences"),
            r#"{"profile":{"exit_type":"Crashed","exited_cleanly":false,"name":"Example"},"other":1}"#,
        )
        .unwrap();
        super::mark_closed_cleanly(&dir);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(prefs.join("Preferences")).unwrap())
                .unwrap();
        assert_eq!(v["profile"]["exit_type"], "Normal");
        assert_eq!(v["profile"]["exited_cleanly"], true);
        assert_eq!(v["profile"]["name"], "Example");
        assert_eq!(v["other"], 1);
        // No profile yet: nothing is made.
        let empty = dir.join("empty");
        super::mark_closed_cleanly(&empty);
        assert!(!empty.join("Default").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_the_browser_reports_is_read_from_its_event() {
        let event = json!({
            "method": "Browser.downloadWillBegin",
            "params": {
                "url": "https://files.example/abc123/archive.part1.rar",
                "suggestedFilename": "archive.part1.rar",
            },
        });
        assert_eq!(
            download_in(&event),
            Some(Download {
                url: "https://files.example/abc123/archive.part1.rar".into(),
                name: Some("archive.part1.rar".into()),
            })
        );
        let unnamed = json!({
            "method": "Browser.downloadWillBegin",
            "params": { "url": "https://files.example/abc123", "suggestedFilename": "" },
        });
        assert_eq!(download_in(&unnamed).unwrap().name, None);
    }

    /// On a wrapper's page, a file from another site is an advert's; on a
    /// host's page, the file may well be on another site.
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
        let blob = json!({
            "method": "Browser.downloadWillBegin",
            "params": { "url": "blob:https://site.example/abc123" },
        });
        assert_eq!(download_in(&blob), None);
        let other = json!({ "method": "Page.loadEventFired", "params": {} });
        assert_eq!(download_in(&other), None);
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

#[cfg(test)]
mod drive_tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::atomic::AtomicUsize,
    };

    use super::*;

    /// What the stand-in browser does.
    #[derive(Clone, Copy, PartialEq)]
    enum Acts {
        /// Its page hands back a file.
        HandsFile,
        /// Its page hands back a file after two seconds.
        HandsFileLate,
        /// It stops answering after a few calls, as a browser that went.
        Goes,
        /// It stops answering while Haul sets up its page.
        GoesAtSetUp,
        /// Its page is closed.
        ClosesPage,
        /// Supports warm-tab creation with an ad popup alongside the anchor tab.
        WarmTabWithPopup,
    }

    /// A stand-in for a browser's DevTools on a port of its own: `/json/version`
    /// and a WebSocket answering what a pass asks. Its calls are counted.
    fn devtools(acts: Acts) -> (u16, Arc<AtomicUsize>) {
        let (port, calls, _) = devtools_tracking(acts);
        (port, calls)
    }

    fn devtools_tracking(acts: Acts) -> (u16, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
        let born = Instant::now();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(Mutex::new(Vec::new()));
        let counted = calls.clone();
        let tracked = closed.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let calls = counted.clone();
                let closed = tracked.clone();
                std::thread::spawn(move || serve(stream, port, acts, born, &calls, &closed));
            }
        });
        (port, calls, closed)
    }

    fn serve(
        mut stream: TcpStream,
        port: u16,
        acts: Acts,
        born: Instant,
        calls: &AtomicUsize,
        closed: &Mutex<Vec<String>>,
    ) {
        let mut head = [0u8; 2048];
        let upgrade = loop {
            let Ok(n) = stream.peek(&mut head) else {
                return;
            };
            let text = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
            if text.contains("\r\n\r\n") {
                break text.contains("upgrade: websocket");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        if !upgrade {
            let _ = stream.read(&mut head);
            let body = json!({
                "Browser": "Stand-in/1.0",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/abc123"),
            })
            .to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            return;
        }
        let Ok(mut ws) = tungstenite::accept(stream) else {
            return;
        };
        loop {
            let Ok(Message::Text(text)) = ws.read() else {
                return;
            };
            let call: Value = serde_json::from_str(text.as_str()).unwrap();
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if acts == Acts::Goes && n >= 12 || acts == Acts::GoesAtSetUp && n >= 2 {
                return;
            }
            let method = call["method"].as_str().unwrap_or_default();
            let result = match method {
                "Target.getTargets" if acts == Acts::ClosesPage && n >= 12 => {
                    json!({ "targetInfos": [] })
                }
                "Target.getTargets" if acts == Acts::WarmTabWithPopup => {
                    let closed_list = haul_core::lock::held(closed);
                    let mut infos = vec![json!({ "type": "page", "targetId": "ANCHOR1" })];
                    if n > 0 && !closed_list.iter().any(|id| id == "TAB2") {
                        infos.push(json!({ "type": "page", "targetId": "TAB2" }));
                    }
                    if n > 0 && !closed_list.iter().any(|id| id == "ADPOPUP") {
                        infos.push(json!({ "type": "page", "targetId": "ADPOPUP" }));
                    }
                    json!({ "targetInfos": infos })
                }
                "Target.getTargets" => {
                    json!({ "targetInfos": [{ "type": "page", "targetId": "PAGE1" }] })
                }
                "Target.createTarget" if acts == Acts::WarmTabWithPopup => {
                    json!({ "targetId": "TAB2" })
                }
                "Target.closeTarget" => {
                    if let Some(id) = call["params"]["targetId"].as_str() {
                        haul_core::lock::held(closed).push(id.to_string());
                    }
                    json!({ "success": true })
                }
                "Target.attachToTarget" => json!({ "sessionId": "SESSION1" }),
                "Network.getCookies" => json!({ "cookies": [] }),
                "SystemInfo.getProcessInfo" => {
                    json!({ "processInfo": [{ "type": "browser", "id": 4242, "cpuTime": 0 }] })
                }
                "Runtime.evaluate"
                    if (acts == Acts::HandsFile
                        || acts == Acts::WarmTabWithPopup
                        || acts == Acts::HandsFileLate
                            && born.elapsed() > Duration::from_secs(2))
                        && call["params"]["expression"]
                            .as_str()
                            .is_some_and(|e| e.contains("__haulHandoff")) =>
                {
                    let said = json!({ "files": [{
                        "url": "https://files.example/abc123/archive.part1.rar",
                        "name": "archive.part1.rar",
                    }] });
                    json!({ "result": { "type": "string", "value": said.to_string() } })
                }
                "Runtime.evaluate" => json!({ "result": { "type": "object", "value": null } }),
                _ => json!({}),
            };
            let mut answer = json!({ "id": call["id"], "result": result });
            if let Some(session) = call.get("sessionId") {
                answer["sessionId"] = session.clone();
            }
            if ws.send(Message::text(answer.to_string())).is_err() {
                return;
            }
        }
    }

    /// A process that exits at once, as a starter that hands over to a
    /// browser it launched, or a browser that hands over to another: this
    /// test binary, which refuses the browser's arguments.
    fn exits_at_once() -> Child {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--remote-debugging-port=1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        child
    }

    /// A process that runs a second, then exits, as a browser that hands
    /// over to another once DevTools is open: this test binary, running
    /// [`lives_a_second`].
    fn exits_in_a_second() -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "chromium::drive_tests::lives_a_second",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    #[ignore = "run by exits_in_a_second"]
    fn lives_a_second() {
        std::thread::sleep(Duration::from_secs(1));
    }

    /// A process that exits a moment after its DevTools went, as a killed
    /// browser does: this test binary, running [`lives_briefly`].
    fn exits_shortly() -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "chromium::drive_tests::lives_briefly",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    #[ignore = "run by exits_shortly"]
    fn lives_briefly() {
        std::thread::sleep(Duration::from_millis(300));
    }

    fn browser(child: Child) -> Browser {
        Browser {
            #[cfg(windows)]
            _job: None,
            hide: Arc::new(AtomicU32::new(child.id())),
            child,
        }
    }

    fn pass_of<'a>(exe: &'a Path, handle: Handle) -> Pass<'a> {
        Pass {
            exe,
            item: "abc123",
            url: "https://site.example/abc123",
            profile: std::env::temp_dir().join("haul-test-profile"),
            proxy: None,
            scripts: &[],
            show_after: Duration::from_secs(20),
            handle,
            take_links: None,
            ends_settled: false,
            press_download_after: None,
            keep_to_site: false,
            hand_clearance: false,
            walk: false,
            force_offscreen: false,
        }
    }

    #[test]
    fn a_browser_whose_started_process_exited_is_driven_while_devtools_answers() {
        let (port, _) = devtools(Acts::HandsFile);
        let exe = std::env::current_exe().unwrap();
        let mut b = browser(exits_at_once());
        let outcome = drive(&mut b, port, &pass_of(&exe, Handle::default()));
        let Ok(Outcome::Files { files, .. }) = outcome else {
            panic!("expected the page's file, got {outcome:?}");
        };
        assert_eq!(
            files[0].url,
            "https://files.example/abc123/archive.part1.rar"
        );
    }

    #[test]
    fn a_browser_whose_started_process_exits_mid_pass_is_driven_while_devtools_answers() {
        let (port, _) = devtools(Acts::HandsFileLate);
        let exe = std::env::current_exe().unwrap();
        let mut b = browser(exits_in_a_second());
        let outcome = drive(&mut b, port, &pass_of(&exe, Handle::default()));
        let Ok(Outcome::Files { files, .. }) = outcome else {
            panic!("expected the page's file, got {outcome:?}");
        };
        assert_eq!(files[0].name.as_deref(), Some("archive.part1.rar"));
        assert!(
            b.child.try_wait().unwrap().is_some(),
            "the process exited meanwhile"
        );
        assert_eq!(
            b.hide.load(Ordering::Relaxed),
            4242,
            "the answering browser is hidden"
        );
    }

    #[test]
    fn devtools_that_stops_answering_ends_the_pass_with_its_cause() {
        let (port, _) = devtools(Acts::Goes);
        let exe = std::env::current_exe().unwrap();
        let mut b = browser(exits_at_once());
        let outcome = drive(&mut b, port, &pass_of(&exe, Handle::default()));
        let Ok(Outcome::Closed(Closed::NoDevTools(process))) = outcome else {
            panic!("expected DevTools gone, got {outcome:?}");
        };
        assert!(process.exited.is_some(), "{process:?}");
        assert_eq!(process.answers.as_deref(), Some("Stand-in/1.0"));
    }

    #[test]
    fn a_page_closed_in_the_browser_ends_the_pass_with_its_cause() {
        let (port, _) = devtools(Acts::ClosesPage);
        let exe = std::env::current_exe().unwrap();
        let mut b = browser(exits_in_a_second());
        let outcome = drive(&mut b, port, &pass_of(&exe, Handle::default()));
        let Ok(Outcome::Closed(Closed::PageGone(_))) = outcome else {
            panic!("expected the page gone, got {outcome:?}");
        };
    }

    #[test]
    fn a_pass_told_to_stop_says_so() {
        let (port, _) = devtools(Acts::HandsFileLate);
        let exe = std::env::current_exe().unwrap();
        let handle = Handle::default();
        handle.stop.store(true, Ordering::Relaxed);
        let mut b = browser(exits_at_once());
        let outcome = drive(&mut b, port, &pass_of(&exe, handle));
        assert!(
            matches!(outcome, Ok(Outcome::Closed(Closed::Stopped))),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_browser_that_goes_while_its_page_is_set_up_closes_the_pass() {
        let (port, _) = devtools(Acts::GoesAtSetUp);
        let exe = std::env::current_exe().unwrap();
        let mut b = browser(exits_in_a_second());
        let outcome = drive(&mut b, port, &pass_of(&exe, Handle::default()));
        let Ok(Outcome::Closed(Closed::SetUp { error, process })) = outcome else {
            panic!("expected a close while setting up, got {outcome:?}");
        };
        assert!(error.starts_with("DevTools"), "{error}");
        assert_eq!(process.answers.as_deref(), Some("Stand-in/1.0"));
    }

    #[test]
    fn a_process_that_exits_with_nothing_on_its_port_fails_after_a_while() {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut b = browser(exits_at_once());
        let start = Instant::now();
        let Err(why) = wait_for_endpoint(&mut b, port) else {
            panic!("nothing answers");
        };
        assert!(why.starts_with("the browser exited at start ("), "{why}");
        assert!(
            why.ends_with("and nothing opened DevTools on its port"),
            "{why}"
        );
        let took = start.elapsed();
        assert!(
            took >= EXITED_AT_START && took < EXITED_AT_START + Duration::from_secs(3),
            "{took:?}"
        );
    }

    #[test]
    fn a_browser_that_dies_just_after_devtools_goes_is_told_as_exited() {
        let (port, _) = devtools(Acts::GoesAtSetUp);
        let exe = std::env::current_exe().unwrap();
        let mut b = browser(exits_shortly());
        let outcome = drive(&mut b, port, &pass_of(&exe, Handle::default()));
        let Ok(Outcome::Closed(Closed::SetUp { process, .. })) = outcome else {
            panic!("expected a close while setting up, got {outcome:?}");
        };
        assert!(process.exited.is_some(), "{process:?}");
    }

    #[test]
    fn warm_tab_pass_closes_popups_and_its_own_tab_while_keeping_anchor() {
        let (port, _, closed) = devtools_tracking(Acts::WarmTabWithPopup);
        let exe = std::env::current_exe().unwrap();
        let mut b = browser(exits_at_once());
        let mut anchor = None;
        let (outcome, target, cdp) = drive_tab(
            &mut b,
            port,
            &pass_of(&exe, Handle::default()),
            true,
            &mut anchor,
            false,
        );
        let Ok(Outcome::Files { files, .. }) = outcome else {
            panic!("expected file from warm tab, got {outcome:?}");
        };
        assert_eq!(
            files[0].url,
            "https://files.example/abc123/archive.part1.rar"
        );
        assert_eq!(anchor.as_deref(), Some("ANCHOR1"));
        assert_eq!(target.as_deref(), Some("TAB2"));
        assert!(finish_warm_tab(cdp, port, target.as_deref(), &mut anchor));
        assert_eq!(anchor.as_deref(), Some("ANCHOR1"));
        let closed = haul_core::lock::held(&closed);
        assert!(
            closed.iter().any(|id| id == "ADPOPUP"),
            "ad popup should be closed: {closed:?}"
        );
        assert!(
            closed.iter().any(|id| id == "TAB2"),
            "pass tab should be closed: {closed:?}"
        );
        assert!(
            !closed.iter().any(|id| id == "ANCHOR1"),
            "anchor tab must stay open: {closed:?}"
        );
    }
}
