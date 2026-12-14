//! Async, multiplexed CDP WebSocket client.
//!
//! One WebSocket connects to a browser daemon; requests are correlated by
//! monotonic `id` via per-call oneshots, and CDP events are routed by
//! `sessionId` directly into each session's unbounded channel.

use std::{
    collections::HashMap,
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

type PendingMap = HashMap<u64, oneshot::Sender<Result<Value, String>>>;
type SessionMap = HashMap<String, mpsc::UnboundedSender<CdpEvent>>;
type FetchGuard = Arc<dyn Fn(&str) -> bool + Send + Sync>;
type GuardMap = HashMap<String, FetchGuard>;

struct Inner {
    next_id: AtomicU64,
    connected: AtomicBool,
    tx: mpsc::UnboundedSender<String>,
    pending: Mutex<PendingMap>,
    sessions: Mutex<SessionMap>,
    guards: Mutex<GuardMap>,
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
                    // Answer `Fetch.requestPaused` directly on the reader task
                    // when a session installed a guard, so in-flight commands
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
                        if let Some(allow_nav) = guard {
                            let url = params
                                .pointer("/request/url")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let reply_id = reader_inner.next_id.fetch_add(1, Ordering::Relaxed);
                            let reply = if allow_nav(url) {
                                json!({
                                    "id": reply_id,
                                    "sessionId": sid,
                                    "method": "Fetch.continueRequest",
                                    "params": { "requestId": req_id },
                                })
                            } else {
                                json!({
                                    "id": reply_id,
                                    "sessionId": sid,
                                    "method": "Fetch.failRequest",
                                    "params": { "requestId": req_id, "errorReason": "Aborted" },
                                })
                            };
                            let _ = reader_inner.tx.send(reply.to_string());
                            continue;
                        }
                    }
                    let event = CdpEvent {
                        method: method.to_string(),
                        params,
                        session_id: session_id.clone(),
                    };
                    if let Some(sid) = session_id {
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
        Ok(CdpSession {
            client: self.clone(),
            session_id,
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
    events: mpsc::UnboundedReceiver<CdpEvent>,
}

impl CdpSession {
    pub fn session_id(&self) -> &str {
        &self.session_id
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

    /// Installs an immediate `Fetch.requestPaused` navigation guard handled
    /// directly by the WebSocket reader task, preventing deadlocks while other
    /// CDP commands (`Page.navigate`, `DOM.*`) are in flight.
    pub fn set_fetch_guard(&self, allow_nav: impl Fn(&str) -> bool + Send + Sync + 'static) {
        self.client
            .inner
            .guards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.session_id.clone(), Arc::new(allow_nav));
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
    }
}
