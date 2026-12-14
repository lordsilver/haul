//! Links whose meaning depends on their enclosing HTML, including download
//! buttons that get their address from a data attribute. No script is run.
use std::{cell::RefCell, rc::Rc};

use lol_html::{HtmlRewriter, Settings, element, text};

const DOWNLOADS: &str = ".dl-wraps-item a, .dl-wraps-item button, .download-links a, .download-links button, a[data-download-url], button[data-download-url]";
const VAULT: &str = "a.target-link, li.list-group-item a";

/// One link on a vault page, with any per-link label and rounded size shown
/// beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VaultLink {
    pub url: String,
    pub label: Option<String>,
    pub listed_size: Option<u64>,
}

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

/// Whether `text` looks like a file name (not a web page or a raw URL).
fn looks_like_filename(text: &str) -> bool {
    let s = text.trim();
    !s.is_empty()
        && !s.contains("://")
        && super::names::FILE_NAME.is_match(s)
        && super::page_extension_of(s).is_none()
}

/// Extracts a candidate filename from a piece of row/anchor text, stripping a
/// trailing parenthesised size (`Example.part1.rar (4.50 GB)`).
fn label_from_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if looks_like_filename(trimmed) {
        return Some(trimmed.to_string());
    }
    if let Some((head, tail)) = trimmed.rsplit_once('(')
        && tail.trim_end().ends_with(')')
        && super::names::find_shown_size(tail, false).is_some()
    {
        let head = head.trim();
        if looks_like_filename(head) {
            return Some(head.to_string());
        }
    }
    None
}

/// Extracts vault links along with any per-link label (filename) and size
/// shown on the anchor or its single-link enclosing row (`li.list-group-item`
/// or `tr`).
pub(super) fn vault_links(html: &str) -> Vec<VaultLink> {
    struct RowState {
        link_start: usize,
        link_count: usize,
        current_text: String,
        segments: Vec<String>,
    }
    struct AnchorState {
        index: usize,
        text: String,
    }
    let links: Rc<RefCell<Vec<VaultLink>>> = Rc::new(RefCell::new(Vec::new()));
    let rows: Rc<RefCell<Vec<RowState>>> = Rc::new(RefCell::new(Vec::new()));
    let anchor: Rc<RefCell<Option<AnchorState>>> = Rc::new(RefCell::new(None));

    let links_el = Rc::clone(&links);
    let rows_el = Rc::clone(&rows);
    let anchor_el = Rc::clone(&anchor);

    let rows_enter = Rc::clone(&rows);
    let links_row_end = Rc::clone(&links);
    let rows_text = Rc::clone(&rows);
    let anchor_text = Rc::clone(&anchor);

    let settings = Settings::new()
        .append_element_content_handler(element!("li.list-group-item, tr", move |el| {
            let start = links_row_end.borrow().len();
            rows_enter.borrow_mut().push(RowState {
                link_start: start,
                link_count: 0,
                current_text: String::new(),
                segments: Vec::new(),
            });
            let rows_end = Rc::clone(&rows_enter);
            let links_end = Rc::clone(&links_row_end);
            let _ = el.on_end_tag(Box::new(move |_: &mut lol_html::html_content::EndTag<'_>| {
                let Some(mut row) = rows_end.borrow_mut().pop() else {
                    return Ok(());
                };
                let tail = row.current_text.trim();
                if !tail.is_empty() {
                    row.segments.push(super::decode_entities(tail));
                }
                // Only apply row-level metadata when the row holds
                // exactly one vault link, so a multi-link container
                // never smears one label across several links.
                if row.link_count != 1 {
                    return Ok(());
                }
                let mut links = links_end.borrow_mut();
                let Some(entry) = links.get_mut(row.link_start) else {
                    return Ok(());
                };
                let joined = row.segments.join(" ");
                if entry.label.is_none() {
                    entry.label = row
                        .segments
                        .iter()
                        .find_map(|seg| label_from_text(seg))
                        .or_else(|| {
                            joined
                                .split_whitespace()
                                .find(|tok| looks_like_filename(tok))
                                .map(str::to_string)
                        });
                }
                if entry.listed_size.is_none() {
                    entry.listed_size = super::names::find_shown_size(&joined, false);
                }
                Ok(())
            }) as lol_html::EndTagHandler<'static>);
            Ok(())
        }))
        .append_element_content_handler(element!(VAULT, move |el| {
            if el.get_attribute("rel").is_some_and(|rel| {
                rel.split_ascii_whitespace()
                    .any(|r| r.eq_ignore_ascii_case("sponsored"))
            }) {
                return Ok(());
            }
            let mut found_url = None;
            for key in ["data-download-url", "href", "data-href", "data-url"] {
                if let Some(raw) = el.get_attribute(key) {
                    let url = raw.trim();
                    if url.starts_with("//") || super::is_http(url) {
                        found_url = Some(super::decode_entities(url));
                        break;
                    }
                }
            }
            let Some(url) = found_url else {
                return Ok(());
            };
            let attr_label = ["data-filename", "data-name", "data-file", "title"]
                .into_iter()
                .find_map(|k| {
                    let raw = el.get_attribute(k)?;
                    let decoded = super::decode_entities(raw.trim());
                    label_from_text(&decoded)
                });
            let attr_size = el
                .get_attribute("data-size")
                .and_then(|raw| super::names::find_shown_size(&raw, true));
            let idx = {
                let mut list = links_el.borrow_mut();
                let idx = list.len();
                list.push(VaultLink {
                    url,
                    label: attr_label,
                    listed_size: attr_size,
                });
                idx
            };
            if let Some(row) = rows_el.borrow_mut().last_mut() {
                if row.link_count == 0 {
                    row.link_start = idx;
                }
                row.link_count += 1;
            }
            *anchor_el.borrow_mut() = Some(AnchorState {
                index: idx,
                text: String::new(),
            });
            let anchor_end = Rc::clone(&anchor_el);
            let links_end = Rc::clone(&links_el);
            let _ = el.on_end_tag(Box::new(move |_: &mut lol_html::html_content::EndTag<'_>| {
                let Some(st) = anchor_end.borrow_mut().take() else {
                    return Ok(());
                };
                let text = super::decode_entities(st.text.trim());
                if text.is_empty() {
                    return Ok(());
                }
                let mut list = links_end.borrow_mut();
                if let Some(entry) = list.get_mut(st.index) {
                    if entry.label.is_none() {
                        entry.label = label_from_text(&text);
                    }
                    if entry.listed_size.is_none() {
                        entry.listed_size = super::names::find_shown_size(&text, false);
                    }
                }
                Ok(())
            }) as lol_html::EndTagHandler<'static>);
            Ok(())
        }))
        .append_element_content_handler(text!(VAULT, move |t| {
            if let Some(a) = anchor_text.borrow_mut().as_mut() {
                a.text.push_str(t.as_str());
            }
            Ok(())
        }))
        .append_element_content_handler(text!("li.list-group-item, tr", move |t| {
            if let Some(row) = rows_text.borrow_mut().last_mut() {
                row.current_text.push_str(t.as_str());
                if t.last_in_text_node() {
                    let seg = std::mem::take(&mut row.current_text);
                    let trimmed = seg.trim();
                    if !trimmed.is_empty() {
                        row.segments.push(super::decode_entities(trimmed));
                    }
                }
            }
            Ok(())
        }));
    let mut reader = HtmlRewriter::new(settings, |_: &[u8]| {});
    if let Err(e) = reader.write(html.as_bytes()).and_then(|_| reader.end()) {
        tracing::debug!("reading vault links: {e}");
    }
    Rc::try_unwrap(links).map_or_else(|r| r.borrow().clone(), RefCell::into_inner)
}
