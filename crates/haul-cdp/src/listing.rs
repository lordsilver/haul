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

use lol_html::{HtmlRewriter, Settings, element};
use serde_json::{Value, json};
use url::Url;

use crate::{
    client::{CdpEvent, CdpSession, EventInterest},
    daemon::{BrowserDaemon, CancelSignal, OpenError},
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
///
/// Reads `<title>` and `<body>` outer HTML in one CDP round-trip each and
/// parses links/attributes locally in Rust with `lol_html`, avoiding N×2
/// per-node `DOM.getAttributes` round-trips (3–44× faster on link-heavy pages)
/// while executing zero page-world JavaScript.
pub async fn extract_page_links(session: &CdpSession) -> Result<PageLinks, String> {
    let base_url = probe::current_url(session).await.unwrap_or_default();
    let base = Url::parse(&base_url).ok();

    let root = probe::document_root(session).await?;
    let title = if let Some(tid) = probe::query_selector_in(session, root, "title").await? {
        let raw = probe::outer_html(session, tid).await?;
        let text = strip_tags(&raw);
        (!text.is_empty()).then_some(text)
    } else {
        None
    };

    let Some(body_id) = probe::query_selector_in(session, root, "body").await? else {
        return Ok(PageLinks {
            title,
            ..PageLinks::default()
        });
    };
    let html = probe::outer_html(session, body_id).await?;
    Ok(parse_body_links(&html, base.as_ref(), title))
}

/// Parses non-sponsored `<a href>` URLs, `data-url`/`data-href` attributes,
/// and plain text from a `<body>` HTML snapshot using `lol_html`.
pub(crate) fn parse_body_links(html: &str, base: Option<&Url>, title: Option<String>) -> PageLinks {
    let mut seen_links = HashSet::new();
    let mut links = Vec::new();
    let mut seen_downloads = HashSet::new();
    let mut downloads = Vec::new();

    let settings = Settings::new()
        .append_element_content_handler(element!("a[href]", |e| {
            let sponsored = e
                .get_attribute("rel")
                .is_some_and(|r| r.to_ascii_lowercase().contains("sponsored"));
            if !sponsored
                && let Some(raw) = e.get_attribute("href")
                && let Some(abs) = resolve_http_url(base, &unescape_attr(&raw))
                && seen_links.insert(abs.clone())
            {
                links.push(abs);
            }
            Ok(())
        }))
        .append_element_content_handler(element!("[data-url], [data-href]", |e| {
            for key in ["data-url", "data-href"] {
                if let Some(raw) = e.get_attribute(key)
                    && let Some(abs) = resolve_http_url(base, &unescape_attr(&raw))
                    && seen_downloads.insert(abs.clone())
                {
                    downloads.push(abs);
                }
            }
            Ok(())
        }));

    let mut rewriter = HtmlRewriter::new(settings, |_: &[u8]| {});
    let _ = rewriter
        .write(html.as_bytes())
        .and_then(|()| rewriter.end());

    let mut text = Vec::new();
    let stripped = strip_tags_excluding_scripts(html);
    if !stripped.is_empty() {
        text.push(stripped);
    }

    PageLinks {
        title,
        links,
        downloads,
        text,
    }
}

fn unescape_attr(raw: &str) -> std::borrow::Cow<'_, str> {
    if !raw.contains('&') {
        return std::borrow::Cow::Borrowed(raw);
    }
    std::borrow::Cow::Owned(
        raw.replace("&amp;", "&")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">"),
    )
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
    pass_listing_cancellable(
        daemon,
        site,
        url,
        proxy_override,
        timeout,
        stop,
        None,
        allow_nav,
        on_links,
    )
    .await
}

/// Cancellation-aware variant of [`pass_listing`].
#[allow(clippy::too_many_arguments)]
pub async fn pass_listing_cancellable(
    daemon: &BrowserDaemon,
    site: &str,
    url: &str,
    proxy_override: Option<SocketAddr>,
    timeout: Duration,
    stop: &AtomicBool,
    cancel: Option<&CancelSignal>,
    allow_nav: impl Fn(&str) -> bool + Send + Sync + 'static,
    on_links: &(dyn Fn(&PageLinks) -> bool + Sync),
) -> Result<ListingOutcome, String> {
    let is_stopped =
        || stop.load(Ordering::Relaxed) || cancel.is_some_and(CancelSignal::is_cancelled);
    if is_stopped() {
        return Ok(ListingOutcome::Stopped);
    }
    let mut pass = match daemon
        .open_pass_cancellable(site, proxy_override, cancel)
        .await
    {
        Ok(p) => p,
        Err(OpenError::Cancelled) => return Ok(ListingOutcome::Stopped),
        Err(OpenError::Failed(e)) => return Err(e),
    };
    pass.session()
        .set_event_interest(EventInterest::NavigationAndDownloads);
    pass.session().set_fetch_guard(allow_nav);
    let _ = enable_document_guard(pass.session()).await;

    let nav_res = match cancel {
        Some(c) => {
            c.race(pass.session().call("Page.navigate", json!({ "url": url })))
                .await
        }
        None => Some(
            pass.session()
                .call("Page.navigate", json!({ "url": url }))
                .await,
        ),
    };
    match nav_res {
        None => {
            pass.dispose().await;
            return Ok(ListingOutcome::Stopped);
        }
        Some(Err(e)) => {
            pass.dispose().await;
            return Err(e);
        }
        Some(Ok(_)) => {}
    }

    let deadline = Instant::now() + timeout;
    let poll = Duration::from_millis(250);
    let settle_after = Duration::from_millis(900);
    let mut last_signature: Option<(usize, usize)> = None;
    let mut stable_since: Option<Instant> = None;

    while Instant::now() < deadline {
        if is_stopped() {
            pass.dispose().await;
            return Ok(ListingOutcome::Stopped);
        }

        let step = deadline.saturating_duration_since(Instant::now()).min(poll);
        if let Some(c) = cancel {
            if c.race(pass.session_mut().recv_event_timeout(step))
                .await
                .is_none()
            {
                pass.dispose().await;
                return Ok(ListingOutcome::Stopped);
            }
        } else {
            let _ = pass.session_mut().recv_event_timeout(step).await;
        }
        for _ in 0..64 {
            if pass.session_mut().try_recv_event().is_none() {
                break;
            }
        }

        if !pass.session().client().is_connected() {
            pass.dispose().await;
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

    #[test]
    fn bulk_lol_html_extracts_links_downloads_entities_and_skips_sponsored() {
        let base = Url::parse("https://index.example/post/1").unwrap();
        let html = r#"<body>
            <a rel="nofollow sponsored" href="https://ads.example/decoy">Sponsor</a>
            <a href="/files/archive.part1.rar?a=1&amp;b=2">Part 1</a>
            <a href="javascript:void(0)">JS</a>
            <button data-url="https://files.example/archive.part2.rar">Mirror</button>
            <span data-href="/files/archive.part3.rar">Mirror 2</span>
            <script>var hidden = "https://bad.example/ignore";</script>
        </body>"#;
        let parsed = parse_body_links(html, Some(&base), Some("Example Set".into()));
        assert_eq!(parsed.title.as_deref(), Some("Example Set"));
        assert_eq!(
            parsed.links,
            vec!["https://index.example/files/archive.part1.rar?a=1&b=2"]
        );
        assert_eq!(
            parsed.downloads,
            vec![
                "https://files.example/archive.part2.rar",
                "https://index.example/files/archive.part3.rar",
            ]
        );
        assert_eq!(parsed.text, vec!["Sponsor Part 1 JS Mirror Mirror 2"]);
    }
}
