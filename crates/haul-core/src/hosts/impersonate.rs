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

type ClientKey = (Option<String>, bool, bool);

/// Cached impersonated clients keyed by `(proxy, follow_redirects, fresh)` so
/// TLS configs, root certs and HTTP/2 pools are reused across requests.
static CLIENTS: LazyLock<Mutex<HashMap<ClientKey, primp::Client>>> = LazyLock::new(Mutex::default);
const MAX_CACHED_CLIENTS: usize = 16;

/// Per-request deadline for quick metadata/HTML lookups.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);

/// `primp::ClientBuilder` defaults to a 30-second total request deadline that
/// aborts streaming file downloads mid-transfer. Use a long ceiling on the
/// client and rely on `read_timeout` for transfers, while lookups set
/// [`LOOKUP_TIMEOUT`] per request.
const STREAM_TIMEOUT_CEILING: Duration = Duration::from_secs(30 * 24 * 3600);

/// A response retrieved via Chrome 158 TLS/HTTP2 impersonation.
pub(super) struct Impersonated {
    pub status: u16,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

fn should_try(url: &str) -> bool {
    // Stand-ins are plain HTTP on this computer: never the real site.
    url.starts_with("https://") && super::stand_in().is_none()
}

fn safe_redirect_policy() -> primp::redirect::Policy {
    primp::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let started_local = attempt
            .previous()
            .first()
            .is_some_and(super::http::is_loopback_or_link_local);
        if !started_local && super::http::is_loopback_or_link_local(attempt.url()) {
            return attempt.error("refused redirect to local address");
        }
        attempt.follow()
    })
}

fn build_client(
    proxy: Option<&str>,
    follow_redirects: bool,
    fresh: bool,
) -> Result<primp::Client, String> {
    let mut b = primp::Client::builder()
        .impersonate(Impersonate::ChromeV158)
        .impersonate_os(primp::ImpersonateOS::Windows)
        .timeout(STREAM_TIMEOUT_CEILING)
        .connect_timeout(Duration::from_secs(if proxy.is_some() { 30 } else { 20 }))
        .read_timeout(Duration::from_secs(60));
    if !follow_redirects {
        b = b.redirect(primp::redirect::Policy::none());
    } else {
        b = b.redirect(safe_redirect_policy());
    }
    if fresh {
        b = b.pool_max_idle_per_host(0);
    }
    if let Some(proxy_url) = proxy {
        // Names resolved on the proxy, as Haul's own clients do.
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

fn cached_client(
    proxy: Option<&str>,
    follow_redirects: bool,
    fresh: bool,
) -> Result<primp::Client, String> {
    let key = (proxy.map(str::to_string), follow_redirects, fresh);
    if let Some(client) = crate::lock::held(&CLIENTS).get(&key).cloned() {
        return Ok(client);
    }
    let client = build_client(proxy, follow_redirects, fresh)?;
    let mut cache = crate::lock::held(&CLIENTS);
    if cache.len() >= MAX_CACHED_CLIENTS {
        cache.clear();
    }
    cache.insert(key, client.clone());
    Ok(client)
}

/// Sends `request` with a browser's TLS and HTTP/2 handshake, following
/// redirects, and gives the answer as reqwest's, so whatever reads answers
/// reads it unchanged (its body streams as it comes). `None` for a request
/// not to be sent so, or one that went nowhere.
pub(super) async fn send(
    proxy: Option<&str>,
    fresh: bool,
    request: &reqwest::Request,
) -> Option<reqwest::Response> {
    if !should_try(request.url().as_str()) {
        return None;
    }
    let client = cached_client(proxy, true, fresh).ok()?;
    let mut headers = request.headers().clone();
    // Let primp send the User-Agent that matches its Chrome 158 TLS and
    // Sec-CH-UA fingerprint rather than forwarding another browser's UA.
    headers.remove(reqwest::header::USER_AGENT);
    let resp = client
        .request(request.method().clone(), request.url().as_str())
        .headers(headers)
        .send()
        .await
        .ok()?;
    Some(as_reqwest(resp))
}

/// `resp`, primp's, as reqwest's.
fn as_reqwest(resp: primp::Response) -> reqwest::Response {
    use reqwest::ResponseBuilderExt;
    let url = resp.url().clone();
    let (parts, body) = http::Response::<primp::Body>::from(resp).into_parts();
    let mut answer = http::Response::builder()
        .status(parts.status)
        .version(parts.version)
        .url(url)
        .body(reqwest::Body::wrap(body))
        .expect("a status and version from a response make a response");
    *answer.headers_mut() = parts.headers;
    reqwest::Response::from(answer)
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
    let client = cached_client(proxy, false, false).ok()?;
    let mut req = client.get(url).timeout(LOOKUP_TIMEOUT);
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
    let client = cached_client(proxy, true, false).ok()?;
    let mut resp = client.get(url).timeout(LOOKUP_TIMEOUT).send().await.ok()?;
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
        assert!(build_client(None, true, false).is_ok());
        assert!(build_client(None, false, false).is_ok());
        assert!(build_client(None, true, true).is_ok());
    }

    /// primp's answer read as reqwest's: its status, headers, final address
    /// after a redirect, and body, chunk by chunk.
    #[tokio::test]
    async fn an_answer_reads_as_reqwests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for answer in [
                "HTTP/1.1 302 Found\r\nLocation: /file.bin\r\nContent-Length: 0\r\n\r\n".to_string(),
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-11/12\r\nContent-Length: 10\r\nContent-Disposition: attachment; filename=\"video.mkv\"\r\n\r\n0123456789".to_string(),
            ] {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await.unwrap();
                s.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        let client = primp::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .get(format!("http://127.0.0.1:{port}/start"))
            .send()
            .await
            .unwrap();
        let mut resp = as_reqwest(resp);
        assert_eq!(resp.status().as_u16(), 206);
        assert_eq!(resp.url().path(), "/file.bin");
        assert_eq!(resp.headers()["content-range"], "bytes 2-11/12");
        assert_eq!(
            super::super::disposition_name(resp.headers()).as_deref(),
            Some("video.mkv")
        );
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.unwrap() {
            body.extend_from_slice(&chunk);
        }
        assert_eq!(body, b"0123456789");
    }
}
