//! Lightweight per-site JSON cookie persistence over CDP.
//!
//! Replaces heavy per-site Chromium `--user-data-dir` profile folders with
//! small JSON files loaded via `Network.setCookies` and saved via
//! `Storage.getCookies` (falling back to `Network.getAllCookies` /
//! `Network.getCookies`) on each isolated `Target.createBrowserContext`.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, Weak},
};

// Separate daemons can share a cookie directory. Keep ordering state only
// while a pass or writer for this path is alive.
type Writers = HashMap<PathBuf, Weak<Mutex<u64>>>;
static WRITERS: LazyLock<Mutex<Writers>> = LazyLock::new(Mutex::default);
static NEXT_PASS: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(crate) struct CaptureOrder {
    committed: Arc<Mutex<u64>>,
    sequence: u64,
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Short timeout for teardown cookie capture so a wedged browser cannot stall
/// pass cleanup for tens of seconds.
const COOKIE_CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::client::{CdpClient, CdpSession};

/// A single cookie persisted for a site.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default = "default_path")]
    pub path: String,
    /// Unix timestamp in seconds (`<= 0.0` or omitted for session cookies).
    #[serde(default)]
    pub expires: f64,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
}

fn default_path() -> String {
    "/".to_string()
}

impl StoredCookie {
    /// Whether this cookie has already expired at `now_unix` seconds.
    /// Session cookies (`expires <= 0.0`) are kept while valid in the jar.
    pub fn is_expired(&self, now_unix: f64) -> bool {
        self.expires > 0.0 && self.expires <= now_unix
    }

    pub(crate) fn from_cdp(v: &Value) -> Option<Self> {
        let name = v.get("name")?.as_str()?.to_string();
        if name.is_empty() {
            return None;
        }
        let value = v
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let domain = v.get("domain")?.as_str()?.to_string();
        if domain.is_empty() {
            return None;
        }
        let path = v
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
            .to_string();
        let expires = v.get("expires").and_then(Value::as_f64).unwrap_or(-1.0);
        let http_only = v.get("httpOnly").and_then(Value::as_bool).unwrap_or(false);
        let secure = v.get("secure").and_then(Value::as_bool).unwrap_or(false);
        let same_site = v
            .get("sameSite")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "Strict" | "Lax" | "None"))
            .map(str::to_string);
        Some(Self {
            name,
            value,
            domain,
            path,
            expires,
            http_only,
            secure,
            same_site,
        })
    }

    fn to_cdp_param(&self) -> Value {
        let mut obj = json!({
            "name": self.name,
            "value": self.value,
            "domain": self.domain,
            "path": self.path,
            "httpOnly": self.http_only,
            "secure": self.secure,
        });
        if self.expires > 0.0 {
            obj["expires"] = json!(self.expires);
        }
        if let Some(ref s) = self.same_site {
            obj["sameSite"] = Value::String(s.clone());
        }
        obj
    }

    /// Formats this cookie as a `Set-Cookie` header line for handing clearance
    /// cookies back to Haul's HTTP client.
    pub fn to_set_cookie_line(&self) -> String {
        let mut line = format!(
            "{}={}; Domain={}; Path={}",
            self.name, self.value, self.domain, self.path
        );
        if self.secure {
            line.push_str("; Secure");
        }
        if self.http_only {
            line.push_str("; HttpOnly");
        }
        line
    }
}

/// Directory-backed JSON cookie store, one `<site>.json` file per site.
#[derive(Debug, Clone)]
pub struct CookieJar {
    dir: PathBuf,
}

impl CookieJar {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Safe path for `site` inside the jar directory.
    pub fn path_for(&self, site: &str) -> PathBuf {
        let safe: String = site
            .to_ascii_lowercase()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let name = if safe.is_empty() || safe.chars().all(|c| c == '.') {
            "default".to_string()
        } else {
            safe.trim_matches('.').to_string()
        };
        self.dir.join(format!("{name}.json"))
    }

    /// Loads non-expired cookies previously saved for `site`.
    pub fn load(&self, site: &str) -> Vec<StoredCookie> {
        let path = self.path_for(site);
        let Ok(bytes) = std::fs::read(&path) else {
            return Vec::new();
        };
        let Ok(cookies) = serde_json::from_slice::<Vec<StoredCookie>>(&bytes) else {
            return Vec::new();
        };
        let now = unix_now();
        cookies
            .into_iter()
            .filter(|c| !c.name.is_empty() && !c.is_expired(now))
            .collect()
    }

    pub(crate) fn begin_capture(&self, site: &str) -> CaptureOrder {
        let path = self.path_for(site);
        let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
        writers.retain(|_, entry| entry.strong_count() > 0);
        let committed = writers
            .get(&path)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let state = Arc::new(Mutex::new(0));
                writers.insert(path, Arc::downgrade(&state));
                state
            });
        CaptureOrder {
            committed,
            sequence: NEXT_PASS.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Atomically writes non-expired cookies for `site` (including empty slices,
    /// so deleted or revoked cookies are not restored on the next pass).
    pub fn save(&self, site: &str, cookies: &[StoredCookie]) -> std::io::Result<()> {
        self.save_ordered(site, cookies, &self.begin_capture(site))
    }

    fn save_ordered(
        &self,
        site: &str,
        cookies: &[StoredCookie],
        order: &CaptureOrder,
    ) -> std::io::Result<()> {
        let mut committed = order.committed.lock().unwrap_or_else(|e| e.into_inner());
        if *committed >= order.sequence {
            return Ok(());
        }
        let now = unix_now();
        let live: Vec<&StoredCookie> = cookies
            .iter()
            .filter(|c| !c.name.is_empty() && !c.is_expired(now))
            .collect();
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path_for(site);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self.dir.join(format!(
            ".{}.{}.{seq}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("cookies"),
            std::process::id()
        ));
        let json = serde_json::to_vec(&live).map_err(std::io::Error::other)?;
        if let Err(err) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, &path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        *committed = order.sequence;
        Ok(())
    }

    /// Restores saved cookies for `site` into `session` via `Network.setCookies`.
    pub async fn restore_into(&self, session: &CdpSession, site: &str) -> Result<usize, String> {
        let cookies = self.load(site);
        if cookies.is_empty() {
            return Ok(0);
        }
        let params: Vec<Value> = cookies.iter().map(StoredCookie::to_cdp_param).collect();
        session
            .call("Network.setCookies", json!({ "cookies": params }))
            .await?;
        Ok(cookies.len())
    }

    /// Captures all cookies currently held by `session`'s browser context,
    /// reconciles them for `site`, and persists the resulting state (including
    /// successful empty captures so deleted cookies stay deleted).
    ///
    /// Returns `Err` without overwriting the saved file if the browser capture
    /// itself fails (disconnect, timeout, malformed reply).
    pub async fn capture_from(
        &self,
        session: &CdpSession,
        site: &str,
    ) -> Result<Vec<StoredCookie>, String> {
        self.capture_from_context(
            session.client(),
            session,
            session.browser_context_id(),
            site,
        )
        .await
    }

    /// Captures complete cookie state for `browser_context_id` via
    /// `Storage.getCookies` (falling back to `Network.getAllCookies` then
    /// `Network.getCookies` for engines without `Storage.getCookies`),
    /// reconciles by `site`, persists even when empty, and returns all captured
    /// context cookies for immediate handoff.
    pub async fn capture_from_context(
        &self,
        client: &CdpClient,
        session: &CdpSession,
        browser_context_id: Option<&str>,
        site: &str,
    ) -> Result<Vec<StoredCookie>, String> {
        self.capture_ordered(
            client,
            session,
            browser_context_id,
            site,
            &self.begin_capture(site),
        )
        .await
    }

    pub(crate) async fn capture_ordered(
        &self,
        client: &CdpClient,
        session: &CdpSession,
        browser_context_id: Option<&str>,
        site: &str,
        order: &CaptureOrder,
    ) -> Result<Vec<StoredCookie>, String> {
        let (reply, complete) = fetch_context_cookies(client, session, browser_context_id).await?;
        let raw_list = reply
            .get("cookies")
            .and_then(Value::as_array)
            .ok_or_else(|| "cookie capture returned no cookies array".to_string())?;
        let captured = decode_capture(raw_list)?;
        // URL-scoped cookies are useful to the current pass, but cannot
        // establish deletion or replace a complete site snapshot.
        if !complete {
            return Ok(captured);
        }
        let for_site = reconcile_for_site(site, &captured);
        self.save_ordered(site, &for_site, order)
            .map_err(|e| format!("saving cookies for {site}: {e}"))?;
        Ok(captured)
    }
}

fn decode_capture(raw: &[Value]) -> Result<Vec<StoredCookie>, String> {
    raw.iter()
        .map(|cookie| {
            cookie
                .get("value")
                .and_then(Value::as_str)
                .and_then(|_| StoredCookie::from_cdp(cookie))
                .ok_or_else(|| "incomplete cookie record".to_string())
        })
        .collect()
}

/// Fetches the complete cookie store for an isolated browser context, trying
/// `Storage.getCookies` first (complete multi-hop context scope) and falling
/// back to `Network.getAllCookies` and `Network.getCookies` on engines that
/// do not implement `Storage.getCookies`.
async fn fetch_context_cookies(
    client: &CdpClient,
    session: &CdpSession,
    browser_context_id: Option<&str>,
) -> Result<(Value, bool), String> {
    let mut last_err = None;
    if let Some(bcid) = browser_context_id.filter(|s| !s.is_empty()) {
        match client
            .call_in(
                None,
                "Storage.getCookies",
                json!({ "browserContextId": bcid }),
                COOKIE_CAPTURE_TIMEOUT,
            )
            .await
        {
            Ok(v) if v.get("cookies").and_then(Value::as_array).is_some() => return Ok((v, true)),
            Ok(_) => {}
            Err(e) => {
                if !client.is_connected() {
                    return Err(e);
                }
                last_err = Some(e);
            }
        }
    }
    for method in [
        "Storage.getCookies",
        "Network.getAllCookies",
        "Network.getCookies",
    ] {
        match session
            .call_timeout(method, json!({}), COOKIE_CAPTURE_TIMEOUT)
            .await
        {
            Ok(v) if v.get("cookies").and_then(Value::as_array).is_some() => {
                return Ok((v, method != "Network.getCookies"));
            }
            Ok(_) => {}
            Err(e) => {
                if !client.is_connected() {
                    return Err(e);
                }
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "cookie capture returned no cookies array".into()))
}

/// Filters captured context cookies to those belonging to `site` (including
/// subdomains and loopback test fixtures), preventing third-party ad/tracker
/// cookies from polluting `<site>.json`.
pub(crate) fn reconcile_for_site(site: &str, captured: &[StoredCookie]) -> Vec<StoredCookie> {
    let site_norm = site.trim().trim_start_matches('.').to_ascii_lowercase();
    if site_norm.is_empty() {
        return captured.to_vec();
    }
    captured
        .iter()
        .filter(|c| cookie_belongs_to_site(&c.domain, &site_norm))
        .cloned()
        .collect()
}

fn cookie_belongs_to_site(cookie_domain: &str, site: &str) -> bool {
    let dom = cookie_domain
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if dom.is_empty() {
        return false;
    }
    if is_loopback_domain(&dom) {
        return true;
    }
    dom == site
        || (dom.len() > site.len()
            && dom.ends_with(site)
            && dom.as_bytes()[dom.len() - site.len() - 1] == b'.')
        || (site.len() > dom.len()
            && site.ends_with(&dom)
            && site.as_bytes()[site.len() - dom.len() - 1] == b'.')
}

fn is_loopback_domain(dom: &str) -> bool {
    dom == "localhost"
        || dom.ends_with(".localhost")
        || dom == "127.0.0.1"
        || dom == "::1"
        || dom == "[::1]"
}

/// Reads the browser's cookies for `url` via `Network.getCookies` and formats
/// them as an HTTP `Cookie` request header.
pub async fn session_cookie_header_for(session: &CdpSession, url: &str) -> Option<String> {
    let got = session
        .call("Network.getCookies", json!({ "urls": [url] }))
        .await
        .ok()?;
    let pairs: Vec<String> = got
        .get("cookies")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|c| Some(format!("{}={}", c["name"].as_str()?, c["value"].as_str()?)))
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

/// Reads Cloudflare / AWS WAF clearance cookies for `url` as `Set-Cookie` lines.
pub async fn session_clearance_lines(session: &CdpSession, url: &str) -> Option<Vec<String>> {
    let got = session
        .call("Network.getCookies", json!({ "urls": [url] }))
        .await
        .ok()?;
    let cookies: Vec<StoredCookie> = got
        .get("cookies")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(StoredCookie::from_cdp)
        .filter(|c| {
            c.name.starts_with("cf_") || c.name.starts_with("__cf") || c.name == "aws-waf-token"
        })
        .collect();
    if !cookies
        .iter()
        .any(|c| c.name == "cf_clearance" || c.name == "aws-waf-token")
    {
        return None;
    }
    Some(
        cookies
            .iter()
            .map(StoredCookie::to_set_cookie_line)
            .collect(),
    )
}

/// Formats a `Cookie` HTTP header value for `target_url` from `cookies`.
pub fn cookie_header_for(cookies: &[StoredCookie], target_url: &str) -> Option<String> {
    let parsed = Url::parse(target_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let path = parsed.path();
    let is_https = parsed.scheme() == "https";
    let now = unix_now();

    let mut pairs: Vec<String> = Vec::new();
    for c in cookies {
        if c.is_expired(now) || (c.secure && !is_https) {
            continue;
        }
        if !domain_matches(&host, &c.domain) || !path_matches(path, &c.path) {
            continue;
        }
        pairs.push(format!("{}={}", c.name, c.value));
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

fn domain_matches(host: &str, domain: &str) -> bool {
    if let Some(suffix) = domain.strip_prefix('.') {
        let d = suffix.to_ascii_lowercase();
        host == d
            || (host.len() > d.len()
                && host.ends_with(&d)
                && host.as_bytes()[host.len() - d.len() - 1] == b'.')
    } else {
        host == domain.to_ascii_lowercase()
    }
}

fn path_matches(req_path: &str, cookie_path: &str) -> bool {
    if cookie_path.is_empty() || cookie_path == "/" {
        return true;
    }
    req_path == cookie_path
        || (req_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/')
                || req_path.as_bytes().get(cookie_path.len()) == Some(&b'/')))
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_snapshot_is_not_a_deletion() {
        assert!(super::decode_capture(&[]).unwrap().is_empty());
        assert!(
            super::decode_capture(&[serde_json::json!({"name":"example","domain":"site.example"})])
                .is_err()
        );
    }

    #[test]
    fn jar_roundtrips_and_drops_expired_cookies() {
        let dir = tempfile::tempdir().unwrap();
        let jar = CookieJar::new(dir.path());
        let future = unix_now() + 3600.0;
        let past = unix_now() - 60.0;
        let cookies = vec![
            StoredCookie {
                name: "cf_clearance".into(),
                value: "tok123".into(),
                domain: ".host.example".into(),
                path: "/".into(),
                expires: future,
                http_only: true,
                secure: true,
                same_site: Some("None".into()),
            },
            StoredCookie {
                name: "stale".into(),
                value: "old".into(),
                domain: "host.example".into(),
                path: "/".into(),
                expires: past,
                http_only: false,
                secure: false,
                same_site: None,
            },
            StoredCookie {
                name: "session".into(),
                value: "abc".into(),
                domain: "host.example".into(),
                path: "/files".into(),
                expires: -1.0,
                http_only: false,
                secure: false,
                same_site: None,
            },
        ];
        jar.save("host.example", &cookies).unwrap();
        let loaded = jar.load("host.example");
        assert_eq!(loaded.len(), 2);
        assert!(loaded.iter().all(|c| c.name != "stale"));

        let hdr_https = cookie_header_for(&loaded, "https://sub.host.example/files/a").unwrap();
        assert!(hdr_https.contains("cf_clearance=tok123"), "{hdr_https}");
        assert!(
            !hdr_https.contains("session=abc"),
            "subdomain mismatch for host-only path"
        );

        let hdr_http = cookie_header_for(&loaded, "http://host.example/files/a").unwrap();
        assert!(
            !hdr_http.contains("cf_clearance="),
            "secure cookie not sent over http"
        );
        assert!(hdr_http.contains("session=abc"), "{hdr_http}");
    }

    #[test]
    fn save_empty_clears_previously_persisted_cookies() {
        let dir = tempfile::tempdir().unwrap();
        let jar = CookieJar::new(dir.path());
        jar.save(
            "host.example",
            &[StoredCookie {
                name: "sid".into(),
                value: "abc123".into(),
                domain: "host.example".into(),
                path: "/".into(),
                expires: -1.0,
                http_only: false,
                secure: false,
                same_site: None,
            }],
        )
        .unwrap();
        assert_eq!(jar.load("host.example").len(), 1);

        jar.save("host.example", &[]).unwrap();
        assert!(jar.load("host.example").is_empty());
    }

    #[test]
    fn reconcile_keeps_site_and_loopback_and_drops_unrelated_third_party() {
        let make = |name: &str, domain: &str| StoredCookie {
            name: name.into(),
            value: "v".into(),
            domain: domain.into(),
            path: "/".into(),
            expires: -1.0,
            http_only: false,
            secure: false,
            same_site: None,
        };
        let captured = vec![
            make("own", ".host.example"),
            make("sub", "dl.host.example"),
            make("ad", "ads.example"),
            make("local", "127.0.0.1"),
        ];
        let kept = reconcile_for_site("host.example", &captured);
        let names: Vec<&str> = kept.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["own", "sub", "local"]);
    }

    #[test]
    fn late_capture_cannot_revive_deleted_session() {
        let dir = tempfile::tempdir().unwrap();
        let jar = CookieJar::new(dir.path());
        let other = CookieJar::new(dir.path());
        let site = "host.example";
        let stale = jar.begin_capture(site);
        let cookie =
            StoredCookie::from_cdp(&json!({"name":"sid","value":"old","domain":site,"path":"/"}))
                .unwrap();
        other.save("HOST.example", &[]).unwrap();
        jar.save_ordered(site, &[cookie], &stale).unwrap();
        assert!(jar.load(site).is_empty());
    }

    #[test]
    fn abandoned_pass_does_not_suppress_earlier_capture() {
        let dir = tempfile::tempdir().unwrap();
        let jar = CookieJar::new(dir.path());
        let site = "host.example";
        let first = jar.begin_capture(site);
        drop(jar.begin_capture(site));
        jar.save_ordered(site, &[], &first).unwrap();
        assert_eq!(std::fs::read(jar.path_for(site)).unwrap(), b"[]");
    }

    #[test]
    fn path_for_sanitizes_traversal() {
        let jar = CookieJar::new("/tmp/jar");
        let p = jar.path_for("../../etc/passwd");
        assert_eq!(p.parent(), Some(Path::new("/tmp/jar")));
    }
}
