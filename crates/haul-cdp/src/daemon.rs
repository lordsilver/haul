//! Single-process browser daemon pool using `Target.createBrowserContext`.
//!
//! One long-lived daemon (Obscura stealth or Chromium/Edge) hosts concurrent
//! passes in isolated browser contexts, with per-site cookies restored and
//! persisted through [`CookieJar`].

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::{Child, Command},
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, oneshot},
};

use crate::{
    client::{CdpClient, CdpSession, EventInterest, TargetInfo},
    cookies::{CookieJar, StoredCookie},
};

/// Short timeout for per-pass teardown CDP commands (`Target.closeTarget`,
/// `Target.disposeBrowserContext`) so a wedged browser cannot hold slots.
const TEARDOWN_CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// Cooperative cancellation signal shared across all stages of a pass
/// (semaphore wait, daemon launch, context creation, navigation, and loop).
#[derive(Clone, Default)]
pub struct CancelSignal {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a [`CancelSignal`] backed by an existing flag and [`Notify`].
    pub fn from_parts(cancelled: Arc<AtomicBool>, notify: Arc<Notify>) -> Self {
        Self { cancelled, notify }
    }

    /// Signals cancellation and wakes every task awaiting [`Self::cancelled`].
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Resolves once [`Self::cancel`] has been called (immediately if already
    /// cancelled).
    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// Runs `fut` until completion or cancellation, returning `None` when
    /// cancelled.
    pub async fn race<F: Future>(&self, fut: F) -> Option<F::Output> {
        if self.is_cancelled() {
            return None;
        }
        tokio::select! {
            biased;
            () = self.cancelled() => None,
            out = fut => Some(out),
        }
    }
}

/// Failure modes for [`BrowserDaemon::open_pass_cancellable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// Cancelled via [`CancelSignal`] before the pass context finished opening.
    Cancelled,
    /// Browser startup, CDP command, or target attachment failed.
    Failed(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("pass cancelled"),
            Self::Failed(e) => f.write_str(e),
        }
    }
}

async fn race_cancel<F: Future>(
    cancel: Option<&CancelSignal>,
    fut: F,
) -> Result<F::Output, OpenError> {
    match cancel {
        Some(c) => c.race(fut).await.ok_or(OpenError::Cancelled),
        None => Ok(fut.await),
    }
}

/// How a pass's own work ended ([`bounded`]).
pub(crate) enum Bounded<T> {
    Done(T),
    TimedOut,
    Cancelled,
}

/// Runs a pass's work to its end, its cancellation or `deadline`, whichever
/// comes first, dropping it where it stands: no command it awaits can hold
/// the pass past either.
pub(crate) async fn bounded<F: Future>(
    cancel: Option<&CancelSignal>,
    deadline: Instant,
    work: F,
) -> Bounded<F::Output> {
    match race_cancel(cancel, tokio::time::timeout_at(deadline.into(), work)).await {
        Ok(Ok(out)) => Bounded::Done(out),
        Ok(Err(_)) => Bounded::TimedOut,
        Err(_) => Bounded::Cancelled,
    }
}

/// Cleanup guard established immediately after `Target.createBrowserContext`
/// so any cancellation or error during target creation, attachment, or cookie
/// restoration disposes the isolated context without leaking browser resources.
struct ContextGuard {
    client: CdpClient,
    browser_context_id: String,
    target_id: Option<String>,
    armed: bool,
}

impl ContextGuard {
    fn new(client: CdpClient, browser_context_id: String) -> Self {
        Self {
            client,
            browser_context_id,
            target_id: None,
            armed: true,
        }
    }

    fn set_target(&mut self, target_id: String) {
        self.target_id = Some(target_id);
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        if self.armed && self.client.is_connected() {
            if let Some(ref tid) = self.target_id {
                self.client.unregister_target(tid);
                self.client
                    .notify_in(None, "Target.closeTarget", json!({ "targetId": tid }));
            }
            self.client.notify_in(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": self.browser_context_id }),
            );
        }
    }
}

/// Which CDP browser engine backs a [`BrowserDaemon`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineKind {
    /// Obscura (`obscura serve --host 127.0.0.1 --port 0 --ready-file ...`).
    Obscura,
    /// Chromium-family browser (Edge, Chrome, ungoogled-chromium).
    Chromium,
}

/// Configuration for a single shared [`BrowserDaemon`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub kind: EngineKind,
    pub exe: PathBuf,
    pub cookies_dir: PathBuf,
    /// Shared `--user-data-dir` for Chromium (ignored by Obscura).
    pub shared_profile_dir: Option<PathBuf>,
    /// Optional default proxy for the daemon.
    pub proxy: Option<SocketAddr>,
    /// Maximum concurrent isolated browser contexts hosted by this daemon.
    pub max_concurrency: usize,
    /// Allow loopback/private-network targets (needed for local test fixtures).
    pub allow_private_network: bool,
    /// Run Chromium in windowless `--headless=new` mode (ignored by Obscura).
    pub headless: bool,
}

impl DaemonConfig {
    pub fn obscura(exe: impl Into<PathBuf>, cookies_dir: impl Into<PathBuf>) -> Self {
        Self {
            kind: EngineKind::Obscura,
            exe: exe.into(),
            cookies_dir: cookies_dir.into(),
            shared_profile_dir: None,
            proxy: None,
            max_concurrency: 16,
            allow_private_network: false,
            headless: true,
        }
    }

    pub fn chromium(
        exe: impl Into<PathBuf>,
        cookies_dir: impl Into<PathBuf>,
        shared_profile_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            kind: EngineKind::Chromium,
            exe: exe.into(),
            cookies_dir: cookies_dir.into(),
            shared_profile_dir: Some(shared_profile_dir.into()),
            proxy: None,
            max_concurrency: 6,
            allow_private_network: false,
            headless: false,
        }
    }
}

#[cfg(windows)]
mod desktop;

enum DaemonChild {
    Regular(Box<Child>),
    #[cfg(windows)]
    Desktop(desktop::Browser),
}

impl DaemonChild {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            Self::Regular(child) => child.try_wait(),
            #[cfg(windows)]
            Self::Desktop(child) => child.try_wait(),
        }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Self::Regular(child) => child.wait().await,
            #[cfg(windows)]
            Self::Desktop(child) => loop {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            },
        }
    }

    async fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Self::Regular(child) => child.kill().await,
            #[cfg(windows)]
            Self::Desktop(child) => child.terminate(),
        }
    }
}

struct RunningDaemon {
    child: DaemonChild,
    client: CdpClient,
    ready_file: Option<PathBuf>,
    kind: EngineKind,
    pid: u32,
    browser_name: Option<String>,
    #[cfg(windows)]
    _job: Option<WinJob>,
}

// Edge can hand the profile to another process and exit successfully.
// The connected DevTools socket still serves every active context.
fn reusable(kind: EngineKind, launcher_success: Option<bool>, connected: bool) -> bool {
    connected
        && (launcher_success.is_none()
            || (kind == EngineKind::Chromium && launcher_success == Some(true)))
}

#[test]
fn launcher_exit_does_not_close_a_live_chromium_session() {
    assert!(reusable(EngineKind::Chromium, Some(true), true));
    assert!(reusable(EngineKind::Chromium, None, true));
    assert!(!reusable(EngineKind::Chromium, Some(true), false));
    assert!(!reusable(EngineKind::Chromium, Some(false), true));
    assert!(!reusable(EngineKind::Obscura, Some(true), true));
}

impl RunningDaemon {
    async fn stop(&mut self) {
        if self.kind == EngineKind::Chromium && self.client.is_connected() {
            let _ = self
                .client
                .call_in(None, "Browser.close", json!({}), Duration::from_secs(2))
                .await;
            let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        }
        self.client.close();
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if let Some(ref path) = self.ready_file {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Process-wide cache of sites that stalled or failed on Obscura so subsequent
/// passes escalate straight to Chromium without paying the stall timeout again
/// (mirroring `haul_core::hosts::http::Http::gates_on_handshake`).
#[derive(Debug, Default)]
pub struct FallbackCache {
    sites: std::sync::Mutex<HashSet<String>>,
}

impl FallbackCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `site` to bypass Obscura and escalate straight to Chromium.
    /// Returns `true` if `site` was newly added.
    pub fn mark(&self, site: &str) -> bool {
        let key = site.trim().to_ascii_lowercase();
        if key.is_empty() {
            return false;
        }
        self.sites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key)
    }

    /// Whether `site` previously stalled on Obscura and should go straight to Chromium.
    pub fn should_skip(&self, site: &str) -> bool {
        let key = site.trim().to_ascii_lowercase();
        if key.is_empty() {
            return false;
        }
        self.sites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
    }

    pub fn clear(&self) {
        self.sites.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn len(&self) -> usize {
        self.sites.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

static OBSCURA_FALLBACK: LazyLock<FallbackCache> = LazyLock::new(FallbackCache::new);

/// Process-wide per-site Obscura fallback cache.
pub fn obscura_fallback() -> &'static FallbackCache {
    &OBSCURA_FALLBACK
}

/// Single long-lived browser daemon hosting isolated pass contexts.
pub struct BrowserDaemon {
    host: Arc<Host>,
    cookies: CookieJar,
    permits: Arc<Semaphore>,
}

/// The browser process, apart from the passes that ask for it: a launch goes
/// on when the pass that started it is cancelled.
struct Host {
    config: DaemonConfig,
    running: Mutex<Option<RunningDaemon>>,
    /// Ends a launch under way at shutdown.
    stopping: Notify,
    alive: AtomicBool,
    pid: AtomicU32,
    browser_name: std::sync::Mutex<Option<String>>,
}

impl Host {
    /// The running browser's client, launching it when needed. Nothing is
    /// launched when `unwanted` by the time its turn comes.
    async fn client(&self, unwanted: impl Fn() -> bool) -> Result<CdpClient, String> {
        let mut guard = self.running.lock().await;
        if unwanted() {
            return Err("nobody waits for the browser".into());
        }
        if let Some(ref mut daemon) = *guard {
            let exited = daemon.child.try_wait().ok().flatten();
            if reusable(
                daemon.kind,
                exited.map(|status| status.success()),
                daemon.client.is_connected(),
            ) {
                return Ok(daemon.client.clone());
            }
            daemon.stop().await;
            self.alive.store(false, Ordering::Release);
            self.pid.store(0, Ordering::Release);
            *guard = None;
        }
        let started = tokio::select! {
            biased;
            () = self.stopping.notified() => return Err("the browser is shutting down".into()),
            started = spawn_daemon(&self.config) => started?,
        };
        let client = started.client.clone();
        // Enable daemon-wide target lifecycle notifications once so concurrent
        // passes share one in-memory target registry instead of polling
        // `Target.getTargets` independently.
        let _ = client.enable_target_discovery().await;
        self.pid.store(started.pid, Ordering::Release);
        *self.browser_name.lock().unwrap_or_else(|e| e.into_inner()) = started.browser_name.clone();
        self.alive.store(true, Ordering::Release);
        *guard = Some(started);
        Ok(client)
    }
}

impl BrowserDaemon {
    pub fn new(config: DaemonConfig) -> Self {
        let concurrency = config.max_concurrency.max(1);
        let cookies = CookieJar::new(&config.cookies_dir);
        Self {
            host: Arc::new(Host {
                config,
                running: Mutex::new(None),
                stopping: Notify::new(),
                alive: AtomicBool::new(false),
                pid: AtomicU32::new(0),
                browser_name: std::sync::Mutex::new(None),
            }),
            cookies,
            permits: Arc::new(Semaphore::new(concurrency)),
        }
    }

    pub fn kind(&self) -> EngineKind {
        self.host.config.kind
    }

    pub fn headless(&self) -> bool {
        self.host.config.headless
    }

    pub fn is_running(&self) -> bool {
        self.host.alive.load(Ordering::Acquire)
    }

    pub fn pid(&self) -> Option<u32> {
        let p = self.host.pid.load(Ordering::Acquire);
        (p != 0).then_some(p)
    }

    pub fn browser_name(&self) -> Option<String> {
        self.host
            .browser_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn max_concurrency(&self) -> usize {
        self.host.config.max_concurrency.max(1)
    }

    /// Number of passes currently holding a context in this daemon.
    pub fn active_passes(&self) -> usize {
        self.max_concurrency()
            .saturating_sub(self.permits.available_permits())
    }

    pub fn cookies(&self) -> &CookieJar {
        &self.cookies
    }

    /// Ensures the daemon process is alive and returns its multiplexed
    /// [`CdpClient`]. A launch belongs to the daemon rather than to the
    /// caller: dropping this future leaves it to the others waiting, instead
    /// of killing a browser the next one would start again on a profile
    /// still in use.
    pub async fn client(&self) -> Result<CdpClient, String> {
        let host = Arc::clone(&self.host);
        let (reply, answer) = oneshot::channel();
        tokio::spawn(async move {
            let client = host.client(|| reply.is_closed()).await;
            let _ = reply.send(client);
        });
        answer
            .await
            .map_err(|_| "the browser launch ended early".to_string())?
    }

    /// Opens an isolated browser context (`Target.createBrowserContext`) and
    /// target page for `site`, restoring any saved cookies from [`CookieJar`].
    pub async fn open_pass(
        &self,
        site: &str,
        proxy_override: Option<SocketAddr>,
    ) -> Result<PassContext, String> {
        self.open_pass_cancellable(site, proxy_override, None)
            .await
            .map_err(|e| e.to_string())
    }

    /// Cancellation-aware [`BrowserDaemon::open_pass`]: stops immediately if
    /// `cancel` fires while waiting for a concurrency permit, launching the
    /// daemon, creating the context/target, or restoring cookies, and disposes
    /// any partially created context automatically.
    pub async fn open_pass_cancellable(
        &self,
        site: &str,
        proxy_override: Option<SocketAddr>,
        cancel: Option<&CancelSignal>,
    ) -> Result<PassContext, OpenError> {
        if cancel.is_some_and(CancelSignal::is_cancelled) {
            return Err(OpenError::Cancelled);
        }
        let permit = race_cancel(cancel, Arc::clone(&self.permits).acquire_owned())
            .await?
            .map_err(|_| OpenError::Failed("browser daemon semaphore closed".to_string()))?;
        let client = race_cancel(cancel, self.client())
            .await?
            .map_err(OpenError::Failed)?;

        let mut ctx_params = json!({});
        if self.host.config.kind == EngineKind::Chromium
            && let Some(proxy) = proxy_override.or(self.host.config.proxy)
        {
            ctx_params["proxyServer"] = Value::String(format!("socks5://{proxy}"));
        }
        // Dropping the join handle detaches the owner. A late successful
        // reply then drops its armed guard and releases the permit.
        let owner = client.clone();
        let creation = tokio::spawn(async move {
            let created = owner
                .call("Target.createBrowserContext", ctx_params)
                .await
                .map_err(OpenError::Failed)?;
            let id = created["browserContextId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    OpenError::Failed(
                        "Target.createBrowserContext returned no browserContextId".into(),
                    )
                })?;
            Ok::<_, OpenError>((ContextGuard::new(owner, id.to_owned()), permit))
        });
        let (mut guard, permit) = race_cancel(cancel, creation)
            .await?
            .map_err(|e| OpenError::Failed(e.to_string()))??;
        let browser_context_id = guard.browser_context_id.clone();

        let mut target_params = json!({
            "url": "about:blank",
            "browserContextId": browser_context_id,
        });
        if self.host.config.kind == EngineKind::Chromium {
            target_params["background"] = Value::Bool(true);
        }
        let target = race_cancel(cancel, client.call("Target.createTarget", target_params))
            .await?
            .map_err(OpenError::Failed)?;
        let target_id = target
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| OpenError::Failed("Target.createTarget returned no targetId".into()))?
            .to_string();
        guard.set_target(target_id.clone());
        client.register_target(TargetInfo {
            target_id: target_id.clone(),
            target_type: "page".into(),
            url: "about:blank".into(),
            browser_context_id: Some(browser_context_id.clone()),
        });

        let session = race_cancel(
            cancel,
            client.attach_target_in_context(&target_id, Some(&browser_context_id)),
        )
        .await?
        .map_err(OpenError::Failed)?;

        let _ = race_cancel(cancel, session.call("Page.enable", json!({}))).await?;
        let _ = race_cancel(cancel, session.call("DOM.enable", json!({}))).await?;
        let _ = race_cancel(cancel, session.call("Network.enable", json!({}))).await?;
        // Several pages are open at once and only one has the focus: a page
        // that counts down only while it has it would never be done.
        if self.host.config.kind == EngineKind::Chromium {
            let focus = session.call(
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
            );
            if let Err(e) = race_cancel(cancel, focus).await? {
                tracing::debug!(site, error = %e, "the page may lose the focus");
            }
        }
        let capture_order = self.cookies.begin_capture(site);
        if let Err(e) = race_cancel(cancel, self.cookies.restore_into(&session, site)).await? {
            tracing::debug!(site, error = %e, "could not restore persisted cookies");
        }

        guard.disarm();
        Ok(PassContext {
            client,
            session,
            cookies: self.cookies.clone(),
            capture_order,
            site: site.to_string(),
            engine: self.host.config.kind,
            browser_context_id,
            target_id,
            disposed: false,
            _permit: permit,
        })
    }

    /// Gracefully stops the running daemon process, if any.
    pub async fn shutdown(&self) {
        self.host.stopping.notify_waiters();
        let mut guard = self.host.running.lock().await;
        if let Some(mut daemon) = guard.take() {
            daemon.stop().await;
        }
        self.host.alive.store(false, Ordering::Release);
        self.host.pid.store(0, Ordering::Release);
    }
}

/// Discovers an Obscura binary from `HAUL_OBSCURA` or bundled next to the
/// current executable (`browser/obscura[.exe]` or `resources/browser/obscura[.exe]`).
pub fn discover_obscura() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HAUL_OBSCURA").map(PathBuf::from) {
        return path.is_file().then_some(path);
    }
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    discover_obscura_in(&dir)
}

fn discover_obscura_in(dir: &Path) -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(windows) {
        &[r"browser\obscura.exe", r"resources\browser\obscura.exe"]
    } else {
        &["browser/obscura", "resources/browser/obscura"]
    };
    candidates
        .iter()
        .map(|rel| dir.join(rel))
        .find(|p| p.is_file())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DaemonKey {
    cookies_dir: PathBuf,
    shared_profile_dir: Option<PathBuf>,
    kind: EngineKind,
    exe: PathBuf,
    proxy: Option<SocketAddr>,
    headless: bool,
}

/// Shared registry of long-lived [`BrowserDaemon`]s keyed by engine, executable, data roots, proxy and mode.
pub struct DaemonPool {
    daemons: std::sync::Mutex<HashMap<DaemonKey, Arc<BrowserDaemon>>>,
}

impl DaemonPool {
    pub fn new() -> Self {
        Self {
            daemons: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Returns an existing daemon matching `config` or registers a new one.
    pub async fn get_or_create(&self, config: DaemonConfig) -> Arc<BrowserDaemon> {
        let key = DaemonKey {
            cookies_dir: config.cookies_dir.clone(),
            shared_profile_dir: config.shared_profile_dir.clone(),
            kind: config.kind,
            exe: config.exe.clone(),
            proxy: config.proxy,
            headless: match config.kind {
                EngineKind::Obscura => true,
                EngineKind::Chromium => config.headless,
            },
        };
        let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(key)
                .or_insert_with(|| Arc::new(BrowserDaemon::new(config))),
        )
    }

    /// Number of running daemon processes currently managed by this pool.
    pub fn running_daemons(&self) -> usize {
        let map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
        map.values().filter(|d| d.is_running()).count()
    }

    /// Total active pass contexts across all daemons in the pool.
    pub async fn active_passes(&self) -> usize {
        let daemons: Vec<Arc<BrowserDaemon>> = {
            let map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };
        daemons.iter().map(|d| d.active_passes()).sum()
    }

    /// Shuts down every daemon managed by this pool.
    pub async fn shutdown_all(&self) {
        let daemons: Vec<Arc<BrowserDaemon>> = {
            let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, d)| d).collect()
        };
        for daemon in daemons {
            daemon.shutdown().await;
        }
    }
}

impl Default for DaemonPool {
    fn default() -> Self {
        Self::new()
    }
}

static SHARED_POOL: LazyLock<DaemonPool> = LazyLock::new(DaemonPool::new);

/// Process-wide shared [`DaemonPool`] used by desktop passes.
pub fn shared_pool() -> &'static DaemonPool {
    &SHARED_POOL
}

static CDP_RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("haul-cdp")
        .enable_all()
        .build()
        .expect("haul-cdp tokio runtime")
});

/// Runs an async `haul-cdp` operation to completion on the crate's dedicated
/// background runtime, safe to call from synchronous threads and tests alike.
pub fn block_on<F: Future>(future: F) -> F::Output {
    CDP_RUNTIME.block_on(future)
}

/// Runs a check-quiet clearance pass for `url` using a single shared
/// [`BrowserDaemon`] context: waits without executing page JS until the check
/// navigates away or issues `cf_clearance` / `aws-waf-token`, persists cookies,
/// and returns `(set_cookie_lines, user_agent)` when cleared.
pub async fn pass_clearance(
    daemon: &BrowserDaemon,
    site: &str,
    url: &str,
    proxy_override: Option<SocketAddr>,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<Option<(Vec<String>, Option<String>)>, String> {
    pass_clearance_cancellable(daemon, site, url, proxy_override, timeout, stop, None).await
}

/// Cancellation-aware variant of [`pass_clearance`].
pub async fn pass_clearance_cancellable(
    daemon: &BrowserDaemon,
    site: &str,
    url: &str,
    proxy_override: Option<SocketAddr>,
    timeout: Duration,
    stop: &AtomicBool,
    cancel: Option<&CancelSignal>,
) -> Result<Option<(Vec<String>, Option<String>)>, String> {
    let is_stopped =
        || stop.load(Ordering::Relaxed) || cancel.is_some_and(CancelSignal::is_cancelled);
    if is_stopped() {
        return Ok(None);
    }
    let mut pass = match daemon
        .open_pass_cancellable(site, proxy_override, cancel)
        .await
    {
        Ok(p) => p,
        Err(OpenError::Cancelled) => return Ok(None),
        Err(OpenError::Failed(e)) => return Err(e),
    };
    pass.session()
        .set_event_interest(EventInterest::NavigationAndDownloads);

    match pass.navigate(url, cancel).await {
        Ok(true) => {}
        Ok(false) => {
            pass.dispose().await;
            return Ok(None);
        }
        Err(e) => {
            pass.dispose().await;
            return Err(e);
        }
    }

    let deadline = Instant::now() + timeout;
    let clearing = wait_cleared(pass.session_mut(), url, &is_stopped);
    let cleared = match bounded(cancel, deadline, clearing).await {
        Bounded::Done(Ok(Some(()))) => true,
        Bounded::TimedOut => false,
        Bounded::Done(Ok(None)) | Bounded::Cancelled => {
            pass.dispose().await;
            return Ok(None);
        }
        Bounded::Done(Err(e)) => {
            pass.dispose().await;
            return Err(e);
        }
    };

    let agent = if cleared {
        crate::probe::user_agent(pass.session()).await
    } else {
        None
    };

    let saved = pass.finish().await?;
    if !cleared {
        return Ok(None);
    }
    let lines: Vec<String> = saved
        .iter()
        .filter(|c| {
            c.name.starts_with("cf_") || c.name.starts_with("__cf") || c.name == "aws-waf-token"
        })
        .map(StoredCookie::to_set_cookie_line)
        .collect();
    if lines.is_empty() {
        return Ok(None);
    }
    Ok(Some((lines, agent)))
}

/// Waits until the browser holds the clearance cookie past the check; `None`
/// when stopped. Runs until it is dropped at the pass's deadline.
async fn wait_cleared(
    session: &mut CdpSession,
    url: &str,
    is_stopped: &(dyn Fn() -> bool + Sync),
) -> Result<Option<()>, String> {
    use crate::probe::{CheckOutcome, has_clearance_cookie, wait_check_clear};
    while !is_stopped() {
        match wait_check_clear(session, url, Duration::from_millis(500)).await {
            CheckOutcome::Cleared { .. } => {
                if has_clearance_cookie(session).await.unwrap_or(false) {
                    return Ok(Some(()));
                }
            }
            CheckOutcome::Disconnected => {
                return Err("browser daemon disconnected during clearance pass".into());
            }
            CheckOutcome::TimedOut => {}
        }
    }
    Ok(None)
}

/// An isolated pass session owned by a [`BrowserDaemon`].
pub struct PassContext {
    capture_order: crate::cookies::CaptureOrder,
    client: CdpClient,
    session: CdpSession,
    cookies: CookieJar,
    site: String,
    engine: EngineKind,
    browser_context_id: String,
    target_id: String,
    disposed: bool,
    _permit: OwnedSemaphorePermit,
}

impl PassContext {
    pub fn site(&self) -> &str {
        &self.site
    }

    pub fn engine(&self) -> EngineKind {
        self.engine
    }

    pub fn client(&self) -> &CdpClient {
        &self.client
    }

    pub fn browser_context_id(&self) -> &str {
        &self.browser_context_id
    }

    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    pub fn session(&self) -> &CdpSession {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut CdpSession {
        &mut self.session
    }

    /// Asks for `url`; false when cancelled first. Errs when the browser has
    /// no page to show for it.
    pub(crate) async fn navigate(
        &self,
        url: &str,
        cancel: Option<&CancelSignal>,
    ) -> Result<bool, String> {
        let asked = self.session.call("Page.navigate", json!({ "url": url }));
        let Ok(reply) = race_cancel(cancel, asked).await else {
            return Ok(false);
        };
        match crate::probe::navigation_error(&reply?) {
            Some(e) => Err(format!("Page.navigate: {e}")),
            None => Ok(true),
        }
    }

    /// Configures the browser to deny saving downloads to disk and emit
    /// `Browser.downloadWillBegin` events for this pass's isolated context.
    pub async fn enable_download_events(&self) -> Result<(), String> {
        if self
            .client
            .call(
                "Browser.setDownloadBehavior",
                json!({
                    "behavior": "deny",
                    "eventsEnabled": true,
                    "browserContextId": self.browser_context_id,
                }),
            )
            .await
            .is_ok()
        {
            return Ok(());
        }
        self.client
            .call(
                "Browser.setDownloadBehavior",
                json!({ "behavior": "deny", "eventsEnabled": true }),
            )
            .await
            .map(|_| ())
    }

    /// Saves cookies captured during the pass back to [`CookieJar`], closes
    /// the target, disposes the isolated browser context, and releases the
    /// concurrency permit.
    pub async fn finish(mut self) -> Result<Vec<StoredCookie>, String> {
        self.session.set_deadline(None);
        let saved = match self
            .cookies
            .capture_ordered(
                &self.client,
                &self.session,
                Some(&self.browser_context_id),
                &self.site,
                &self.capture_order,
            )
            .await
        {
            Ok(cookies) => cookies,
            Err(e) => {
                tracing::debug!(site = %self.site, error = %e, "could not capture context cookies");
                Vec::new()
            }
        };
        self.dispose_now().await;
        Ok(saved)
    }

    /// Disposes the target and isolated browser context promptly without
    /// capturing cookies (used when a pass is cancelled or abandoned mid-flight).
    pub async fn dispose(mut self) {
        self.dispose_now().await;
    }

    async fn dispose_now(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        self.client.unregister_target(&self.target_id);
        let _ = self
            .client
            .call_in(
                None,
                "Target.closeTarget",
                json!({ "targetId": self.target_id }),
                TEARDOWN_CALL_TIMEOUT,
            )
            .await;
        let _ = self
            .client
            .call_in(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": self.browser_context_id }),
                TEARDOWN_CALL_TIMEOUT,
            )
            .await;
    }
}

impl Drop for PassContext {
    fn drop(&mut self) {
        if !self.disposed && self.client.is_connected() {
            self.client.unregister_target(&self.target_id);
            let client = self.client.clone();
            let target_id = self.target_id.clone();
            let bcid = self.browser_context_id.clone();
            client.notify_in(None, "Target.closeTarget", json!({ "targetId": target_id }));
            client.notify_in(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": bcid }),
            );
        }
    }
}

async fn spawn_daemon(cfg: &DaemonConfig) -> Result<RunningDaemon, String> {
    match cfg.kind {
        EngineKind::Obscura => spawn_obscura(cfg).await,
        EngineKind::Chromium => spawn_chromium(cfg).await,
    }
}

async fn spawn_obscura(cfg: &DaemonConfig) -> Result<RunningDaemon, String> {
    std::fs::create_dir_all(&cfg.cookies_dir)
        .map_err(|e| format!("create cookies dir {}: {e}", cfg.cookies_dir.display()))?;
    let ready_file = cfg.cookies_dir.join(format!(
        ".obscura-ready-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&ready_file);
    let mut ready_guard = Some(ready_file.clone());
    struct ReadyCleanup(Option<PathBuf>);
    impl Drop for ReadyCleanup {
        fn drop(&mut self) {
            if let Some(ref p) = self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let mut ready_cleanup = ReadyCleanup(ready_guard.take());

    let mut cmd = Command::new(&cfg.exe);
    cmd.args([
        "serve",
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--ready-file",
    ])
    .arg(&ready_file);
    if cfg.allow_private_network {
        cmd.arg("--allow-private-network");
    }
    if let Some(proxy) = cfg.proxy {
        cmd.args(["--proxy", &format!("socks5://{proxy}")]);
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("launch obscura {}: {e}", cfg.exe.display()))?;
    let pid = child.id().unwrap_or(0);
    #[cfg(windows)]
    let job = child.raw_handle().and_then(WinJob::holding);

    let deadline = Instant::now() + Duration::from_secs(10);
    let (host, port) = loop {
        if let Ok(Some(status)) = child.try_wait() {
            let _ = std::fs::remove_file(&ready_file);
            return Err(format!("obscura exited during startup ({status})"));
        }
        if let Ok(text) = std::fs::read_to_string(&ready_file)
            && let Ok(v) = serde_json::from_str::<Value>(text.trim())
            && let (Some(h), Some(p)) = (
                v.get("host").and_then(Value::as_str),
                v.get("port").and_then(Value::as_u64),
            )
        {
            break (h.to_string(), p as u16);
        }
        if Instant::now() >= deadline {
            let _ = child.kill().await;
            let _ = std::fs::remove_file(&ready_file);
            return Err("obscura did not become ready within 10s".into());
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    };

    let (ws_url, browser_name) = fetch_version_info(&host, port, Duration::from_secs(5)).await?;
    let client = CdpClient::connect(&ws_url).await?;
    Ok(RunningDaemon {
        child: DaemonChild::Regular(Box::new(child)),
        client,
        ready_file: ready_cleanup.0.take(),
        kind: EngineKind::Obscura,
        pid,
        browser_name,
        #[cfg(windows)]
        _job: job,
    })
}

async fn spawn_chromium(cfg: &DaemonConfig) -> Result<RunningDaemon, String> {
    let profile = cfg
        .shared_profile_dir
        .clone()
        .unwrap_or_else(|| cfg.cookies_dir.join("chromium-shared"));
    std::fs::create_dir_all(&profile)
        .map_err(|e| format!("create shared profile {}: {e}", profile.display()))?;
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map_err(|e| format!("reserve DevTools port: {e}"))?
        .port();

    let mut args = vec![
        format!("--remote-debugging-port={port}"),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-search-engine-choice-screen".into(),
        "--disable-blink-features=AutomationControlled".into(),
        "--disable-features=CalculateNativeWinOcclusion,Prerender2,NoStatePrefetch,OptimizationHints,MediaRouter,DialMediaRouteProvider,AutofillServerCommunication".into(),
        "--disable-backgrounding-occluded-windows".into(),
        "--window-size=1100,800".into(),
        "--hide-crash-restore-bubble".into(),
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into(),
    ];
    if cfg.headless {
        args.push("--headless=new".into());
    } else {
        args.push("--window-position=-20000,-20000".into());
    }
    if let Some(proxy) = cfg.proxy {
        args.push(format!("--proxy-server=socks5://{proxy}"));
    }
    args.push("about:blank".into());

    let mut cmd = Command::new(&cfg.exe);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut spawn = || {
        cmd.spawn()
            .map_err(|e| format!("launch chromium {}: {e}", cfg.exe.display()))
    };
    #[cfg(windows)]
    let (mut child, pid, job) = {
        let private = if cfg.headless {
            None
        } else {
            match desktop::Browser::spawn(&cfg.exe, &args) {
                Ok(pair) => Some(pair),
                Err(error) => {
                    tracing::warn!(%error, "private desktop unavailable, using off-screen windows");
                    None
                }
            }
        };
        if let Some((child, job)) = private {
            let pid = child.pid;
            (DaemonChild::Desktop(child), pid, Some(job))
        } else {
            let child = spawn()?;
            let job = child.raw_handle().and_then(WinJob::holding);
            let pid = child.id().unwrap_or(0);
            (DaemonChild::Regular(Box::new(child)), pid, job)
        }
    };
    #[cfg(not(windows))]
    let (mut child, pid) = {
        let child = spawn()?;
        let pid = child.id().unwrap_or(0);
        (DaemonChild::Regular(Box::new(child)), pid)
    };

    let started = Instant::now();
    let deadline = started + Duration::from_secs(20);
    let mut exited_at: Option<(std::process::ExitStatus, Instant)> = None;
    let (ws_url, browser_name) = loop {
        if exited_at.is_none()
            && let Ok(Some(status)) = child.try_wait()
        {
            exited_at = Some((status, Instant::now()));
        }
        if let Ok(info) = fetch_version_info("127.0.0.1", port, Duration::from_millis(200)).await {
            break info;
        }
        if let Some((status, at)) = exited_at
            && at.elapsed() >= Duration::from_secs(5)
        {
            return Err(format!(
                "the browser exited at start ({status}), and nothing opened DevTools on its port"
            ));
        }
        if Instant::now() >= deadline {
            let _ = child.kill().await;
            return Err("the browser did not open DevTools in time".into());
        }
        let pause = if started.elapsed() < Duration::from_secs(1) {
            25
        } else {
            100
        };
        tokio::time::sleep(Duration::from_millis(pause)).await;
    };

    let client = CdpClient::connect(&ws_url).await?;
    Ok(RunningDaemon {
        child,
        client,
        ready_file: None,
        kind: EngineKind::Chromium,
        pid,
        browser_name,
        #[cfg(windows)]
        _job: job,
    })
}

/// Lightweight loopback HTTP/1.1 `GET /json/version` without pulling in an
/// extra HTTP client dependency. Returns `(webSocketDebuggerUrl, Browser)`.
///
/// Chromium's DevTools HTTP server ignores `Connection: close` and keeps the
/// socket open after sending `Content-Length` bytes, so reading until EOF
/// would block until timeout. Read headers first, respect `Content-Length`
/// when present, and fall back to EOF otherwise.
async fn fetch_version_info(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(String, Option<String>), String> {
    tokio::time::timeout(timeout, async {
        let mut stream = TcpStream::connect((host, port))
            .await
            .map_err(|e| format!("connect {host}:{port}: {e}"))?;
        let req = format!(
            "GET /json/version HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("write /json/version: {e}"))?;
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        let mut header_end: Option<usize> = None;
        let mut content_len: Option<usize> = None;
        loop {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("read /json/version: {e}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&buf[..pos]);
                for line in headers.lines().skip(1) {
                    if let Some((name, val)) = line.split_once(':')
                        && name.trim().eq_ignore_ascii_case("content-length")
                        && let Ok(len) = val.trim().parse::<usize>()
                    {
                        content_len = Some(len);
                    }
                }
            }
            if let (Some(end), Some(len)) = (header_end, content_len)
                && buf.len() >= end + len
            {
                break;
            }
            if buf.len() > 64 * 1024 {
                return Err("oversized HTTP response from /json/version".to_string());
            }
        }
        let end =
            header_end.ok_or_else(|| "malformed HTTP response from /json/version".to_string())?;
        let body_bytes = match content_len {
            Some(len) => &buf[end..(end + len).min(buf.len())],
            None => &buf[end..],
        };
        let body = String::from_utf8_lossy(body_bytes);
        let v: Value = serde_json::from_str(body.trim())
            .map_err(|e| format!("parse /json/version JSON: {e}"))?;
        let ws = v
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "/json/version missing webSocketDebuggerUrl".to_string())?;
        let browser = v.get("Browser").and_then(Value::as_str).map(str::to_string);
        Ok((ws, browser))
    })
    .await
    .map_err(|_| format!("timeout reading http://{host}:{port}/json/version"))?
}

/// A Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so the shared
/// browser daemon terminates automatically if Haul exits unexpectedly.
#[cfg(windows)]
struct WinJob(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: A Windows Job Object handle is an opaque kernel handle that may be
// moved between threads and closed from any thread via `CloseHandle`.
#[cfg(windows)]
unsafe impl Send for WinJob {}

#[cfg(windows)]
impl WinJob {
    fn holding(raw: std::os::windows::io::RawHandle) -> Option<Self> {
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: no attributes and no name, as CreateJobObjectW permits.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        let job = WinJob(handle);
        // SAFETY: plain C struct; all zeroes is valid initial state.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` outlives the call and matches the information class.
        let set = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        // SAFETY: `job.0` and `raw` are valid open handles for the duration of the call.
        let assigned = set != 0 && unsafe { AssignProcessToJobObject(job.0, raw.cast()) } != 0;
        assigned.then_some(job)
    }
}

#[cfg(windows)]
impl Drop for WinJob {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned exclusively by this `WinJob` and closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn pool_respects_profile_and_cookie_roots() {
        let pool = super::DaemonPool::new();
        let get = |root: &str, profile: &str| {
            let mut config = super::DaemonConfig::obscura("browser", root);
            config.shared_profile_dir = Some(profile.into());
            pool.get_or_create(config)
        };
        let one = get("one", "profile").await;
        assert!(std::sync::Arc::ptr_eq(&one, &get("one", "profile").await));
        assert!(!std::sync::Arc::ptr_eq(&one, &get("two", "profile").await));
        assert!(!std::sync::Arc::ptr_eq(&one, &get("one", "other").await));
    }

    #[tokio::test]
    async fn fetch_version_info_handles_keep_alive_content_length() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = r#"{"Browser":"Chrome/159.0.0.0","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/browser/abc123"}"#;
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length:{}\r\nContent-Type:application/json\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            // Intentionally keep socket open (Chromium DevTools ignores Connection: close).
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let (ws, browser) = fetch_version_info("127.0.0.1", port, Duration::from_millis(500))
            .await
            .expect("must not time out on keep-alive response");
        assert_eq!(ws, "ws://127.0.0.1:9222/devtools/browser/abc123");
        assert_eq!(browser.as_deref(), Some("Chrome/159.0.0.0"));
        server.abort();
    }
}
