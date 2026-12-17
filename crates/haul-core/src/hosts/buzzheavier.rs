//! buzzheavier: the download endpoint answers an htmx request with the file's
//! address in `hx-redirect` (or `Location`).

use std::collections::BTreeMap;

use reqwest::header::{ACCEPT_ENCODING, LOCATION, RANGE, REFERER};

use super::{Cx, Entry, Look, Probed, ResolveError};

fn file_id(url: &str) -> Result<&str, ResolveError> {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let trimmed = path.strip_suffix("/download").unwrap_or(path);
    let id = super::last_path_part(trimmed);
    if !super::safe_path_segment(id) {
        return Err(ResolveError::failed("buzzheavier: bad link id"));
    }
    Ok(id)
}

pub(super) async fn look(cx: &Cx<'_>, url: &str) -> Look {
    const PEEK: usize = 64 * 1024;
    let Ok(id) = file_id(url) else {
        return Look::Unknown;
    };
    let base = &cx.cfg.endpoints.buzzheavier;
    let page_url = format!("{base}/{id}");
    if let Ok(r) = cx
        .http
        .client
        .get(&page_url)
        .header(RANGE, format!("bytes=0-{}", PEEK - 1))
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
    {
        if matches!(r.status().as_u16(), 429 | 503) {
            return Look::Unknown;
        }
        if super::generic::challenged(r.status().as_u16(), r.headers()) {
            if let Some(imp) =
                super::impersonate::get_follow(cx.http.proxy.as_deref(), &page_url, PEEK).await
                && !super::generic::challenged(imp.status, &imp.headers)
            {
                if imp.status < 400 {
                    cx.http.gates_on_handshake(&page_url);
                }
                if matches!(imp.status, 429 | 503) {
                    return Look::Unknown;
                }
                if matches!(imp.status, 404 | 410) {
                    return Look::Gone("buzzheavier: the file was deleted".into());
                }
                if imp.status < 400
                    && super::is_html_type(&imp.headers)
                    && let Some(name) =
                        super::generic::named_in_title(&String::from_utf8_lossy(&imp.body))
                {
                    return Look::Found(Probed {
                        name,
                        size: None,
                        checksum: None,
                    });
                }
            }
        } else {
            let status = r.status().as_u16();
            if matches!(status, 404 | 410) {
                return Look::Gone("buzzheavier: the file was deleted".into());
            }
            if status < 400 && super::is_html_type(r.headers()) {
                let mut r = r;
                let mut buf = Vec::new();
                while buf.len() < PEEK {
                    match r.chunk().await {
                        Ok(Some(chunk)) => buf.extend_from_slice(&chunk),
                        _ => break,
                    }
                }
                buf.truncate(PEEK);
                if let Some(name) = super::generic::named_in_title(&String::from_utf8_lossy(&buf)) {
                    return Look::Found(Probed {
                        name,
                        size: None,
                        checksum: None,
                    });
                }
            }
        }
    }
    // Fall back to the lightweight htmx redirect endpoint: deleted files
    // return 404/410 here even when the landing page didn't say, and live
    // redirects often carry the filename in their URL.
    let endpoint = format!("{base}/{id}/download");
    let Ok(r) = cx
        .http
        .no_redirect
        .get(&endpoint)
        .header("HX-Request", "true")
        .header(REFERER, url)
        .send()
        .await
    else {
        return Look::Unknown;
    };
    if matches!(r.status().as_u16(), 429 | 503) {
        return Look::Unknown;
    }
    let (status, headers) = if super::generic::challenged(r.status().as_u16(), r.headers()) {
        match super::impersonate::get_no_redirect(
            cx.http.proxy.as_deref(),
            &endpoint,
            &[("HX-Request", "true"), ("Referer", url)],
        )
        .await
        {
            Some(imp) if !super::generic::challenged(imp.status, &imp.headers) => {
                if imp.status < 400 {
                    cx.http.gates_on_handshake(&endpoint);
                }
                (imp.status, imp.headers)
            }
            _ => return Look::Unknown,
        }
    } else {
        (r.status().as_u16(), r.headers().clone())
    };
    if matches!(status, 404 | 410) {
        return Look::Gone("buzzheavier: the file was deleted".into());
    }
    if matches!(status, 429 | 503) || status >= 400 {
        return Look::Unknown;
    }
    let location = [headers.get("hx-redirect"), headers.get(LOCATION)]
        .into_iter()
        .flatten()
        .find_map(|v| {
            v.to_str()
                .ok()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    if let Some(location) = location
        && let Ok(resolved) = url::Url::parse(base).and_then(|b| b.join(&location))
        && let Some(name) = super::guess_name(resolved.as_str())
    {
        return Look::Found(Probed {
            name,
            size: None,
            checksum: None,
        });
    }
    Look::Unknown
}

pub(super) async fn resolve(cx: &Cx<'_>, url: &str) -> Result<Vec<Entry>, ResolveError> {
    let id = file_id(url)?;
    let base = &cx.cfg.endpoints.buzzheavier;
    let endpoint = format!("{base}/{id}/download");
    let r = cx
        .http
        .no_redirect
        .get(&endpoint)
        .header("HX-Request", "true")
        .header(REFERER, url)
        .send()
        .await?;
    super::wait_429(&r, "buzzheavier", 120)?;
    // Cloudflare scores each request to the site: if plain rustls is
    // challenged, retry with Chrome 158 TLS/HTTP2 impersonation before
    // falling back to a browser pass.
    let (status, headers) = if super::generic::challenged(r.status().as_u16(), r.headers()) {
        match super::impersonate::get_no_redirect(
            cx.http.proxy.as_deref(),
            &endpoint,
            &[("HX-Request", "true"), ("Referer", url)],
        )
        .await
        {
            Some(imp) if !super::generic::challenged(imp.status, &imp.headers) => {
                if imp.status < 400 {
                    cx.http.gates_on_handshake(&endpoint);
                }
                (imp.status, imp.headers)
            }
            _ => return Err(super::generic::guarded_by(url, r).await),
        }
    } else {
        super::wait_from(&r, "buzzheavier", 120)?;
        (r.status().as_u16(), r.headers().clone())
    };
    if matches!(status, 429 | 503) {
        let seconds = super::retry_after(&headers, 120);
        return Err(ResolveError::Wait {
            seconds,
            message: format!("buzzheavier: {status} rate limited"),
        });
    }
    if matches!(status, 404 | 410) {
        return Err(ResolveError::gone("buzzheavier: the file was deleted"));
    }
    if status >= 500 {
        return Err(ResolveError::Network(format!("buzzheavier: HTTP {status}")));
    }
    let location = [headers.get("hx-redirect"), headers.get(LOCATION)]
        .into_iter()
        .flatten()
        .find_map(|v| {
            v.to_str()
                .ok()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let Some(location) = location else {
        return Err(ResolveError::person(
            "buzzheavier: no download link (file removed, or it needs a browser)",
        ));
    };
    let resolved = url::Url::parse(base)
        .and_then(|b| b.join(&location))
        .map_err(|_| ResolveError::failed("buzzheavier: invalid redirect URL"))?;
    let location = resolved.to_string();
    if !super::is_http(&location) {
        return Err(ResolveError::failed("buzzheavier: non-HTTP redirect URL"));
    }
    Ok(vec![Entry {
        name: super::guess_name(&location),
        url: location,
        headers: BTreeMap::from([("Referer".into(), url.to_string())]),
        ..Entry::default()
    }])
}
