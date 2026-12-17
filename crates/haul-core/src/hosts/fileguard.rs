//! fileguard.cc: a wrapper page (a "vault") that lists a set of files on
//! many hosts behind an ALTCHA proof of work. That gate asks for no person —
//! the challenge is a hash (SHA-256 today) the client can search — so one
//! solve here yields every link at once.

use std::{
    collections::HashSet,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

use base64::Engine as _;
use regex::Regex;
use reqwest::header::REFERER;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};

use super::{
    Cx, Listed, ResolveError, StopOnDrop, Unwrapped, gone_or_broken, group_listed,
    html_links::VaultLink, page_text, rate_limited,
};

/// One vault at a time: a burst of solves from one address is refused, and
/// a session that has passed a vault's gate is shown its links straight away.
static SOLVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

static CSRF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"name="csrf_token"\s+value="([^"]+)""#).unwrap());
/// Where the page's widget fetches its challenge.
static CHALLENGE_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<altcha-widget\s[^>]*challengeurl="([^"]+)""#).unwrap());
/// The vault's name, above its links.
static TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)class="folder-title"[^>]*>\s*<h1[^>]*>(.*?)</h1>"#).unwrap()
});
/// The proof-of-work challenge, as the page's `altcha_challenge.php` sends it.
#[derive(Deserialize)]
struct Challenge {
    algorithm: String,
    challenge: String,
    salt: String,
    #[serde(rename = "maxNumber")]
    max_number: u64,
    #[serde(default)]
    signature: String,
}

/// The solved challenge; base64 of this JSON goes to the page as `altcha`.
#[derive(Serialize)]
struct Solution<'a> {
    algorithm: &'a str,
    challenge: &'a str,
    number: u64,
    salt: &'a str,
    signature: &'a str,
}

/// The number whose hash of `salt + number` is `challenge`, searched up to
/// `max_number` unless `stop` is set first.
fn solve<D: Digest + Clone>(
    salt: &str,
    challenge: &[u8],
    max_number: u64,
    stop: &AtomicBool,
) -> Option<u64> {
    let mut salted = D::new();
    salted.update(salt.as_bytes());
    let mut buf = [0u8; 20];
    (0..=max_number)
        .take_while(|number| !number.is_multiple_of(4096) || !stop.load(Ordering::Relaxed))
        .find(|&number| {
            // Format `u64` in decimal onto the stack to avoid a heap allocation per hash.
            let mut n = number;
            let mut i = buf.len();
            loop {
                i -= 1;
                buf[i] = b'0' + (n % 10) as u8;
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            let mut hash = salted.clone();
            hash.update(&buf[i..]);
            hash.finalize()[..] == *challenge
        })
}

/// The search for the algorithm a challenge names; ALTCHA's are spelled
/// `SHA-256` and the like.
type Search = fn(&str, &[u8], u64, &AtomicBool) -> Option<u64>;

fn search_for(algorithm: &str) -> Option<Search> {
    match algorithm.to_ascii_uppercase().as_str() {
        "SHA-256" => Some(solve::<Sha256>),
        "SHA-512" => Some(solve::<Sha512>),
        _ => None,
    }
}

/// `hex` as bytes, when it is hexadecimal.
fn unhex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

/// The links on the solved page, in order, with any per-link label and size
/// shown beside them, without the site's navigation.
fn target_entries(html: &str) -> Vec<VaultLink> {
    let mut seen = HashSet::new();
    super::html_links::vault_links(html)
        .into_iter()
        .map(|mut entry| {
            if entry.url.starts_with("//") {
                entry.url = format!("https:{}", entry.url);
            }
            entry
        })
        .filter(|entry| super::is_http(&entry.url) && seen.insert(entry.url.clone()))
        .collect()
}

/// Builds `Unwrapped` from a solved vault page: preserves raw labels/sizes in
/// `listing`, validates labels through `hint_labels`, and merges named entries
/// whose listed sizes agree.
fn unwrap_page(html: &str, entries: Vec<VaultLink>) -> Unwrapped {
    let raw_labels: Vec<Option<String>> = entries.iter().map(|e| e.label.clone()).collect();
    let names = super::names::hint_labels(raw_labels);
    let listing: Vec<Listed> = entries
        .iter()
        .enumerate()
        .map(|(at, e)| Listed {
            urls: vec![e.url.clone()],
            at: at as u32 + 1,
            label: e.label.clone(),
            listed_size: e.listed_size,
            listed_alive: None,
        })
        .collect();
    let grouped = entries
        .into_iter()
        .zip(names)
        .map(|(e, name)| (e.url, name, e.listed_size))
        .collect();
    Unwrapped {
        title: title(html),
        files: group_listed(grouped),
        listing,
        ..Unwrapped::default()
    }
}

#[cfg(test)]
fn target_links(html: &str) -> Vec<String> {
    target_entries(html).into_iter().map(|e| e.url).collect()
}

/// The vault a link points at: every `/<vault>/<host>` link of one vault
/// shows the same page, the host only choosing where it scrolls to.
pub(super) fn key(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let vault = url.path_segments()?.find(|s| !s.is_empty())?;
    Some(format!("fileguard.cc/{vault}"))
}

/// The vault's name, as its page shows it.
fn title(html: &str) -> Option<String> {
    page_text(&TITLE.captures(html)?[1])
}

pub(super) async fn unwrap(cx: &Cx<'_>, url: &str) -> Result<Unwrapped, ResolveError> {
    let base = &cx.cfg.endpoints.fileguard;
    let path = url::Url::parse(url)
        .ok()
        .map(|u| u.path().to_string())
        .filter(|path| path.len() > 1)
        .ok_or_else(|| ResolveError::failed("bad fileguard url"))?;
    let page = format!("{base}{path}");
    let _one_at_a_time = SOLVING.lock().await;
    let r = cx.http.client.get(&page).send().await?;
    rate_limited(&r)?;
    gone_or_broken(&r)?;
    let status = r.status().as_u16();
    if status >= 400 {
        return Err(ResolveError::person(format!(
            "fileguard.cc answered HTTP {status}; open the page"
        )));
    }
    let html = super::read_text_bounded(r, super::HTML_LIMIT).await?;
    // A session that passed this vault's gate before is shown its links.
    let shown = target_entries(&html);
    if !shown.is_empty() {
        return Ok(unwrap_page(&html, shown));
    }
    let Some(csrf) = CSRF.captures(&html).map(|c| c[1].to_string()) else {
        return Err(ResolveError::person(
            "fileguard.cc answered without its proof-of-work form; open the page",
        ));
    };
    // Where the page's own widget asks, constrained to the same origin, else the default endpoint.
    let challenge_url = CHALLENGE_URL
        .captures(&html)
        .and_then(|c| {
            let parsed = url::Url::parse(&page).ok()?;
            let joined = parsed.join(&c[1].replace("&amp;", "&")).ok()?;
            super::same_origin(&page, &joined).then_some(joined)
        })
        .map_or_else(|| format!("{base}/altcha_challenge.php"), String::from);
    let r = cx
        .http
        .client
        .get(challenge_url)
        .header(REFERER, &page)
        .send()
        .await?;
    rate_limited(&r)?;
    gone_or_broken(&r)?;
    let status = r.status().as_u16();
    if status >= 400 {
        return Err(ResolveError::person(format!(
            "fileguard.cc challenge answered HTTP {status}; open the page"
        )));
    }
    let bytes = super::read_bounded(r, super::JSON_LIMIT).await?;
    let challenge: Challenge = match serde_json::from_slice(&bytes) {
        Ok(challenge) => challenge,
        // A page where the challenge should be, a browser check say.
        Err(_) => {
            return Err(ResolveError::person(
                "fileguard.cc answered without its proof-of-work challenge; open the page",
            ));
        }
    };
    // A challenge Haul cannot work is still one a browser can.
    let unsolved = |why: &str| {
        ResolveError::person(format!("fileguard.cc's proof of work {why}; open the page"))
    };
    let Some(search) = search_for(&challenge.algorithm) else {
        return Err(unsolved(&format!(
            "uses {}, which Haul does not do",
            challenge.algorithm
        )));
    };
    let Some(target) = unhex(&challenge.challenge) else {
        return Err(unsolved("is not hexadecimal"));
    };
    const MAX_POW_ITERATIONS: u64 = 10_000_000;
    if challenge.max_number > MAX_POW_ITERATIONS {
        return Err(unsolved("asks for too many iterations"));
    }
    let (_one_at_a_time, number) = {
        let (salt, max) = (challenge.salt.clone(), challenge.max_number);
        let stop = Arc::new(AtomicBool::new(false));
        // Dropping this resolve (the download paused or removed) stops the
        // search as well; the host decides how long it may be.
        let _stop = StopOnDrop(stop.clone());
        // The search is CPU work with no await in it: keep it off the reactor.
        // Keep the site lock through physical worker exit on cancellation,
        // and return it for the rest of the session on normal completion.
        let (guard, result) = tokio::task::spawn_blocking(move || {
            (_one_at_a_time, search(&salt, &target, max, &stop))
        })
        .await
        .map_err(|e| ResolveError::failed(e.to_string()))?;
        (
            guard,
            result.ok_or_else(|| unsolved("has no answer Haul can find"))?,
        )
    };
    let solution = Solution {
        algorithm: &challenge.algorithm,
        challenge: &challenge.challenge,
        number,
        salt: &challenge.salt,
        signature: &challenge.signature,
    };
    let payload = base64::engine::general_purpose::STANDARD
        .encode(serde_json::to_string(&solution).map_err(|e| ResolveError::failed(e.to_string()))?);
    let r = cx
        .http
        .client
        .post(&page)
        .header(REFERER, &page)
        .form(&[("csrf_token", csrf), ("altcha", payload)])
        .send()
        .await?;
    rate_limited(&r)?;
    gone_or_broken(&r)?;
    let status = r.status().as_u16();
    if status >= 400 {
        // Seen as 403 when many solves came at once: worth another try later,
        // not a page for a person.
        return Err(ResolveError::Network(format!(
            "refused the solve (HTTP {status})"
        )));
    }
    let solved = super::read_text_bounded(r, super::HTML_LIMIT).await?;
    let entries = target_entries(&solved);
    if entries.is_empty() {
        return Err(ResolveError::failed(
            "solved without links (expired, or the page changed)",
        ));
    }
    Ok(unwrap_page(&solved, entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest<D: Digest>(salt: &str, number: u64) -> Vec<u8> {
        let mut hash = D::new();
        hash.update(salt.as_bytes());
        hash.update(number.to_string().as_bytes());
        hash.finalize().to_vec()
    }

    #[test]
    fn proof_of_work_finds_the_number() {
        let salt = "cc348abfe0f7d4fded4b8dba?expires=1792121341";
        let number = 13186;
        let go = AtomicBool::new(false);
        let challenge = digest::<Sha256>(salt, number);
        assert_eq!(
            solve::<Sha256>(salt, &challenge, 180_000, &go),
            Some(number)
        );
        assert_eq!(solve::<Sha256>(salt, &challenge, number - 1, &go), None);
        assert_eq!(solve::<Sha256>(salt, &[0; 32], 100, &go), None);
        // The algorithm the challenge names.
        let sha512 = search_for("SHA-512").unwrap();
        assert_eq!(
            sha512(salt, &digest::<Sha512>(salt, number), 180_000, &go),
            Some(number)
        );
        assert!(search_for("SHA-1").is_none());
        // A search told to stop gives up, however far it may go.
        let stop = AtomicBool::new(true);
        assert_eq!(solve::<Sha256>(salt, &challenge, u64::MAX, &stop), None);
        assert_eq!(unhex("0aFf"), Some(vec![0x0a, 0xff]));
        assert_eq!(unhex("0a0"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn a_vault_is_one_key_and_has_a_title() {
        for url in [
            "https://fileguard.cc/0a1b2c3d4e/mega",
            "https://www.fileguard.cc/0a1b2c3d4e/transfer?x=1",
            "https://fileguard.cc/0a1b2c3d4e",
        ] {
            assert_eq!(
                key(url).as_deref(),
                Some("fileguard.cc/0a1b2c3d4e"),
                "{url}"
            );
        }
        assert_eq!(key("https://fileguard.cc/"), None);
        assert_eq!(
            title(r#"<div class="folder-title"><h1>Other.Set &amp; more</h1></div>"#).as_deref(),
            Some("Other.Set & more")
        );
        assert_eq!(title("<h1>Elsewhere</h1>"), None);
    }

    #[test]
    fn plain_list_items_are_targets_too() {
        let html = r#"<a href="https://ads.example/banner">Ad</a>
            <ul class="list-group">
              <li class="list-group-item"> <a href="https://1fichier.com/?abc&amp;af=12">1</a></li>
              <li class="list-group-item"><a href='https://1fichier.com/?def'>2</a></li>
              <li class="list-group-item"><a href="/login">Login</a></li>
            </ul>"#;
        assert_eq!(
            target_links(html),
            [
                "https://1fichier.com/?abc&af=12",
                "https://1fichier.com/?def"
            ]
        );
    }

    #[test]
    fn nested_vault_links_keep_order_and_ignore_commented_entries() {
        let html = r#"<li class='list-group-item'><span>
            <a href=//files.example/one>first</a></span></li>
            <!-- <a class='target-link' href='https://stale.example/old'>old</a> -->
            <a class='target-link' data-url="https://files.example/two">second</a>"#;
        assert_eq!(
            target_links(html),
            ["https://files.example/one", "https://files.example/two"]
        );
    }

    #[test]
    fn links_are_the_target_anchors() {
        let html = r#"
            <a class="nav-link" href="/login.php">Login</a>
            <div class="link-group" data-host="1fichier.com">
              <a class="target-link" href="https://1fichier.com/?a1b2c3d4e5f6g7h8i9j0&amp;af=12345">one</a>
            </div>
            <div class="link-group" data-host="pixeldrain.com">
              <a class="target-link" href="https://pixeldrain.com/u/AbCd1234">two</a>
              <a class="target-link" href="https://pixeldrain.com/u/AbCd1234">same again</a>
            </div>
        "#;
        assert_eq!(
            target_links(html),
            [
                "https://1fichier.com/?a1b2c3d4e5f6g7h8i9j0&af=12345",
                "https://pixeldrain.com/u/AbCd1234"
            ]
        );
        assert!(target_links("<a href=\"https://x.example/\">x</a>").is_empty());
    }

    #[test]
    fn vault_table_metadata_merges_named_entries_and_keeps_size_mismatches_apart() {
        let html = r#"
            <div class="folder-title"><h1>Example.Set</h1></div>
            <ul class="list-group">
              <li class="list-group-item">
                <span>Example.Set.part1.rar</span>
                <span class="badge">4.50 GB</span>
                <a class="target-link" href="https://pixeldrain.com/u/pd01">Download</a>
              </li>
              <li class="list-group-item">
                <span>Example.Set.part2.rar</span>
                <span class="badge">2.00 GB</span>
                <a class="target-link" href="https://pixeldrain.com/u/pd02">Download</a>
              </li>
              <li class="list-group-item">
                <a class="target-link" href="https://buzzheavier.com/bh01" title="Example.Set.part1.rar" data-size="4.50 GB">Open</a>
              </li>
              <li class="list-group-item">
                <a class="target-link" href="https://buzzheavier.com/bh02" data-filename="Example.Set.part1.rar" data-size="2.00 GB">Open</a>
              </li>
              <li class="list-group-item">
                <a class="target-link" href="https://freedl.ink/fd01">1</a>
              </li>
            </ul>
        "#;
        let entries = target_entries(html);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].label.as_deref(), Some("Example.Set.part1.rar"));
        assert!(entries[0].listed_size.is_some());
        assert_eq!(entries[4].label, None);

        let unwrapped = unwrap_page(html, entries);
        assert_eq!(unwrapped.listing.len(), 5);
        // pd01 + bh01 share name and compatible 4.50 GB size -> merged into one Entry.
        let part1 = unwrapped
            .files
            .iter()
            .find(|e| e.url == "https://pixeldrain.com/u/pd01")
            .unwrap();
        assert_eq!(part1.name.as_deref(), Some("Example.Set.part1.rar"));
        assert_eq!(part1.mirrors, ["https://buzzheavier.com/bh01"]);
        // bh02 claimed part1.rar at 2.00 GB (mismatched listed_size) -> NOT merged into part1!
        assert!(
            !part1
                .mirrors
                .iter()
                .any(|m| m == "https://buzzheavier.com/bh02")
        );
        assert!(
            unwrapped
                .files
                .iter()
                .any(|e| e.url == "https://buzzheavier.com/bh02")
        );
        // Anonymous freedl link stays ungrouped with name = None.
        let anon = unwrapped
            .files
            .iter()
            .find(|e| e.url == "https://freedl.ink/fd01")
            .unwrap();
        assert_eq!(anon.name, None);
        assert!(anon.mirrors.is_empty());
    }
}
