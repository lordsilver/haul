//! Check-quiet, pure-CDP `DOM.*` probing and input helpers.
//!
//! Every selector lookup runs inside the browser's native DOM engine via CDP
//! (`DOM.getDocument`, `DOM.querySelector`, `DOM.querySelectorAll`,
//! `DOM.getAttributes`, `DOM.getBoxModel`) with **zero** page-world
//! `document.querySelector` invocations. When a live JS property (such as a
//! dynamically filled captcha response token or computed style) is needed, it
//! resolves the specific node via `DOM.resolveNode` and invokes
//! `Runtime.callFunctionOn` on that node alone.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::client::CdpSession;

/// Viewport-relative layout box returned by `DOM.getBoxModel`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    pub fn is_non_empty(self) -> bool {
        self.width > 0.0 && self.height > 0.0
    }
}

/// Result of waiting quietly for an interstitial browser check to clear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The frame navigated away from the check page or issued clearance cookies.
    Cleared { url: String },
    /// The wait timed out without clearance.
    TimedOut,
    /// The CDP session disconnected while waiting.
    Disconnected,
}

/// Returns the main frame's current URL via `Page.getFrameTree` (zero JS).
pub async fn current_url(session: &CdpSession) -> Result<String, String> {
    let reply = session.call("Page.getFrameTree", json!({})).await?;
    Ok(reply
        .pointer("/frameTree/frame/url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

/// Returns the root `nodeId` of the current document (`DOM.getDocument`).
pub async fn document_root(session: &CdpSession) -> Result<i64, String> {
    let reply = session
        .call("DOM.getDocument", json!({ "depth": 0 }))
        .await?;
    reply
        .pointer("/root/nodeId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "DOM.getDocument returned no root nodeId".to_string())
}

/// Finds the first node matching `selector` without executing page JS.
pub async fn query_selector(session: &CdpSession, selector: &str) -> Result<Option<i64>, String> {
    let root = document_root(session).await?;
    let reply = session
        .call(
            "DOM.querySelector",
            json!({ "nodeId": root, "selector": selector }),
        )
        .await?;
    Ok(reply
        .get("nodeId")
        .and_then(Value::as_i64)
        .filter(|&id| id > 0))
}

/// Finds all nodes matching `selector` without executing page JS.
pub async fn query_selector_all(session: &CdpSession, selector: &str) -> Result<Vec<i64>, String> {
    let root = document_root(session).await?;
    let reply = session
        .call(
            "DOM.querySelectorAll",
            json!({ "nodeId": root, "selector": selector }),
        )
        .await?;
    Ok(reply
        .get("nodeIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .filter(|&id| id > 0)
        .collect())
}

/// Reads a node's HTML attributes via `DOM.getAttributes` (zero JS).
pub async fn attributes(
    session: &CdpSession,
    node_id: i64,
) -> Result<HashMap<String, String>, String> {
    let reply = session
        .call("DOM.getAttributes", json!({ "nodeId": node_id }))
        .await?;
    let mut out = HashMap::new();
    if let Some(arr) = reply.get("attributes").and_then(Value::as_array) {
        for [k, v] in arr.as_chunks::<2>().0 {
            if let (Some(k), Some(v)) = (k.as_str(), v.as_str()) {
                out.insert(k.to_ascii_lowercase(), v.to_string());
            }
        }
    }
    Ok(out)
}

/// Reads a node's outer HTML via `DOM.getOuterHTML` (zero JS).
pub async fn outer_html(session: &CdpSession, node_id: i64) -> Result<String, String> {
    let reply = session
        .call("DOM.getOuterHTML", json!({ "nodeId": node_id }))
        .await?;
    Ok(reply
        .get("outerHTML")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

/// Reads a node's layout box via `DOM.getBoxModel` (zero JS).
pub async fn box_model(session: &CdpSession, node_id: i64) -> Result<Option<Rect>, String> {
    let reply = match session
        .call("DOM.getBoxModel", json!({ "nodeId": node_id }))
        .await
    {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };
    let Some(model) = reply.get("model") else {
        return Ok(None);
    };
    let width = model.get("width").and_then(Value::as_f64).unwrap_or(0.0);
    let height = model.get("height").and_then(Value::as_f64).unwrap_or(0.0);
    let Some(quad) = model.get("border").and_then(Value::as_array) else {
        return Ok(None);
    };
    if quad.len() < 2 {
        return Ok(None);
    }
    let (Some(x), Some(y)) = (quad[0].as_f64(), quad[1].as_f64()) else {
        return Ok(None);
    };
    Ok(Some(Rect {
        x,
        y,
        width,
        height,
    }))
}

/// Reads a form control's live `.value` property without calling
/// `document.querySelector` in page JS (`DOM.resolveNode` +
/// `Runtime.callFunctionOn`).
pub async fn live_value(session: &CdpSession, node_id: i64) -> Result<String, String> {
    let resolved = session
        .call("DOM.resolveNode", json!({ "nodeId": node_id }))
        .await?;
    let Some(object_id) = resolved.pointer("/object/objectId").and_then(Value::as_str) else {
        return Ok(String::new());
    };
    let reply = session
        .call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": "function() { return typeof this.value === 'string' ? this.value : ''; }",
                "returnByValue": true,
            }),
        )
        .await?;
    Ok(reply
        .pointer("/result/value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

/// Checks whether `node_id` has a non-empty layout box and is not hidden via
/// `display: none`, `visibility: hidden`, or `opacity: 0` on itself or an
/// ancestor (still without calling `document.querySelector` in page JS).
pub async fn is_visible(session: &CdpSession, node_id: i64) -> Result<bool, String> {
    let Some(rect) = box_model(session, node_id).await? else {
        return Ok(false);
    };
    if !rect.is_non_empty() {
        return Ok(false);
    }
    let resolved = session
        .call("DOM.resolveNode", json!({ "nodeId": node_id }))
        .await?;
    let Some(object_id) = resolved.pointer("/object/objectId").and_then(Value::as_str) else {
        return Ok(false);
    };
    let reply = session
        .call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": "function() { for (let p = this; p && p.nodeType === 1; p = p.parentElement) { const s = getComputedStyle(p); if (s.display === 'none' || s.visibility === 'hidden' || parseFloat(s.opacity) === 0) return false; } return true; }",
                "returnByValue": true,
            }),
        )
        .await?;
    Ok(reply
        .pointer("/result/value")
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

/// Scrolls `node_id` into view and dispatches a real left click at its center.
pub async fn click_node(session: &CdpSession, node_id: i64) -> Result<Rect, String> {
    let _ = session
        .call("DOM.scrollIntoViewIfNeeded", json!({ "nodeId": node_id }))
        .await;
    let rect = box_model(session, node_id)
        .await?
        .filter(|r| r.is_non_empty())
        .ok_or_else(|| format!("node {node_id} has no clickable layout box"))?;
    let (x, y) = rect.center();
    click_at(session, x, y).await?;
    Ok(rect)
}

/// Dispatches a mouse press and release at viewport coordinates `(x, y)`.
pub async fn click_at(session: &CdpSession, x: f64, y: f64) -> Result<(), String> {
    session
        .call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
        )
        .await?;
    session
        .call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
        )
        .await?;
    Ok(())
}

/// Returns whether the session currently holds a Cloudflare or AWS WAF
/// clearance cookie (`Network.getCookies`, zero JS).
pub async fn has_clearance_cookie(session: &CdpSession) -> Result<bool, String> {
    let reply = session.call("Network.getCookies", json!({})).await?;
    Ok(reply
        .get("cookies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c.get("name")?.as_str()?;
            let val = c.get("value")?.as_str()?;
            (!val.is_empty()).then_some(name)
        })
        .any(|name| name == "cf_clearance" || name == "aws-waf-token"))
}

/// Detects an interstitial browser check page ("Just a moment..." or a
/// Turnstile response field on a check page) purely via CDP `DOM.*` (zero JS).
pub async fn is_interstitial_check(session: &CdpSession) -> Result<bool, String> {
    if let Some(title_id) = query_selector(session, "title").await? {
        let html = outer_html(session, title_id).await?.to_ascii_lowercase();
        if html.contains("just a moment")
            || html.contains("attention required")
            || html.contains("checking your browser")
            || html.contains("ddos-guard")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Waits quietly for an interstitial browser check to clear without executing
/// **any** JavaScript in the page. Listens for `Page.frameNavigated` to a new
/// URL and periodically checks `Network.getCookies` for clearance tokens.
pub async fn wait_check_clear(
    session: &mut CdpSession,
    initial_url: &str,
    timeout: Duration,
) -> CheckOutcome {
    let deadline = Instant::now() + timeout;
    let poll_interval = Duration::from_millis(350);

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return CheckOutcome::TimedOut;
        }
        let step = remaining.min(poll_interval);
        if let Some(ev) = session.recv_event_timeout(step).await {
            if ev.method == "Page.frameNavigated"
                && ev.params.pointer("/frame/parentId").is_none()
                && let Some(url) = ev.params.pointer("/frame/url").and_then(Value::as_str)
                && !url.is_empty()
                && url != "about:blank"
                && url != initial_url
            {
                return CheckOutcome::Cleared {
                    url: url.to_string(),
                };
            }
            continue;
        }
        if !session.client().is_connected() {
            return CheckOutcome::Disconnected;
        }
        if let Ok(url) = current_url(session).await
            && !url.is_empty()
            && url != "about:blank"
            && url != initial_url
        {
            return CheckOutcome::Cleared { url };
        }
        if has_clearance_cookie(session).await.unwrap_or(false)
            && !is_interstitial_check(session).await.unwrap_or(true)
        {
            let url = current_url(session)
                .await
                .unwrap_or_else(|_| initial_url.to_string());
            return CheckOutcome::Cleared { url };
        }
    }
}
