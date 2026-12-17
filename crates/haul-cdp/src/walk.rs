//! Pure-CDP multi-hop page walker (`pass_walk`).
//!
//! Combines:
//! - Check-quiet waiting during interstitial checks (zero JS probes),
//! - Reader-task `Document`-only `Fetch` navigation guarding (zero deadlock,
//!   zero subresource overhead),
//! - Pure-CDP `DOM.*` clickable step discovery with shortest-match action
//!   scoring (inspired by Zendriver's `best_match`),
//! - Event-driven adaptive waiting on `Page.frameNavigated`,
//!   `Page.domContentEventFired`, and `Browser.downloadWillBegin` /
//!   main-frame `Document` attachment responses (never mistaking background
//!   subresource fetches for downloads).

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::Value;
use url::Url;

use crate::{
    client::{CdpEvent, CdpSession, EventInterest, parse_download_will_begin},
    cookies::StoredCookie,
    daemon::{Bounded, BrowserDaemon, CancelSignal, OpenError, bounded},
    listing::{enable_document_guard, resolve_http_url, strip_tags},
    probe::{self, Rect},
};

/// A clickable step discovered purely via CDP `DOM.*`.
#[derive(Debug, Clone)]
pub struct StepCandidate {
    pub node_id: i64,
    pub key: String,
    pub text: String,
    pub href: Option<String>,
    pub rect: Rect,
    pub score: i32,
}

/// Bounds for a [`pass_walk`] run.
#[derive(Debug, Clone)]
pub struct WalkConfig {
    pub timeout: Duration,
    pub max_presses: u32,
    pub max_presses_per_step: u32,
    pub max_foreign_presses: u32,
    pub press_interval: Duration,
    pub settle_after_nav: Duration,
    pub idle_timeout: Duration,
}

impl Default for WalkConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(90),
            max_presses: 25,
            max_presses_per_step: 3,
            max_foreign_presses: 3,
            press_interval: Duration::from_millis(1800),
            settle_after_nav: Duration::from_millis(600),
            idle_timeout: Duration::from_secs(20),
        }
    }
}

/// Result of a pure-CDP [`pass_walk`].
#[derive(Debug, Clone, PartialEq)]
pub enum WalkOutcome {
    /// Walk reached or discovered one or more target URLs (`is_target(url)`).
    LedTo(Vec<String>),
    /// Walk triggered a direct file download (`Browser.downloadWillBegin` or a
    /// main-frame `Document` attachment navigation).
    File {
        url: String,
        name: Option<String>,
        cookies: Vec<StoredCookie>,
        agent: Option<String>,
    },
    /// Walk ran out of steps, foreign presses, or idled without a target.
    Settled,
    /// Timed out waiting on a check or page.
    TimedOut,
    /// Cancelled via `stop`.
    Stopped,
}

const ACTION_WORDS: &[&str] = &[
    "get link",
    "continue",
    "download",
    "free download",
    "proceed",
    "next",
    "skip",
    "open",
    "go to link",
    "create download link",
    "click here",
    "siguiente",
    "continuar",
    "descargar",
    "weiter",
];

const DECOY_WORDS: &[&str] = &[
    "premium",
    "high speed",
    "turbo",
    "subscribe",
    "sign up",
    "log in",
    "login",
    "register",
    "upgrade",
    "unlimited",
    "fast download",
    "pro plan",
];

/// Scores a candidate step label using shortest-match action ranking while
/// penalizing premium/ad decoys.
pub fn score_step_label(label: &str, has_href: bool, is_button: bool) -> i32 {
    let lower = label.trim().to_ascii_lowercase();
    let mut score = if is_button { 10 } else { 4 };
    if has_href {
        score += 4;
    }
    if lower.is_empty() {
        return score - 2;
    }
    if DECOY_WORDS.iter().any(|w| lower.contains(w)) {
        return -100;
    }
    let mut matched = false;
    for &word in ACTION_WORDS {
        if lower == word {
            score += 60;
            matched = true;
            break;
        } else if lower.contains(word) {
            score += 35;
            matched = true;
            break;
        }
    }
    // Zendriver-style best_match bias: concise button text beats noisy banners.
    let len = lower.len() as i32;
    if matched {
        score -= (len - 12).clamp(0, 30);
    } else if len > 48 {
        score -= 15;
    }
    score
}

/// Discovers visible, enabled clickable steps on the current page purely via
/// CDP `DOM.*` (zero page-world `document.querySelector`).
pub async fn discover_steps(session: &CdpSession) -> Result<Vec<StepCandidate>, String> {
    let base_url = probe::current_url(session).await.unwrap_or_default();
    let base = Url::parse(&base_url).ok();
    let selector =
        r#"a[href], button, input[type="submit"], input[type="button"], [role="button"]"#;
    let nodes = probe::query_selector_all(session, selector).await?;

    let mut out = Vec::new();
    for nid in nodes {
        let attrs = probe::attributes(session, nid).await?;
        if attrs.contains_key("disabled")
            || attrs
                .get("aria-disabled")
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
            || attrs
                .get("rel")
                .is_some_and(|r| r.to_ascii_lowercase().contains("sponsored"))
        {
            continue;
        }
        let Some(rect) = probe::box_model(session, nid).await? else {
            continue;
        };
        if rect.width < 8.0 || rect.height < 8.0 {
            continue;
        }
        let html = probe::outer_html(session, nid).await?;
        let tag_lower = html
            .trim_start()
            .strip_prefix('<')
            .and_then(|s| s.split(|c: char| c.is_whitespace() || c == '>').next())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_button = tag_lower == "button"
            || tag_lower == "input"
            || attrs
                .get("role")
                .is_some_and(|r| r.eq_ignore_ascii_case("button"));

        let mut text = strip_tags(&html);
        if text.is_empty() {
            for attr in ["value", "aria-label", "title"] {
                if let Some(v) = attrs.get(attr).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    text = v.to_string();
                    break;
                }
            }
        }
        let href = attrs
            .get("href")
            .and_then(|h| resolve_http_url(base.as_ref(), h));
        let score = score_step_label(&text, href.is_some(), is_button);
        if score < 0 {
            continue;
        }
        let id_part = attrs.get("id").map(String::as_str).unwrap_or("");
        let key = format!("{tag_lower}:{id_part}:{text}");
        out.push(StepCandidate {
            node_id: nid,
            key,
            text,
            href,
            rect,
            score,
        });
    }

    out.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.text.len().cmp(&b.text.len()))
    });
    Ok(out)
}

/// Correlates CDP download and navigation events for a single walk session so
/// background subresource requests (e.g. `fetch('/asset.bin')` with
/// `application/octet-stream`) are never mistaken for file downloads.
#[derive(Debug, Default)]
pub struct WalkEventTracker {
    main_frame_id: String,
    document_requests: HashSet<String>,
}

impl WalkEventTracker {
    pub fn new(main_frame_id: impl Into<String>) -> Self {
        Self {
            main_frame_id: main_frame_id.into(),
            document_requests: HashSet::new(),
        }
    }

    /// Processes a CDP event and returns `Some((url, filename))` only when an
    /// actual download begins (`Browser.downloadWillBegin`) or a main-frame
    /// `Document` navigation responds with a file attachment.
    pub fn observe(&mut self, ev: &CdpEvent) -> Option<(String, Option<String>)> {
        match ev.method.as_str() {
            "Browser.downloadWillBegin" => {
                let dl = parse_download_will_begin(&ev.params)?;
                Some((dl.url, dl.suggested_filename))
            }
            "Network.requestWillBeSent" => {
                let is_doc = ev.params.get("type").and_then(Value::as_str) == Some("Document");
                let frame_ok = self.main_frame_id.is_empty()
                    || ev
                        .params
                        .get("frameId")
                        .and_then(Value::as_str)
                        .is_none_or(|f| f == self.main_frame_id);
                if is_doc
                    && frame_ok
                    && let Some(req_id) = ev.params.get("requestId").and_then(Value::as_str)
                {
                    self.document_requests.insert(req_id.to_string());
                }
                None
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                if let Some(req_id) = ev.params.get("requestId").and_then(Value::as_str) {
                    self.document_requests.remove(req_id);
                }
                None
            }
            "Network.responseReceived" => self.attachment_from_response(ev),
            _ => None,
        }
    }

    fn attachment_from_response(&self, ev: &CdpEvent) -> Option<(String, Option<String>)> {
        let req_type = ev.params.get("type").and_then(Value::as_str);
        // Never treat background Fetch/XHR/Script/Image/Media/Other subresources
        // as browser downloads, even when they return binary MIME types.
        if let Some(rtype) = req_type
            && rtype != "Document"
        {
            return None;
        }
        if !self.main_frame_id.is_empty()
            && let Some(fid) = ev.params.get("frameId").and_then(Value::as_str)
            && fid != self.main_frame_id
        {
            return None;
        }
        let is_known_doc = req_type == Some("Document")
            || ev
                .params
                .get("requestId")
                .and_then(Value::as_str)
                .is_some_and(|id| self.document_requests.contains(id));
        attachment_from_response_params(&ev.params, is_known_doc)
    }
}

/// Checks whether a CDP event represents an actual download:
/// - `Browser.downloadWillBegin` (authoritative), or
/// - a `Document` navigation `Network.responseReceived` carrying
///   `Content-Disposition: attachment` or a binary archive/octet-stream MIME.
///
/// Rejects background `Fetch`/`XHR`/`Other`/subresource responses so ordinary
/// binary asset requests are never misclassified as downloads.
pub fn attachment_from_event(ev: &CdpEvent) -> Option<(String, Option<String>)> {
    if ev.method == "Browser.downloadWillBegin" {
        let dl = parse_download_will_begin(&ev.params)?;
        return Some((dl.url, dl.suggested_filename));
    }
    if ev.method != "Network.responseReceived" {
        return None;
    }
    let req_type = ev.params.get("type").and_then(Value::as_str);
    if let Some(rtype) = req_type
        && rtype != "Document"
    {
        return None;
    }
    attachment_from_response_params(&ev.params, req_type == Some("Document"))
}

fn attachment_from_response_params(
    params: &Value,
    is_document_nav: bool,
) -> Option<(String, Option<String>)> {
    let resp = params.get("response")?;
    let status = resp.get("status").and_then(Value::as_u64).unwrap_or(0);
    if !(200..300).contains(&status) {
        return None;
    }
    let url = resp.get("url").and_then(Value::as_str)?.to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let mime = resp
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let disp = resp
        .get("headers")
        .and_then(Value::as_object)
        .and_then(|h| {
            h.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-disposition"))
                .and_then(|(_, v)| v.as_str())
        });
    let is_attachment = disp.is_some_and(|d| d.to_ascii_lowercase().contains("attachment"));
    let is_binary = mime == "application/octet-stream"
        || mime == "application/x-rar-compressed"
        || mime == "application/zip"
        || mime == "application/x-7z-compressed";
    // Require an explicit Document navigation for binary MIME detection; when
    // `type` was omitted by a minimal engine, only accept explicit
    // `Content-Disposition: attachment`.
    if !is_attachment && !(is_document_nav && is_binary) {
        return None;
    }
    let name = disp.and_then(parse_disposition_filename);
    Some((url, name))
}

fn parse_disposition_filename(disp: &str) -> Option<String> {
    for part in disp.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename=") {
            let offset = trimmed.len() - rest.len();
            let raw = trimmed[offset..]
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if !raw.is_empty() {
                return Some(raw.to_string());
            }
        }
    }
    None
}

fn host_of(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

/// Runs a multi-hop pure-CDP page walk inside an isolated context of `daemon`.
#[allow(clippy::too_many_arguments)]
pub async fn pass_walk(
    daemon: &BrowserDaemon,
    site: &str,
    url: &str,
    proxy_override: Option<SocketAddr>,
    config: WalkConfig,
    stop: &AtomicBool,
    allow_nav: impl Fn(&str) -> bool + Send + Sync + 'static,
    is_target: &(dyn Fn(&str) -> bool + Sync),
) -> Result<WalkOutcome, String> {
    pass_walk_cancellable(
        daemon,
        site,
        url,
        proxy_override,
        config,
        stop,
        None,
        allow_nav,
        is_target,
    )
    .await
}

/// Cancellation-aware variant of [`pass_walk`].
#[allow(clippy::too_many_arguments)]
pub async fn pass_walk_cancellable(
    daemon: &BrowserDaemon,
    site: &str,
    url: &str,
    proxy_override: Option<SocketAddr>,
    config: WalkConfig,
    stop: &AtomicBool,
    cancel: Option<&CancelSignal>,
    allow_nav: impl Fn(&str) -> bool + Send + Sync + 'static,
    is_target: &(dyn Fn(&str) -> bool + Sync),
) -> Result<WalkOutcome, String> {
    let is_stopped =
        || stop.load(Ordering::Relaxed) || cancel.is_some_and(CancelSignal::is_cancelled);
    if is_stopped() {
        return Ok(WalkOutcome::Stopped);
    }
    let mut pass = match daemon
        .open_pass_cancellable(site, proxy_override, cancel)
        .await
    {
        Ok(p) => p,
        Err(OpenError::Cancelled) => return Ok(WalkOutcome::Stopped),
        Err(OpenError::Failed(e)) => return Err(e),
    };
    pass.session()
        .set_event_interest(EventInterest::NavigationNetworkAndDownloads);
    pass.session().set_fetch_guard(allow_nav);
    let _ = enable_document_guard(pass.session()).await;
    let _ = pass.enable_download_events().await;

    match pass.navigate(url, cancel).await {
        Ok(true) => {}
        Ok(false) => {
            pass.dispose().await;
            return Ok(WalkOutcome::Stopped);
        }
        Err(e) => {
            pass.dispose().await;
            return Err(e);
        }
    }

    let deadline = Instant::now() + config.timeout;
    let mut tracker = WalkEventTracker::new(pass.target_id());
    let walked = walk_pages(
        pass.session_mut(),
        url,
        &config,
        &mut tracker,
        &is_stopped,
        is_target,
    );
    let ended = match bounded(cancel, deadline, walked).await {
        Bounded::Done(Ok(ended)) => ended,
        Bounded::Done(Err(e)) => {
            pass.dispose().await;
            return Err(format!("browser daemon disconnected during walk: {e}"));
        }
        Bounded::Cancelled => Ended::Stopped,
        // A file that began while the last command ran is still an answer.
        Bounded::TimedOut => {
            let mut file = None;
            for _ in 0..pass.session().buffered_events() {
                let Some(ev) = pass.session_mut().try_recv_event() else {
                    break;
                };
                file = file.or_else(|| tracker.observe(&ev));
            }
            file.map_or(Ended::TimedOut, |(url, name)| Ended::File(url, name))
        }
    };
    Ok(match ended {
        Ended::Stopped => {
            pass.dispose().await;
            WalkOutcome::Stopped
        }
        Ended::File(url, name) => {
            let agent = probe::user_agent(pass.session()).await;
            let cookies = pass.finish().await.unwrap_or_default();
            WalkOutcome::File {
                url,
                name,
                cookies,
                agent,
            }
        }
        Ended::LedTo(to) => {
            let _ = pass.finish().await;
            WalkOutcome::LedTo(to)
        }
        Ended::Settled => {
            let _ = pass.finish().await;
            WalkOutcome::Settled
        }
        Ended::TimedOut => {
            let _ = pass.finish().await;
            WalkOutcome::TimedOut
        }
    })
}

/// How [`walk_pages`] ended, before the pass is closed.
enum Ended {
    LedTo(Vec<String>),
    File(String, Option<String>),
    Settled,
    Stopped,
    TimedOut,
}

/// The walk itself. Runs until it is dropped at the pass's deadline.
async fn walk_pages(
    session: &mut CdpSession,
    url: &str,
    config: &WalkConfig,
    tracker: &mut WalkEventTracker,
    is_stopped: &(dyn Fn() -> bool + Sync),
    is_target: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Ended, String> {
    const POLL: Duration = Duration::from_millis(200);
    let home_host = host_of(url);
    let mut current_page = String::new();
    let mut page_since = Instant::now();
    let mut busy_since = Instant::now();
    let mut last_press: Option<Instant> = None;
    let mut total_presses = 0u32;
    let mut foreign_presses = 0u32;
    let mut pressed: HashMap<(String, String), u32> = HashMap::new();
    let mut next_poll = Instant::now() + POLL;

    loop {
        // React at once to navigations, loads and downloads. Other traffic
        // neither brings the next look forward nor puts it off.
        let mut download = None;
        probe::wait_turn(session, next_poll, |ev| {
            download = tracker.observe(ev);
            download.is_some() || probe::page_moved(ev)
        })
        .await?;
        next_poll = Instant::now() + POLL;
        if is_stopped() {
            return Ok(Ended::Stopped);
        }
        if let Some((url, name)) = download {
            return Ok(Ended::File(url, name));
        }

        let cur_url = probe::current_url(session).await.unwrap_or_default();
        if cur_url.is_empty() || cur_url == "about:blank" {
            continue;
        }
        if is_target(&cur_url) {
            return Ok(Ended::LedTo(vec![cur_url]));
        }
        if cur_url != current_page {
            current_page = cur_url.clone();
            page_since = Instant::now();
            busy_since = Instant::now();
        }

        // Check-quiet: never probe steps while an interstitial check is active.
        if probe::is_interstitial_check(session).await.unwrap_or(false) {
            busy_since = Instant::now();
            continue;
        }

        let Ok(steps) = discover_steps(session).await else {
            continue;
        };

        // Direct target links discovered on the page end the walk immediately.
        let mut targets = Vec::new();
        let mut seen = HashSet::new();
        for s in &steps {
            if let Some(ref href) = s.href
                && is_target(href)
                && seen.insert(href.clone())
            {
                targets.push(href.clone());
            }
        }
        if !targets.is_empty() {
            return Ok(Ended::LedTo(targets));
        }

        // Wait between presses (shorter settle right after a page navigation).
        if let Some(at) = last_press {
            let moved_on = page_since > at && page_since.elapsed() >= config.settle_after_nav;
            if at.elapsed() < config.press_interval && !moved_on {
                continue;
            }
        }

        let cur_host = host_of(&current_page);
        let foreign = !home_host.is_empty() && !cur_host.is_empty() && cur_host != home_host;
        if foreign && foreign_presses >= config.max_foreign_presses {
            return Ok(Ended::Settled);
        }

        let next_step = steps
            .iter()
            .filter(|s| {
                pressed
                    .get(&(current_page.clone(), s.key.clone()))
                    .copied()
                    .unwrap_or(0)
                    < config.max_presses_per_step
            })
            .min_by(|a, b| {
                let pa = pressed
                    .get(&(current_page.clone(), a.key.clone()))
                    .copied()
                    .unwrap_or(0);
                let pb = pressed
                    .get(&(current_page.clone(), b.key.clone()))
                    .copied()
                    .unwrap_or(0);
                pa.cmp(&pb).then_with(|| b.score.cmp(&a.score))
            })
            .filter(|_| total_presses < config.max_presses);

        let Some(chosen) = next_step else {
            if busy_since.elapsed() >= config.idle_timeout {
                return Ok(Ended::Settled);
            }
            continue;
        };

        if probe::click_node(session, chosen.node_id).await.is_ok() {
            *pressed
                .entry((current_page.clone(), chosen.key.clone()))
                .or_default() += 1;
            total_presses += 1;
            if foreign {
                foreign_presses += 1;
            }
            last_press = Some(Instant::now());
            busy_since = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn step_scoring_prefers_concise_action_labels_and_rejects_decoys() {
        let dl = score_step_label("Get Link", false, true);
        let noisy = score_step_label(
            "Continue reading this very long article banner",
            false,
            true,
        );
        let decoy = score_step_label("Download faster with Premium (NO LIMITS)", true, false);
        assert!(dl > noisy, "concise label {dl} should beat noisy {noisy}");
        assert!(decoy < 0, "premium decoy should be rejected: {decoy}");
    }

    #[test]
    fn parses_attachment_disposition_filename() {
        assert_eq!(
            parse_disposition_filename(r#"attachment; filename="archive.part1.rar""#).as_deref(),
            Some("archive.part1.rar")
        );
        assert_eq!(
            parse_disposition_filename("inline; filename=pic.png").as_deref(),
            Some("pic.png")
        );
    }

    #[test]
    fn ignores_background_binary_subresource_and_accepts_real_downloads() {
        let mut tracker = WalkEventTracker::new("frame-main");

        // Background fetch() returning application/octet-stream (and even
        // Content-Disposition: attachment) is NOT a browser download.
        let bg_fetch = CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("s1".into()),
            params: json!({
                "requestId": "req-bg-1",
                "frameId": "frame-main",
                "type": "Fetch",
                "response": {
                    "url": "https://site.example/asset.bin",
                    "status": 200,
                    "mimeType": "application/octet-stream",
                    "headers": { "Content-Disposition": "attachment; filename=\"asset.bin\"" }
                }
            }),
        };
        assert_eq!(tracker.observe(&bg_fetch), None);
        assert_eq!(attachment_from_event(&bg_fetch), None);

        // Background XHR binary response is ignored.
        let bg_xhr = CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("s1".into()),
            params: json!({
                "requestId": "req-bg-2",
                "frameId": "frame-main",
                "type": "XHR",
                "response": {
                    "url": "https://site.example/chunk.bin",
                    "status": 200,
                    "mimeType": "application/octet-stream",
                    "headers": {}
                }
            }),
        };
        assert_eq!(tracker.observe(&bg_xhr), None);

        // Subframe document response is ignored by tracker.
        let subframe_doc = CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("s1".into()),
            params: json!({
                "requestId": "req-sub-1",
                "frameId": "frame-ad-iframe",
                "type": "Document",
                "response": {
                    "url": "https://ads.example/payload.zip",
                    "status": 200,
                    "mimeType": "application/zip",
                    "headers": {}
                }
            }),
        };
        assert_eq!(tracker.observe(&subframe_doc), None);

        // Main-frame Document attachment navigation IS accepted.
        let main_doc = CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("s1".into()),
            params: json!({
                "requestId": "req-doc-1",
                "frameId": "frame-main",
                "type": "Document",
                "response": {
                    "url": "https://files.example/archive.part1.rar",
                    "status": 200,
                    "mimeType": "application/octet-stream",
                    "headers": { "Content-Disposition": "attachment; filename=\"archive.part1.rar\"" }
                }
            }),
        };
        assert_eq!(
            tracker.observe(&main_doc),
            Some((
                "https://files.example/archive.part1.rar".into(),
                Some("archive.part1.rar".into())
            ))
        );

        // Authoritative Browser.downloadWillBegin IS accepted.
        let dl_begin = CdpEvent {
            method: "Browser.downloadWillBegin".into(),
            session_id: None,
            params: json!({
                "frameId": "frame-main",
                "guid": "dl-1",
                "url": "https://files.example/video.mkv",
                "suggestedFilename": "video.mkv"
            }),
        };
        assert_eq!(
            tracker.observe(&dl_begin),
            Some((
                "https://files.example/video.mkv".into(),
                Some("video.mkv".into())
            ))
        );
    }
}
