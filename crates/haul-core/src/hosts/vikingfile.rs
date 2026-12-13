//! vikingfile: a file's page asks for a Cloudflare Turnstile check and, once
//! it passes, posts its token back to the page for the file's link. The
//! token is only minted on the host's own page, so a person's browser has
//! to show it: from most addresses the check passes by itself, from some
//! (VPNs, some mobile networks) it shows a box to tick. The desktop app
//! opens the page on its own, out of sight, takes the link the page
//! receives, and brings the window forward only when the box shows.
//!
//! `/api/check-file` says without a check whether a file is there, and its
//! name and size, so a gone file is not sent to a person and mirrors merge
//! before anyone opens a page.

use std::{
    collections::HashMap,
    sync::LazyLock,
    time::{Duration, Instant},
};

use regex::Regex;
use serde::Deserialize;

use super::{Cx, Entry, Look, Probed, ResolveError, retry_after};

/// The least time between two `check-file` lookups.
const SPACING: Duration = Duration::from_millis(400);

/// Maximum hashes accepted per `check-file` batch request (per API docs).
pub(crate) const BATCH_LIMIT: usize = 100;

const DELETED: &str = "vikingfile: the file was deleted";

static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/f/([A-Za-z0-9]+)").unwrap());

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    hash: Option<String>,
    exist: bool,
    #[serde(default)]
    name: String,
    size: Option<u64>,
}

async fn check_many(cx: &Cx<'_>, ids: &[&str]) -> Result<Vec<File>, ResolveError> {
    let base = &cx.cfg.endpoints.vikingfile;
    let form: Vec<(&str, &str)> = if ids.len() == 1 {
        vec![("hash", ids[0])]
    } else {
        ids.iter().map(|id| ("hash[]", *id)).collect()
    };
    // It turns away a burst (a wrapper's thirty parts looked up at once)
    // with 429, so lookups go one at a time and spaced out, and one turned
    // away waits as long as it is asked to before the next goes.
    let mut next = cx.tokens.vikingfile_next.lock().await;
    let mut tries = 0;
    let r = loop {
        if let Some(at) = *next {
            tokio::time::sleep_until(at.into()).await;
        }
        let r = cx
            .http
            .client
            .post(format!("{base}/api/check-file"))
            .form(&form)
            .send()
            .await;
        tries += 1;
        let now = Instant::now();
        *next = Some(now + SPACING);
        let r = r?;
        if r.status() != 429 {
            break r;
        }
        let seconds = retry_after(r.headers(), 2 << tries.min(4)).clamp(1, 30);
        *next = Some(now + Duration::from_secs(seconds));
        if tries == 5 {
            return Err(ResolveError::Wait {
                seconds: seconds.max(30),
                message: "vikingfile: too many requests".into(),
            });
        }
    };
    drop(next);
    if !r.status().is_success() {
        return Err(ResolveError::Network(format!(
            "vikingfile: check-file answered {}",
            r.status()
        )));
    }
    r.json()
        .await
        .map_err(|e| ResolveError::failed(format!("vikingfile: check-file: {e}")))
}

async fn check(cx: &Cx<'_>, url: &str) -> Result<File, ResolveError> {
    let id = super::link_id(&LINK, url, "vikingfile")?;
    check_many(cx, &[id.as_str()])
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| ResolveError::failed("vikingfile: check-file said nothing"))
}

fn look_of(file: File) -> Look {
    if !file.exist {
        return Look::Gone(DELETED.into());
    }
    if file.name.is_empty() {
        return Look::Unknown;
    }
    Look::Found(Probed {
        name: file.name,
        size: file.size,
        checksum: None,
    })
}

pub(crate) async fn look_batch(cx: &Cx<'_>, urls: &[&str]) -> Vec<Option<Look>> {
    let parsed: Vec<Option<String>> = urls
        .iter()
        .map(|u| super::link_id(&LINK, u, "vikingfile").ok())
        .collect();
    let ids: Vec<&str> = parsed.iter().filter_map(|id| id.as_deref()).collect();
    if ids.is_empty() {
        return vec![Some(Look::Unknown); urls.len()];
    }
    let Ok(files) = check_many(cx, &ids).await else {
        // Do not multiply a network failure or rate limit into N retries.
        return vec![Some(Look::Unknown); urls.len()];
    };
    if files.iter().any(|f| f.hash.is_some()) {
        let mut by_hash: HashMap<String, Look> = files
            .into_iter()
            .filter_map(|f| {
                let hash = f.hash.clone()?;
                Some((hash, look_of(f)))
            })
            .collect();
        return parsed
            .into_iter()
            .map(|id| match id {
                Some(h) => by_hash.remove(&h),
                None => Some(Look::Unknown),
            })
            .collect();
    }
    // Fallback if a mock omits `hash` and returns one entry per input in order.
    if files.len() == ids.len() {
        let mut iter = files.into_iter().map(look_of);
        return parsed
            .into_iter()
            .map(|id| match id {
                Some(_) => iter.next(),
                None => Some(Look::Unknown),
            })
            .collect();
    }
    vec![None; urls.len()]
}

pub(super) async fn resolve(cx: &Cx<'_>, url: &str) -> Result<Vec<Entry>, ResolveError> {
    if !check(cx, url).await?.exist {
        return Err(ResolveError::gone(DELETED));
    }
    Err(ResolveError::person(
        "vikingfile wants its Cloudflare check passed in a browser: the desktop app does it on its own and shows the page only if it wants a box ticked",
    ))
}

pub(super) async fn look(cx: &Cx<'_>, url: &str) -> Look {
    match check(cx, url).await {
        Ok(file) if file.exist => Look::Found(Probed {
            name: file.name,
            size: file.size,
            checksum: None,
        }),
        Ok(_) => Look::Gone(DELETED.into()),
        Err(_) => Look::Unknown,
    }
}
