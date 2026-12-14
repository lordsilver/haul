//! Pure-CDP multi-hop page walker (`pass_walk`).
//!
//! Combines:
//! - Check-quiet waiting during interstitial checks (zero JS probes),
//! - Reader-task `Document`-only `Fetch` navigation guarding (zero deadlock,
//!   zero subresource overhead),
//! - Pure-CDP `DOM.*` clickable step discovery with shortest-match action
//!   scoring (inspired by Zendriver's `best_match`),
//! - Event-driven adaptive waiting on `Page.frameNavigated`,
//!   `Page.domContentEventFired`, and `Network.responseReceived` (inspired by
//!   Flashwright),
//! - Direct attachment download recognition from `Network.responseReceived`.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use url::Url;

use crate::{
    client::{CdpEvent, CdpSession},
    cookies::StoredCookie,
    daemon::BrowserDaemon,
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
    /// Walk triggered a direct file download (`Content-Disposition: attachment`
    /// or `application/octet-stream`).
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

/// Checks whether a `Network.responseReceived` event represents a direct file
/// attachment download (`Content-Disposition: attachment` or binary MIME).
pub fn attachment_from_event(ev: &CdpEvent) -> Option<(String, Option<String>)> {
    if ev.method != "Network.responseReceived" {
        return None;
    }
    let resp = ev.params.get("response")?;
    let status = resp.get("status").and_then(Value::as_u64).unwrap_or(0);
    if !(200..300).contains(&status) {
        return None;
    }
    let url = resp.get("url").and_then(Value::as_str)?.to_string();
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
    if !is_attachment && !is_binary {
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
    is_target: &dyn Fn(&str) -> bool,
) -> Result<WalkOutcome, String> {
    if stop.load(Ordering::Relaxed) {
        return Ok(WalkOutcome::Stopped);
    }
    let mut pass = daemon.open_pass(site, proxy_override).await?;
    pass.session().set_fetch_guard(allow_nav);
    let _ = enable_document_guard(pass.session()).await;

    pass.session()
        .call("Page.navigate", json!({ "url": url }))
        .await?;

    let home_host = host_of(url);
    let deadline = Instant::now() + config.timeout;
    let poll = Duration::from_millis(200);
    let mut current_page = String::new();
    let mut page_since = Instant::now();
    let mut busy_since = Instant::now();
    let mut last_press: Option<Instant> = None;
    let mut total_presses = 0u32;
    let mut foreign_presses = 0u32;
    let mut pressed: HashMap<(String, String), u32> = HashMap::new();

    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            let _ = pass.finish().await;
            return Ok(WalkOutcome::Stopped);
        }

        // Event-driven wait: react immediately to navigations, load events,
        // and attachment downloads without blind sleeps.
        let step = deadline.saturating_duration_since(Instant::now()).min(poll);
        let mut download: Option<(String, Option<String>)> = None;
        if let Some(ev) = pass.session_mut().recv_event_timeout(step).await {
            if let Some(att) = attachment_from_event(&ev) {
                download = Some(att);
            }
            while let Some(more) = pass.session_mut().try_recv_event() {
                if download.is_none()
                    && let Some(att) = attachment_from_event(&more)
                {
                    download = Some(att);
                }
            }
        }
        if let Some((dl_url, name)) = download {
            let agent = pass
                .session()
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": "navigator.userAgent", "returnByValue": true }),
                )
                .await
                .ok()
                .and_then(|v| {
                    v.pointer("/result/value")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            let cookies = pass.finish().await.unwrap_or_default();
            return Ok(WalkOutcome::File {
                url: dl_url,
                name,
                cookies,
                agent,
            });
        }

        if !pass.session().client().is_connected() {
            let _ = pass.finish().await;
            return Err("browser daemon disconnected during walk".into());
        }

        let cur_url = probe::current_url(pass.session()).await.unwrap_or_default();
        if cur_url.is_empty() || cur_url == "about:blank" {
            continue;
        }
        if is_target(&cur_url) {
            let _ = pass.finish().await;
            return Ok(WalkOutcome::LedTo(vec![cur_url]));
        }
        if cur_url != current_page {
            current_page = cur_url.clone();
            page_since = Instant::now();
            busy_since = Instant::now();
        }

        // Check-quiet: never probe steps while an interstitial check is active.
        if probe::is_interstitial_check(pass.session())
            .await
            .unwrap_or(false)
        {
            busy_since = Instant::now();
            continue;
        }

        let Ok(steps) = discover_steps(pass.session()).await else {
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
            let _ = pass.finish().await;
            return Ok(WalkOutcome::LedTo(targets));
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
            let _ = pass.finish().await;
            return Ok(WalkOutcome::Settled);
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
                let _ = pass.finish().await;
                return Ok(WalkOutcome::Settled);
            }
            continue;
        };

        if probe::click_node(pass.session(), chosen.node_id)
            .await
            .is_ok()
        {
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

    let _ = pass.finish().await;
    Ok(WalkOutcome::TimedOut)
}

#[cfg(test)]
mod tests {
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
}
