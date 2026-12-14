//! Async, multiplexed CDP WebSocket client.
//!
//! One WebSocket connects to a browser daemon; requests are correlated by
//! monotonic `id` via per-call oneshots, and CDP events are routed by
//! `sessionId` directly into each session's unbounded channel.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// Default timeout for a single CDP command.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// An event emitted by the browser over CDP.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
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
    /// an empty 200 for quiet ad-blocking.
    Fulfill {
        status: u16,
        content_type: Option<&'static str>,
        cors: bool,
    },
}

type PendingMap = HashMap<u64, oneshot::Sender<Result<Value, String>>>;
type SessionMap = HashMap<String, mpsc::UnboundedSender<CdpEvent>>;
type FetchHandler = Arc<dyn Fn(&Value) -> FetchAction + Send + Sync>;
type GuardMap = HashMap<String, FetchHandler>;

struct Inner {
    next_id: AtomicU64,
    connected: AtomicBool,
    tx: mpsc::UnboundedSender<String>,
    pending: Mutex<PendingMap>,
    sessions: Mutex<SessionMap>,
    guards: Mutex<GuardMap>,
    auto_dialogs: Mutex<HashSet<String>>,
    /// Maps target/frame IDs to owning `sessionId` so browser-level events
    /// carrying `frameId` (such as `Browser.downloadWillBegin`) route directly
    /// to the owning pass session without cross-talk between concurrent tabs.
    frame_sessions: Mutex<HashMap<String, String>>,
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

        let inner = Arc::new(Inner {
            next_id: AtomicU64::new(1),
            connected: AtomicBool::new(true),
            tx,
            pending: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            guards: Mutex::new(HashMap::new()),
            auto_dialogs: Mutex::new(HashSet::new()),
            frame_sessions: Mutex::new(HashMap::new()),
        });

        // Writer task: drains outgoing JSON-RPC commands onto the WebSocket.
        let writer_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
            writer_inner.connected.store(false, Ordering::Release);
        });

        // Reader task: correlates responses by `id` and dispatches events by `sessionId`.
        let reader_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Binary(b)) => match String::from_utf8(b.to_vec()) {
                        Ok(s) => s,
                        Err(_) => continue,
                    },
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                    Ok(Message::Close(_)) | Err(_) => break,
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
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
                    let waiter = reader_inner
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    if let Some(tx) = waiter {
                        let _ = tx.send(reply);
                    }
                } else if let Some(method) = value.get("method").and_then(Value::as_str) {
                    let session_id = value
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let params = value.get("params").cloned().unwrap_or(Value::Null);
                    // Track child frames so browser-level events carrying
                    // `frameId` (e.g. `Browser.downloadWillBegin`) route to
                    // the owning session even when triggered from an iframe.
                    if method == "Page.frameAttached"
                        && let Some(ref sid) = session_id
                        && let Some(fid) = params.get("frameId").and_then(Value::as_str)
                    {
                        reader_inner
                            .frame_sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(fid.to_string(), sid.clone());
                    }
                    // Dismiss JS dialogs immediately on the reader task when
                    // opted in so alerts/confirms never freeze in-flight CDP
                    // calls; still forward the event for logging.
                    if method == "Page.javascriptDialogOpening"
                        && let Some(ref sid) = session_id
                        && reader_inner
                            .auto_dialogs
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .contains(sid)
                    {
                        let reply_id = reader_inner.next_id.fetch_add(1, Ordering::Relaxed);
                        let reply = json!({
                            "id": reply_id,
                            "sessionId": sid,
                            "method": "Page.handleJavaScriptDialog",
                            "params": { "accept": true },
                        });
                        let _ = reader_inner.tx.send(reply.to_string());
                    }
                    // Answer `Fetch.requestPaused` directly on the reader task
                    // when a session installed a handler, so in-flight commands
                    // (`Page.navigate`, `DOM.*`) can never deadlock waiting on
                    // a paused request.
                    if method == "Fetch.requestPaused"
                        && let Some(ref sid) = session_id
                        && let Some(req_id) = params.get("requestId").and_then(Value::as_str)
                    {
                        let guard = reader_inner
                            .guards
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(sid)
                            .cloned();
                        if let Some(handler) = guard {
                            let reply_id = reader_inner.next_id.fetch_add(1, Ordering::Relaxed);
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
                                } => {
                                    let mut fulfill = json!({
                                        "requestId": req_id,
                                        "responseCode": status,
                                    });
                                    let mut headers = Vec::new();
                                    if let Some(ct) = content_type {
                                        headers
                                            .push(json!({ "name": "Content-Type", "value": ct }));
                                    }
                                    if cors {
                                        headers.push(json!({ "name": "Access-Control-Allow-Origin", "value": "*" }));
                                    }
                                    if !headers.is_empty() {
                                        fulfill["responseHeaders"] = Value::Array(headers);
                                        fulfill["body"] = Value::String(String::new());
                                    }
                                    json!({
                                        "id": reply_id,
                                        "sessionId": sid,
                                        "method": "Fetch.fulfillRequest",
                                        "params": fulfill,
                                    })
                                }
                            };
                            let _ = reader_inner.tx.send(reply.to_string());
                            continue;
                        }
                    }
                    let target_sid = session_id.clone().or_else(|| {
                        if let Some(fid) = params.get("frameId").and_then(Value::as_str)
                            && let Some(sid) = reader_inner
                                .frame_sessions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(fid)
                                .cloned()
                        {
                            return Some(sid);
                        }
                        let sessions = reader_inner
                            .sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        (sessions.len() == 1)
                            .then(|| sessions.keys().next().cloned())
                            .flatten()
                    });
                    let event = CdpEvent {
                        method: method.to_string(),
                        params,
                        session_id,
                    };
                    if let Some(sid) = target_sid {
                        let sender = reader_inner
                            .sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&sid)
                            .cloned();
                        if let Some(tx) = sender {
                            let _ = tx.send(event);
                        }
                    }
                }
            }
            reader_inner.connected.store(false, Ordering::Release);
            let mut pending = reader_inner
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err("CDP connection closed".into()));
            }
            reader_inner
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            reader_inner
                .guards
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            reader_inner
                .auto_dialogs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            reader_inner
                .frame_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        });

        Ok(Self { inner })
    }

    /// Whether the underlying WebSocket connection is still open.
    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::Acquire)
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
            .insert(id, tx);

        if self.inner.tx.send(msg.to_string()).is_err() {
            self.inner
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err("CDP writer closed".into());
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("CDP connection closed".into()),
            Err(_) => {
                self.inner
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                Err(format!(
                    "CDP timeout after {}s on {method}",
                    timeout.as_secs()
                ))
            }
        }
    }

    /// Attaches to `target_id` in flattened session mode and returns a
    /// [`CdpSession`] with its own dedicated event stream.
    pub async fn attach_target(&self, target_id: &str) -> Result<CdpSession, String> {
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
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.clone(), tx);
        self.inner
            .frame_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target_id.to_string(), session_id.clone());
        Ok(CdpSession {
            client: self.clone(),
            session_id,
            target_id: target_id.to_string(),
            isolated_world: None,
            events: rx,
        })
    }

    /// Sends a fire-and-forget CDP reply (e.g. `Fetch.continueRequest` /
    /// `Fetch.failRequest`) without awaiting its acknowledgement.
    pub fn notify_in(&self, session_id: Option<&str>, method: &str, params: Value) {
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

/// A flattened CDP target session attached to a [`CdpClient`].
pub struct CdpSession {
    client: CdpClient,
    session_id: String,
    target_id: String,
    isolated_world: Option<i64>,
    events: mpsc::UnboundedReceiver<CdpEvent>,
}

impl CdpSession {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    pub fn client(&self) -> &CdpClient {
        &self.client
    }

    /// Sends a session-scoped CDP command with the default timeout.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.client
            .call_in(Some(&self.session_id), method, params, DEFAULT_CALL_TIMEOUT)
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
                Ok(answer) => return Ok(answer["result"]["value"].clone()),
                Err(e) => {
                    self.isolated_world = None;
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
    }
}
