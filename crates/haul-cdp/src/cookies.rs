//! Lightweight per-site JSON cookie persistence over CDP.
//!
//! Replaces heavy per-site Chromium `--user-data-dir` profile folders with
//! small JSON files loaded via `Network.setCookies` and saved via
//! `Network.getCookies` on each isolated `Target.createBrowserContext`.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::client::CdpSession;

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

    fn from_cdp(v: &Value) -> Option<Self> {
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

    /// Atomically writes non-expired cookies for `site`.
    pub fn save(&self, site: &str, cookies: &[StoredCookie]) -> std::io::Result<()> {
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
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &path)?;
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

    /// Captures all cookies currently held by `session` and saves them for `site`.
    pub async fn capture_from(
        &self,
        session: &CdpSession,
        site: &str,
    ) -> Result<Vec<StoredCookie>, String> {
        let reply = session.call("Network.getCookies", json!({})).await?;
        let cookies: Vec<StoredCookie> = reply
            .get("cookies")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(StoredCookie::from_cdp)
            .collect();
        if !cookies.is_empty() {
            self.save(site, &cookies)
                .map_err(|e| format!("saving cookies for {site}: {e}"))?;
        }
        Ok(cookies)
    }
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
    fn path_for_sanitizes_traversal() {
        let jar = CookieJar::new("/tmp/jar");
        let p = jar.path_for("../../etc/passwd");
        assert_eq!(p.parent(), Some(Path::new("/tmp/jar")));
    }
}
