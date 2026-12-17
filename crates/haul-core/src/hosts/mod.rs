//! Per-host resolvers: a page link in, direct links out, with the headers,
//! name and size the host reports.
//!
//! The resolvers use these routes today: public APIs, guest tokens, the
//! user's own premium or API-key accounts, and a wrapper page's own form once
//! its gate is passed. A gate Haul can answer without a browser is answered
//! here: the proof of work behind fileguard's ALTCHA and filecrypt's
//! checkbox. A host
//! that needs a person (a captcha, a browser check) raises
//! [`ResolveError::NeedsUser`] and the item waits for one, and a host's wait
//! timer is waited out.

mod buzzheavier;
mod ddownload;
mod drive;
mod filecrypt;
mod fileguard;
pub mod gates;
mod generic;
mod gofile;
mod mediafire;
mod mega;
mod mirrored;
mod nitroflare;
mod onefichier;
mod pixeldrain;
mod rapidgator;
mod rootz;
mod vikingfile;

mod checksum;
mod headers;
mod html_links;
mod http;
mod impersonate;
mod known;
mod names;
mod sites;
mod stand_in;

pub use checksum::*;
pub(crate) use headers::*;
pub use http::*;
pub use known::*;
pub use names::*;
use sites::Site;
pub(crate) use stand_in::asked as stand_in_asked;
pub use stand_in::{reach, real, set_stand_in, stand_in};

pub use generic::{
    browser_part_name, is_paste, is_paste_host, is_shortener_host, keep_shown_text, pasted_links,
    short_title, walk_removed,
};
pub(crate) use generic::{gate_message, gated_page};
pub use gofile::{PageAnswer, page_answer};
pub use headers::page_retry_after;
pub(crate) use onefichier::look_batch as check_onefichier;
pub(crate) use vikingfile::{
    BATCH_LIMIT as VIKINGFILE_BATCH_LIMIT, look_batch as check_vikingfile,
};

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Read,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use regex::Regex;
use reqwest::header::{
    CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, RETRY_AFTER,
};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::config::Config;

/// What a resolver hands back: one downloadable file, or — with `deferred`
/// — a link to resolve in its own turn.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub url: String,
    #[serde(default)]
    pub name: Option<String>,
    /// The package the host's own listing puts the file in, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    /// The rounded size a wrapper's page shows for the file, to tell its
    /// files from another wrapper's. Never the file's size: that is
    /// [`Entry::size`], from its host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_size: Option<u64>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The file's checksum, when the host publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<Checksum>,
    /// The URL is a page to resolve at download time, not a download: a
    /// wrapper's list is links like any pasted one, each resolved by its own
    /// host when its turn comes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred: bool,
    /// The same file's links on other hosts, for an entry a wrapper lists:
    /// one row with every host as a mirror.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
    /// The key the file's bytes are encrypted with (MEGA's), decrypted as
    /// they arrive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decrypt: Option<mega::Key>,
    /// What the link holds, when the browser that handed it back fetched it
    /// too (a container's `.dlc`): the site let the browser in, and may
    /// still refuse Haul.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// What one source listed for one file, kept as it was read (plan §4.2):
/// its links, its place in the list, the text beside it, the size shown and
/// the source's own online or offline mark. Page text is a hint, never a
/// fact.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    /// One, or one per host for a source that lists several hosts' links.
    pub urls: Vec<String>,
    /// Its place in the list, from 1.
    pub at: u32,
    /// The text beside it, as shown, whether or not it reads as a name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The size shown, rounded as the source rounds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_size: Option<u64>,
    /// The source's own mark of whether the file is there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_alive: Option<bool>,
}

/// A listing for `files` as a source without a table of its own gives
/// them: each file's links, its name as the label, in order.
pub fn listing_of(files: &[Entry]) -> Vec<Listed> {
    files
        .iter()
        .filter(|e| !lists(&e.url))
        .zip(1..)
        .map(|(e, at)| Listed {
            urls: std::iter::once(e.url.clone())
                .chain(e.mirrors.iter().cloned())
                .collect(),
            at,
            label: e.name.clone(),
            listed_size: e.listed_size,
            listed_alive: None,
        })
        .collect()
}

/// What a wrapper's page holds once its gate is passed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Unwrapped {
    /// Each file's row as the source showed it, when it shows a table of
    /// its own (filecrypt's); else made from `files` ([`listing_of`]).
    pub listing: Vec<Listed>,
    /// The page's own name for what it holds, when it gives one.
    pub title: Option<String>,
    /// One entry per file, each with its links on every host.
    pub files: Vec<Entry>,
    /// The archive password the page gives beside its links
    /// ([`generic::password_in`]), tried first on their archives.
    pub password: Option<String>,
}

/// What a probe learns about a file without downloading it.
#[derive(Debug, Clone, PartialEq)]
pub struct Probed {
    pub name: String,
    pub size: Option<u64>,
    pub checksum: Option<Checksum>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ResolveError {
    /// The host asked for a pause (rate limit or free-tier timer).
    #[error("{message}")]
    Wait { seconds: u64, message: String },
    /// The link needs a person, or a browser, before it gives its file.
    #[error("{1}")]
    NeedsUser(Need, String),
    /// The host could not be reached; worth trying again shortly.
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Failed(String),
    /// The host says the file is no more (deleted, taken down, a paste that
    /// lists nothing): no use trying the link again on a timer.
    #[error("{0}")]
    Gone(String),
}

/// What a link that needs someone needs: a person, or a browser that may get
/// past by itself, which the desktop app opens out of sight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Need {
    /// A captcha, a click, an account: a person.
    Person,
    /// A browser check in front of the site (Cloudflare's), which a browser
    /// usually passes by itself.
    Check,
    /// A gate past that check that Haul cannot answer: the browser reads the
    /// page, since a clearance handed to Haul would only bring it back here.
    Gate,
    /// A page on a site Haul has no code for, which a browser may get through
    /// by itself, pressing its download.
    Page,
}

impl ResolveError {
    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }

    /// A link that needs a person.
    pub(crate) fn person(message: impl Into<String>) -> Self {
        Self::NeedsUser(Need::Person, message.into())
    }

    pub(crate) fn gone(message: impl Into<String>) -> Self {
        Self::Gone(message.into())
    }
}

/// The host's own words when it refuses a request: a JSON `message` (or
/// `value`, `error`, `detail`), or the first line of a short plain-text body.
/// Reads at most 4 KiB, for at most two seconds.
pub(crate) async fn refusal_reason(mut resp: reqwest::Response) -> Option<String> {
    let json = is_json_type(resp.headers());
    let mut body = Vec::new();
    while body.len() < 4096 {
        match tokio::time::timeout(Duration::from_secs(2), resp.chunk()).await {
            Ok(Ok(Some(chunk))) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    body.truncate(4096);
    let text = String::from_utf8_lossy(&body);
    let text = text.trim();
    let clip = |s: &str| s.trim().chars().take(160).collect::<String>();
    if json || text.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        return ["message", "value", "error", "detail"]
            .iter()
            .find_map(|key| value.get(key)?.as_str().filter(|s| !s.trim().is_empty()))
            .map(clip);
    }
    let line = text.lines().next()?.trim();
    (!line.is_empty() && !line.starts_with('<')).then(|| clip(line))
}

/// reqwest's message and the root cause under it, since "error sending
/// request" alone does not say whether DNS, the connection or TLS failed. The
/// URL is left out: it can carry account credentials in its query.
pub(crate) fn error_text(e: reqwest::Error) -> String {
    let e = e.without_url();
    let top = e.to_string();
    let mut cause: &dyn std::error::Error = &e;
    while let Some(next) = cause.source() {
        cause = next;
    }
    let root = cause.to_string();
    if root == top || top.ends_with(&root) {
        top
    } else {
        format!("{top}: {root}")
    }
}

impl From<reqwest::Error> for ResolveError {
    fn from(e: reqwest::Error) -> Self {
        let network = e.is_connect() || e.is_timeout() || e.is_request() || e.is_body();
        let message = error_text(e);
        if network {
            Self::Network(message)
        } else {
            Self::Failed(message)
        }
    }
}

/// Whether `target` shares scheme, host, and effective port with `base_url`.
pub(super) fn same_origin(base_url: &str, target: &url::Url) -> bool {
    let Ok(base) = url::Url::parse(base_url) else {
        return false;
    };
    base.scheme() == target.scheme()
        && base.host() == target.host()
        && base.port_or_known_default() == target.port_or_known_default()
}

fn safe_segment_bytes(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains("..")
        && !s
            .bytes()
            .any(|b| b <= b' ' || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@'))
}

/// Whether `s` is safe to interpolate as a single URL path segment.
pub(super) fn safe_path_segment(s: &str) -> bool {
    if !safe_segment_bytes(s) {
        return false;
    }
    let decoded = percent_encoding::percent_decode_str(s).decode_utf8_lossy();
    safe_segment_bytes(&decoded)
}

/// The allowance of the address `cx` reaches `host` from, for a host that
/// tells ([`Known::tells_allowance`]).
pub async fn allowance(cx: &Cx<'_>, host: &str) -> Option<Allowance> {
    known(host)?.site.allowance(cx).await
}

/// Whether a link is worth adding when it shows up on the clipboard: a host
/// Haul knows, a shortener's link, or a link to a file rather than to a web
/// page.
pub fn is_download_link(url: &str) -> bool {
    if known_of(url).is_some()
        || is_paste(url)
        || url::Url::parse(url).is_ok_and(|u| generic::is_short_link(&u))
    {
        return true;
    }
    // A page that names a file (`name.rar.html`), or whose address ends
    // like a folder's (a forum's `/threads/name.12345/`), is still a page.
    let folder = url::Url::parse(url).is_ok_and(|u| u.path().ends_with('/'));
    !folder
        && last_segment(url).is_some_and(|last| page_extension(&last).is_none())
        && guess_name(url).is_some()
}

/// Whether `url` is a well-formed `http` or `https` address.
pub fn is_http(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// Whether `url` is a web page that may list download links: on a site
/// Haul has no code for, and not the site's front page.
pub fn is_web_page(url: &str) -> bool {
    may_list_links(url)
        && url::Url::parse(url).is_ok_and(|u| {
            matches!(u.scheme(), "http" | "https") && u.path().trim_matches('/').len() > 1
        })
}

/// Whether clipboard watching looks at `url` as a copied page: a web page
/// ([`is_web_page`]) whose address does not look like a one-time link
/// ([`ONE_TIME_WORDS`]).
pub fn is_copied_page(url: &str) -> bool {
    is_web_page(url) && !looks_one_time(url)
}

/// Words that make a copied page's address look like a one-time link, as
/// whole words of a path segment or a query key (`access_token`,
/// `verify-email`, `sign-in`, but not `authors`), in any case: a plain
/// GET can use such a link up (a sign-in, an email's confirmation, an
/// unsubscribe, a password reset), so clipboard watching does not look at
/// it. The user approved this, and only for copied pages
/// ([`is_copied_page`]), on 2026-10-24; links pasted into Add, dropped or
/// in containers, and copied links to known hosts, files, wrappers and
/// pastes, are not affected.
const ONE_TIME_WORDS: [&str; 16] = [
    "token",
    "confirm",
    "verify",
    "verification",
    "unsubscribe",
    "login",
    "signin",
    "sign-in",
    "logout",
    "reset",
    "activate",
    "magic",
    "otp",
    "auth",
    "callback",
    "oauth",
];

/// Whether a path segment or query key of `url` holds one of
/// [`ONE_TIME_WORDS`].
fn looks_one_time(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    let segments = u.path_segments().into_iter().flatten().map(|s| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .into_owned()
    });
    let keys = u.query_pairs().map(|(key, _)| key.into_owned());
    segments.chain(keys).any(|part| {
        let part = part.to_ascii_lowercase();
        let words: Vec<&str> = part
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        // Two words in a row stand for a hyphenated one (`sign-in`).
        let pairs = words.windows(2).map(|w| format!("{}-{}", w[0], w[1]));
        words
            .iter()
            .map(|w| (*w).to_string())
            .chain(pairs)
            .any(|w| ONE_TIME_WORDS.contains(&w.as_str()))
    })
}

/// Extensions of web pages, as opposed to files.
const PAGE_EXTENSIONS: [&str; 9] = [
    "html", "htm", "shtml", "xhtml", "php", "asp", "aspx", "jsp", "cgi",
];

/// [`page_extension`] for [`names::hint_labels`].
fn page_extension_of(name: &str) -> Option<&str> {
    page_extension(name)
}

/// `name` without its extension when that extension is a web page's.
fn page_extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    PAGE_EXTENSIONS
        .iter()
        .any(|page| page.eq_ignore_ascii_case(ext))
        .then_some(stem)
}

/// Whether the link is a wrapper's, gated page or container alike: it
/// stands for further links, never for one file, whether it is added or a
/// person hands it back.
pub fn wraps(url: &str) -> bool {
    wraps_host(&host_of(url))
}

/// [`wraps`] for host `name`.
pub fn wraps_host(name: &str) -> bool {
    known(name).is_some_and(Known::wraps)
}
/// A vault can sort each host's opaque IDs independently. Equal counts
/// alone say nothing about which archive part an ID points at.
#[cfg(test)]
fn group_mirrors(urls: Vec<String>) -> Vec<Entry> {
    group_named(urls.into_iter().map(|url| (url, None)).collect())
}

/// Match by the wrapper's label or the file name in the path. Only a
/// single-file listing (one link per host and no conflicting names) can
/// attach anonymous mirrors straight away. Otherwise their own lookups
/// name them before the engine merges them.
#[cfg(test)]
fn group_named(links: Vec<(String, Option<String>)>) -> Vec<Entry> {
    group_listed(
        links
            .into_iter()
            .map(|(url, label)| (url, label, None))
            .collect(),
    )
}

/// As [`group_named`], carrying each row's rounded `listed_size` when the
/// wrapper shows one. Two entries whose labels match but whose listed sizes
/// clearly disagree are never merged onto one part row.
fn group_listed(links: Vec<(String, Option<String>, Option<u64>)>) -> Vec<Entry> {
    let (nested, links): (Vec<_>, Vec<_>) = links.into_iter().partition(|(u, _, _)| wraps(u));
    let mut hosts = HashSet::new();
    let files: Vec<Entry> = links
        .into_iter()
        .map(|(url, label, listed_size)| Entry {
            name: label
                .filter(|l| !names::names_its_site(l, &url))
                .or_else(|| guess_name(&url)),
            listed_size,
            url,
            deferred: true,
            ..Entry::default()
        })
        .collect();
    let single_sizes_agree = {
        let mut first_size = None;
        files.iter().filter_map(|e| e.listed_size).all(|s| {
            let base = *first_size.get_or_insert(s);
            names::about_the_same_size(base, s)
        })
    };
    let single = files.iter().all(|e| hosts.insert(host_of(&e.url)))
        && files
            .iter()
            .filter_map(|e| e.name.as_deref().map(name_key))
            .collect::<HashSet<_>>()
            .len()
            <= 1
        && single_sizes_agree;
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    let mut out: Vec<Entry> = Vec::new();
    for file in files {
        let key = if single {
            Some(String::new())
        } else {
            file.name.as_deref().map(name_key)
        };
        if let Some(key) = key {
            let slots = by_name.entry(key).or_default();
            let compatible = slots.iter().copied().find(|&at| {
                out[at]
                    .listed_size
                    .zip(file.listed_size)
                    .is_none_or(|(a, b)| names::about_the_same_size(a, b))
            });
            if let Some(at) = compatible {
                let first = &mut out[at];
                first.mirrors.push(file.url);
                first.name = first
                    .name
                    .take()
                    .into_iter()
                    .chain(file.name)
                    .reduce(better_name);
                if first.listed_size.is_none() {
                    first.listed_size = file.listed_size;
                }
                continue;
            }
            slots.push(out.len());
        }
        out.push(file);
    }
    out.extend(nested.into_iter().map(|(url, _, _)| Entry {
        url,
        deferred: true,
        ..Entry::default()
    }));
    out
}

/// Tells a search on another thread to stop once the resolve that started it
/// is dropped, as a paused or removed download's is.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// What a wrapper link points at, so two links to it count as one: every
/// fileguard.cc link of a vault (`/<vault>/<host>`) shows the same page.
pub fn wrapper_key(url: &str) -> String {
    known_of(url)
        .and_then(|k| k.site.key(url))
        .unwrap_or_else(|| url.to_string())
}

/// The files behind a wrapper link, once its gate is passed. A web page on
/// a site Haul has no code for (a post that lists links, a paste) unwraps to the
/// links it shows.
pub async fn unwrap(cx: &Cx<'_>, url: &str) -> Result<Unwrapped, ResolveError> {
    match known_of(url) {
        Some(k) => k.site.unwrap(cx, url).await,
        None => {
            let (title, links, password) = generic::page(cx, url).await?;
            Ok(Unwrapped {
                password,
                ..listed(title, links)
            })
        }
    }
}

/// As [`unwrap`], for a link whose contents (`body`) came with it.
pub async fn unwrap_body(cx: &Cx<'_>, url: &str, body: &str) -> Result<Unwrapped, ResolveError> {
    match host_of(url).as_str() {
        "filecrypt.cc" => filecrypt::unpack(cx, body.as_bytes()).await,
        _ => unwrap(cx, url).await,
    }
}

/// What a wrapper's page holds, read off the page as the desktop app's
/// browser shows it past a gate Haul cannot answer itself; `None` when it
/// shows nothing Haul reads there.
pub fn shown(url: &str, html: &str) -> Option<Unwrapped> {
    known_of(url)?.site.shown(html)
}

/// A page's links as what unwrapping it found: one entry each, resolved
/// when its turn comes.
pub fn listed(title: Option<String>, links: Vec<String>) -> Unwrapped {
    Unwrapped {
        listing: Vec::new(),
        password: None,
        title,
        files: links
            .into_iter()
            .map(|url| Entry {
                name: guess_name(&url),
                url,
                deferred: true,
                ..Entry::default()
            })
            .collect(),
    }
}

/// Whether `url` stands for more links rather than a file: a wrapper's, or
/// a paste.
pub fn lists(url: &str) -> bool {
    wraps(url) || is_paste(url)
}

/// What a paste that lists no links says of itself, whether Haul read it or
/// the desktop app passed it out of sight.
pub fn lists_nothing(url: &str) -> String {
    format!("the paste on {} lists no links", host_of(url))
}

/// What a host whose free download is its page's (a wait, then a captcha)
/// asks of a person without its account.
pub(super) const FREE_ON_PAGE: &str =
    "a free download is on its page (a wait, then a captcha): open it, or set the account";

/// Whether link `url`'s address names a file (an archive's part, a video):
/// one the desktop app's browser was sent to is the file itself.
pub fn names_a_file(url: &str) -> bool {
    generic::names_file(url)
}

/// Whether `url` may be a web page that lists links: a host Haul has no
/// code for.
pub fn may_list_links(url: &str) -> bool {
    known_of(url).is_none()
}

/// Whether Haul's own code reads `url` once a browser has passed the
/// check in front of its site (Cloudflare's, [`is_guarded`]): a wrapper's
/// or a host's page, but not one whose own page is passed for its file
/// ([`page_passes`]).
pub fn reads_past_check(url: &str) -> bool {
    known_of(url).is_some() && !page_passes(url)
}

/// The links in `text` (addresses, one per line or in a page's markup) to
/// hosts Haul knows, to wrappers and to pastes, as [`look`] keeps them
/// from the page at `page`.
pub fn listed_links(text: &str, page: &str, downloads: &[String]) -> Vec<String> {
    url::Url::parse(page).map_or_else(
        |_| Vec::new(),
        // A browser may be pages away from the one asked for, on a blog that
        // advertises shorteners: only its download section lists them.
        |base| generic::merge_links(text, &base, page, downloads, false),
    )
}

/// Direct links for `url`. Folders and lists expand to several entries.
pub async fn resolve(cx: &Cx<'_>, url: &str) -> Result<Vec<Entry>, ResolveError> {
    match known_of(url) {
        Some(k) => k.site.resolve(cx, url).await,
        None => generic::resolve(cx, url).await,
    }
}

/// What a lookup learns of a file without downloading it.
#[derive(Debug, Clone, PartialEq)]
pub enum Look {
    Found(Probed),
    /// The host says it deleted the file (or took it down), in these words.
    Gone(String),
    /// Nothing either way: the host will not say, or did not answer.
    Unknown,
    /// A web page on a host Haul has no code for, read: its own name for
    /// what it holds, the file its title names, and the links it lists
    /// ([`listed_links`]).
    Page {
        title: Option<String>,
        named: Option<String>,
        links: Vec<String>,
        /// A download section explicitly says it is still populating.
        loading: bool,
        /// The archive password it gives beside them.
        password: Option<String>,
        /// Whether its markup establishes a gate or needs a closer look.
        gate: Option<gates::PageGate>,
    },
    /// A partial listing passed to the desktop browser to finish rendering.
    Loading,
    /// A page behind a browser check a browser usually passes by itself
    /// (Cloudflare's).
    Guarded(String),
}

impl Look {
    /// The file this is, as far as it tells: a page counts by the file its
    /// title names.
    pub fn found(self) -> Option<Probed> {
        match self {
            Self::Found(p) => Some(p),
            Self::Page {
                named: Some(name), ..
            } => Some(Probed {
                name,
                size: None,
                checksum: None,
            }),
            _ => None,
        }
    }
}

impl From<Option<Probed>> for Look {
    fn from(p: Option<Probed>) -> Self {
        p.map_or(Self::Unknown, Self::Found)
    }
}

/// Whether `url`'s host says what a file is (its size, whether it is still
/// there) through an API, without a download or its page: such a link is
/// looked up as it is added even when it names its file, so its size counts
/// in its archive's total before it downloads.
pub fn tells_size(url: &str) -> bool {
    known_of(url).is_some_and(|k| k.tells_size)
}

/// What a lookup that can tell a deleted file came to, as a [`Look`].
pub(super) fn look_from(found: Result<Option<Probed>, ResolveError>) -> Look {
    match found {
        Ok(Some(p)) => Look::Found(p),
        Err(ResolveError::Gone(m)) => Look::Gone(m),
        Ok(None) | Err(_) => Look::Unknown,
    }
}

/// A cheap lookup of the name, size and checksum that does not start a
/// download, so the same file on several hosts can be merged, and a file
/// already downloaded recognised, before anything is fetched; from a host
/// that can also say the file was deleted, so a row knows before its turn
/// that a link is dead.
pub async fn look(cx: &Cx<'_>, url: &str) -> Look {
    match known_of(url) {
        Some(k) => k.site.look(cx, url).await,
        None => generic::look(cx, url).await,
    }
}

/// A viewer may supply a usable download address in the very response
/// that names the file. Keep that result for an immediate start only.
pub(crate) async fn look_for_start(
    cx: &Cx<'_>,
    url: &str,
) -> (Look, Option<Result<Entry, ResolveError>>) {
    if known_of(url).is_some_and(|k| k.names.contains(&"drive.google.com")) {
        return drive::prepare(cx, url).await;
    }
    (look(cx, url).await, None)
}

#[cfg(test)]
mod resolver_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn hosts_and_names() {
        assert_eq!(
            host_of("https://www.Pixeldrain.com/u/abc"),
            "pixeldrain.com"
        );
        assert_eq!(host_of("http://user:pw@example.org:8080/x"), "example.org");
        assert_eq!(host_of("not a url"), "");
        // A host's other domain counts as its main one; its site stays its own.
        assert_eq!(host_of("https://vik1ngf1le.online/f/abc"), "vikingfile.com");
        assert_eq!(host_of("https://ddl.to/abc"), "ddownload.com");
        assert_eq!(host_of("https://transfer.it/t/abc"), "transfer.it");
        assert_eq!(
            site_of("https://vik1ngf1le.online/f/abc"),
            "vik1ngf1le.online"
        );
        assert_eq!(
            guess_name("https://h.example/a/file.part01.rar").as_deref(),
            Some("file.part01.rar")
        );
        assert_eq!(
            guess_name("https://h.example/a/My%20File.zip/").as_deref(),
            Some("My File.zip")
        );
        assert_eq!(guess_name("https://h.example/d/abc123"), None);
        assert_eq!(guess_name("https://1fichier.com/?abc&af=1"), None);
        // A host's page for a file names the file; a page of its own names none.
        assert_eq!(
            guess_name("https://rapidgator.net/file/0123abcd/archive.part1.rar.html").as_deref(),
            Some("archive.part1.rar")
        );
        assert_eq!(
            guess_name("https://h.example/f/Clip%20One.mkv.HTM").as_deref(),
            Some("Clip One.mkv")
        );
        assert_eq!(guess_name("https://h.example/getfile.html"), None);
        assert_eq!(guess_name("https://h.example/download.php?id=7"), None);
        // A link that names its file after `#`; a key or an anchor names none.
        assert_eq!(
            guess_name("https://fuckingfast.net/abc#Archive.part01.rar").as_deref(),
            Some("Archive.part01.rar")
        );
        assert_eq!(guess_name("https://mega.nz/file/abc#k3yAbC"), None);
        assert_eq!(guess_name("https://mega.nz/#!abc!k3y.zip"), None);
        assert_eq!(guess_name("https://news.example/post#comments"), None);
        assert_eq!(
            guess_name("https://h.example/f/file.rar#x.zip").as_deref(),
            Some("file.rar")
        );
    }

    #[test]
    fn every_host_is_known_once() {
        let mut names: Vec<&str> = KNOWN
            .iter()
            .flat_map(|k| k.names)
            .chain(generic::PASTES)
            .chain(generic::SHORTENERS)
            .copied()
            .collect();
        let all = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), all, "a name in two entries");
        assert!(
            wraps("https://fileguard.cc/abc") && wraps("https://filecrypt.cc/Container/X.html")
        );
        assert!(!wraps("https://pixeldrain.com/u/abc"));
        assert_eq!(known("mega.co.nz").map(|k| k.names[0]), Some("mega.nz"));
        // A host's other domain is one of its entry's names, so the table and
        // the aliases cannot drift apart (not every name is an alias:
        // transfer.it is mega's but keeps its own name). A paste site's other
        // domain stands for the paste site.
        for (alias, name) in ALIASES {
            match known(name) {
                Some(entry) => assert!(
                    entry.names.contains(alias),
                    "{alias} is not among {name}'s names"
                ),
                None => assert!(
                    generic::PASTES.contains(name),
                    "{name}, which {alias} stands for, is neither a known host nor a paste site"
                ),
            }
        }
        // pixeldrain's free limit holds until its account is set.
        let pixeldrain = known("pixeldrain.com").unwrap();
        let mut cfg = Config::default();
        assert_eq!(pixeldrain.at_once(&cfg), Some(5));
        cfg.accounts.insert("pixeldrain_key".into(), "key".into());
        assert_eq!(pixeldrain.at_once(&cfg), None);
        assert!(pixeldrain.has_account(&cfg));
        // Both halves of a login, or it is none.
        let rapidgator = known("rapidgator.net").unwrap();
        cfg.accounts.insert("rapidgator_user".into(), "me".into());
        assert!(!rapidgator.has_account(&cfg));
        assert!(
            !known("mega.nz").unwrap().has_account(&cfg),
            "no account to set"
        );
    }

    #[test]
    fn sites() {
        assert_eq!(site_of("https://www.1fichier.com/?abc"), "1fichier.com");
        assert_eq!(site_of("https://a-7.1fichier.com/c123"), "1fichier.com");
        assert_eq!(site_of("https://dl.files.example.co.uk/x"), "example.co.uk");
        assert_eq!(site_of("https://cdn.host.example.de/x"), "example.de");
        assert_eq!(site_of("http://127.0.0.1:8080/x"), "127.0.0.1");
        assert_eq!(site_of("https://localhost/x"), "localhost");
        assert_eq!(site_of("not a url"), "");
    }

    #[test]
    fn clipboard_links() {
        assert!(is_download_link("https://1fichier.com/?abc"));
        assert!(is_download_link("https://www.pixeldrain.com/u/x"));
        assert!(is_download_link(
            "https://cdn.example/files/video.part2.rar"
        ));
        assert!(!is_download_link("https://news.example/story.html"));
        assert!(!is_download_link("https://example.com/index.php"));
        assert!(!is_download_link("https://files.example/a1/video.mkv.html"));
        assert!(!is_download_link("https://github.com/lordsilver/haul"));
        // A forum's thread, whatever its number looks like.
        assert!(!is_download_link(
            "https://forum.example/threads/some-files.12345/"
        ));
        // A link that names its file after `#` is a file's.
        assert!(is_download_link(
            "https://fuckingfast.net/abc123def456#Archive.part01.rar"
        ));
        assert!(is_download_link("https://fileguard.cc/9f8e7d6c5b/1fichier"));
        assert!(is_download_link("https://filecrypt.cc/DLC/0123ABCDEF.dlc"));
        assert!(is_download_link("https://ouo.io/AAAAAA"));
        assert!(!is_download_link("https://ouo.io/"));
        // Pastes are lists of links to take.
        assert!(is_download_link("https://zpaste.net/p/q7r6s"));
        // Any other page may list download links: looked at, not taken
        // as is; a site's front page is neither.
        assert!(is_web_page("https://downloads.example/files/some-files"));
        assert!(!is_web_page("https://downloads.example/"));
        assert!(!is_web_page("https://pixeldrain.com/u/x"));
        // A copied page whose address looks like a one-time link is not
        // looked at: a plain GET can use it up.
        for url in [
            "https://shop.example/account/confirm?token=abc123",
            "https://news.example/unsubscribe/abc",
            "https://forum.example/login",
            "https://app.example/verify-email/abc",
            "https://app.example/account/sign-in",
            "https://app.example/landing?access_token=x",
        ] {
            assert!(!is_copied_page(url), "{url}");
        }
        // Whole words only: a word that merely holds one is no sign.
        for url in [
            "https://downloads.example/files/some-files",
            "https://forum.example/threads/name.12345/",
            "https://blog.example/authors/some-files",
            "https://blog.example/tokenomics-files",
        ] {
            assert!(is_copied_page(url), "{url}");
        }
        assert!(is_download_link(
            "https://filecrypt.cc/Container/0123ABCDEF.html"
        ));
    }

    #[test]
    fn only_wrapper_links_wrap() {
        assert!(wraps("https://fileguard.cc/9f8e7d6c5b/1fichier"));
        assert!(wraps("https://fileguard.cc/9f8e7d6c5b"));
        assert!(wraps("https://filecrypt.cc/DLC/0123ABCDEF.dlc"));
        assert!(wraps("https://www.filecrypt.cc/Container/0123ABCDEF.html"));
        assert!(wraps("https://filecrypt.co/Container/0123ABCDEF.html"));
        assert!(wraps("https://filecrypt.to/Container/0123ABCDEF.html"));
        assert!(!wraps("https://pixeldrain.com/u/AbCd1234"));
    }

    fn names(entries: &[Entry]) -> Vec<Option<&str>> {
        entries.iter().map(|e| e.name.as_deref()).collect()
    }

    #[test]
    fn links_group_into_files() {
        // One link per host: one file, named after the link that names it,
        // every host a mirror.
        let one = group_mirrors(vec![
            "https://1fichier.com/?a1b2c3d4e5f6g7h8i9j0".into(),
            "https://pixeldrain.com/u/AbCd1234".into(),
            "https://rapidgator.net/file/xyz/Example.Set.rar".into(),
        ]);
        assert_eq!(names(&one), [Some("Example.Set.rar")]);
        assert_eq!(one[0].url, "https://1fichier.com/?a1b2c3d4e5f6g7h8i9j0");
        assert_eq!(
            one[0].mirrors,
            [
                "https://pixeldrain.com/u/AbCd1234",
                "https://rapidgator.net/file/xyz/Example.Set.rar"
            ]
        );

        // Two hosts list the parts in different orders, and two links
        // reveal no name until the host answers.
        let parts = group_mirrors(vec![
            "https://first.example/R.part1.rar".into(),
            "https://first.example/R.part2.rar".into(),
            "https://second.example/R.part2.rar".into(),
            "https://second.example/R.part1.rar".into(),
            "https://pixeldrain.com/u/abc".into(),
            "https://pixeldrain.com/u/def".into(),
        ]);
        assert_eq!(
            names(&parts),
            [Some("R.part1.rar"), Some("R.part2.rar"), None, None]
        );
        assert_eq!(parts[0].mirrors, ["https://second.example/R.part1.rar"]);
        assert_eq!(parts[1].mirrors, ["https://second.example/R.part2.rar"]);
        assert_eq!(parts[2].url, "https://pixeldrain.com/u/abc");
        assert_eq!(parts[3].url, "https://pixeldrain.com/u/def");

        // Hosts that list different counts: each link on its own.
        let uneven = group_mirrors(vec![
            "https://host.example/a/one.rar".into(),
            "https://host.example/b/two.rar".into(),
            "https://other.example/x".into(),
        ]);
        assert_eq!(names(&uneven), [Some("one.rar"), Some("two.rar"), None]);
        assert!(uneven.iter().all(|e| e.mirrors.is_empty()));

        // An outlier folder is independent of the named parts too.
        let partial = group_mirrors(vec![
            "https://first.example/R.part1.rar".into(),
            "https://first.example/R.part2.rar".into(),
            "https://second.example/R.part1.rar".into(),
            "https://second.example/R.part2.rar".into(),
            "https://gofile.io/d/folder1".into(),
        ]);
        assert_eq!(
            names(&partial),
            [Some("R.part1.rar"), Some("R.part2.rar"), None]
        );
        assert_eq!(partial[0].mirrors, ["https://second.example/R.part1.rar"]);
        assert_eq!(partial[1].mirrors, ["https://second.example/R.part2.rar"]);
        assert!(partial[2].mirrors.is_empty());

        // One link per host whose names disagree: two files, not one.
        let disagree = group_mirrors(vec![
            "https://host.example/a/one.rar".into(),
            "https://other.example/b/two.rar".into(),
        ]);
        assert_eq!(names(&disagree), [Some("one.rar"), Some("two.rar")]);

        // Another wrapper's links are more links: entries of their own,
        // neither a mirror nor a name for the file.
        let nested = group_mirrors(vec![
            "https://rapidgator.net/file/xyz/Example.Set.rar".into(),
            "https://fileguard.cc/0123456789/pixeldrain".into(),
            "https://pixeldrain.com/u/AbCd1234".into(),
            "https://filecrypt.cc/DLC/ABCDEF.dlc".into(),
        ]);
        assert_eq!(
            nested
                .iter()
                .map(|e| (e.url.as_str(), e.name.as_deref(), e.mirrors.len()))
                .collect::<Vec<_>>(),
            [
                (
                    "https://rapidgator.net/file/xyz/Example.Set.rar",
                    Some("Example.Set.rar"),
                    1
                ),
                ("https://fileguard.cc/0123456789/pixeldrain", None, 0),
                ("https://filecrypt.cc/DLC/ABCDEF.dlc", None, 0),
            ]
        );
        assert_eq!(page_text(" A &amp; B ").as_deref(), Some("A & B"));
        assert_eq!(
            page_text("Dra.0.10 &#40;15.10.2026&#41; &#x41;&bogus;.rar").as_deref(),
            Some("Dra.0.10 (15.10.2026) A&bogus;.rar")
        );
        assert_eq!(page_text("  "), None);
    }

    #[test]
    fn names_are_tidied_and_recognised_across_hosts() {
        assert_eq!(
            tidy_name("Example.Set.part1 (2).rar"),
            "Example.Set.part1.rar"
        );
        assert_eq!(
            tidy_name("Dra.0.10 .1.1 &amp;#40;15.10.2026&amp;#41;.rar"),
            "Dra.0.10 .1.1 (15.10.2026).rar"
        );
        assert_eq!(
            tidy_name("Game (2024).rar"),
            "Game (2024).rar",
            "a year is not a copy mark"
        );
        assert_eq!(
            name_key("Dra.0.10_.1.1_(.10.202-_1.1.1_(15.10.2026).rar"),
            name_key("Dra.0.10 .1.1 (.10.202- 1.1.1 (15.10.2026).rar")
        );
        assert_eq!(name_key("a.part1 (2).rar"), name_key("A.part1.rar"));
        assert_ne!(name_key("a.part1.rar"), name_key("a.part2.rar"));
        assert_eq!(better_name("a_b.rar".into(), "a b.rar".into()), "a b.rar");
        assert_eq!(better_name("a b.rar".into(), "a_b.rar".into()), "a b.rar");
        // One file on two hosts that spell its name apart is still one file.
        let files = group_mirrors(vec![
            "https://megaup.net/x/A_B.part1.rar".into(),
            "https://rapidgator.net/file/y/A B.part1.rar.html".into(),
        ]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name.as_deref(), Some("A B.part1.rar"));
    }

    #[test]
    fn header_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static(
                r#"attachment; filename="a b.zip"; filename*=UTF-8''r%C3%A9sum%C3%A9.zip"#,
            ),
        );
        assert_eq!(disposition_name(&h).as_deref(), Some("résumé.zip"));
        h.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename*=utf-8'en'Caf%C3%A9.7z"),
        );
        assert_eq!(disposition_name(&h).as_deref(), Some("Café.7z"));
        h.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=plain.rar"),
        );
        assert_eq!(disposition_name(&h).as_deref(), Some("plain.rar"));
        h.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static(r#"attachment; filename="Example; Part 1.rar""#),
        );
        assert_eq!(disposition_name(&h).as_deref(), Some("Example; Part 1.rar"));
        h.insert(
            CONTENT_RANGE,
            HeaderValue::from_static("Bytes 100-199/1000"),
        );
        assert_eq!(content_range(&h), Some((100, Some(1000))));
        h.insert(CONTENT_RANGE, HeaderValue::from_static("BYTES */1234"));
        assert_eq!(unsatisfied_total(&h), Some(1234));
        assert_eq!(
            last_path_part("https://buzzheavier.com/abc123#Archive.part1.rar"),
            "abc123"
        );
        assert_eq!(last_path_part("https://gofile.io/d/abc123?ref=1"), "abc123");
        h.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-0/*"));
        assert_eq!(content_range(&h), Some((0, None)));
        h.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        // A past date asks for no wait: the fallback stands.
        assert_eq!(retry_after(&h, 90), 90);
        // A future HTTP date (RFC 9110's other form) is honored: the wait it
        // names, not the fallback. Built from now so the test never ages out.
        let until = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
        let text = headers::http_date_text(until);
        h.insert(
            RETRY_AFTER,
            HeaderValue::from_str(&text).expect("http date is a header value"),
        );
        let waited = retry_after(&h, 90);
        assert!(
            (115..=120).contains(&waited),
            "a future Retry-After date should wait ~120s, got {waited}"
        );
        h.insert(RETRY_AFTER, HeaderValue::from_static("12"));
        assert_eq!(retry_after(&h, 90), 12);
        assert_eq!(remote_dns("socks5://u:p@h:1080"), "socks5h://u:p@h:1080");
        assert_eq!(remote_dns("http://h:8080"), "http://h:8080");
    }

    #[test]
    fn checksums_from_apis_and_headers() {
        // Of the bytes "abc".
        let md5 = "900150983cd24fb0d6963f7d28e17f72";
        let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let sha512 = "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
                      2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f";
        assert_eq!(
            Checksum::from_hex(Algo::Md5, &md5.to_uppercase()).map(|c| c.hex),
            Some(md5.into())
        );
        assert_eq!(Checksum::from_hex(Algo::Sha256, md5), None, "too short");
        assert_eq!(
            Checksum::from_hex(Algo::Md5, &format!("zz{}", &md5[2..])),
            None
        );

        let b64 = |hex: &str| {
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            STANDARD.encode(bytes)
        };
        let value = |v: String| HeaderValue::from_str(&v).unwrap();
        let mut h = HeaderMap::new();
        h.insert("content-md5", value(b64(md5)));
        assert_eq!(
            header_checksum(&h, false),
            None,
            "a 206 body is not the file"
        );
        assert_eq!(
            header_checksum(&h, true),
            Checksum::from_hex(Algo::Md5, md5)
        );
        h.insert(
            "x-goog-hash",
            value(format!("crc32c=n03x6A==, md5={}", b64(md5))),
        );
        assert_eq!(
            header_checksum(&h, false),
            Checksum::from_hex(Algo::Md5, md5)
        );
        h.insert(
            "digest",
            value(format!("MD5={}, SHA-256={}", b64(md5), b64(sha256))),
        );
        assert_eq!(
            header_checksum(&h, false),
            Checksum::from_hex(Algo::Sha256, sha256)
        );
        h.insert(
            "repr-digest",
            value(format!(
                "sha-256=:{}:, sha-512=:{}:",
                b64(sha256),
                b64(sha512)
            )),
        );
        assert_eq!(
            header_checksum(&h, false),
            Checksum::from_hex(Algo::Sha512, sha512)
        );
        h.insert("repr-digest", value("sha-256=:dG9vIHNob3J0:".into()));
        assert_eq!(
            header_checksum(&h, false),
            Checksum::from_hex(Algo::Sha256, sha256),
            "a digest of the wrong length is skipped"
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("abc");
        std::fs::write(&file, "abc").unwrap();
        for (algo, hex) in [
            (Algo::Md5, md5),
            (Algo::Sha256, sha256),
            (Algo::Sha512, sha512),
        ] {
            assert!(
                Checksum::from_hex(algo, hex)
                    .unwrap()
                    .matches_steered(&file, &|| Steer::Go)
                    .unwrap()
            );
        }
        let zeros = Checksum::from_hex(Algo::Sha256, &"0".repeat(64)).unwrap();
        assert!(!zeros.matches_steered(&file, &|| Steer::Go).unwrap());
    }

    #[tokio::test]
    async fn network_errors_say_what_failed() {
        // Nothing listens on port 1.
        let e = reqwest::get("http://127.0.0.1:1/file?key=secret")
            .await
            .unwrap_err();
        assert!(e.is_connect());
        let text = error_text(e);
        assert!(text.starts_with("error sending request: "), "{text}");
        assert!(text.len() > "error sending request: ".len() + 5, "{text}");
        assert!(
            !text.contains("secret") && !text.contains("127.0.0.1"),
            "{text}"
        );
    }

    #[test]
    fn a_checksum_read_can_wait_and_stop() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("abc");
        std::fs::write(&file, "abc").unwrap();
        let sha = Checksum::from_hex(
            Algo::Sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )
        .unwrap();
        let asked = std::cell::Cell::new(0);
        let waits_twice = || {
            asked.set(asked.get() + 1);
            if asked.get() <= 2 {
                Steer::Wait
            } else {
                Steer::Go
            }
        };
        assert!(sha.matches_steered(&file, &waits_twice).unwrap());
        assert!(asked.get() > 2);
        let stopped = sha.matches_steered(&file, &|| Steer::Stop).unwrap_err();
        assert_eq!(stopped.kind(), std::io::ErrorKind::Interrupted);
    }

    #[test]
    fn path_segment_and_local_redirect_guards_catch_encoded_and_fqdn_forms() {
        assert!(safe_path_segment("abc123"));
        for bad in ["..", ".", "%2e", "%2e%2e", ".%2e", "%2E.", "a%2fb", "a%5cb"] {
            assert!(!safe_path_segment(bad), "expected {bad} to be rejected");
        }
        assert!(http::is_loopback_or_link_local(
            &url::Url::parse("http://localhost./api").unwrap()
        ));
        assert!(http::is_loopback_or_link_local(
            &url::Url::parse("http://sub.localhost./api").unwrap()
        ));
        assert!(!http::is_loopback_or_link_local(
            &url::Url::parse("https://site.example/file.bin").unwrap()
        ));
    }
}
