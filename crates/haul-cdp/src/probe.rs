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

use crate::client::{CdpEvent, CdpSession};

/// Hands events to `on_event` until it returns true (something the pass acts
/// on happened) or `next_poll` is due, however many events keep coming.
/// Errs once the browser is gone.
pub(crate) async fn wait_turn(
    session: &mut CdpSession,
    next_poll: Instant,
    mut on_event: impl FnMut(&CdpEvent) -> bool,
) -> Result<(), String> {
    while Instant::now() < next_poll {
        match tokio::time::timeout_at(next_poll.into(), session.recv_event()).await {
            Ok(Some(ev)) if on_event(&ev) => break,
            Ok(Some(_)) => {}
            Ok(None) => return Err("the browser went away".into()),
            Err(_) => break,
        }
    }
    Ok(())
}

/// Whether `ev` says the main page moved on or loaded.
pub(crate) fn page_moved(ev: &CdpEvent) -> bool {
    match ev.method.as_str() {
        "Page.frameNavigated" => ev.params.pointer("/frame/parentId").is_none(),
        "Page.domContentEventFired" | "Page.loadEventFired" => true,
        _ => false,
    }
}

/// Why a `Page.navigate` reply is no page: the browser answers the command
/// either way, and shows an error page of its own.
pub fn navigation_error(reply: &Value) -> Option<&str> {
    reply["errorText"]
        .as_str()
        .filter(|e| !e.is_empty() && *e != "net::ERR_ABORTED")
        .filter(|_| reply["isDownload"].as_bool() != Some(true))
}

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

/// Finds the first node matching `selector` inside `root_node_id` without
/// executing page JS.
pub async fn query_selector_in(
    session: &CdpSession,
    root_node_id: i64,
    selector: &str,
) -> Result<Option<i64>, String> {
    let reply = session
        .call(
            "DOM.querySelector",
            json!({ "nodeId": root_node_id, "selector": selector }),
        )
        .await?;
    Ok(reply
        .get("nodeId")
        .and_then(Value::as_i64)
        .filter(|&id| id > 0))
}

/// Finds the first node matching `selector` without executing page JS.
pub async fn query_selector(session: &CdpSession, selector: &str) -> Result<Option<i64>, String> {
    let root = document_root(session).await?;
    query_selector_in(session, root, selector).await
}

/// Finds all nodes matching `selector` inside `root_node_id` without executing
/// page JS.
pub async fn query_selector_all_in(
    session: &CdpSession,
    root_node_id: i64,
    selector: &str,
) -> Result<Vec<i64>, String> {
    let reply = session
        .call(
            "DOM.querySelectorAll",
            json!({ "nodeId": root_node_id, "selector": selector }),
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

/// Finds all nodes matching `selector` without executing page JS.
pub async fn query_selector_all(session: &CdpSession, selector: &str) -> Result<Vec<i64>, String> {
    let root = document_root(session).await?;
    query_selector_all_in(session, root, selector).await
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

/// Scrolls `node_id` into the viewport via `DOM.scrollIntoViewIfNeeded` (zero JS).
pub async fn scroll_into_view(session: &CdpSession, node_id: i64) -> Result<(), String> {
    session
        .call("DOM.scrollIntoViewIfNeeded", json!({ "nodeId": node_id }))
        .await
        .map(|_| ())
}

/// Reads the browser's `User-Agent` string via `Browser.getVersion` (zero JS),
/// falling back to `Runtime.evaluate("navigator.userAgent")` when the engine
/// does not return `userAgent` in `Browser.getVersion`.
pub async fn user_agent(session: &CdpSession) -> Option<String> {
    if let Ok(v) = session.client().call("Browser.getVersion", json!({})).await
        && let Some(ua) = v
            .get("userAgent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        return Some(ua.to_string());
    }
    session
        .call(
            "Runtime.evaluate",
            json!({ "expression": "navigator.userAgent", "returnByValue": true }),
        )
        .await
        .ok()
        .and_then(|v| {
            v.pointer("/result/value")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

/// Scrolls `node_id` into view and dispatches a real left click at its center.
pub async fn click_node(session: &CdpSession, node_id: i64) -> Result<Rect, String> {
    let _ = scroll_into_view(session, node_id).await;
    let rect = box_model(session, node_id)
        .await?
        .filter(|r| r.is_non_empty())
        .ok_or_else(|| format!("node {node_id} has no clickable layout box"))?;
    let (x, y) = rect.center();
    click_at(session, x, y).await?;
    Ok(rect)
}

/// Dispatches mouse move, press, and release at viewport coordinates `(x, y)`.
pub async fn click_at(session: &CdpSession, x: f64, y: f64) -> Result<(), String> {
    click_at_checked(session, x, y, || true).await
}

/// Validate ownership after moving, immediately before sending the press.
pub async fn click_at_checked(
    session: &CdpSession,
    x: f64,
    y: f64,
    ready: impl Fn() -> bool,
) -> Result<(), String> {
    for (kind, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
        if kind == "mousePressed" && !ready() {
            return Err("stale click".into());
        }
        session
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": kind,
                    "x": x,
                    "y": y,
                    "button": "left",
                    "buttons": buttons,
                    "clickCount": 1,
                }),
            )
            .await?;
    }
    Ok(())
}

/// Pure-CDP observation of a checkbox reCAPTCHA or hCaptcha widget on the page.
#[derive(Debug, Clone, PartialEq)]
pub enum CheckboxGateState {
    /// No captcha widget present, or its response field is already filled.
    NoneOrAnswered,
    /// Widget is an invisible badge (`<= 4×4`): form submit carries the challenge.
    Invisible,
    /// Checkbox widget is visible and ready to press at viewport `(x, y)`.
    Checkbox { x: f64, y: f64 },
    /// Widget expanded into an interactive puzzle (or a visible challenge iframe appeared).
    Puzzle,
}

/// Probes for a checkbox reCAPTCHA or hCaptcha gate purely via CDP `DOM.*`
/// (zero `document.querySelector` calls in page JS).
///
/// Calls `DOM.getDocument` once and reuses `root` for every query so Chromium
/// does not invalidate `widget_id` before querying its inner checkbox node.
pub async fn checkbox_gate_probe(session: &CdpSession) -> Result<CheckboxGateState, String> {
    let root = document_root(session).await?;
    let Some(field_id) = query_selector_in(
        session,
        root,
        "[name=g-recaptcha-response], [name=h-captcha-response]",
    )
    .await?
    else {
        return Ok(CheckboxGateState::NoneOrAnswered);
    };
    if !live_value(session, field_id).await?.is_empty() {
        return Ok(CheckboxGateState::NoneOrAnswered);
    }
    let widget_id = match query_selector_in(session, root, ".g-recaptcha, .h-captcha").await? {
        Some(id) => id,
        None => {
            match query_selector_in(
                session,
                root,
                r#"iframe[src*="recaptcha"], iframe[src*="hcaptcha"]"#,
            )
            .await?
            {
                Some(id) => id,
                None => return Ok(CheckboxGateState::NoneOrAnswered),
            }
        }
    };
    let _ = scroll_into_view(session, widget_id).await;
    let Some(rect) = box_model(session, widget_id).await? else {
        return Ok(CheckboxGateState::Invisible);
    };
    if rect.width > 400.0 || rect.height > 400.0 {
        return Ok(CheckboxGateState::Puzzle);
    }
    let iframes = query_selector_all_in(
        session,
        root,
        r#"iframe[src*="recaptcha"], iframe[src*="hcaptcha"]"#,
    )
    .await
    .unwrap_or_default();
    for fid in iframes {
        if fid == widget_id {
            continue;
        }
        if is_visible(session, fid).await.unwrap_or(false)
            && box_model(session, fid)
                .await
                .ok()
                .flatten()
                .is_some_and(|r| r.height > 340.0)
        {
            return Ok(CheckboxGateState::Puzzle);
        }
    }
    if rect.width <= 4.0 || rect.height <= 4.0 {
        return Ok(CheckboxGateState::Invisible);
    }
    if let Ok(Some(cb_id)) = query_selector_in(
        session,
        widget_id,
        r#".recaptcha-checkbox, [role="checkbox"]"#,
    )
    .await
        && let Ok(Some(cb_rect)) = box_model(session, cb_id).await
        && cb_rect.is_non_empty()
    {
        let (x, y) = cb_rect.center();
        return Ok(CheckboxGateState::Checkbox { x, y });
    }
    Ok(CheckboxGateState::Checkbox {
        x: rect.x + 24.0,
        y: rect.y + rect.height / 2.0,
    })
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

    while Instant::now() < deadline {
        let next_poll = deadline.min(Instant::now() + poll_interval);
        let mut went = None;
        let waited = wait_turn(session, next_poll, |ev| {
            went = page_moved(ev)
                .then(|| ev.params.pointer("/frame/url").and_then(Value::as_str))
                .flatten()
                .filter(|u| !u.is_empty() && *u != "about:blank" && *u != initial_url)
                .map(str::to_string);
            went.is_some()
        })
        .await;
        if let Some(url) = went {
            return CheckOutcome::Cleared { url };
        }
        if waited.is_err() {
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
    CheckOutcome::TimedOut
}
