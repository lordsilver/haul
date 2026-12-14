//! 1fichier: the API with the user's key, or one free attempt that honours
//! the host's own cooldown and stops at its captcha.
//!
//! Its link checker (`/check_links.pl`, no key) says whether a file is there,
//! and its name and size, so a deleted file fails before anyone is sent to
//! its page and mirrors merge before anything downloads.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::{Cx, Entry, Look, Probed, ResolveError, domain_of};

static OK_LINK: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        Regex::new(r#"href="(https?://[^"]+)"[^>]*class="ok btn-general"#).unwrap(),
        Regex::new(r#"class="ok btn-general[^>]*href="(https?://[^"]+)""#).unwrap(),
    ]
});
static WAIT: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        Regex::new(r"wait (\d+) min").unwrap(),
        Regex::new(r"(\d+) minutes?").unwrap(),
    ]
});

/// The link without its fragment or affiliate parameter, keeping 1fichier's
/// bare `?ID` form.
fn clean(url: &str) -> String {
    let url = url.split_once('#').map_or(url, |(head, _)| head);
    match url.split_once('?') {
        Some((base, query)) => {
            let kept: Vec<&str> = query
                .split('&')
                .filter(|p| *p != "af" && !p.starts_with("af="))
                .collect();
            if kept.is_empty() {
                base.to_string()
            } else {
                format!("{base}?{}", kept.join("&"))
            }
        }
        None => url.to_string(),
    }
}

/// The file's id: the query's first parameter, or the old `ID.1fichier.com`
/// form's subdomain.
fn file_id(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let from_query = u.query().and_then(|q| {
        q.split('&')
            .find(|p| !p.is_empty() && *p != "af" && !p.starts_with("af="))
            .and_then(|p| p.split('=').next())
            .map(str::to_string)
    });
    from_query.or_else(|| {
        domain_of(url)
            .strip_suffix(".1fichier.com")
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

/// What the link checker says of a file.
#[derive(Debug, PartialEq)]
enum Checked {
    Found {
        name: String,
        size: u64,
    },
    Gone,
    /// Private or behind a password: there, but nothing more is said.
    Private,
}

/// The checker's line for file `id`: `link;name;size`, or `link;;;NOT FOUND`
/// (also `BAD LINK`, `PRIVATE`). Names may hold `;`, so the size is taken
/// after the last `;`.
fn parse_check(answer: &str, id: &str) -> Option<Checked> {
    // A shorter ID can occur in a different link or even in a file name.
    let line = answer.lines().map(str::trim).find(|line| {
        line.split_once(';')
            .and_then(|(link, _)| file_id(link))
            .as_deref()
            == Some(id)
    })?;
    parse_result(line.split_once(';')?.1)
}

fn parse_result(rest: &str) -> Option<Checked> {
    match rest {
        ";;NOT FOUND" | ";;BAD LINK" => return Some(Checked::Gone),
        ";;PRIVATE" => return Some(Checked::Private),
        _ => {}
    }
    let (name, size) = rest.rsplit_once(';')?;
    if name.is_empty() {
        return None;
    }
    Some(Checked::Found {
        name: name.to_string(),
        size: size.parse().ok()?,
    })
}

/// The checker accepts repeated links[] fields. Its order is independent
/// of the wrapper's and it may omit an entry.
async fn checker(cx: &Cx<'_>, urls: &[&str]) -> Option<String> {
    let site = &cx.cfg.endpoints.onefichier_site;
    let form: Vec<_> = urls.iter().map(|url| ("links[]", clean(url))).collect();
    let r = cx
        .http
        .client
        .post(format!("{site}/check_links.pl"))
        .form(&form)
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    super::read_text_bounded(r, super::HTML_LIMIT).await.ok()
}

async fn check(cx: &Cx<'_>, url: &str) -> Option<Checked> {
    let id = file_id(url)?;
    parse_check(&checker(cx, &[url]).await?, &id)
}

pub(crate) async fn look_batch(cx: &Cx<'_>, urls: &[&str]) -> Vec<Option<Look>> {
    let Some(answer) = checker(cx, urls).await else {
        // Do not multiply a network failure or rate limit into N retries.
        return vec![Some(Look::Unknown); urls.len()];
    };
    batch_results(&answer, urls)
}

fn batch_results(answer: &str, urls: &[&str]) -> Vec<Option<Look>> {
    let checked: std::collections::HashMap<_, _> = answer
        .lines()
        .filter_map(|line| {
            let (link, rest) = line.trim().split_once(';')?;
            Some((file_id(link)?, as_look(Some(parse_result(rest)?))))
        })
        .collect();
    let results: Vec<_> = urls
        .iter()
        .map(|url| checked.get(&file_id(url)?).cloned())
        .collect();
    // An empty reply or an HTML error with HTTP 200 is a failed request,
    // not a partial list. Avoid immediately repeating it for every link.
    if results.iter().all(Option::is_none) {
        return vec![Some(Look::Unknown); urls.len()];
    }
    results
}

pub(super) async fn look(cx: &Cx<'_>, url: &str) -> Look {
    as_look(check(cx, url).await)
}

fn as_look(checked: Option<Checked>) -> Look {
    match checked {
        Some(Checked::Found { name, size }) => Look::Found(Probed {
            name,
            size: Some(size),
            checksum: None,
        }),
        Some(Checked::Gone) => Look::Gone(GONE.into()),
        Some(Checked::Private) | None => Look::Unknown,
    }
}

const GONE: &str = "1fichier: the file was deleted";

pub(super) async fn resolve(cx: &Cx<'_>, url: &str) -> Result<Vec<Entry>, ResolveError> {
    let clean = clean(url);
    if check(cx, url).await == Some(Checked::Gone) {
        return Err(ResolveError::gone(GONE));
    }
    if let Some(key) = cx.cfg.account("1fichier_key") {
        let base = &cx.cfg.endpoints.onefichier;
        let j = cx
            .http
            .client
            .post(format!("{base}/v1/download/get_token.cgi"))
            .bearer_auth(key)
            .json(&json!({ "url": clean }))
            .send()
            .await?;
        let j: Value = super::api_json(j, "1fichier").await?;
        if j["status"] != "OK" {
            return Err(ResolveError::Failed(format!(
                "1fichier api: {}",
                j["message"].as_str().unwrap_or("error")
            )));
        }
        let link = j["url"]
            .as_str()
            .ok_or_else(|| ResolveError::failed("1fichier api: no url"))?;
        return Ok(vec![Entry {
            url: link.into(),
            ..Entry::default()
        }]);
    }
    let r = cx
        .http
        .client
        .post(&clean)
        .form(&[("dl_no_ssl", "on"), ("dlinline", "on")])
        .send()
        .await?;
    super::wait_429(&r, "1fichier", 90)?;
    if super::generic::challenged(r.status().as_u16(), r.headers()) {
        return Err(super::generic::guarded_by(url, r).await);
    }
    super::rate_limited(&r)?;
    let status = r.status().as_u16();
    if matches!(status, 404 | 410) {
        return Err(ResolveError::gone(GONE));
    }
    if status >= 500 {
        return Err(ResolveError::Network(format!("1fichier: HTTP {status}")));
    }
    let html = super::read_text_bounded(r, super::HTML_LIMIT).await?;
    if let Some(link) = OK_LINK.iter().find_map(|re| re.captures(&html)) {
        return Ok(vec![Entry {
            url: link[1].to_string(),
            ..Entry::default()
        }]);
    }
    // The checker did not answer, and the page says the file is not there.
    if html.contains("File not found") || html.contains("Fichier introuvable") {
        return Err(ResolveError::gone(GONE));
    }
    let minutes = WAIT
        .iter()
        .find_map(|re| re.captures(&html)?[1].parse::<u64>().ok());
    if html.contains("must wait") || minutes.is_some() {
        let seconds = minutes.map_or(300, |m| m.saturating_mul(60).saturating_add(5).min(86_400));
        return Err(ResolveError::Wait {
            seconds,
            message: "1fichier free cooldown".into(),
        });
    }
    Err(ResolveError::person(
        "1fichier: captcha (or set 1fichier_key)",
    ))
}

#[cfg(test)]
mod tests {
    use super::{Checked, clean, file_id, parse_check};

    #[test]
    fn reads_the_link_checker() {
        let answer = "https://1fichier.com/?k9l8m7n6o5p4q3r2s1t0;;;NOT FOUND\n\
                      https://1fichier.com/?abc123;Archive.part1.rar;4294967296\n\
                      https://1fichier.com/?priv9;;;PRIVATE\n";
        assert_eq!(
            parse_check(answer, "k9l8m7n6o5p4q3r2s1t0"),
            Some(Checked::Gone)
        );
        assert_eq!(
            parse_check(answer, "abc123"),
            Some(Checked::Found {
                name: "Archive.part1.rar".into(),
                size: 4_294_967_296
            })
        );
        assert_eq!(parse_check(answer, "priv9"), Some(Checked::Private));
        assert_eq!(parse_check(answer, "missing"), None);
        assert_eq!(
            parse_check(
                "https://1fichier.com/?semi1;Example; Part 1.rar;1234\n",
                "semi1"
            ),
            Some(Checked::Found {
                name: "Example; Part 1.rar".into(),
                size: 1234,
            })
        );
    }

    #[test]
    fn checks_only_the_exact_id_even_in_a_shuffled_reply() {
        let answer = "https://1fichier.com/?abc123;;;NOT FOUND\n\
                      https://1fichier.com/?other;abc.rar;42\n\
                      https://1fichier.com/?abc;Example.part2.rar;77\n";
        assert_eq!(
            parse_check(answer, "abc"),
            Some(Checked::Found {
                name: "Example.part2.rar".into(),
                size: 77
            })
        );
        assert_eq!(parse_check(answer, "abc12"), None);
    }

    #[test]
    fn a_checker_error_page_is_one_failure_not_a_retry_per_link() {
        let urls = ["https://1fichier.com/?abc", "https://1fichier.com/?abc123"];
        let error = super::batch_results("<html>Unavailable</html>", &urls);
        assert!(
            error
                .iter()
                .all(|answer| matches!(answer, Some(super::Look::Unknown)))
        );
        let partial = super::batch_results("https://1fichier.com/?abc123;;;PRIVATE", &urls);
        assert_eq!(partial, [None, Some(super::Look::Unknown)]);
    }

    #[test]
    fn finds_the_file_id() {
        assert_eq!(
            file_id("https://1fichier.com/?abc123&af=12345").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            file_id("https://1fichier.com/?af=1&abc").as_deref(),
            Some("abc")
        );
        assert_eq!(
            file_id("https://abc123.1fichier.com/").as_deref(),
            Some("abc123")
        );
        assert_eq!(file_id("https://1fichier.com/"), None);
    }

    #[test]
    fn strips_affiliate() {
        assert_eq!(
            clean("https://1fichier.com/?abc123&af=12345"),
            "https://1fichier.com/?abc123"
        );
        assert_eq!(
            clean("https://1fichier.com/?af=1&abc"),
            "https://1fichier.com/?abc"
        );
        assert_eq!(
            clean("https://1fichier.com/?abc"),
            "https://1fichier.com/?abc"
        );
        assert_eq!(
            clean("https://1fichier.com/?abc#Archive.part1.rar"),
            "https://1fichier.com/?abc"
        );
        assert_eq!(clean("https://1fichier.com/?af=1"), "https://1fichier.com/");
    }
}
