//! Links whose meaning depends on their enclosing HTML, including download
//! buttons that get their address from a data attribute. No script is run.
use lol_html::{HtmlRewriter, Settings, element};

const DOWNLOADS: &str = ".dl-wraps-item a, .dl-wraps-item button, .download-links a, .download-links button, a[data-download-url], button[data-download-url]";
const VAULT: &str = "a.target-link, li.list-group-item a";

/// The general URL scan also sees links in raw markup. Omit paid placements
/// there too, including a redirect containing an otherwise plausible URL.
/// A separate ordinary link to the same file still counts.
pub(super) fn without_ads(html: &str) -> std::borrow::Cow<'_, str> {
    if !html
        .as_bytes()
        .windows(9)
        .any(|w| w.eq_ignore_ascii_case(b"sponsored"))
    {
        return html.into();
    }
    let settings =
        Settings::new().append_element_content_handler(element!("a[rel], button[rel]", |el| {
            if el.get_attribute("rel").is_some_and(|rel| {
                rel.split_ascii_whitespace()
                    .any(|r| r.eq_ignore_ascii_case("sponsored"))
            }) {
                el.remove();
            }
            Ok(())
        }));
    lol_html::rewrite_str(html, settings).map_or_else(|_| html.into(), Into::into)
}

/// A server-rendered first batch may already contain plausible files.
/// Only an explicit busy signal on a download section warrants a render.
pub(super) fn loading(html: &str) -> bool {
    if !html.contains("aria-busy") {
        return false;
    }
    let mut pending = false;
    let settings = Settings::new().append_element_content_handler(element!(
        ".dl-wraps-item[aria-busy], .download-links[aria-busy]",
        |el| {
            pending |= el
                .get_attribute("aria-busy")
                .is_some_and(|s| s.eq_ignore_ascii_case("true"));
            Ok(())
        }
    ));
    let mut reader = HtmlRewriter::new(settings, |_: &[u8]| {});
    reader
        .write(html.as_bytes())
        .and_then(|_| reader.end())
        .is_ok()
        && pending
}

fn collect(html: &str, selector: &str) -> Vec<String> {
    let mut links = Vec::new();
    let settings = Settings::new().append_element_content_handler(element!(selector, |el| {
        if el.get_attribute("rel").is_some_and(|rel| {
            rel.split_ascii_whitespace()
                .any(|r| r.eq_ignore_ascii_case("sponsored"))
        }) {
            return Ok(());
        }
        for key in ["data-download-url", "href", "data-href", "data-url"] {
            if let Some(raw) = el.get_attribute(key) {
                let url = raw.trim();
                if url.starts_with("//") || super::is_http(url) {
                    links.push(super::decode_entities(url));
                    break;
                }
            }
        }
        Ok(())
    }));
    let mut reader = HtmlRewriter::new(settings, |_: &[u8]| {});
    if let Err(e) = reader.write(html.as_bytes()).and_then(|_| reader.end()) {
        tracing::debug!("reading the download section: {e}");
    }
    links
}

pub(super) fn downloads(html: &str) -> Vec<String> {
    if !["dl-wraps-item", "download-links", "data-download-url"]
        .iter()
        .any(|key| html.contains(key))
    {
        return Vec::new();
    }
    collect(html, DOWNLOADS)
}

pub(super) fn vault(html: &str) -> Vec<String> {
    collect(html, VAULT)
}
