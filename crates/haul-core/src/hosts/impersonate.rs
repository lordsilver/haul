//! Browser TLS and HTTP/2 impersonation fast-path (`primp`, pure `rustls` +
//! `aws-lc-rs`).
//!
//! Used when plain `reqwest` receives a passive Cloudflare TLS/HTTP2
//! challenge (`cf-mitigated: challenge`) on `https://` URLs: retrying with a
//! genuine Chrome 158 JA4 + Akamai HTTP/2 handshake resolves hosts such as
//! `buzzheavier.com`, `fuckingfast.co`, and TLS-gated release posts in ~220 ms
//! without launching a browser. Local HTTP stand-in/test servers are never
//! retried here.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use primp::Impersonate;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

type ClientKey = (Option<String>, bool);

/// Cached impersonated clients keyed by `(proxy, follow_redirects)` so TLS
/// configs, root certs and HTTP/2 pools are reused across requests.
static CLIENTS: LazyLock<Mutex<HashMap<ClientKey, primp::Client>>> = LazyLock::new(Mutex::default);
const MAX_CACHED_CLIENTS: usize = 16;

/// A response retrieved via Chrome 158 TLS/HTTP2 impersonation.
pub(super) struct Impersonated {
    pub status: u16,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

fn should_try(url: &str) -> bool {
    url.starts_with("https://")
}

fn build_client(proxy: Option<&str>, follow_redirects: bool) -> Result<primp::Client, String> {
    let mut b = primp::Client::builder()
        .impersonate(Impersonate::ChromeV158)
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10));
    if !follow_redirects {
        b = b.redirect(primp::redirect::Policy::none());
    }
    if let Some(proxy_url) = proxy {
        let p = primp::Proxy::all(super::http::remote_dns(proxy_url)).map_err(|e| e.to_string())?;
        b = b.proxy(p);
    } else {
        b = b.no_proxy();
    }
    b.build().map_err(|e| e.to_string())
}

fn copy_headers(src: &primp::header::HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in src {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_str().as_bytes()),
            HeaderValue::from_bytes(v.as_bytes()),
        ) {
            out.append(name, val);
        }
    }
    out
}

fn cached_client(proxy: Option<&str>, follow_redirects: bool) -> Result<primp::Client, String> {
    let key = (proxy.map(str::to_string), follow_redirects);
    if let Some(client) = crate::lock::held(&CLIENTS).get(&key).cloned() {
        return Ok(client);
    }
    let client = build_client(proxy, follow_redirects)?;
    let mut cache = crate::lock::held(&CLIENTS);
    if cache.len() >= MAX_CACHED_CLIENTS {
        cache.clear();
    }
    cache.insert(key, client.clone());
    Ok(client)
}

/// Fetches `url` with Chrome 158 TLS/HTTP2 impersonation without following
/// redirects (for htmx/Location endpoints such as `buzzheavier`).
pub(super) async fn get_no_redirect(
    proxy: Option<&str>,
    url: &str,
    extra_headers: &[(&str, &str)],
) -> Option<Impersonated> {
    if !should_try(url) {
        return None;
    }
    let client = cached_client(proxy, false).ok()?;
    let mut req = client.get(url);
    for &(k, v) in extra_headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.ok()?;
    let status = resp.status().as_u16();
    let final_url = resp.url().to_string();
    let headers = copy_headers(resp.headers());
    Some(Impersonated {
        status,
        url: final_url,
        headers,
        body: Vec::new(),
    })
}

/// Fetches `url` with Chrome 158 TLS/HTTP2 impersonation, following redirects,
/// and reads up to `max_bytes` of the response body (for HTML link extraction
/// and file header checks).
pub(super) async fn get_follow(
    proxy: Option<&str>,
    url: &str,
    max_bytes: usize,
) -> Option<Impersonated> {
    if !should_try(url) {
        return None;
    }
    let client = cached_client(proxy, true).ok()?;
    let mut resp = client.get(url).send().await.ok()?;
    let status = resp.status().as_u16();
    let final_url = resp.url().to_string();
    let headers = copy_headers(resp.headers());
    // Only a page is read, and only its first `max_bytes`: a file behind
    // the check is never downloaded here.
    let mut body = Vec::new();
    if super::headers::is_html_type(&headers) {
        while body.len() < max_bytes {
            match resp.chunk().await {
                Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                _ => break,
            }
        }
        body.truncate(max_bytes);
    }
    Some(Impersonated {
        status,
        url: final_url,
        headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_non_https_and_builds_chrome_client() {
        assert!(!should_try("http://127.0.0.1:8080/page"));
        assert!(!should_try("http://site.localhost:8080/page"));
        assert!(should_try("https://site.example/page"));
        assert!(build_client(None, true).is_ok());
        assert!(build_client(None, false).is_ok());
    }
}
