//! Async, multiplexed CDP WebSocket client.
//!
//! One WebSocket connects to a browser daemon; requests are correlated by
//! monotonic `id` via per-call oneshots, and CDP events are routed by explicit
//! session, frame, target, browser-context, and download-guid ownership into
//! bounded per-session channels.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

/// Default timeout for a single CDP command.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// How many events wait for a session at most, so a noisy page cannot grow
/// memory without bound or stall the shared WebSocket reader task. A page's
/// requests take the first 512 places; the rest are kept for what it did
/// (navigations, loads, dialogs), and the last of them for its downloads.
/// The channel takes memory for the events in it, not for its places.
const LIFECYCLE_RESERVE: usize = 1024;
const DOWNLOAD_RESERVE: usize = 1024;
const SESSION_EVENT_CAPACITY: usize = 512 + LIFECYCLE_RESERVE + DOWNLOAD_RESERVE;

/// Events a session had no room for.
#[derive(Debug, Default)]
struct Dropped {
    /// Every one of them.
    all: AtomicU64,
    /// Those that tell what the page did, not what it asked its servers.
    page: AtomicU64,
}

impl Dropped {
    fn count(&self, reserved: usize) {
        self.all.fetch_add(1, Ordering::Relaxed);
        if reserved < LIFECYCLE_RESERVE + DOWNLOAD_RESERVE {
            self.page.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The places `method` must leave free for events that matter more. One
/// queue for all, so a download is read after the navigation before it.
fn reserved_slots(method: &str, params: &Value) -> usize {
    match method {
        "Browser.downloadWillBegin" => 0,
        "Browser.downloadProgress"
            if matches!(params["state"].as_str(), Some("completed" | "canceled")) =>
        {
            0
        }
        "Page.frameNavigated" if params.pointer("/frame/parentId").is_none() => DOWNLOAD_RESERVE,
        "Page.loadEventFired" | "Page.domContentEventFired" | "Page.javascriptDialogOpening" => {
            DOWNLOAD_RESERVE
        }
        _ => LIFECYCLE_RESERVE + DOWNLOAD_RESERVE,
    }
}

/// Coalescing window for fallback `Target.getTargets` polling when target
/// lifecycle discovery (`Target.setDiscoverTargets`) is unavailable.
const FALLBACK_TARGET_SYNC_WINDOW: Duration = Duration::from_millis(150);

/// An event emitted by the browser over CDP.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

/// Snapshot of a browser target tracked in the daemon-wide target registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetInfo {
    pub target_id: String,
    pub target_type: String,
    pub url: String,
    pub browser_context_id: Option<String>,
}

impl TargetInfo {
    pub(crate) fn from_cdp(v: &Value) -> Option<Self> {
        let target_id = v.get("targetId").and_then(Value::as_str)?.to_string();
        if target_id.is_empty() {
            return None;
        }
        let target_type = v
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let url = v
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let browser_context_id = v
            .get("browserContextId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(Self {
            target_id,
            target_type,
            url,
            browser_context_id,
        })
    }
}

/// Parsed `Browser.downloadWillBegin` event payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadWillBegin {
    pub url: String,
    pub suggested_filename: Option<String>,
    pub frame_id: Option<String>,
    pub guid: Option<String>,
}

/// Extracts an HTTP(S) download descriptor from `Browser.downloadWillBegin` params.
pub fn parse_download_will_begin(params: &Value) -> Option<DownloadWillBegin> {
    let url = params.get("url").and_then(Value::as_str)?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let suggested_filename = params
        .get("suggestedFilename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let frame_id = params
        .get("frameId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let guid = params
        .get("guid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(DownloadWillBegin {
        url: url.to_string(),
        suggested_filename,
        frame_id,
        guid,
    })
}

/// Controls which CDP event families are queued into a [`CdpSession`]'s
/// bounded channel by the reader task, dropping unsubscribed telemetry early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventInterest {
    /// Forward every event routed to this session (default).
    All,
    /// Forward only navigation, load, dialog, and download lifecycle events.
    NavigationAndDownloads,
    /// Forward navigation, load, dialog, download, and core network response events.
    NavigationNetworkAndDownloads,
}

impl EventInterest {
    fn accepts(self, method: &str) -> bool {
        match self {
            Self::All => true,
            Self::NavigationAndDownloads => matches!(
                method,
                "Page.frameNavigated"
                    | "Page.loadEventFired"
                    | "Page.domContentEventFired"
                    | "Page.javascriptDialogOpening"
                    | "Page.windowOpen"
                    | "Page.frameAttached"
                    | "Page.frameDetached"
                    | "Browser.downloadWillBegin"
                    | "Browser.downloadProgress"
            ),
            Self::NavigationNetworkAndDownloads => matches!(
                method,
                "Page.frameNavigated"
                    | "Page.loadEventFired"
                    | "Page.domContentEventFired"
                    | "Page.javascriptDialogOpening"
                    | "Page.windowOpen"
                    | "Page.frameAttached"
                    | "Page.frameDetached"
                    | "Browser.downloadWillBegin"
                    | "Browser.downloadProgress"
                    | "Network.requestWillBeSent"
                    | "Network.responseReceived"
                    | "Network.loadingFinished"
                    | "Network.loadingFailed"
            ),
        }
    }
}

/// Action returned by a reader-task `Fetch.requestPaused` handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchAction {
    /// Resume the paused request unchanged (`Fetch.continueRequest`).
    Continue,
    /// Abort the paused request with `errorReason` (`Fetch.failRequest`).
    Fail(&'static str),
    /// Fulfill the paused request locally (`Fetch.fulfillRequest`), e.g.
    /// HTTP 204 to cancel a navigation without replacing the current page, or
    /// a 200 with a stand-in `body` (base64) for a refused ad.
    Fulfill {
        status: u16,
        content_type: Option<&'static str>,
        cors: bool,
        body: &'static str,
    },
}

struct SessionEntry {
    dropped: Arc<Dropped>,
    tx: mpsc::Sender<CdpEvent>,
    interest: EventInterest,
}

struct PendingCall<'a>(&'a Mutex<PendingMap>, u64);
impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}
/// A command waiting for its reply.
struct Waiter {
    reply: oneshot::Sender<Result<Value, String>>,
    /// The reply is the target inventory, which the reader applies itself:
    /// lifecycle events that follow it on the wire must not be undone by a
    /// caller that wakes up later.
    inventory: bool,
}
type PendingMap = HashMap<u64, Waiter>;
type SessionMap = HashMap<String, SessionEntry>;
type FetchHandler = Arc<dyn Fn(&Value) -> FetchAction + Send + Sync>;
type GuardMap = HashMap<String, FetchHandler>;

struct Inner {
    next_id: AtomicU64,
    connected: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    tx: mpsc::UnboundedSender<String>,
    pending: Mutex<PendingMap>,
    sessions: Mutex<SessionMap>,
    guards: Mutex<GuardMap>,
    auto_dialogs: Mutex<HashSet<String>>,
    /// Maps target/frame IDs to owning `sessionId` so browser-level events
    /// carrying `frameId` (such as `Browser.downloadWillBegin`) route directly
    /// to the owning pass session without cross-talk between concurrent tabs.
    frame_sessions: Mutex<HashMap<String, String>>,
    /// Maps `targetId` to `browserContextId` so popup/child targets inside an
    /// isolated context resolve cleanly to their owning pass.
    target_contexts: Mutex<HashMap<String, String>>,
    /// Maps `browserContextId` to the primary owning `sessionId`.
    context_sessions: Mutex<HashMap<String, String>>,
    /// Maps download `guid` (from `Browser.downloadWillBegin`) to `sessionId`
    /// so subsequent `Browser.downloadProgress` events stay scoped to the
    /// owning session.
    download_sessions: Mutex<HashMap<String, String>>,
    /// Daemon-wide target inventory maintained from `Target.*` lifecycle events
    /// and periodic single-flight `Target.getTargets` reconciliation.
    targets: Mutex<HashMap<String, TargetInfo>>,
    target_discovery: AtomicBool,
    last_target_sync: Mutex<Option<Instant>>,
    target_sync_lock: tokio::sync::Mutex<()>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.connected.store(false, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
    }
}

/// Counts of what a connection keeps ([`CdpClient::resources`]): all but the
/// browser's own targets go back to zero once every pass is over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resources {
    pub pending: usize,
    pub sessions: usize,
    pub fetch_handlers: usize,
    pub auto_dialogs: usize,
    pub frames: usize,
    pub contexts: usize,
    pub downloads: usize,
    pub targets: usize,
    pub target_contexts: usize,
}

/// Shared handle to a single multiplexed CDP WebSocket connection.
#[derive(Clone)]
pub struct CdpClient {
    inner: Arc<Inner>,
}

impl CdpClient {
    /// Connects to a CDP WebSocket endpoint (e.g. `ws://127.0.0.1:9222/devtools/browser/...`).
    pub async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| format!("CDP connect {ws_url}: {e}"))?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let connected = Arc::new(AtomicBool::new(true));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let inner = Arc::new(Inner {
            next_id: AtomicU64::new(1),
            connected: Arc::clone(&connected),
            shutdown_tx: shutdown_tx.clone(),
            tx,
            pending: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            guards: Mutex::new(HashMap::new()),
            auto_dialogs: Mutex::new(HashSet::new()),
            frame_sessions: Mutex::new(HashMap::new()),
            target_contexts: Mutex::new(HashMap::new()),
            context_sessions: Mutex::new(HashMap::new()),
            download_sessions: Mutex::new(HashMap::new()),
            targets: Mutex::new(HashMap::new()),
            target_discovery: AtomicBool::new(false),
            last_target_sync: Mutex::new(None),
            target_sync_lock: tokio::sync::Mutex::new(()),
        });

        // Writer task: drains outgoing JSON-RPC commands onto the WebSocket.
        // Deliberately holds NO strong `Arc<Inner>` so dropping external
        // handles or closing the reader immediately shuts down the task
        // without reference cycles.
        let writer_connected = Arc::clone(&connected);
        let writer_shutdown_tx = shutdown_tx.clone();
        let mut writer_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = writer_shutdown_rx.changed() => {
                        if changed.is_err() || *writer_shutdown_rx.borrow() {
                            break;
                        }
                    }
                    msg = rx.recv() => {
                        let Some(text) = msg else {
                            break;
                        };
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            writer_connected.store(false, Ordering::Release);
            let _ = writer_shutdown_tx.send(true);
            let _ = sink.close().await;
        });

        // Reader task: correlates responses by `id` and dispatches events by
        // explicit session/frame/context/download ownership. Holds only a
        // `Weak<Inner>` so dropping all external `CdpClient` handles tears down
        // the WebSocket cleanly.
        let weak_inner: Weak<Inner> = Arc::downgrade(&inner);
        let reader_connected = Arc::clone(&connected);
        let reader_shutdown_tx = shutdown_tx;
        let mut reader_shutdown_rx = shutdown_rx;
        tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    changed = reader_shutdown_rx.changed() => {
                        if changed.is_err() || *reader_shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    next = stream.next() => match next {
                        Some(m) => m,
                        None => break,
                    }
                };
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Binary(b)) => match String::from_utf8(b.to_vec()) {
                        Ok(s) => s,
                        Err(_) => continue,
                    },
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                    Ok(Message::Close(_)) | Err(_) => break,
                };
                let Some(reader_inner) = weak_inner.upgrade() else {
                    break;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                handle_incoming_message(&reader_inner, value);
            }

            reader_connected.store(false, Ordering::Release);
            let _ = reader_shutdown_tx.send(true);
            if let Some(reader_inner) = weak_inner.upgrade() {
                clear_inner_state(&reader_inner);
            }
        });

        Ok(Self { inner })
    }

    /// Whether the underlying WebSocket connection is still open.
    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::Acquire)
    }

    /// Explicitly shuts down the WebSocket reader and writer tasks.
    pub fn close(&self) {
        self.inner.connected.store(false, Ordering::Release);
        let _ = self.inner.shutdown_tx.send(true);
    }

    /// What this connection holds at the moment, for tests of cleanup.
    pub fn resources(&self) -> Resources {
        fn len<T>(m: &Mutex<T>, len: impl Fn(&T) -> usize) -> usize {
            len(&m.lock().unwrap_or_else(|e| e.into_inner()))
        }
        let i = &self.inner;
        Resources {
            pending: len(&i.pending, HashMap::len),
            sessions: len(&i.sessions, HashMap::len),
            fetch_handlers: len(&i.guards, HashMap::len),
            auto_dialogs: len(&i.auto_dialogs, HashSet::len),
            frames: len(&i.frame_sessions, HashMap::len),
            contexts: len(&i.context_sessions, HashMap::len),
            downloads: len(&i.download_sessions, HashMap::len),
            targets: len(&i.targets, HashMap::len),
            target_contexts: len(&i.target_contexts, HashMap::len),
        }
    }

    /// Enables daemon-wide target lifecycle notifications
    /// (`Target.setDiscoverTargets`) and seeds the shared target registry once.
    pub async fn enable_target_discovery(&self) -> Result<(), String> {
        self.call("Target.setDiscoverTargets", json!({ "discover": true }))
            .await?;
        self.inner.target_discovery.store(true, Ordering::Release);
        let _ = self.sync_targets().await;
        Ok(())
    }

    /// Records a newly created target in the shared registry before the
    /// asynchronous `Target.targetCreated` event arrives.
    pub fn register_target(&self, info: TargetInfo) {
        if let Some(ref bcid) = info.browser_context_id {
            self.inner
                .target_contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(info.target_id.clone(), bcid.clone());
        }
        self.inner
            .targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(info.target_id.clone(), info);
    }

    /// Removes a closed target from the shared registry.
    pub fn unregister_target(&self, target_id: &str) {
        self.inner
            .targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(target_id);
        self.inner
            .target_contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(target_id);
    }

    /// Refreshes the daemon-wide target inventory with a single `Target.getTargets`
    /// call (coalesced across concurrent callers).
    pub async fn sync_targets(&self) -> Result<(), String> {
        let _guard = self.inner.target_sync_lock.lock().await;
        self.sync_targets_locked().await
    }

    async fn sync_targets_locked(&self) -> Result<(), String> {
        self.request(
            None,
            "Target.getTargets",
            json!({}),
            DEFAULT_CALL_TIMEOUT,
            true,
        )
        .await
        .map(|_| ())
    }

    /// Returns page target IDs belonging to `browser_context_id` and the
    /// current URL of `target_id` from the in-memory target registry.
    pub fn context_pages_cached(
        &self,
        browser_context_id: &str,
        target_id: &str,
    ) -> (Vec<String>, Option<String>) {
        let targets = self.inner.targets.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids = Vec::new();
        let mut current_url = None;
        for info in targets.values() {
            if info.target_type != "page" {
                continue;
            }
            let ctx_matches = match info.browser_context_id.as_deref() {
                Some(ctx) => ctx == browser_context_id,
                None => info.target_id == target_id,
            };
            if !ctx_matches {
                continue;
            }
            if info.target_id == target_id && !info.url.is_empty() {
                current_url = Some(info.url.clone());
            }
            ids.push(info.target_id.clone());
        }
        (ids, current_url)
    }

    /// Returns page target IDs for `browser_context_id` and the current URL of
    /// `target_id`, using the event-driven target registry when fresh and
    /// coalescing reconciliation `Target.getTargets` calls across all passes.
    pub async fn context_pages_fresh(
        &self,
        browser_context_id: &str,
        target_id: &str,
        reconcile_every: Duration,
    ) -> Result<(Vec<String>, Option<String>), String> {
        if !self.is_connected() {
            return Err("CDP connection closed".into());
        }
        let fresh_window = if self.inner.target_discovery.load(Ordering::Acquire) {
            reconcile_every
        } else {
            FALLBACK_TARGET_SYNC_WINDOW.min(reconcile_every)
        };
        if self.is_target_sync_fresh(fresh_window) {
            return Ok(self.context_pages_cached(browser_context_id, target_id));
        }
        let _guard = self.inner.target_sync_lock.lock().await;
        if !self.is_target_sync_fresh(fresh_window) {
            self.sync_targets_locked().await?;
        }
        Ok(self.context_pages_cached(browser_context_id, target_id))
    }

    fn is_target_sync_fresh(&self, max_age: Duration) -> bool {
        self.inner
            .last_target_sync
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < max_age)
    }

    /// Sends a browser-level CDP command with the default timeout.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.call_in(None, method, params, DEFAULT_CALL_TIMEOUT)
            .await
    }

    /// Sends a CDP command on `session_id` (or browser-level when `None`).
    pub async fn call_in(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.request(session_id, method, params, timeout, false)
            .await
    }

    async fn request(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
        inventory: bool,
    ) -> Result<Value, String> {
        if !self.is_connected() {
            return Err("CDP connection closed".into());
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = Value::String(sid.to_string());
        }
        let (tx, rx) = oneshot::channel();
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                Waiter {
                    reply: tx,
                    inventory,
                },
            );

        let _pending = PendingCall(&self.inner.pending, id);
        if self.inner.tx.send(msg.to_string()).is_err() {
            return Err("CDP writer closed".into());
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("CDP connection closed".into()),
            Err(_) => Err(format!(
                "CDP timeout after {:.1}s on {method}",
                timeout.as_secs_f32()
            )),
        }
    }

    /// Attaches to `target_id` in flattened session mode and returns a
    /// [`CdpSession`] with its own dedicated bounded event stream.
    pub async fn attach_target(&self, target_id: &str) -> Result<CdpSession, String> {
        self.attach_target_in_context(target_id, None).await
    }

    /// Attaches to `target_id` in flattened session mode and associates the
    /// resulting session with `browser_context_id` so browser-level events
    /// (such as downloads from popups or child frames in that context) route
    /// accurately to this session.
    pub async fn attach_target_in_context(
        &self,
        target_id: &str,
        browser_context_id: Option<&str>,
    ) -> Result<CdpSession, String> {
        let attached = self
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| "Target.attachToTarget returned no sessionId".to_string())?
            .to_string();
        let (tx, rx) = mpsc::channel(SESSION_EVENT_CAPACITY);
        let dropped = Arc::new(Dropped::default());
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                session_id.clone(),
                SessionEntry {
                    dropped: dropped.clone(),
                    tx,
                    interest: EventInterest::All,
                },
            );
        self.inner
            .frame_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target_id.to_string(), session_id.clone());
        if let Some(bcid) = browser_context_id.filter(|s| !s.is_empty()) {
            self.inner
                .context_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(bcid.to_string(), session_id.clone());
            self.inner
                .target_contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(target_id.to_string(), bcid.to_string());
        }
        Ok(CdpSession {
            client: self.clone(),
            session_id,
            target_id: target_id.to_string(),
            browser_context_id: browser_context_id.map(str::to_string),
            isolated_world: None,
            events: rx,
            dropped,
            deadline: None,
        })
    }

    /// Sends a fire-and-forget CDP reply (e.g. `Fetch.continueRequest` /
    /// `Fetch.failRequest`) without awaiting its acknowledgement.
    pub fn notify_in(&self, session_id: Option<&str>, method: &str, params: Value) {
        if !self.is_connected() {
            return;
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = Value::String(sid.to_string());
        }
        let _ = self.inner.tx.send(msg.to_string());
    }
}

/// Replaces the target registry with a `Target.getTargets` reply. Runs on the
/// reader, so the registry changes in the order the browser told of it.
fn apply_inventory(inner: &Inner, reply: &Value) -> Result<(), String> {
    let infos = reply["targetInfos"]
        .as_array()
        .ok_or_else(|| "Target.getTargets returned no targetInfos".to_string())?;
    let targets: HashMap<String, TargetInfo> = infos
        .iter()
        .filter_map(TargetInfo::from_cdp)
        .map(|info| (info.target_id.clone(), info))
        .collect();
    let attached: HashSet<String> = inner
        .frame_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    {
        let mut contexts = inner
            .target_contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Without lifecycle events nothing else retires a closed target. An
        // attached one stays: not every engine names its context here.
        contexts.retain(|id, _| targets.contains_key(id) || attached.contains(id));
        contexts.extend(
            targets.values().filter_map(|info| {
                Some((info.target_id.clone(), info.browser_context_id.clone()?))
            }),
        );
    }
    *inner.targets.lock().unwrap_or_else(|e| e.into_inner()) = targets;
    *inner
        .last_target_sync
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    Ok(())
}

fn handle_incoming_message(inner: &Inner, value: Value) {
    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        let reply = if let Some(err) = value.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown CDP error");
            Err(format!("CDP {code}: {msg}"))
        } else {
            Ok(value.get("result").cloned().unwrap_or(Value::Null))
        };
        let waiter = inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(waiter) = waiter {
            let reply = if waiter.inventory {
                reply.and_then(|inventory| {
                    apply_inventory(inner, &inventory)?;
                    Ok(inventory)
                })
            } else {
                reply
            };
            let _ = waiter.reply.send(reply);
        }
        return;
    }

    let Some(method) = value.get("method").and_then(Value::as_str) else {
        return;
    };
    let session_id = value
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let params = value.get("params").cloned().unwrap_or(Value::Null);

    // Maintain the daemon-wide target registry from Target lifecycle events.
    match method {
        "Target.targetCreated" | "Target.targetInfoChanged" => {
            if let Some(info) = params.get("targetInfo").and_then(TargetInfo::from_cdp) {
                if let Some(ref bcid) = info.browser_context_id {
                    inner
                        .target_contexts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(info.target_id.clone(), bcid.clone());
                }
                inner
                    .targets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(info.target_id.clone(), info);
            }
        }
        "Target.targetDestroyed" => {
            if let Some(tid) = params.get("targetId").and_then(Value::as_str) {
                inner
                    .targets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(tid);
                inner
                    .target_contexts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(tid);
            }
        }
        _ => {}
    }

    // Track frame -> session ownership for browser-level events carrying
    // `frameId` (such as `Browser.downloadWillBegin`), and keep cached target
    // URLs fresh on main-frame navigation.
    if matches!(
        method,
        "Page.frameAttached"
            | "Page.frameStartedLoading"
            | "Page.frameNavigated"
            | "Page.frameDetached"
    ) && let Some(ref sid) = session_id
    {
        let sessions = inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if !sessions.contains_key(sid) {
            return;
        }
        match method {
            "Page.frameDetached" => {
                if let Some(fid) = params["frameId"].as_str() {
                    let mut frames = inner
                        .frame_sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if frames.get(fid) == Some(sid) {
                        frames.remove(fid);
                    }
                }
            }
            "Page.frameAttached" | "Page.frameStartedLoading" => {
                if let Some(fid) = params.get("frameId").and_then(Value::as_str) {
                    inner
                        .frame_sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(fid.to_string(), sid.clone());
                }
            }
            "Page.frameNavigated" => {
                if let Some(fid) = params.pointer("/frame/id").and_then(Value::as_str) {
                    inner
                        .frame_sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(fid.to_string(), sid.clone());
                    if params.pointer("/frame/parentId").is_none()
                        && let Some(url) = params.pointer("/frame/url").and_then(Value::as_str)
                        && let Some(entry) = inner
                            .targets
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_mut(fid)
                    {
                        entry.url = url.to_string();
                    }
                }
            }
            _ => {}
        }
    }

    // Dismiss JS dialogs immediately on the reader task when opted in so
    // alerts/confirms never freeze in-flight CDP calls; still forward the
    // event for logging.
    if method == "Page.javascriptDialogOpening"
        && let Some(ref sid) = session_id
        && inner
            .auto_dialogs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(sid)
    {
        let reply_id = inner.next_id.fetch_add(1, Ordering::Relaxed);
        let reply = json!({
            "id": reply_id,
            "sessionId": sid,
            "method": "Page.handleJavaScriptDialog",
            "params": { "accept": true },
        });
        let _ = inner.tx.send(reply.to_string());
    }

    // Answer `Fetch.requestPaused` directly on the reader task when a session
    // installed a handler, so in-flight commands (`Page.navigate`, `DOM.*`)
    // can never deadlock waiting on a paused request.
    if method == "Fetch.requestPaused"
        && let Some(ref sid) = session_id
        && let Some(req_id) = params.get("requestId").and_then(Value::as_str)
    {
        let guard = inner
            .guards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
            .cloned();
        if let Some(handler) = guard {
            let reply_id = inner.next_id.fetch_add(1, Ordering::Relaxed);
            let reply = match handler(&params) {
                FetchAction::Continue => json!({
                    "id": reply_id,
                    "sessionId": sid,
                    "method": "Fetch.continueRequest",
                    "params": { "requestId": req_id },
                }),
                FetchAction::Fail(reason) => json!({
                    "id": reply_id,
                    "sessionId": sid,
                    "method": "Fetch.failRequest",
                    "params": { "requestId": req_id, "errorReason": reason },
                }),
                FetchAction::Fulfill {
                    status,
                    content_type,
                    cors,
                    body,
                } => {
                    let mut fulfill = json!({
                        "requestId": req_id,
                        "responseCode": status,
                    });
                    let mut headers = Vec::new();
                    if let Some(ct) = content_type {
                        headers.push(json!({ "name": "Content-Type", "value": ct }));
                    }
                    if cors {
                        headers
                            .push(json!({ "name": "Access-Control-Allow-Origin", "value": "*" }));
                    }
                    if !headers.is_empty() {
                        fulfill["responseHeaders"] = Value::Array(headers);
                        fulfill["body"] = Value::String(body.to_string());
                    }
                    json!({
                        "id": reply_id,
                        "sessionId": sid,
                        "method": "Fetch.fulfillRequest",
                        "params": fulfill,
                    })
                }
            };
            let _ = inner.tx.send(reply.to_string());
            return;
        }
    }

    // Resolve owning session strictly through explicit session, frame, target,
    // browser-context, or download-guid mappings. Never fall back to an
    // arbitrary remaining session when ownership is unknown (e.g. a delayed
    // event from a pass that just closed).
    let target_sid = resolve_event_session(inner, session_id.as_deref(), &params);

    let Some(sid) = target_sid else {
        return;
    };
    let target = {
        let sessions = inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = sessions.get(&sid) else {
            return;
        };
        if let Some(guid) = params["guid"].as_str().filter(|g| !g.is_empty()) {
            if method == "Browser.downloadWillBegin" {
                inner
                    .download_sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(guid.to_owned(), sid.clone());
            } else if method == "Browser.downloadProgress"
                && matches!(params["state"].as_str(), Some("completed" | "canceled"))
            {
                let mut downloads = inner
                    .download_sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if downloads.get(guid) == Some(&sid) {
                    downloads.remove(guid);
                }
            }
        }
        entry
            .interest
            .accepts(method)
            .then(|| (entry.tx.clone(), entry.dropped.clone()))
    };
    if let Some((tx, dropped)) = target {
        let reserved = reserved_slots(method, &params);
        if tx.capacity() <= reserved {
            dropped.count(reserved);
            return;
        }
        let event = CdpEvent {
            method: method.to_string(),
            params,
            session_id,
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(event) {
            dropped.count(reserved);
        }
    }
}

fn resolve_event_session(
    inner: &Inner,
    session_id: Option<&str>,
    params: &Value,
) -> Option<String> {
    if let Some(sid) = session_id {
        return Some(sid.to_string());
    }

    if let Some(fid) = params
        .get("frameId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if let Some(sid) = inner
            .frame_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(fid)
            .cloned()
        {
            return Some(sid);
        }
        // Popup/child targets inside an isolated browser context may emit
        // `frameId == targetId` without being attached directly; reconcile via
        // `targetId -> browserContextId -> sessionId`.
        let bcid = inner
            .target_contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(fid)
            .cloned();
        if let Some(bcid) = bcid
            && let Some(sid) = inner
                .context_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&bcid)
                .cloned()
        {
            return Some(sid);
        }
    }

    if let Some(bcid) = params
        .get("browserContextId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        && let Some(sid) = inner
            .context_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(bcid)
            .cloned()
    {
        return Some(sid);
    }

    if let Some(guid) = params
        .get("guid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return inner
            .download_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(guid)
            .cloned();
    }

    None
}

fn clear_inner_state(inner: &Inner) {
    let mut pending = inner.pending.lock().unwrap_or_else(|e| e.into_inner());
    for (_, waiter) in pending.drain() {
        let _ = waiter.reply.send(Err("CDP connection closed".into()));
    }
    inner
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    inner
        .guards
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    inner
        .auto_dialogs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    inner
        .frame_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    inner
        .target_contexts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    inner
        .context_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    inner
        .download_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    inner
        .targets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    inner.target_discovery.store(false, Ordering::Release);
    *inner
        .last_target_sync
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// Extracts page target IDs belonging to `browser_context_id` and the current
/// URL of `target_id` from a raw `Target.getTargets` JSON reply.
pub fn context_pages_from_value(
    targets: &Value,
    browser_context_id: &str,
    target_id: &str,
) -> (Vec<String>, Option<String>) {
    let mut ids = Vec::new();
    let mut current_url = None;
    for t in targets["targetInfos"].as_array().into_iter().flatten() {
        let Some(info) = TargetInfo::from_cdp(t) else {
            continue;
        };
        if info.target_type != "page" {
            continue;
        }
        let ctx_matches = match info.browser_context_id.as_deref() {
            Some(ctx) => ctx == browser_context_id,
            None => info.target_id == target_id,
        };
        if !ctx_matches {
            continue;
        }
        if info.target_id == target_id && !info.url.is_empty() {
            current_url = Some(info.url);
        }
        ids.push(info.target_id);
    }
    (ids, current_url)
}

/// A flattened CDP target session attached to a [`CdpClient`].
pub struct CdpSession {
    client: CdpClient,
    session_id: String,
    target_id: String,
    browser_context_id: Option<String>,
    isolated_world: Option<i64>,
    events: mpsc::Receiver<CdpEvent>,
    dropped: Arc<Dropped>,
    deadline: Option<Instant>,
}

impl CdpSession {
    /// Holds every [`CdpSession::call`] to `deadline` besides its own
    /// timeout, so one unanswered command cannot outlive the pass's time.
    /// [`CdpSession::call_timeout`] is not held to it.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    pub fn browser_context_id(&self) -> Option<&str> {
        self.browser_context_id.as_deref()
    }

    pub fn client(&self) -> &CdpClient {
        &self.client
    }

    /// Configures which CDP event families are queued into this session's
    /// bounded event stream.
    pub fn set_event_interest(&self, interest: EventInterest) {
        if let Some(entry) = self
            .client
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.session_id)
        {
            entry.interest = interest;
        }
    }

    /// Sends a session-scoped CDP command with the default timeout.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let timeout = match self.deadline {
            None => DEFAULT_CALL_TIMEOUT,
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(format!("no time left for {method}"));
                }
                left.min(DEFAULT_CALL_TIMEOUT)
            }
        };
        self.client
            .call_in(Some(&self.session_id), method, params, timeout)
            .await
    }

    /// Sends a session-scoped CDP command with a custom timeout.
    pub async fn call_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.client
            .call_in(Some(&self.session_id), method, params, timeout)
            .await
    }

    /// Sends a session-scoped command without waiting for a response.
    pub fn notify(&self, method: &str, params: Value) {
        self.client
            .notify_in(Some(&self.session_id), method, params);
    }

    /// Installs a full `Fetch.requestPaused` handler executed directly on the
    /// WebSocket reader task, preventing deadlocks while other CDP commands
    /// (`Page.navigate`, `DOM.*`) are in flight.
    pub fn set_fetch_handler(
        &self,
        handler: impl Fn(&Value) -> FetchAction + Send + Sync + 'static,
    ) {
        self.client
            .inner
            .guards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.session_id.clone(), Arc::new(handler));
    }

    /// Installs an immediate `Fetch.requestPaused` navigation guard handled
    /// directly by the WebSocket reader task, preventing deadlocks while other
    /// CDP commands (`Page.navigate`, `DOM.*`) are in flight.
    pub fn set_fetch_guard(&self, allow_nav: impl Fn(&str) -> bool + Send + Sync + 'static) {
        self.set_fetch_handler(move |params| {
            let url = params
                .pointer("/request/url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if allow_nav(url) {
                FetchAction::Continue
            } else {
                FetchAction::Fail("Aborted")
            }
        });
    }

    /// Removes any installed `Fetch.requestPaused` guard for this session.
    pub fn clear_fetch_guard(&self) {
        self.client
            .inner
            .guards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session_id);
    }

    /// Automatically accepts `Page.javascriptDialogOpening` dialogs directly on
    /// the WebSocket reader task so alert/confirm prompts never freeze CDP calls.
    pub fn set_auto_dismiss_dialogs(&self, enabled: bool) {
        let mut set = self
            .client
            .inner
            .auto_dialogs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if enabled {
            set.insert(self.session_id.clone());
        } else {
            set.remove(&self.session_id);
        }
    }

    /// Evaluates `expression` in an isolated execution world created via
    /// `Page.createIsolatedWorld`, recreating the world automatically after a
    /// document navigation invalidates the previous context.
    pub async fn evaluate_apart(&mut self, expression: &str) -> Result<Value, String> {
        let mut failed = String::new();
        for _ in 0..2 {
            let context = match self.isolated_world {
                Some(id) => id,
                None => {
                    let made = self
                        .call(
                            "Page.createIsolatedWorld",
                            json!({ "frameId": self.target_id, "worldName": "haul" }),
                        )
                        .await?;
                    let id = made
                        .get("executionContextId")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| "the browser made no isolated world".to_string())?;
                    self.isolated_world = Some(id);
                    id
                }
            };
            match self
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": expression, "returnByValue": true, "contextId": context }),
                )
                .await
            {
                Ok(answer) if answer.get("exceptionDetails").is_some() => {
                    return Err("isolated evaluation threw an exception".into());
                }
                Ok(answer) => {
                    return answer["result"]
                        .get("value")
                        .cloned()
                        .ok_or_else(|| "isolated evaluation returned no value".into());
                }
                Err(e) => {
                    self.isolated_world = None;
                    // Only a navigation that took the world away is worth
                    // another try: a silent page stays silent.
                    if e.starts_with("CDP timeout") || !self.client.is_connected() {
                        return Err(e);
                    }
                    failed = e;
                }
            }
        }
        Err(failed)
    }

    /// Invalidates any cached isolated execution world (e.g. on main-frame navigation).
    pub fn reset_isolated_world(&mut self) {
        self.isolated_world = None;
    }

    /// The events this session had no room for. With any, that an event was
    /// not seen does not mean it did not happen.
    pub fn dropped_events(&self) -> u64 {
        self.dropped.all.load(Ordering::Relaxed)
    }

    /// Those of [`Self::dropped_events`] that told of a navigation, a load,
    /// a dialog or a download: what the page did is then not known.
    pub fn dropped_page_events(&self) -> u64 {
        self.dropped.page.load(Ordering::Relaxed)
    }

    /// Snapshot a finite drain budget even while the reader continues enqueueing.
    pub fn buffered_events(&self) -> usize {
        self.events.len()
    }

    /// Non-blocking poll for the next buffered event on this session.
    pub fn try_recv_event(&mut self) -> Option<CdpEvent> {
        self.events.try_recv().ok()
    }

    /// Waits for the next event on this session, or `None` if disconnected.
    pub async fn recv_event(&mut self) -> Option<CdpEvent> {
        self.events.recv().await
    }

    /// Waits up to `timeout` for the next event on this session.
    pub async fn recv_event_timeout(&mut self, timeout: Duration) -> Option<CdpEvent> {
        tokio::time::timeout(timeout, self.events.recv())
            .await
            .ok()
            .flatten()
    }
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        self.client
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session_id);
        self.client
            .inner
            .guards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session_id);
        self.client
            .inner
            .auto_dialogs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session_id);
        self.client
            .inner
            .frame_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, sid| sid != &self.session_id);
        self.client
            .inner
            .context_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, sid| sid != &self.session_id);
        self.client
            .inner
            .download_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, sid| sid != &self.session_id);
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn writer_and_reader_release_inner_after_peer_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (close_tx, close_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut sink, _stream) = ws.split();
            let _ = close_rx.await;
            let _ = sink.close().await;
        });

        let client = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
        {
            let mut call = Box::pin(client.call("Test.neverReplies", serde_json::json!({})));
            assert!(matches!(
                futures_util::poll!(&mut call),
                std::task::Poll::Pending
            ));
            assert_eq!(client.inner.pending.lock().unwrap().len(), 1);
        }
        assert!(client.inner.pending.lock().unwrap().is_empty());
        let weak = Arc::downgrade(&client.inner);
        assert_eq!(
            weak.strong_count(),
            1,
            "tasks must not hold strong Inner refs"
        );

        let _ = close_tx.send(());
        server.await.unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while client.is_connected() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!client.is_connected());

        drop(client);
        let deadline = Instant::now() + Duration::from_secs(2);
        while weak.strong_count() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            weak.strong_count(),
            0,
            "writer task must exit and release all Inner references after disconnect"
        );
    }

    #[tokio::test]
    async fn dropping_all_clients_closes_websocket_tasks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (closed_tx, closed_rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (_sink, mut stream) = ws.split();
            while let Some(Ok(msg)) = stream.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
            let _ = closed_tx.send(());
        });

        let client = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
        let weak = Arc::downgrade(&client.inner);
        drop(client);

        assert_eq!(weak.strong_count(), 0);
        tokio::time::timeout(Duration::from_secs(2), closed_rx)
            .await
            .expect("peer should observe WebSocket close when last CdpClient drops")
            .unwrap();
    }
}
