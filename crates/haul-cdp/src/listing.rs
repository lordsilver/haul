//! Pure-CDP link-listing pass runner with `Document`-only `Fetch` navigation
//! guarding.
//!
//! Extracts `<title>`, `<a href>` links, `data-url`/`data-href` attributes,
//! and stripped body text using only CDP `DOM.*` calls (zero page-world
//! `document.querySelector`), while guarding main-frame navigations via
//! `Fetch.enable` (`resourceType: "Document"`) so subresources pay zero CDP
//! round-trip overhead.

use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use url::Url;

use crate::{
    client::{CdpEvent, CdpSession},
    daemon::BrowserDaemon,
    probe,
};

/// Links and text extracted from a page purely via CDP `DOM.*`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PageLinks {
    pub title: Option<String>,
    pub links: Vec<String>,
    pub downloads: Vec<String>,
    pub text: Vec<String>,
}

impl PageLinks {
    pub fn is_empty(&self) -> bool {
        self.links.is_empty() && self.downloads.is_empty() && self.text.is_empty()
    }
}

/// Outcome of a pure-CDP link-listing pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingOutcome {
    /// `on_links` accepted links from the page.
    Listed,
    /// The page settled past checks without producing accepted links.
    Settled,
    /// Timed out waiting for checks or content.
    TimedOut,
    /// Stopped by caller via the `stop` flag.
    Stopped,
}

/// Enables `Document`-only `Fetch` interception on `session` so unwanted
/// navigations can be aborted (`Fetch.failRequest`) without touching
/// subresources.
pub async fn enable_document_guard(session: &CdpSession) -> Result<(), String> {
    session
        .call(
            "Fetch.enable",
            json!({
                "patterns": [{ "urlPattern": "*", "resourceType": "Document" }]
            }),
        )
        .await?;
    Ok(())
}

/// Handles a single `Fetch.requestPaused` event: continues the request if
/// `allow_nav(url)` returns `true`, otherwise aborts it cleanly without
/// destroying the current document. Returns `true` if the event was a Fetch
/// pause.
pub fn handle_fetch_event(
    session: &CdpSession,
    ev: &CdpEvent,
    allow_nav: &dyn Fn(&str) -> bool,
) -> bool {
    if ev.method != "Fetch.requestPaused" {
        return false;
    }
    let Some(req_id) = ev.params.get("requestId").and_then(Value::as_str) else {
        return true;
    };
    let url = ev
        .params
        .pointer("/request/url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if allow_nav(url) {
        session.notify("Fetch.continueRequest", json!({ "requestId": req_id }));
    } else {
        session.notify(
            "Fetch.failRequest",
            json!({ "requestId": req_id, "errorReason": "Aborted" }),
        );
    }
    true
}

/// Extracts `<title>`, non-sponsored `<a href>` URLs, `data-url`/`data-href`
/// download targets, and plain body text lines purely via CDP `DOM.*`.
pub async fn extract_page_links(session: &CdpSession) -> Result<PageLinks, String> {
    let base_url = probe::current_url(session).await.unwrap_or_default();
    let base = Url::parse(&base_url).ok();

    let title = if let Some(tid) = probe::query_selector(session, "title").await? {
        let raw = probe::outer_html(session, tid).await?;
        let text = strip_tags(&raw);
        (!text.is_empty()).then_some(text)
    } else {
        None
    };

    let mut seen_links = HashSet::new();
    let mut links = Vec::new();
    for nid in probe::query_selector_all(session, "a[href]").await? {
        let attrs = probe::attributes(session, nid).await?;
        if attrs
            .get("rel")
            .is_some_and(|r| r.to_ascii_lowercase().contains("sponsored"))
        {
            continue;
        }
        let Some(href) = attrs.get("href") else {
            continue;
        };
        if let Some(abs) = resolve_http_url(base.as_ref(), href)
            && seen_links.insert(abs.clone())
        {
            links.push(abs);
        }
    }

    let mut seen_downloads = HashSet::new();
    let mut downloads = Vec::new();
    for nid in probe::query_selector_all(session, "[data-url], [data-href]").await? {
        let attrs = probe::attributes(session, nid).await?;
        for key in ["data-url", "data-href"] {
            if let Some(raw) = attrs.get(key)
                && let Some(abs) = resolve_http_url(base.as_ref(), raw)
                && seen_downloads.insert(abs.clone())
            {
                downloads.push(abs);
            }
        }
    }

    let mut text = Vec::new();
    if let Some(body_id) = probe::query_selector(session, "body").await? {
        let html = probe::outer_html(session, body_id).await?;
        let stripped = strip_tags_excluding_scripts(&html);
        if !stripped.is_empty() {
            text.push(stripped);
        }
    }

    Ok(PageLinks {
        title,
        links,
        downloads,
        text,
    })
}

/// Runs a pure-CDP link-listing pass in a single isolated context of `daemon`.
///
/// Stays completely JS-quiet while an interstitial check is active, refuses
/// disallowed navigations via `Document`-only `Fetch.failRequest` handled
/// directly on the WebSocket reader task, offers discovered links to
/// `on_links`, and settles once the page stops mutating.
#[allow(clippy::too_many_arguments)]
pub async fn pass_listing(
    daemon: &BrowserDaemon,
    site: &str,
    url: &str,
    proxy_override: Option<SocketAddr>,
    timeout: Duration,
    stop: &AtomicBool,
    allow_nav: impl Fn(&str) -> bool + Send + Sync + 'static,
    on_links: &(dyn Fn(&PageLinks) -> bool + Sync),
) -> Result<ListingOutcome, String> {
    if stop.load(Ordering::Relaxed) {
        return Ok(ListingOutcome::Stopped);
    }
    let mut pass = daemon.open_pass(site, proxy_override).await?;
    pass.session().set_fetch_guard(allow_nav);
    let _ = enable_document_guard(pass.session()).await;

    pass.session()
        .call("Page.navigate", json!({ "url": url }))
        .await?;

    let deadline = Instant::now() + timeout;
    let poll = Duration::from_millis(250);
    let settle_after = Duration::from_millis(900);
    let mut last_signature: Option<(usize, usize)> = None;
    let mut stable_since: Option<Instant> = None;

    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            let _ = pass.finish().await;
            return Ok(ListingOutcome::Stopped);
        }

        let step = deadline.saturating_duration_since(Instant::now()).min(poll);
        let _ = pass.session_mut().recv_event_timeout(step).await;
        while pass.session_mut().try_recv_event().is_some() {}

        if !pass.session().client().is_connected() {
            let _ = pass.finish().await;
            return Err("browser daemon disconnected during listing pass".into());
        }

        // Wait until the initial navigation has left `about:blank`.
        let cur_url = probe::current_url(pass.session()).await.unwrap_or_default();
        if cur_url.is_empty() || cur_url == "about:blank" {
            continue;
        }

        // Check-quiet: never extract links while an interstitial check is up.
        if probe::is_interstitial_check(pass.session())
            .await
            .unwrap_or(false)
        {
            stable_since = None;
            continue;
        }

        // Wait if a dynamic section marks itself aria-busy="true".
        if probe::query_selector(pass.session(), "[aria-busy=\"true\"]")
            .await
            .ok()
            .flatten()
            .is_some()
        {
            stable_since = None;
            continue;
        }

        if let Ok(found) = extract_page_links(pass.session()).await {
            if !found.is_empty() && on_links(&found) {
                let _ = pass.finish().await;
                return Ok(ListingOutcome::Listed);
            }
            let sig = (found.links.len(), found.downloads.len());
            if last_signature == Some(sig) {
                if let Some(since) = stable_since
                    && since.elapsed() >= settle_after
                {
                    let _ = pass.finish().await;
                    return Ok(ListingOutcome::Settled);
                }
            } else {
                last_signature = Some(sig);
                stable_since = Some(Instant::now());
            }
        }
    }

    let _ = pass.finish().await;
    Ok(ListingOutcome::TimedOut)
}

pub(crate) fn resolve_http_url(base: Option<&Url>, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("javascript:") {
        return None;
    }
    let parsed = match Url::parse(trimmed) {
        Ok(u) => u,
        Err(_) => base?.join(trimmed).ok()?,
    };
    matches!(parsed.scheme(), "http" | "https").then(|| parsed.into())
}

pub(crate) fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_tags_excluding_scripts(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut cleaned = String::with_capacity(html.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest_lower = &lower[i..];
        if rest_lower.starts_with("<script") {
            if let Some(end) = rest_lower.find("</script>") {
                i += end + "</script>".len();
                continue;
            }
            break;
        }
        if rest_lower.starts_with("<style") {
            if let Some(end) = rest_lower.find("</style>") {
                i += end + "</style>".len();
                continue;
            }
            break;
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        cleaned.push(ch);
        i += ch.len_utf8();
    }
    strip_tags(&cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_tags_drops_scripts_and_styles() {
        let html = r#"<body><style>.x{color:red}</style><p>Hello</p><script>var s="https://bad.example";</script><a>World</a></body>"#;
        assert_eq!(strip_tags_excluding_scripts(html), "Hello World");
    }

    #[test]
    fn resolve_http_url_filters_non_http_and_resolves_relative() {
        let base = Url::parse("https://index.example/post/1").unwrap();
        assert_eq!(
            resolve_http_url(Some(&base), "/files/part1.rar").as_deref(),
            Some("https://index.example/files/part1.rar")
        );
        assert_eq!(resolve_http_url(Some(&base), "javascript:void(0)"), None);
        assert_eq!(resolve_http_url(Some(&base), "#top"), None);
    }
}
