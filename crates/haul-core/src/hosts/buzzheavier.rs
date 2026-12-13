//! buzzheavier: the download endpoint answers an htmx request with the file's
//! address in `hx-redirect` (or `Location`).

use std::collections::BTreeMap;

use reqwest::header::{LOCATION, REFERER};

use super::{Cx, Entry, ResolveError};

pub(super) async fn resolve(cx: &Cx<'_>, url: &str) -> Result<Vec<Entry>, ResolveError> {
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
    let (status, headers) = if super::generic::challenged(r.headers()) {
        match super::impersonate::get_no_redirect(
            cx.http.proxy.as_deref(),
            &endpoint,
            &[("HX-Request", "true"), ("Referer", url)],
        )
        .await
        {
            Some(imp) if !super::generic::challenged(&imp.headers) => {
                cx.http.gates_on_handshake(&endpoint);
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
        url: location,
        headers: BTreeMap::from([("Referer".into(), url.to_string())]),
        ..Entry::default()
    }])
}
