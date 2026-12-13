//! Public Google Drive file viewers. Read the metadata the page provides,
//! without running page scripts or manufacturing confirmation parameters.
use serde_json::Value;
use url::Url;

use super::{Cx, Entry, Look, Probed, ResolveError, rate_limited};

pub(super) fn id(link: &str) -> Option<String> {
    let url = Url::parse(link).ok()?;
    let mut path = url.path_segments()?;
    if path.next()? != "file" || path.next()? != "d" {
        return None;
    }
    let id = path.next()?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        || !matches!(path.next(), None | Some("" | "view" | "preview"))
        || path.next().is_some()
    {
        return None;
    }
    Some(id.to_owned())
}

struct Viewer {
    info: Probed,
    download: Option<String>,
}

/// This array is part of the viewer, not a versioned API. Require the
/// viewer URL itself to agree with the requested ID before using its
/// name or size. A missing field is not evidence that a file is gone.
fn metadata(page: &str, expected: &str) -> Option<Viewer> {
    page.split("itemJson:").skip(1).find_map(|tail| {
        let data = serde_json::Deserializer::from_str(tail.trim_start())
            .into_iter::<Value>()
            .next()?
            .ok()?;
        let viewer = Url::parse(data[16].as_str()?).ok()?;
        if viewer.host_str() != Some("drive.google.com")
            || id(viewer.as_str()).as_deref() != Some(expected)
        {
            return None;
        }
        let name = data[1].as_str()?.trim();
        if name.is_empty() {
            return None;
        }
        let bytes = &data[25][2];
        let size = bytes.as_u64().or_else(|| bytes.as_str()?.parse().ok());
        let download = data[18]
            .as_str()
            .and_then(|v| Url::parse(v).ok())
            .filter(|url| {
                let mut ids = url.query_pairs().filter(|(k, _)| k == "id");
                url.scheme() == "https"
                    && url.host_str() == Some("drive.usercontent.google.com")
                    && url.port().is_none()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && matches!(url.path(), "/uc" | "/download")
                    && ids.next().is_some_and(|(_, v)| v == expected)
                    && ids.next().is_none()
                    && url
                        .query_pairs()
                        .any(|(k, v)| k == "export" && v == "download")
            });
        Some(Viewer {
            info: Probed {
                name: name.into(),
                size,
                checksum: None,
            },
            download: download.map(String::from),
        })
    })
}

async fn viewer(cx: &Cx<'_>, link: &str) -> Result<Viewer, ResolveError> {
    let expected = id(link).ok_or_else(|| ResolveError::failed("invalid Drive file link"))?;
    let mut r = cx.http.client.get(link).send().await?;
    rate_limited(&r)?;
    super::gone_or_broken(&r)?;
    if !r.status().is_success()
        || !super::is_html_type(r.headers())
        || super::host_of(&super::real(r.url().as_str())) != "drive.google.com"
    {
        return Err(ResolveError::person(
            "Google Drive needs access to this file. Open the viewer.",
        ));
    }
    let mut page = Vec::new();
    const LIMIT: usize = 1024 * 1024;
    while page.len() < LIMIT {
        let Some(chunk) = r.chunk().await? else { break };
        page.extend_from_slice(&chunk[..chunk.len().min(LIMIT - page.len())]);
    }
    metadata(&String::from_utf8_lossy(&page), &expected).ok_or_else(|| {
        ResolveError::person("Google Drive did not show the file details. Open the viewer.")
    })
}

pub(super) async fn prepare(cx: &Cx<'_>, url: &str) -> (Look, Option<Result<Entry, ResolveError>>) {
    match viewer(cx, url).await {
        Ok(viewer) => (Look::Found(viewer.info.clone()), Some(viewer.entry())),
        Err(e @ ResolveError::NeedsUser(..)) => (Look::Unknown, Some(Err(e))),
        Err(e) => (super::look_from(Err(e)), None),
    }
}

pub(super) async fn look(cx: &Cx<'_>, url: &str) -> Look {
    match viewer(cx, url).await {
        Ok(viewer) => Look::Found(viewer.info),
        Err(e) => super::look_from(Err(e)),
    }
}

pub(super) async fn resolve(cx: &Cx<'_>, url: &str) -> Result<Vec<Entry>, ResolveError> {
    Ok(vec![viewer(cx, url).await?.entry()?])
}

impl Viewer {
    fn entry(self) -> Result<Entry, ResolveError> {
        let url = self.download.ok_or_else(|| {
            ResolveError::person(
                "Google Drive did not offer this file for download. Open the viewer.",
            )
        })?;
        Ok(Entry {
            url,
            name: Some(self.info.name),
            size: self.info.size,
            ..Entry::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn example(download: &str) -> String {
        let mut data = vec![Value::Null; 26];
        data[1] = json!("Example.part01.rar");
        data[16] = json!("https://drive.google.com/file/d/abc123/view");
        data[18] = json!(download);
        data[25] = json!([null, null, "8589934592"]);
        format!(
            "<script>window.viewerData = {{itemJson: {}, other: 1}};</script>",
            json!(data)
        )
    }

    #[test]
    fn public_file_matches_the_viewer_and_download_ids() {
        let link = "https://drive.usercontent.google.com/uc?id=abc123&export=download";
        let html = example(link).replace('=', "\\u003d");
        let file = metadata(&html, "abc123").unwrap().entry().unwrap();
        assert_eq!(file.name.as_deref(), Some("Example.part01.rar"));
        assert_eq!(file.size, Some(8_589_934_592));
        assert_eq!(file.url, link);
        assert!(metadata(&html, "other").is_none());
        assert!(metadata("<title>Request access</title>", "abc123").is_none());
        assert!(super::super::tells_size(
            "https://drive.google.com/file/d/abc123/view?usp=sharing"
        ));
        assert!(super::super::walks(
            "https://drive.google.com/drive/folders/abc123"
        ));
    }

    #[test]
    fn no_file_link_when_metadata_is_missing_or_points_elsewhere() {
        for value in [
            "",
            "https://ads.example/uc?id=abc123&export=download",
            "https://drive.usercontent.google.com/uc?id=abc123&id=other&export=download",
            "https://drive.usercontent.google.com/uc?id=other&export=download",
        ] {
            let info = metadata(&example(value), "abc123").unwrap();
            assert!(matches!(info.entry(), Err(ResolveError::NeedsUser(..))));
        }
    }
}
