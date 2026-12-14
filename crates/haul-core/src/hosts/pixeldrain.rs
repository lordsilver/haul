//! pixeldrain: public API for files (`/u/ID`), lists (`/l/ID`), and shared
//! filesystem entries (`/d/ID[/path]`), with an optional API key.

use std::{collections::BTreeMap, sync::LazyLock};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use regex::Regex;
use serde::Deserialize;

use super::{Algo, Checksum, Cx, Entry, Probed, ResolveError};

static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/(u|l)/([\w-]+)").unwrap());

#[derive(Deserialize)]
struct File {
    id: Option<String>,
    name: String,
    size: u64,
    /// Non-empty when the host wants a captcha first, such as
    /// `file_rate_limited_captcha_required`.
    #[serde(default)]
    availability: String,
    /// In file info; list entries may leave it out.
    #[serde(default)]
    hash_sha256: Option<String>,
}

impl File {
    fn checksum(&self) -> Option<Checksum> {
        Checksum::from_hex(Algo::Sha256, self.hash_sha256.as_deref()?)
    }
}

#[derive(Deserialize)]
struct List {
    files: Vec<File>,
}

#[derive(Deserialize)]
struct FsStat {
    #[serde(default)]
    path: Vec<FsNode>,
    #[serde(default)]
    base_index: usize,
    #[serde(default)]
    children: Vec<FsNode>,
}

#[derive(Deserialize)]
struct FsNode {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    file_size: Option<u64>,
    #[serde(default)]
    sha256_sum: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    abuse_type: String,
}

impl FsNode {
    fn checksum(&self) -> Option<Checksum> {
        Checksum::from_hex(Algo::Sha256, self.sha256_sum.as_deref()?)
    }
}

/// The filesystem path after `/d/`, preserving already-encoded segments.
fn filesystem_path(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let rest = parsed.path().strip_prefix("/d/")?.trim_matches('/');
    if rest.is_empty() || rest.split('/').any(|seg| !super::safe_path_segment(seg)) {
        return None;
    }
    Some(rest.to_string())
}

fn filesystem_download_url(base: &str, fs_path: &str, child: Option<&FsNode>) -> String {
    if let Some(node) = child {
        if let Some(id) = node.id.as_deref().filter(|s| super::safe_path_segment(s)) {
            return format!("{base}/api/filesystem/{id}?attach");
        }
        if let Ok(mut u) = url::Url::parse(&format!("{base}/api/filesystem/{fs_path}")) {
            if let Ok(mut segs) = u.path_segments_mut() {
                segs.push(&node.name);
            }
            u.set_query(Some("attach"));
            return u.to_string();
        }
    }
    format!("{base}/api/filesystem/{fs_path}?attach")
}

fn auth(cx: &Cx<'_>) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(key) = cx.cfg.account("pixeldrain_key") {
        headers.insert(
            "Authorization".into(),
            format!("Basic {}", STANDARD.encode(format!(":{key}"))),
        );
    }
    headers
}

fn request(
    cx: &Cx<'_>,
    url: String,
    headers: &BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    headers
        .iter()
        .fold(cx.http.client.get(url), |req, (k, v)| req.header(k, v))
}

pub(super) async fn resolve(cx: &Cx<'_>, url: &str) -> Result<Vec<Entry>, ResolveError> {
    let headers = auth(cx);
    let base = &cx.cfg.endpoints.pixeldrain;
    if let Some(fs_path) = filesystem_path(url) {
        let r = request(
            cx,
            format!("{base}/api/filesystem/{fs_path}?stat"),
            &headers,
        )
        .send()
        .await?;
        let stat: FsStat = super::api_json(r, "pixeldrain").await?;
        let node = stat
            .path
            .get(stat.base_index)
            .or_else(|| stat.path.last())
            .ok_or_else(|| ResolveError::failed("pixeldrain: empty filesystem response"))?;
        if !node.abuse_type.is_empty() {
            return Err(ResolveError::gone(format!(
                "pixeldrain: {}",
                node.abuse_type
            )));
        }
        if node.kind == "dir" {
            let entries: Vec<Entry> = stat
                .children
                .iter()
                .filter(|c| c.kind == "file" && c.abuse_type.is_empty())
                .map(|c| Entry {
                    url: filesystem_download_url(base, &fs_path, Some(c)),
                    name: (!c.name.is_empty()).then(|| c.name.clone()),
                    size: c.file_size,
                    headers: headers.clone(),
                    checksum: c.checksum(),
                    ..Entry::default()
                })
                .collect();
            if entries.is_empty() {
                return Err(ResolveError::gone(
                    "pixeldrain: shared directory holds no files",
                ));
            }
            return Ok(entries);
        }
        return Ok(vec![Entry {
            url: filesystem_download_url(base, &fs_path, None),
            name: (!node.name.is_empty()).then(|| node.name.clone()),
            size: node.file_size,
            headers,
            checksum: node.checksum(),
            ..Entry::default()
        }]);
    }
    let caps = LINK
        .captures(url)
        .ok_or_else(|| ResolveError::failed("bad pixeldrain url"))?;
    let id = &caps[2];
    if &caps[1] == "l" {
        let r = request(cx, format!("{base}/api/list/{id}"), &headers)
            .send()
            .await?;
        let list: List = super::api_json(r, "pixeldrain").await?;
        return Ok(list
            .files
            .into_iter()
            .filter_map(|f| {
                let checksum = f.checksum();
                Some(Entry {
                    url: format!("{base}/api/file/{}?download", f.id?),
                    name: Some(f.name),
                    size: Some(f.size),
                    headers: headers.clone(),
                    checksum,
                    ..Entry::default()
                })
            })
            .collect());
    }
    let r = request(cx, format!("{base}/api/file/{id}/info"), &headers)
        .send()
        .await?;
    let file: File = super::api_json(r, "pixeldrain").await?;
    if file.availability.contains("captcha") {
        return Err(ResolveError::person(format!(
            "pixeldrain: {}",
            file.availability
        )));
    }
    let checksum = file.checksum();
    Ok(vec![Entry {
        url: format!("{base}/api/file/{id}?download"),
        name: Some(file.name),
        size: Some(file.size),
        headers,
        checksum,
        ..Entry::default()
    }])
}

/// What pixeldrain says of the file at `url` before a download: its name,
/// size and checksum, or that it is gone (a 404 from its API: deleted).
pub(super) async fn look(cx: &Cx<'_>, url: &str) -> super::Look {
    let base = &cx.cfg.endpoints.pixeldrain;
    if let Some(fs_path) = filesystem_path(url) {
        let Ok(r) = request(
            cx,
            format!("{base}/api/filesystem/{fs_path}?stat"),
            &auth(cx),
        )
        .send()
        .await
        else {
            return super::Look::Unknown;
        };
        if matches!(r.status().as_u16(), 404 | 410) {
            return super::Look::Gone("pixeldrain: the file was deleted".into());
        }
        if r.status() != 200 {
            return super::Look::Unknown;
        }
        let Ok(stat) = r.json::<FsStat>().await else {
            return super::Look::Unknown;
        };
        let Some(node) = stat.path.get(stat.base_index).or_else(|| stat.path.last()) else {
            return super::Look::Unknown;
        };
        if !node.abuse_type.is_empty() {
            return super::Look::Gone(format!("pixeldrain: {}", node.abuse_type));
        }
        if node.kind == "file" && !node.name.is_empty() {
            return super::Look::Found(Probed {
                checksum: node.checksum(),
                name: node.name.clone(),
                size: node.file_size,
            });
        }
        return super::Look::Unknown;
    }
    let Some(caps) = LINK.captures(url).filter(|c| &c[1] == "u") else {
        return super::Look::Unknown;
    };
    let Ok(r) = request(cx, format!("{base}/api/file/{}/info", &caps[2]), &auth(cx))
        .send()
        .await
    else {
        return super::Look::Unknown;
    };
    if matches!(r.status().as_u16(), 404 | 410) {
        return super::Look::Gone("pixeldrain: the file was deleted".into());
    }
    if r.status() != 200 {
        return super::Look::Unknown;
    }
    match r.json::<File>().await {
        Ok(file) => super::Look::Found(Probed {
            checksum: file.checksum(),
            name: file.name,
            size: Some(file.size),
        }),
        Err(_) => super::Look::Unknown,
    }
}

/// The allowance of the address `cx` reaches pixeldrain from: 6 GB a day at
/// full speed, then 1 MiB/s, per its `/api/misc/rate_limits`.
pub(super) async fn allowance(cx: &Cx<'_>) -> Option<super::Allowance> {
    let base = &cx.cfg.endpoints.pixeldrain;
    let r = request(cx, format!("{base}/api/misc/rate_limits"), &auth(cx))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.json().await.ok()
}
