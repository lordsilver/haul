//! Any host without its own resolver: a link that answers with a file is used
//! as is; one that answers with a web page needs a person, unless the page
//! links files on hosts Haul knows, wrappers, or files on other sites (a
//! post on a blog or forum that lists download links, say): then those links are added as
//! if pasted
//! ([`look`]).

use std::sync::LazyLock;

use regex::Regex;
use reqwest::header::{ACCEPT_ENCODING, RANGE};

use super::{
    Cx, Entry, FILE_EXTENSIONS, Look, Need, Probed, ResolveError, content_length, content_range,
    disposition_name, gates, guess_name, header_checksum, host_of, is_html_type, is_text_html,
    real, site_of, wraps,
};

/// What a site's answer means by its status and headers alone, whichever of
/// Haul's requests it answers. docs/protections.md has the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// Too many requests: the host is left alone for as long as it asks.
    Limited,
    /// A browser check in front of the site.
    Check(Check),
    /// A job still queued, or nothing at all: asked again shortly.
    NotYet,
    /// The host has nothing there. A lookup tells it as gone; a download
    /// fails that link, and tries it again later as any failed one: the
    /// status of a site Haul has no code for is not a host's word that the
    /// file was deleted.
    Gone,
    /// The host's own trouble.
    Broken,
    /// Any other refusal, which names no check.
    Refused,
    /// The file, or a page.
    Given,
}

fn answer(status: u16, headers: &reqwest::header::HeaderMap) -> Answer {
    // A rate limit carrying a check is a wait for the host, not a box for
    // a person (plan PASS-07).
    if status == 429 {
        return Answer::Limited;
    }
    if let Some(check) = check(status, headers) {
        return Answer::Check(check);
    }
    match status {
        503 => Answer::Limited,
        202 | 204 => Answer::NotYet,
        404 | 410 => Answer::Gone,
        500.. => Answer::Broken,
        400.. => Answer::Refused,
        _ => Answer::Given,
    }
}

fn answer_of(r: &reqwest::Response) -> Answer {
    answer(r.status().as_u16(), r.headers())
}

/// What an answer that is neither a check nor a refusal a browser may get
/// past does to the link: waited out, asked again, or failed for now.
fn settled(
    url: &str,
    status: u16,
    headers: &reqwest::header::HeaderMap,
) -> Result<(), ResolveError> {
    match answer(status, headers) {
        Answer::Limited => Err(ResolveError::Wait {
            seconds: super::retry_after(headers, 90),
            message: format!("{}: {status} rate limited", host_of(url)),
        }),
        Answer::NotYet => Err(ResolveError::Network(format!(
            "{}: HTTP {status}, file not available yet",
            host_of(url)
        ))),
        Answer::Gone | Answer::Broken => Err(ResolveError::failed(format!(
            "{}: HTTP {status}",
            host_of(url)
        ))),
        Answer::Check(_) | Answer::Refused | Answer::Given => Ok(()),
    }
}

fn settled_by(url: &str, r: &reqwest::Response) -> Result<(), ResolveError> {
    settled(url, r.status().as_u16(), r.headers())
}

pub(super) async fn resolve(cx: &Cx<'_>, url: &str) -> Result<Vec<Entry>, ResolveError> {
    // HEAD first, for the headers it is cheaper for. A 405/501, or a host
    // that never answers it (transfer.it stalls HEAD), gets one byte through
    // a ranged GET instead.
    // Sizes as stored: a compressed answer would report another length.
    // A non-responsive HEAD otherwise holds the resolver until its full
    // read timeout. The ranged GET keeps the normal network timeout.
    let head = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        cx.http
            .client
            .head(url)
            .header(ACCEPT_ENCODING, "identity")
            .send(),
    )
    .await;
    let get = || {
        cx.http
            .client
            .get(url)
            .header(RANGE, "bytes=0-0")
            .header(ACCEPT_ENCODING, "identity")
            .send()
    };
    let (mut r, headed) = match head {
        Ok(Ok(r))
            if challenged(r.status().as_u16(), r.headers())
                || !matches!(r.status().as_u16(), 405 | 501) =>
        {
            (r, true)
        }
        _ => (get().await?, false),
    };
    // Some servers know no HEAD and answer it with a 404: a file is only
    // missing once asking for it says so.
    if headed && answer_of(&r) == Answer::Gone {
        r = get().await?;
    }
    settled_by(url, &r)?;
    if let Some(said) = removed_at(&answered_at(&r)) {
        return Err(ResolveError::gone(said));
    }
    if challenged(r.status().as_u16(), r.headers()) {
        // Retry passive TLS/HTTP2-scored challenges (Cloudflare's, or AWS
        // WAF's answered as one) with Chrome 158 impersonation before
        // escalating to a browser pass: harmless where the check is scored
        // on the page it runs, not on the handshake.
        if let Some(imp) = super::impersonate::get_follow(cx.http.proxy.as_deref(), url, PEEK).await
            && !challenged(imp.status, &imp.headers)
        {
            if matches!(imp.status, 200 | 206) {
                cx.http.gates_on_handshake(url);
            }
            settled(url, imp.status, &imp.headers)?;
            if imp.status < 400 && !is_text_html(&imp.headers) {
                let size = match content_range(&imp.headers) {
                    Some((_, total)) => total,
                    None => content_length(&imp.headers),
                };
                let final_url = real(&imp.url).into_owned();
                let name = disposition_name(&imp.headers)
                    .or_else(|| guess_name(&final_url))
                    .or_else(|| guess_name(url));
                return Ok(vec![Entry {
                    url: final_url,
                    name,
                    size,
                    checksum: header_checksum(&imp.headers, imp.status == 200),
                    ..Entry::default()
                }]);
            }
            if imp.status < 400 && is_html_type(&imp.headers) {
                let page = String::from_utf8_lossy(&imp.body);
                if let Some(said) = removed_on(url, &page) {
                    return Err(ResolveError::gone(said));
                }
                return Err(gated_page(url, gates::on_page(&page)));
            }
        }
        // A check answers HEAD with no page, which names its kind.
        if headed && let Ok(page) = get().await {
            match answer_of(&page) {
                Answer::Limited => settled_by(url, &page)?,
                Answer::Check(_) => r = page,
                _ => {}
            }
        }
        // The machine's last turn before a person's: the challenge solver
        // runs the check's page's JavaScript in the process. What it
        // collects past the check is its cookies and the user agent it
        // used; handed to the route as a browser pass hands them over, the
        // site's next answer is the cleared page, and the resolve goes on
        // with it. The page is fetched once more either way, and a site
        // still behind its check leaves `r` challenged for the escalation
        // below to take on.
        let attempt = solve_challenge(cx, url).await;
        tracing::debug!(outcome=?attempt.status,candidate=attempt.candidate.is_some(),"embedded solver completed");
        if let Some((cookies, agent)) = attempt.candidate {
            cx.http.add_clearance(url, &cookies, Some(&agent));
        }
        // One fetch more either way: even a solve that failed can find the
        // check cleared, a person's browser pass having gone through in the
        // meantime, and a site still behind its check answers as before for
        // the escalation below to take on.
        let re = cx
            .http
            .for_page(url)
            .client
            .get(url)
            .header(RANGE, "bytes=0-0")
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await;
        if let Ok(re) = re {
            r = re;
        }
        if challenged(r.status().as_u16(), r.headers()) {
            return Err(guarded_by(url, r).await);
        }
    }
    settled_by(url, &r)?;
    let status = r.status().as_u16();
    if status < 400 && !is_text_html(r.headers()) {
        let size = match content_range(r.headers()) {
            Some((_, total)) => total,
            None => content_length(r.headers()),
        };
        // Its real form in stand-in mode, as a list names the same file.
        let final_url = real(r.url().as_str()).into_owned();
        let name = disposition_name(r.headers())
            .or_else(|| guess_name(&final_url))
            .or_else(|| guess_name(url));
        return Ok(vec![Entry {
            url: final_url,
            name,
            size,
            checksum: header_checksum(r.headers(), status == 200),
            ..Entry::default()
        }]);
    }
    // The page's start, for the gate it shows: the row can then say what
    // stands in the way. A HEAD gave no body to read it from.
    let gate = match cx
        .http
        .for_page(url)
        .client
        .get(url)
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
    {
        Ok(page) if challenged(page.status().as_u16(), page.headers()) => {
            return Err(guarded_by(url, page).await);
        }
        Ok(mut page) => {
            settled_by(url, &page)?;
            if let Some(said) = removed_at(&answered_at(&page)) {
                return Err(ResolveError::gone(said));
            }
            if is_html(&page) {
                let page = read(&mut page, PEEK).await;
                let page = String::from_utf8_lossy(&page);
                if let Some(said) = removed_on(url, &page) {
                    return Err(ResolveError::gone(said));
                }
                gates::on_page(&page)
            } else {
                None
            }
        }
        Err(_) => None,
    };
    Err(gated_page(url, gate))
}

/// Why a page on a site Haul has no code for wants a browser: the gate it
/// shows, or no gate Haul knows (a timer, a button). One the desktop app's
/// browser gets past with nobody asked, or none, is passed out of sight by
/// the desktop app, which looks for the page's download there
/// ([`Need::Page`]); one that needs a person goes to them.
pub(crate) fn gated_page(url: &str, gate: Option<gates::PageGate>) -> ResolveError {
    match gate {
        Some(gates::PageGate::Unconfirmed) => ResolveError::NeedsUser(
            Need::Page,
            format!(
                "{} mentions a captcha but the download may be available",
                host_of(url)
            ),
        ),
        Some(gates::PageGate::Known(gate)) if gate.passes_in_browser() => ResolveError::NeedsUser(
            Need::Page,
            format!(
                "{} shows {}, which Haul's browser gets past with nobody asked",
                host_of(url),
                gate.name()
            ),
        ),
        Some(gates::PageGate::Known(gate)) => ResolveError::person(format!(
            "{} shows {}: it wants a person",
            host_of(url),
            gate.name()
        )),
        None => ResolveError::NeedsUser(
            Need::Page,
            format!(
                "{} answers with a web page: it wants a browser (captcha, timer or a click)",
                host_of(url)
            ),
        ),
    }
}

/// Whether a site answered with a browser check instead of the page —
/// Cloudflare's (`cf-mitigated: challenge`, on whatever status it refuses
/// with), or AWS WAF's (202 `x-amzn-waf-action: challenge`, 405
/// `x-amzn-waf-action: captcha`): a person's browser usually passes either
/// by itself, and the solver attempts both before that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Cloudflare,
    WafChallenge,
    WafCaptcha,
    Conflicting,
}

fn check(status: u16, headers: &reqwest::header::HeaderMap) -> Option<Check> {
    if status == 429 {
        return None;
    }
    let cf = headers
        .get("cf-mitigated")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"challenge"));
    let waf = headers.get("x-amzn-waf-action").and_then(|v| match status {
        202 if v.as_bytes().eq_ignore_ascii_case(b"challenge") => Some(Check::WafChallenge),
        405 if v.as_bytes().eq_ignore_ascii_case(b"captcha") => Some(Check::WafCaptcha),
        _ => None,
    });
    match (cf, waf) {
        (true, Some(_)) => Some(Check::Conflicting),
        (true, None) => Some(Check::Cloudflare),
        (false, action) => action,
    }
}

pub(super) fn challenged(status: u16, headers: &reqwest::header::HeaderMap) -> bool {
    check(status, headers).is_some()
}

/// What a page behind a browser check needs: a browser, which the desktop
/// app opens out of sight. The check's own page `r` says what kind of check
/// it is ([`challenge_kind`]), which the row names.
/// Where `r` answered from, in its real form in stand-in mode
/// ([`real`]): the base a page's relative links are read against, so they
/// name the same addresses as its absolute ones.
fn answered_at(r: &reqwest::Response) -> url::Url {
    url::Url::parse(&real(r.url().as_str())).unwrap_or_else(|_| r.url().clone())
}

pub(super) async fn guarded_by(url: &str, r: reqwest::Response) -> ResolveError {
    if let Err(wait) = super::wait_429(&r, "", 90) {
        return wait;
    }
    ResolveError::NeedsUser(Need::Check, check_reason(url, r).await)
}

async fn check_reason(url: &str, mut r: reqwest::Response) -> String {
    // The headers name the shield for free, before the body is read.
    let headers = r.headers().clone();
    let provider = check(r.status().as_u16(), &headers);
    match provider {
        Some(Check::WafChallenge) => {
            return format!("{} is behind an AWS WAF browser challenge", host_of(url));
        }
        Some(Check::WafCaptcha) => return format!("{} requires an AWS WAF CAPTCHA", host_of(url)),
        Some(Check::Conflicting) => {
            return format!(
                "{} returned conflicting browser check headers",
                host_of(url)
            );
        }
        _ => {}
    }
    let page = tokio::time::timeout(std::time::Duration::from_secs(1), read(&mut r, PEEK))
        .await
        .unwrap_or_default();
    let page = String::from_utf8_lossy(&page);
    if provider.is_none()
        && let Some(shield) = shield_name(&headers, &page)
    {
        return format!("{} is behind a browser check ({shield})", host_of(url));
    }
    if provider.is_none() {
        return format!("{} is behind a browser check", host_of(url));
    }
    let kind = challenge_kind(&page)
        .map(|k| format!(", {k}"))
        .unwrap_or_default();
    format!(
        "{} is behind a browser check (Cloudflare's{kind})",
        host_of(url)
    )
}

/// The other edge shield a check page shows itself to be, when it does:
/// DataDome stamps its `x-datadome` header on the refusal, and Akamai's
/// deny page carries its `Reference #` line. Cloudflare's own check has
/// neither, so its row keeps saying Cloudflare. No solver is attempted for
/// these: the seam answers Cloudflare checks only, and a browser that
/// gets past one does so on its own.
fn shield_name(headers: &reqwest::header::HeaderMap, page: &str) -> Option<&'static str> {
    if headers.contains_key("x-datadome") {
        return Some("DataDome");
    }
    if page.contains("Reference #") {
        return Some("Akamai");
    }
    None
}

/// The solver's per-round deadline: a round ends the moment its page
/// settles, so a well-behaved check clears in seconds; the ceiling is this
/// wait times the rounds, which the engine's own waits take up.
#[cfg(feature = "challenge-solver")]
const SOLVE_WAIT_SECONDS: u64 = 8;

/// How many solves run at once. A solve keeps a V8 heap to itself, capped
/// near 200 MiB, and a host's checks arrive in a storm — 32 downloads at
/// once — which would start that many heaps together; the rest of the
/// solves wait here for a free one.
#[cfg(feature = "challenge-solver")]
static SOLVE_SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(4));

/// Capacity follows the blocking job even when its async caller disappears.
#[cfg(any(feature = "challenge-solver", test))]
async fn run_worker<T: Send + 'static>(
    slots: &'static tokio::sync::Semaphore,
    work: impl FnOnce(std::sync::Arc<std::sync::atomic::AtomicBool>) -> T + Send + 'static,
) -> Option<T> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let _stop = super::StopOnDrop(cancel.clone());
    let queued = std::time::Instant::now();
    let slot = slots.acquire().await.ok()?;
    let acquired = std::time::Instant::now();
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let started = std::time::Instant::now();
        let value = work(cancel.clone());
        tracing::debug!(
            queue_ms = acquired.duration_since(queued).as_millis(),
            dispatch_ms = started.duration_since(acquired).as_millis(),
            work_ms = started.elapsed().as_millis(),
            cancelled = cancel.load(Ordering::Relaxed),
            "solver worker exited"
        );
        Some(value)
    })
    .await
    .ok()
    .flatten()
}

#[tokio::test]
async fn cancelled_callers_leave_capacity_with_their_workers() {
    use std::sync::{Arc, Barrier};
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let gate = Arc::new(Barrier::new(5));
    let (started, mut running) = tokio::sync::mpsc::unbounded_channel();
    let (finished, mut done) = tokio::sync::mpsc::unbounded_channel();
    let mut callers = Vec::new();
    for _ in 0..32 {
        let gate = gate.clone();
        let started = started.clone();
        let finished = finished.clone();
        callers.push(tokio::spawn(run_worker(&SLOTS, move |cancel| {
            started.send(()).unwrap();
            gate.wait();
            finished
                .send(cancel.load(std::sync::atomic::Ordering::Relaxed))
                .unwrap();
        })));
    }
    for _ in 0..4 {
        running.recv().await.unwrap();
    }
    for caller in &callers {
        caller.abort();
    }
    for caller in callers {
        let _ = caller.await;
    }
    let available = SLOTS.available_permits();
    gate.wait();
    for _ in 0..4 {
        assert!(done.recv().await.unwrap());
    }
    let all = tokio::time::timeout(std::time::Duration::from_secs(5), SLOTS.acquire_many(4))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(available, 0);
    assert!(running.try_recv().is_err());
    drop(all);
    assert_eq!(run_worker(&SLOTS, |_| 42).await, Some(42));
}

/// Keep credentials out of diagnostics. Only a separate resource fetch
/// can confirm a successful resolution.
struct Attempt {
    status: SolverStatus,
    candidate: Option<(Vec<String>, String)>,
}

#[derive(Debug, PartialEq, Eq)]
enum SolverStatus {
    #[cfg(not(feature = "challenge-solver"))]
    Unavailable,
    #[cfg(feature = "challenge-solver")]
    WorkerFailed,
    #[cfg(feature = "challenge-solver")]
    Verdict(challenge_solver::Verdict),
    #[cfg(feature = "challenge-solver")]
    Error(SolverError),
}

#[cfg(feature = "challenge-solver")]
#[derive(Debug, PartialEq, Eq)]
enum SolverError {
    Target,
    Country,
    Proxy,
    Machine,
    Document,
    Unsolved,
    HeapExhausted,
    NetworkStalled,
    Stalled,
    Cancelled,
}

#[cfg(feature = "challenge-solver")]
impl From<challenge_solver::Error> for SolverError {
    fn from(error: challenge_solver::Error) -> Self {
        use challenge_solver::Error;
        match error {
            Error::Target(_) => Self::Target,
            Error::Country(_) => Self::Country,
            Error::Proxy(_) => Self::Proxy,
            Error::Machine(_) => Self::Machine,
            Error::Document(_) => Self::Document,
            Error::Unsolved { .. } => Self::Unsolved,
            Error::HeapExhausted { .. } => Self::HeapExhausted,
            Error::NetworkStalled { .. } => Self::NetworkStalled,
            Error::Stalled { .. } => Self::Stalled,
            Error::Cancelled { .. } => Self::Cancelled,
        }
    }
}

#[cfg(feature = "challenge-solver")]
async fn solve_challenge(cx: &Cx<'_>, url: &str) -> Attempt {
    // Where the solver sends its own requests: the stand-in's in stand-in
    // mode, else the real site — the URL as it is, for an address or a
    // non-HTTP scheme.
    let target = super::reach(url).into_owned();
    let proxy = cx.http.proxy.clone();
    // The solver blocks, running V8 on a thread of its own: off the
    // runtime's threads, as any blocking work goes.
    let result = run_worker(&SOLVE_SLOTS, move |cancel| {
        let mut options = challenge_solver::Options::new(target)
            .with_cancel(cancel)
            .with_wait(std::time::Duration::from_secs(SOLVE_WAIT_SECONDS))
            .with_stall_limit(std::time::Duration::from_secs(5));
        if let Some(proxy) = proxy {
            options = options.with_proxy(proxy);
        }
        challenge_solver::solve(&options)
    })
    .await;
    match result {
        None => Attempt {
            status: SolverStatus::WorkerFailed,
            candidate: None,
        },
        Some(Err(e)) => Attempt {
            status: SolverStatus::Error(e.into()),
            candidate: None,
        },
        Some(Ok(solved)) => Attempt {
            status: SolverStatus::Verdict(solved.verdict),
            candidate: solved.cleared.then(|| {
                let cookies = solved
                    .clearance
                    .cookies
                    .iter()
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect();
                (cookies, solved.clearance.user_agent)
            }),
        },
    }
}

#[cfg(not(feature = "challenge-solver"))]
async fn solve_challenge(_cx: &Cx<'_>, _url: &str) -> Attempt {
    Attempt {
        status: SolverStatus::Unavailable,
        candidate: None,
    }
}

static CHALLENGE_KIND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"cType:\s*'([A-Za-z][\w-]*)'").unwrap());

/// The kind of check Cloudflare's check page says it is (its `cType`), in
/// words: "managed", "non interactive" (a wait page), "interactive" (a box
/// to tick), or another it names, such as filecrypt.cc's "precursor
/// interstitial" (2026-11-07).
fn challenge_kind(page: &str) -> Option<String> {
    let kind = &CHALLENGE_KIND.captures(page)?[1];
    Some(kind.replace(['_', '-'], " "))
}

/// What a page needs when it answers with a gate Haul has no code for, past
/// any check in front of its site: a browser, which may be let through. The
/// gate, when Haul knows it, is named.
pub(super) fn gated(url: &str, gate: Option<gates::Gate>) -> ResolveError {
    ResolveError::NeedsUser(Need::Gate, gate_message(url, gate))
}

/// What the row says of a gate only a browser gets past on `url`'s page.
pub(crate) fn gate_message(url: &str, gate: Option<gates::Gate>) -> String {
    let named = gate.map(|g| format!(" ({})", g.name())).unwrap_or_default();
    format!(
        "{} shows a gate only a browser gets past{named}",
        host_of(url)
    )
}

const PEEK: usize = 64 * 1024;

static OG_TITLE: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        Regex::new(r#"(?i)<meta\b[^>]*\bproperty\s*=\s*["']og:title["'][^>]*\bcontent\s*=\s*["']([^"']+)["']"#).unwrap(),
        Regex::new(r#"(?i)<meta\b[^>]*\bcontent\s*=\s*["']([^"']+)["'][^>]*\bproperty\s*=\s*["']og:title["']"#).unwrap(),
    ]
});
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<title\b[^>]*>([^<]+)</title>").unwrap());
static FILE_IN_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r#"(?i)([^\s<>/:*?"|]+\.(?:{FILE_EXTENSIONS})\b)"#)).unwrap()
});

/// Name and size from the headers of a file, or the name from the title of a
/// page, reading at most the first 64 KiB.
pub(super) async fn probe(cx: &Cx<'_>, url: &str) -> Option<Probed> {
    let mut r = cx
        .http
        .client
        .get(url)
        .header(RANGE, format!("bytes=0-{}", PEEK - 1))
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .ok()?;
    if matches!(
        answer_of(&r),
        Answer::Limited | Answer::Check(_) | Answer::NotYet
    ) {
        return None;
    }
    if !is_html(&r) {
        return file_probed(&r);
    }
    let mut page = read(&mut r, PEEK).await;
    page.truncate(PEEK);
    named_in_title(&String::from_utf8_lossy(&page)).map(|name| Probed {
        name,
        size: None,
        checksum: None,
    })
}

/// Whether `r` is a web page that answered (not an error's page).
fn is_html(r: &reqwest::Response) -> bool {
    r.status().as_u16() < 400 && is_html_type(r.headers())
}

fn file_probed_headers(
    status: u16,
    final_url: &str,
    headers: &reqwest::header::HeaderMap,
) -> Option<Probed> {
    if matches!(
        answer(status, headers),
        Answer::Limited | Answer::Check(_) | Answer::NotYet
    ) {
        return None;
    }
    let name = disposition_name(headers).or_else(|| {
        (200..300)
            .contains(&status)
            .then(|| guess_name(final_url))
            .flatten()
    })?;
    let size = match status {
        206 => content_range(headers).and_then(|(_, total)| total),
        200 => content_length(headers),
        _ => None,
    };
    Some(Probed {
        name,
        size,
        checksum: header_checksum(headers, status == 200),
    })
}

/// What the headers of a file (or of an error) say of it.
fn file_probed(r: &reqwest::Response) -> Option<Probed> {
    file_probed_headers(r.status().as_u16(), r.url().as_str(), r.headers())
}

/// A single complete archive name on a checked file page. Ambiguous
/// titles cannot identify a part, regardless of the order in its container.
pub fn browser_part_name(title: &str) -> Option<String> {
    let name = short_title(title)?;
    if FILE_IN_TITLE.find_iter(title).count() != 1 || name.contains("://") {
        return None;
    }
    crate::parts::PartName::parse(&name)?;
    Some(name)
}

/// The file a page's title names (`Download Archive.part1.rar - Host`).
pub(super) fn named_in_title(page: &str) -> Option<String> {
    OG_TITLE
        .iter()
        .chain(std::iter::once(&*TITLE))
        .find_map(|pattern| {
            let title = pattern.captures(page)?;
            Some(FILE_IN_TITLE.captures(&title[1])?[1].to_string())
        })
}

/// Up to about `most` bytes of `r`'s body.
async fn read(r: &mut reqwest::Response, most: usize) -> Vec<u8> {
    let mut page = Vec::new();
    while page.len() < most {
        match r.chunk().await {
            Ok(Some(chunk)) => page.extend_from_slice(&chunk),
            _ => break,
        }
    }
    page
}

/// What `url` is, from one request: a file (its headers, as [`probe`]
/// reads them), a page behind a browser check, or a web page read for its
/// links and for the file its title names. A page that sent only its start
/// for the range asked is fetched once more, whole.
pub(super) async fn look(cx: &Cx<'_>, url: &str) -> Look {
    let peek = |range: bool| {
        let get = cx.http.client.get(url).header(ACCEPT_ENCODING, "identity");
        match range {
            true => get.header(RANGE, format!("bytes=0-{}", PEEK - 1)),
            false => get,
        }
        .send()
    };
    // A release post often exceeds the file probe's first 64 KiB.
    // Request HTML once, allowing compression. Keep the small byte range
    // on ambiguous paths and query links which could hold a file.
    let post = url::Url::parse(url).is_ok_and(|u| {
        u.query().is_none()
            && (u.path().ends_with('/')
                || u.path().rsplit('.').next().is_some_and(|ext| {
                    ["html", "htm", "shtml", "xhtml"]
                        .iter()
                        .any(|e| ext.eq_ignore_ascii_case(e))
                }))
    });
    let response = if post {
        cx.http.client.get(url).send().await
    } else {
        peek(true).await
    };
    let Ok(mut r) = response else {
        return Look::Unknown;
    };
    if answer_of(&r) == Answer::Limited {
        return Look::Unknown;
    }
    if challenged(r.status().as_u16(), r.headers()) {
        // Retry passive TLS/HTTP2-scored challenges (Cloudflare's, or AWS
        // WAF's answered as one) with Chrome 158 impersonation so release
        // posts, pastes, and TLS-gated sites extract links in ~220 ms
        // without launching a browser.
        if let Some(imp) = super::impersonate::get_follow(cx.http.proxy.as_deref(), url, PAGE).await
            && !challenged(imp.status, &imp.headers)
        {
            if matches!(imp.status, 200 | 206) {
                cx.http.gates_on_handshake(url);
            }
            match answer(imp.status, &imp.headers) {
                Answer::Limited => return Look::Unknown,
                Answer::Gone => {
                    return Look::Gone(format!("{}: HTTP {}", host_of(url), imp.status));
                }
                _ => {}
            }
            if imp.status < 400 && is_html_type(&imp.headers) {
                let base = url::Url::parse(&real(&imp.url))
                    .or_else(|_| url::Url::parse(url))
                    .unwrap_or_else(|_| answered_at(&r));
                let page = String::from_utf8_lossy(&imp.body);
                if let Some(said) = removed_on(url, &page) {
                    return Look::Gone(said);
                }
                return Look::Page {
                    title: page_title(&page),
                    named: named_in_title(&page),
                    links: links_in(&page, &base, url),
                    loading: super::html_links::loading(&page),
                    password: password_in(&page),
                    gate: gates::on_page(&page),
                };
            }
            if imp.status < 400 {
                return file_probed_headers(imp.status, &real(&imp.url), &imp.headers).into();
            }
            return Look::Unknown;
        }
        return Look::Guarded(check_reason(url, r).await);
    }
    if answer_of(&r) == Answer::Gone {
        return Look::Gone(format!("{}: HTTP {}", host_of(url), r.status().as_u16()));
    }
    if let Some(said) = removed_at(&answered_at(&r)) {
        return Look::Gone(said);
    }
    if !is_html(&r) {
        return file_probed(&r).into();
    }
    let mut page = read(&mut r, PAGE).await;
    let more = page.len() < PAGE
        && r.status().as_u16() == 206
        && content_range(r.headers())
            .is_none_or(|(_, total)| total.is_none_or(|total| total > page.len() as u64));
    if more {
        match peek(false).await {
            Ok(whole) if answer_of(&whole) == Answer::Limited => return Look::Unknown,
            Ok(whole) if challenged(whole.status().as_u16(), whole.headers()) => {
                return Look::Guarded(check_reason(url, whole).await);
            }
            Ok(whole) if is_html(&whole) => {
                r = whole;
                page = read(&mut r, PAGE).await;
            }
            _ => {}
        }
    }
    let page = String::from_utf8_lossy(&page);
    if let Some(said) = removed_on(url, &page) {
        return Look::Gone(said);
    }
    Look::Page {
        title: page_title(&page),
        named: named_in_title(&page),
        links: links_in(&page, &answered_at(&r), url),
        loading: super::html_links::loading(&page),
        password: password_in(&page),
        gate: gates::on_page(&page),
    }
}

/// The host's word that the file is no more, from the address its error page
/// is at: the script several small hosts run sends a deleted file's link to
/// `/error?e=File+has+been+removed+due+to+inactivity.`, a page that answers
/// like any other.
fn removed_at(answered: &url::Url) -> Option<String> {
    static REMOVED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\bfile\b.*\b(?:removed|deleted|not found|no longer available|does not exist)\b",
        )
        .unwrap()
    });
    let page = answered.path().trim_end_matches('/');
    if !matches!(page, "/error" | "/error.html") {
        return None;
    }
    let (_, said) = answered.query_pairs().find(|(k, _)| k == "e")?;
    REMOVED.is_match(&said).then(|| {
        format!(
            "{}: {}",
            host_of(answered.as_str()),
            said.trim_end_matches('.')
        )
    })
}

/// The host's word that the file is no more, from a page that answers like
/// any other: its title or its heading says so and nothing else ("File Not
/// Found"). The same words in its text are not looked for: they may be about
/// another file, or in a script that has not run.
fn removed_on(url: &str, page: &str) -> Option<String> {
    static SAYS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:title|h[1-3])\b[^>]*>(.*?)</(?:title|h[1-3])>").unwrap()
    });
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());
    SAYS.captures_iter(page).find_map(|said| {
        let said = TAG.replace_all(&said[1], " ");
        let said = super::decode_entities(&said);
        removed_heading(url, &said)
    })
}

/// Only the original site, before the first press, can speak for this link.
pub fn walk_removed(start: &str, address: &str, presses: u32, headings: &[&str]) -> Option<String> {
    let url = url::Url::parse(address).ok()?;
    if presses != 0
        || !matches!(url.scheme(), "http" | "https")
        || super::site_of(start) != super::site_of(address)
    {
        return None;
    }
    removed_at(&url).or_else(|| headings.iter().find_map(|s| removed_heading(address, s)))
}

fn removed_heading(url: &str, said: &str) -> Option<String> {
    static REMOVED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:error:? )?(?:sorry, )?(?:the |this |your )?(?:requested )?file (?:was |is |has been |could not be )?(?:not found|found|deleted|removed|no longer available|does not exist)[.!]?$",
        )
        .unwrap()
    });
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    // A title may name the site too ("File Not Found - Host").
    let said = short_title(&said).unwrap_or(said);
    // "File found" says the opposite; only "could not be found" is in it.
    let found = said.to_lowercase();
    let found = found.contains("found") && !found.contains("not ");
    (REMOVED.is_match(&said) && !found)
        .then(|| format!("{}: {}", host_of(url), said.trim_end_matches(['.', '!'])))
}

/// The most of a page read for its links.
const PAGE: usize = 4 * 1024 * 1024;

/// Addresses in a page: in `href`s, and written out in its text.
static HREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bhref\s*=\s*["']([^"'\s]+)"#).unwrap());
static BARE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s"'<>()\[\]{}]+"#).unwrap());

/// An address written out in a paste's text, with or without `http(s)://`
/// (`site.example/abc123`): those without are kept only on hosts, wrappers
/// and pastes Haul knows ([`pasted_links`]).
static WRITTEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:https?://)?(?:[a-z0-9-]+\.)+[a-z]{2,}/[^\s"'<>()\[\]{}]+"#).unwrap()
});

/// The tags of what a page embeds (videos, sounds, pictures): their
/// addresses are what the page plays or shows, not links it lists.
static EMBEDDED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<(?:video|audio|source|track|img|embed|picture)\b[^>]*>").unwrap()
});

/// The links of a web page to files on hosts Haul knows, to wrappers and to
/// files on other sites, each once, in the page's order. Links elsewhere (the site's own pages,
/// ads) are left out; a page with none waits for a person as before.
/// With them, the page's own name for what it holds.
pub(super) async fn page(
    cx: &Cx<'_>,
    url: &str,
) -> Result<(Option<String>, Vec<String>, Option<String>), ResolveError> {
    let mut r = cx.http.client.get(url).send().await?;
    let status = r.status().as_u16();
    if status == 429 {
        settled_by(url, &r)?;
    }
    let base = answered_at(&r);
    // A shortener can redirect straight to a known container or host.
    // Keep that URL even if its own page is a gate, so its resolver (and
    // any browser pass) starts at the destination with the right profile.
    if super::walks(url)
        && super::walk_ends_at(base.as_str())
        && (base.path().len() > 1 || base.query().is_some())
    {
        return Ok((None, vec![base.to_string()], None));
    }
    if challenged(status, r.headers()) {
        return Err(guarded_by(url, r).await);
    }
    // A 202 that carries a page is read: only a file can be "not yet".
    if answer_of(&r) != Answer::NotYet || !is_html_type(r.headers()) {
        settled_by(url, &r)?;
    }
    if status >= 400 {
        return Err(ResolveError::Failed(format!("HTTP {status}")));
    }
    if !is_html_type(r.headers()) {
        return Err(ResolveError::failed("not a web page"));
    }
    let page = read(&mut r, PAGE).await;
    let page = String::from_utf8_lossy(&page);
    if let Some(said) = removed_on(url, &page) {
        return Err(ResolveError::gone(said));
    }
    let mut urls = links_in(&page, &base, url);
    if is_paste(url) {
        // A paste's whole list, on any host, as its window would give it.
        for link in paste_text_links(&page, url) {
            if !urls.contains(&link) {
                urls.push(link);
            }
        }
        if urls.is_empty() {
            keep_paste_text(url, &page);
            return Err(ResolveError::gone(super::lists_nothing(url)));
        }
    }
    if urls.is_empty() {
        return Err(match gates::on_page(&page) {
            Some(gate) => gated_page(url, Some(gate)),
            None => ResolveError::NeedsUser(
                Need::Page,
                format!(
                    "{} answers with a web page that links no host Haul knows: it wants a browser",
                    host_of(url)
                ),
            ),
        });
    }
    Ok((page_title(&page), urls, password_in(&page)))
}

/// A page's name for itself: its `og:title`, else its `<title>`, the site's
/// name after a separator left off.
pub(super) fn page_title(page: &str) -> Option<String> {
    let raw = OG_TITLE
        .iter()
        .chain(std::iter::once(&*TITLE))
        .find_map(|re| re.captures(page).map(|c| c[1].to_string()))?;
    short_title(&super::decode_entities(&raw))
}

/// A page's title without the site's name after a separator ("Example |
/// Site" is "Example"). Stronger separators (`|`, `»`, `—`, `–`) win over
/// a plain hyphen so subtitles like `Example - Special Edition | Site` stay
/// intact; when only ` - ` appears, only the last one is stripped.
pub fn short_title(raw: &str) -> Option<String> {
    let strong = [" | ", " » ", " — ", " – "]
        .iter()
        .find_map(|sep| raw.split_once(sep).map(|(head, _)| head));
    let name = strong
        .or_else(|| raw.rsplit_once(" - ").map(|(head, _)| head))
        .unwrap_or(raw)
        .trim();
    // Download sites title every page "Download …".
    let name = name
        .strip_prefix("Download ")
        .or_else(|| name.strip_prefix("Descargar "))
        .unwrap_or(name)
        .trim()
        .to_string();
    (!name.is_empty()).then_some(name)
}

/// Whether `url` is a paste (zpaste.net, paste2.org…): a list of links,
/// taken as a wrapper from the start.
pub fn is_paste(url: &str) -> bool {
    is_paste_host(&host_of(url))
}

/// [`is_paste`] for host `name`.
pub fn is_paste_host(name: &str) -> bool {
    !super::generic_only() && PASTES.contains(&name)
}

/// The paste sites Haul recognises today, a fixed list: sites that hold
/// lists of links. A download page often links one per host instead of
/// the hosts' links, so they are read in turn, each as a page of links.
pub(super) const PASTES: &[&str] = &[
    "zpaste.net",
    "paste2.org",
    "pastebin.com",
    "rentry.co",
    "justpaste.it",
    "controlc.com",
    "pastes.io",
    "pastee.dev",
    "privatebin.net",
    "anotepad.com",
    "pastelink.net",
    "telegra.ph",
    "notes.io",
    "pastebin.pl",
    "pastecode.io",
    "bitbin.it",
    "dpaste.com",
];

/// Sites whose links stand for links elsewhere and that Haul has no code
/// for: link shorteners, link protectors and mirror indexes. A page's link
/// to one is taken ([`links_in`]) and the Hosts view lists them with the
/// wrappers; their pages are walked like any other ([`super::walks`]).
/// Shorteners anyone uses for any page (a plain redirect) are not here: a
/// link to one says nothing of a download.
pub(super) const SHORTENERS: &[&str] = &[
    "adfoc.us",
    "bc.vc",
    "clk.sh",
    "clksz.com",
    "cpmlink.net",
    "cuty.io",
    "droplink.co",
    "exe.io",
    "exeo.app",
    "exey.io",
    "fc.lc",
    "gplinks.co",
    "link-to.net",
    "linkjust.com",
    "linkvertise.com",
    "loot-link.com",
    "lootdest.org",
    "mboost.me",
    "oii.io",
    "ouo.io",
    "ouo.press",
    "rekonise.com",
    "shorte.st",
    "shrinki.cc",
    "shrinkme.click",
    "shrinkme.io",
    "srnky.com",
    "sub2unlock.com",
    "tmearn.com",
    "tmearn.net",
    "try2link.com",
    "uii.io",
    "work.ink",
    "za.gl",
    // Link protectors.
    "hide.cx",
    "keeplinks.org",
    "tolink.to",
    // Mirror indexes.
    "mirrorace.org",
    "multiup.io",
    "multiup.org",
];

/// Whether host `name` is a shortener, a link protector or a mirror index
/// Haul knows by name only ([`SHORTENERS`]).
pub fn is_shortener_host(name: &str) -> bool {
    !super::generic_only() && SHORTENERS.contains(&name)
}

/// Whether `url` is a link on one of [`SHORTENERS`] that may lead to a
/// download: not its front page, nor a banner that invites to join it.
pub fn is_short_link(url: &url::Url) -> bool {
    let path = url.path().trim_matches('/');
    is_shortener_host(&host_of(url.as_str())) && !path.is_empty() && !path.starts_with("ref/")
}

/// Scripts and styles, whose addresses are no paste's list.
static SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<script\b.*?</script\s*>|<style\b.*?</style\s*>").unwrap());
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());

/// The most of a paste's text the log keeps.
const PASTE_KEPT: usize = 2048;

/// What a paste that lists no links (at `url`, its markup `page`) holds, in
/// the log only (a `paste` signal), never in a notification or the UI: its
/// text's length and its first 2 KB, so a report shows what it held.
fn keep_paste_text(url: &str, page: &str) {
    keep_shown_text(url, &paste_text(page), None);
}

/// [`keep_paste_text`] for the text a browser showed of the paste: `text`,
/// of `length` characters in all when it was cut short.
pub fn keep_shown_text(url: &str, text: &str, length: Option<usize>) {
    let mut cut = text.len().min(PASTE_KEPT);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    crate::debug::emit(
        "paste",
        serde_json::json!({ "url": url, "length": length.unwrap_or_else(|| text.chars().count()), "text": &text[..cut] }),
    );
}

/// The text a paste's window shows (`page`, its markup): without its
/// scripts, styles and tags, references decoded, each run of blanks one.
fn paste_text(page: &str) -> String {
    let text = SCRIPT.replace_all(page, " ");
    let text = super::decode_entities(&TAG.replace_all(&text, " "));
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The addresses the paste at `url` writes out in its text (`page`, its
/// markup), on any host, in order: what its window shows, without the
/// addresses in its scripts, styles and tags (menus, ads).
fn paste_text_links(page: &str, url: &str) -> Vec<String> {
    let text = SCRIPT.replace_all(page, " ");
    let text = super::decode_entities(&TAG.replace_all(&text, " "));
    let shown: Vec<String> = WRITTEN
        .find_iter(&text)
        .map(|m| m.as_str().to_string())
        .collect();
    pasted_links(&shown, url)
}

/// The addresses a paste at `page` writes out, on any host: its list. None
/// when `page` is no paste, whose text may name anything.
pub fn pasted_links(shown: &[String], page: &str) -> Vec<String> {
    let site = host_of(page);
    if !PASTES.contains(&site.as_str()) {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    shown
        .iter()
        .filter_map(|s| {
            let lower = s.to_ascii_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") {
                return url::Url::parse(s).ok();
            }
            // Written without its scheme: an address only on a site Haul
            // knows, where a file's or a list's name would be anything else.
            let u = url::Url::parse(&format!("https://{s}")).ok()?;
            let host = host_of(u.as_str());
            (super::known(&host).is_some() || PASTES.contains(&host.as_str()) || is_short_link(&u))
                .then_some(u)
        })
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .filter(|u| host_of(u.as_str()) != site && (u.path().len() > 1 || u.query().is_some()))
        .map(|u| u.to_string())
        .filter(|u| seen.insert(u.clone()))
        .collect()
}

/// Whether link `u` names a file (in its path or after `#`) by an archive's,
/// a part's or a media extension ([`FILE_EXTENSIONS`]).
pub(super) fn names_file(u: &str) -> bool {
    guess_name(u).is_some_and(|name| FILE_EXTENSION.is_match(&name))
}

static FILE_EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)\.(?:{FILE_EXTENSIONS})$")).unwrap());

/// The links in `page` to known hosts, wrappers and pastes, and to files
/// on other sites ([`names_file`]), absolute, each once. Also those written escaped (`https:\/\/…`, `https&#58;//…`), and
/// those a link carries to a redirector or dereferer (`/?https://…`,
/// `?url=https%3A…`, or in base64). What the page embeds ([`EMBEDDED`]) is
/// left out.
pub(super) fn links_in(page: &str, base: &url::Url, own: &str) -> Vec<String> {
    let page = super::html_links::without_ads(page);
    // The blogs a shortener leads through advertise others of its kind:
    // only the page that was asked for lists any.
    let shorteners = !is_shortener_host(&host_of(own)) && site_of(base.as_str()) == site_of(own);
    let downloads = super::html_links::downloads(&page);
    merge_links(&page, base, own, &downloads, shorteners)
}

/// The HTTP parser and browser both know which links were in the
/// download section. A short link outside it has no such evidence, unless
/// its site is one of [`SHORTENERS`] and the page may list them
/// (`shorteners`).
pub(super) fn merge_links(
    page: &str,
    base: &url::Url,
    own: &str,
    downloads: &[String],
    shorteners: bool,
) -> Vec<String> {
    let page = &EMBEDDED.replace_all(page, " ");
    let mut plain = std::borrow::Cow::Borrowed(page.as_ref());
    for escape in ["\\/", "\\u002F", "\\u002f"] {
        if plain.contains(escape) {
            plain = std::borrow::Cow::Owned(plain.replace(escape, "/"));
        }
    }
    if plain.contains('&') {
        plain = std::borrow::Cow::Owned(super::decode_entities(&plain));
    }
    let in_page = |page: &str| -> Vec<String> {
        HREF.captures_iter(page)
            .map(|c| c[1].to_string())
            .filter(|href| !href.starts_with('#'))
            .chain(BARE.find_iter(page).map(|m| m.as_str().to_string()))
            .collect()
    };
    // The plain copy first, for the page's order; then whatever decoding
    // may have cut short in the page as written.
    let mut found = downloads.to_vec();
    found.extend(in_page(&plain));
    if plain != page.as_ref() {
        found.extend(in_page(page));
    }
    let own_site = host_of(own);
    let own_site_of = site_of(own);
    let download_links: std::collections::HashSet<_> = downloads
        .iter()
        .filter_map(|raw| base.join(raw).ok())
        .filter(|u| site_of(u.as_str()) != own_site_of && carried(u).is_empty())
        .map(String::from)
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut raw_seen = std::collections::HashSet::new();
    found
        .iter()
        .filter(|raw| raw_seen.insert(raw.as_str()))
        .filter_map(|raw| base.join(&raw.replace("&amp;", "&")).ok())
        .flat_map(|u| {
            let carried = carried(&u);
            std::iter::once(u).chain(carried)
        })
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        // A host's front page is not a file.
        .filter(|u| u.path().len() > 1 || u.query().is_some())
        .filter_map(|mut u| {
            let host = host_of(u.as_str());
            if PASTES.contains(&host.as_str()) {
                // A paste site's own menu (its other pastes, its terms) is
                // not what a page on it lists; a paste is the same paste
                // whatever part of it a link points at.
                if host == own_site {
                    return None;
                }
                u.set_fragment(None);
                return Some(u.to_string());
            }
            let short = shorteners && is_short_link(&u);
            let u = u.to_string();
            (short
                || wraps(&u)
                || super::known_of(&u).is_some_and(|k| !k.wraps())
                || download_links.contains(&u)
                || (site_of(&u) != own_site_of && names_file(&u)))
            .then_some(u)
        })
        .filter(|u| u != own && seen.insert(u.clone()))
        .collect()
}

/// The addresses link `u` carries to a redirector or dereferer: its whole
/// query (`/?https://…`), a query value (percent-decoded), or a query value
/// or the last part of its path in base64 (standard or URL-safe, padded or
/// not), when it is an `http(s)://` address.
fn carried(u: &url::Url) -> Vec<url::Url> {
    use base64::{
        Engine as _,
        engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD},
    };
    let address = |s: &str| {
        let s = s.trim();
        (s.starts_with("http://") || s.starts_with("https://"))
            .then(|| url::Url::parse(s).ok())
            .flatten()
    };
    let unbase64 = |s: &str| {
        // Padded or not: the padding is dropped first.
        [STANDARD_NO_PAD, URL_SAFE_NO_PAD]
            .iter()
            .find_map(|engine| engine.decode(s.trim_end_matches('=')).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|s| address(&s))
    };
    let mut out = Vec::new();
    if let Some(query) = u.query() {
        out.extend(address(
            &percent_encoding::percent_decode_str(query).decode_utf8_lossy(),
        ));
    }
    for (_, value) in u.query_pairs() {
        out.extend(address(&value).or_else(|| unbase64(&value)));
    }
    if let Some(last) = u.path_segments().and_then(|mut s| s.next_back()) {
        out.extend(unbase64(last));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hosts_heading_says_the_file_is_gone() {
        let said = |page: &str| removed_on("https://host.example/abc", page);
        for page in [
            "<title>Host - Share files</title><h1>File Not Found</h1><p>The file is no longer available!</p>",
            "<title>File Not Found | Host</title>",
            "<h2 class=\"t\"><b>The file</b> was deleted.</h2>",
            "<h3>File has been removed</h3>",
            "<h1>The requested file could not be found</h1>",
        ] {
            assert!(said(page).is_some(), "{page}");
        }
        for page in [
            "<title>example.rar</title><h1>File found</h1>",
            "<h1>example.rar</h1><script>show('File Not Found')</script>",
            "<h1>example.rar</h1><p>File not found? Contact us.</p>",
            "<h1>How to fix: file not found in example.dll</h1>",
            "<h2>Page Not Found</h2>",
        ] {
            assert_eq!(said(page), None, "{page}");
        }
    }

    #[test]
    fn walk_removal_requires_the_original_site_before_input() {
        let home = "https://site.example/start";
        let heading = &["File Not Found"];
        assert!(walk_removed(home, home, 0, heading).is_some());
        assert!(walk_removed(home, home, 1, heading).is_none());
        assert!(walk_removed(home, "https://ads.example/", 0, heading).is_none());
        assert!(
            walk_removed(
                home,
                "https://site.example/error?e=File+was+removed",
                0,
                &[]
            )
            .is_some()
        );
    }

    #[test]
    fn a_hosts_error_address_says_the_file_is_gone() {
        let said = |url: &str| removed_at(&url::Url::parse(url).unwrap());
        assert_eq!(
            said("https://host.example/error?e=File+has+been+removed+due+to+inactivity.")
                .as_deref(),
            Some("host.example: File has been removed due to inactivity")
        );
        for url in [
            "https://host.example/error?e=Please+wait+60+seconds.",
            "https://host.example/error",
            "https://host.example/abc?e=File+has+been+removed",
        ] {
            assert_eq!(said(url), None, "{url}");
        }
    }

    #[test]
    fn a_title_names_a_file_only_by_its_whole_extension() {
        let named = |title: &str| named_in_title(&format!("<title>{title}</title>"));
        assert_eq!(
            named("Download Archive.part1.rar - Host").as_deref(),
            Some("Archive.part1.rar")
        );
        assert_eq!(named("Example.Notes.2026.Final | Blog"), None);
    }

    #[test]
    fn browser_titles_cannot_join_two_parts_or_drop_the_set_prefix() {
        assert_eq!(
            browser_part_name("Download Example Set.part2.rar - Host").as_deref(),
            Some("Example Set.part2.rar")
        );
        assert!(browser_part_name("Example.part1.rar | Example.part2.rar").is_none());
        assert!(browser_part_name("Example.part1.rar.bak").is_none());
    }

    #[test]
    fn a_page_title_names_the_release_alone() {
        assert_eq!(
            short_title("Download Example Files [v2] | Example Site").as_deref(),
            Some("Example Files [v2]")
        );
        assert_eq!(short_title("Example R").as_deref(), Some("Example R"));
        assert_eq!(short_title(" | Site"), None);
        // The separator written as a character reference, as blogs do.
        assert_eq!(
            page_title(
                r#"<meta property="og:title" content="Example Set-GRP &#187; SITE.example" />"#
            )
            .as_deref(),
            Some("Example Set-GRP")
        );
        // Named entities and reversed og:title attributes.
        assert_eq!(
            page_title(
                r#"<meta content="Example &ndash; Edition &raquo; SITE.example" property="og:title" />"#
            )
            .as_deref(),
            Some("Example – Edition")
        );
        assert_eq!(
            short_title("Example - Special Edition | Site").as_deref(),
            Some("Example - Special Edition")
        );
        assert_eq!(
            short_title("Example - Special Edition - Site").as_deref(),
            Some("Example - Special Edition")
        );
        assert_eq!(
            page_title(r#"<title id="t">Example Set &mdash; Site</title>"#).as_deref(),
            Some("Example Set")
        );
    }

    #[test]
    fn href_keeps_fragments_for_mega_and_named_links() {
        let base = url::Url::parse("https://blog.example/post/1").unwrap();
        let page = r##"<a href="#comments">Comments</a>
            <a href="https://mega.nz/file/AbCdEfGh#AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8">MEGA</a>
            <a href="https://pixeldrain.com/u/abc123#Archive.part01.rar">Part 1</a>"##;
        assert_eq!(
            links_in(page, &base, "https://blog.example/post/1"),
            [
                "https://mega.nz/file/AbCdEfGh#AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
                "https://pixeldrain.com/u/abc123#Archive.part01.rar",
            ]
        );
    }

    #[test]
    fn a_paste_lists_what_its_text_shows_on_any_host() {
        let shown = [
            "https://fuckingfast.net/abc123def456".to_string(),
            "https://zpaste.net/p/other".to_string(),
            "https://fuckingfast.net/".to_string(),
        ];
        assert_eq!(
            pasted_links(&shown, "https://zpaste.net/p/a1b2c"),
            ["https://fuckingfast.net/abc123def456"]
        );
        assert!(
            pasted_links(&shown, "https://blog.example/post").is_empty(),
            "only a paste's text is a list"
        );
    }

    /// Addresses written without `https://` count on hosts, wrappers and
    /// pastes Haul knows, and nowhere else.
    #[test]
    fn a_paste_lists_known_addresses_written_without_a_scheme() {
        let page = "<pre>Part 1: pixeldrain.com/u/abc123\nPart 2: filecrypt.cc/Container/AAAAAAAA.html\nsee readme.example/notes and example.com/x</pre>";
        assert_eq!(
            paste_text_links(page, "https://paste2.org/paste/example-set"),
            [
                "https://pixeldrain.com/u/abc123",
                "https://filecrypt.cc/Container/AAAAAAAA.html"
            ]
        );
    }

    #[test]
    fn a_paste_read_by_haul_gives_its_whole_list() {
        let page = r#"<html><head><script>var cdn = "https://cdn.example/lib/app.js";</script>
            <style>body { background: url(https://img.example/bg.png) }</style></head><body>
            <a href="/p/other">Recent paste</a>
            <a href="https://zpaste.net/pages/terms">Terms</a>
            <a href="https://casino.example/win"><img src="https://casino.example/ad.png"></a>
            <pre>https://fuckingfast.net/abc123def456#Archive.part01.rar
https://megaup.net/abc/Archive.part02.rar
https://unknown.example/f/x?y=1&amp;z=2</pre></body></html>"#;
        assert_eq!(
            paste_text_links(page, "https://zpaste.net/p/x9y8z"),
            [
                "https://fuckingfast.net/abc123def456#Archive.part01.rar",
                "https://megaup.net/abc/Archive.part02.rar",
                "https://unknown.example/f/x?y=1&z=2",
            ]
        );
    }

    #[test]
    fn a_paste_gives_its_links_not_its_sites_menu() {
        let page = r#"<a href="/p/other#tm-mobile">Recent paste</a>
            <a href="/pages/terms">Terms</a>
            <pre>https://mega.nz/file/AbCdEfGh#AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8</pre>"#;
        let base = url::Url::parse("https://zpaste.net/p/x9y8z").unwrap();
        assert_eq!(
            links_in(page, &base, "https://zpaste.net/p/x9y8z"),
            ["https://mega.nz/file/AbCdEfGh#AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"]
        );
    }

    #[test]
    fn an_anotepad_note_lists_the_links_its_text_shows() {
        // anotepad sends each link through its own checker, whose address
        // says nothing of where it goes; the note's text still names it.
        let url = "https://anotepad.com/notes/abc123";
        let page = r#"<html><head>
            <meta name="description" content="Download https://filecrypt.cc/Container/AAAAAAAA.html" />
            </head><body><a href="/notes/other">Other note</a>
            <div class="plaintext"><a href="/link-check?u=1.AAAAAAAA&amp;n=1" title="https://filecrypt.cc/Container/AAAAAAAA.html">https://filecrypt.cc/Container/AAAAAAAA.html</a>
            https://unknown.example/f/abc123</div>
            <a href="https://www.ads.example">Ad</a></body></html>"#;
        assert!(is_paste(url));
        let base = url::Url::parse(url).unwrap();
        assert_eq!(
            links_in(page, &base, url),
            ["https://filecrypt.cc/Container/AAAAAAAA.html"]
        );
        assert_eq!(
            paste_text_links(page, url),
            [
                "https://filecrypt.cc/Container/AAAAAAAA.html",
                "https://unknown.example/f/abc123",
            ]
        );
    }

    #[test]
    fn a_link_behind_a_redirector_or_written_escaped_is_found() {
        let base = url::Url::parse("https://blog.example/post/1").unwrap();
        let find = |page: &str| links_in(page, &base, "https://blog.example/post/1");
        for page in [
            r#"<a href="https://anon.example/?https://pixeldrain.com/u/abc">Part 1</a>"#,
            r#"<a href="/out?url=https%3A%2F%2Fpixeldrain.com%2Fu%2Fabc">Part 1</a>"#,
            r#"<a href="https://go.example/go?u=aHR0cHM6Ly9waXhlbGRyYWluLmNvbS91L2FiYw==">Part 1</a>"#,
            r#"<a href="https://go.example/to/aHR0cHM6Ly9waXhlbGRyYWluLmNvbS91L2FiYw">Part 1</a>"#,
            r#"<script>var links = {"one":"https:\/\/pixeldrain.com\/u\/abc"};</script>"#,
            r#"<script>var one = "https:\u002F\u002Fpixeldrain.com\u002Fu\u002Fabc";</script>"#,
            r#"<p>https&#58;//pixeldrain.com/u/abc</p>"#,
        ] {
            assert_eq!(find(page), ["https://pixeldrain.com/u/abc"], "{page}");
        }
        // An ad stays out however it is carried.
        let ads = r#"<a href="https://anon.example/?https://casino.example/win">Win</a>
            <a href="https://go.example/go?u=aHR0cHM6Ly9jYXNpbm8uZXhhbXBsZS93aW4=">Win</a>"#;
        assert!(find(ads).is_empty(), "{:?}", find(ads));
    }

    #[test]
    fn a_page_lists_links_on_known_shorteners_but_no_invitation_to_one() {
        let page = r#"<p><a href="https://ouo.io/AAAAAA">Part 1</a>
            <a href="https://short.example/abc123">Elsewhere</a>
            <a href="https://www.keeplinks.org/p1/abc123">All parts</a>
            <a href="https://ouo.io/ref/abc123">Earn money</a>
            <a href="https://ouo.io/">Shortener</a></p>"#;
        let own = "https://blog.example/post/1";
        let base = url::Url::parse(own).unwrap();
        assert_eq!(
            links_in(page, &base, own),
            [
                "https://ouo.io/AAAAAA",
                "https://www.keeplinks.org/p1/abc123"
            ]
        );
        // A shortener's own page, and a blog it leads through, advertise
        // others: the walk goes on instead.
        assert!(links_in(page, &base, "https://exe.io/abc123").is_empty());
        assert!(links_in(page, &base, "https://short.example/abc123").is_empty());
    }

    #[test]
    fn a_paste_names_a_known_shorteners_link_without_its_scheme() {
        let shown =
            ["ouo.io/AAAAAA", "short.example/abc123", "ouo.io/ref/abc123"].map(String::from);
        assert_eq!(
            pasted_links(&shown, "https://paste2.org/paste/abc123"),
            ["https://ouo.io/AAAAAA"]
        );
    }

    #[test]
    fn download_items_list_short_links_without_the_surrounding_ads() {
        let base = url::Url::parse("https://blog.example/post").unwrap();
        let page = r#"<a href="https://ads.example/banner">Ad</a>
          <div class="dl-wraps-item">
            <a href="https://short.example/abc">Mirror A</a>
            <a target="_blank" href='//other.example/def'>Mirror B</a>
            <a href="/help">Help</a>
            <a href="https://short.example/abc">Again</a>
            <a href="/out?url=https%3A%2F%2Fpixeldrain.com%2Fu%2Fabc">Direct</a>
          </div><a href="https://ads.example/other">More</a>"#;
        assert_eq!(
            links_in(page, &base, base.as_str()),
            [
                "https://short.example/abc",
                "https://other.example/def",
                "https://pixeldrain.com/u/abc"
            ]
        );
    }

    #[test]
    fn structured_mirrors_survive_nested_markup_and_unquoted_attributes() {
        let base = url::Url::parse("https://blog.example/post").unwrap();
        let html = r#"<div class="dl-wraps-item">
            <div><a href='https://one.example/abc'>one</a></div>
            <a href=https://two.example/abc>two</a>
            <button data-url='//three.example/abc?a=1&amp;b=2'>three</button>
            <a href='https://ads.example/banner' rel="nofollow sponsored">ad</a>
            <a rel='SPONSORED' href='https://ads.example/banner.zip'>install</a>
            <a rel='sponsored nofollow' href='https://pixeldrain.com/u/decoy001'>Download</a>
            <!-- <a href='https://stale.example/link'>old</a> -->
            <script>let template = "<a href='https://stale.example/template'>";</script>
            </div><button data-url='https://ads.example/outside'>More</button>
            <div class='download-links'><a data-href="//one.example/abc">same</a></div>"#;
        let expected = [
            "https://one.example/abc",
            "https://two.example/abc",
            "https://three.example/abc?a=1&b=2",
        ];
        assert_eq!(links_in(html, &base, base.as_str()), expected);
        let rendered = expected.map(str::to_string);
        assert_eq!(
            super::super::listed_links("https://ads.example/outside", base.as_str(), &rendered),
            expected
        );
    }

    #[test]
    fn a_page_gives_its_links_to_files_on_other_sites() {
        let page = r#"<video poster="https://cdn.example/trailer.jpg"><source src="https://cdn.example/trailer.webm" type="video/webm">
              <source src='https://cdn.example/trailer.mp4'>
              <a href="https://cdn.example/files/video.mkv">Download the video</a></video>
            <img src="https://img.example/cover.png"><audio src="https://cdn.example/theme.mp3"></audio>
            <VIDEO><SOURCE SRC=https://cdn.example/clip.mp4></VIDEO>
            <a href="https://unknown.example/x/Archive.part01.rar">Part 1</a>
            <a href="https://ff.example/abc#Archive.part02.rar">Part 2</a>
            <a href="/files/site.rar">This site's</a>
            <a href="https://cdn.blog.example/files/also-site.rar">This site's, too</a>
            <a href="https://casino.example/win">Ad</a>"#;
        let base = url::Url::parse("https://blog.example/post/1").unwrap();
        assert_eq!(
            links_in(page, &base, "https://blog.example/post/1"),
            [
                "https://cdn.example/files/video.mkv",
                "https://unknown.example/x/Archive.part01.rar",
                "https://ff.example/abc#Archive.part02.rar",
            ],
            "an address in a media tag's attributes is not a link the page lists"
        );
    }

    #[test]
    fn a_page_gives_its_links_to_known_hosts() {
        let page = r#"<a href="/about">About</a>
            <a href="https://casino.example/win">Ad</a>
            <a href="https://filecrypt.cc/Container/ABCDEF0123.html">Mirror 1</a>
            <a href='https://rapidgator.net/file/abc/R.part1.rar.html'>Part 1</a>
            <a href="https://rapidgator.net/">Rapidgator</a>
            <a href="https://zpaste.net/p/x9y8z">MEGA</a>
            <a href="https://zpaste.net/p/x9y8z#tm-mobile">MEGA, on a phone</a>
            <a href="https://zpaste.net/">zpaste</a>
            <p>Also: https://pixeldrain.com/u/xyz and https://filecrypt.cc/Container/ABCDEF0123.html again</p>"#;
        let base = url::Url::parse("https://blog.example/post/1").unwrap();
        assert_eq!(
            links_in(page, &base, "https://blog.example/post/1"),
            [
                "https://filecrypt.cc/Container/ABCDEF0123.html",
                "https://rapidgator.net/file/abc/R.part1.rar.html",
                "https://zpaste.net/p/x9y8z",
                "https://pixeldrain.com/u/xyz",
            ]
        );
    }
}

/// "Password:" (or its like in a few languages) and what follows, in a page's
/// text, as a post or a paste gives an archive's password beside its links.
static PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:archive\s+|rar\s+)?(?:password|passwort|passwd|pass|pwd|pw|mot de passe|contraseña|senha)",
        r#"\s*[:=]\s*(?:"([^"<>]{1,80})"|“([^”<>]{1,80})”|([^\s<>"']{1,80}))"#,
    ))
    .unwrap()
});

/// Words that say there is no password rather than give one.
const NO_PASSWORD: &[&str] = &[
    "none", "no", "nothing", "n/a", "na", "-", "--", "?", "required", "*", "empty", "free",
];

/// The archive password a page gives in its text, when it gives one: what
/// follows the first "Password:" outside its scripts and tags. A guess, so it
/// is only tried first; a wrong one costs one try before the others.
pub(super) fn password_in(page: &str) -> Option<String> {
    let text = SCRIPT.replace_all(page, " ");
    let text = super::decode_entities(&TAG.replace_all(&text, " "));
    PASSWORD.captures_iter(&text).find_map(|c| {
        // Quoted, it may hold spaces; bare, it ends at the first one.
        let quoted = c
            .get(1)
            .or_else(|| c.get(2))
            .map(|m| m.as_str().to_string());
        let value = quoted.unwrap_or_else(|| {
            c.get(3)
                .map_or("", |m| m.as_str())
                .trim_end_matches(['.', ',', ';', ')'])
                .to_string()
        });
        (!value.is_empty() && !NO_PASSWORD.contains(&value.to_ascii_lowercase().as_str()))
            .then_some(value)
    })
}

#[cfg(test)]
mod password_tests {
    use super::password_in;

    #[test]
    fn a_page_gives_its_archives_password() {
        let cases = [
            ("<p>Password: open-sesame</p>", Some("open-sesame")),
            (
                "<b>Archive password</b>: <code>www.site.example</code>",
                Some("www.site.example"),
            ),
            ("Passwort = Beispiel123.", Some("Beispiel123")),
            ("pw: abc123", Some("abc123")),
            (
                r#"Password: "open sesame" (case sensitive)"#,
                Some("open sesame"),
            ),
            ("Password: none", None),
            ("No password needed", None),
            ("<input type=\"password\" name=\"password\">", None),
            ("<script>var password = 'x'</script><p>links</p>", None),
        ];
        for (page, want) in cases {
            assert_eq!(password_in(page).as_deref(), want, "{page}");
        }
    }
}

#[cfg(test)]
mod challenge_tests {
    use super::{challenge_kind, challenged};

    /// Both checks name themselves in a header: Cloudflare's on any status
    /// it refuses with, AWS WAF's only on the statuses its check answers
    /// with (202 challenge, 405 captcha) — its header on a plain answer is
    /// no check, and an unrecognized action is none either.
    #[test]
    fn an_answer_names_its_check_by_its_headers() {
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = reqwest::header::HeaderMap::new();
            for &(name, value) in pairs {
                map.insert(
                    reqwest::header::HeaderName::from_static(name),
                    reqwest::header::HeaderValue::from_static(value),
                );
            }
            map
        };
        // Every answer Haul tells apart, as docs/protections.md lists them.
        use super::{Answer, Check, ResolveError, answer, settled};
        let matrix = [
            (200, vec![], Answer::Given),
            (206, vec![], Answer::Given),
            // Its check's header on a page that came is no check.
            (200, vec![("x-amzn-waf-action", "challenge")], Answer::Given),
            (202, vec![], Answer::NotYet),
            (204, vec![], Answer::NotYet),
            (
                202,
                vec![("x-amzn-waf-action", "challenge")],
                Answer::Check(Check::WafChallenge),
            ),
            (
                405,
                vec![("x-amzn-waf-action", "captcha")],
                Answer::Check(Check::WafCaptcha),
            ),
            // The pairs AWS does not document name no check.
            (202, vec![("x-amzn-waf-action", "captcha")], Answer::NotYet),
            (
                405,
                vec![("x-amzn-waf-action", "challenge")],
                Answer::Refused,
            ),
            (
                403,
                vec![("x-amzn-waf-action", "challenge")],
                Answer::Refused,
            ),
            (405, vec![], Answer::Refused),
            (
                403,
                vec![("cf-mitigated", "challenge")],
                Answer::Check(Check::Cloudflare),
            ),
            (
                503,
                vec![("cf-mitigated", "challenge"), ("retry-after", "7")],
                Answer::Check(Check::Cloudflare),
            ),
            (403, vec![("cf-mitigated", "block")], Answer::Refused),
            (403, vec![], Answer::Refused),
            (401, vec![], Answer::Refused),
            // A limit is a wait, whatever else it carries.
            (429, vec![], Answer::Limited),
            (429, vec![("cf-mitigated", "challenge")], Answer::Limited),
            (429, vec![("x-amzn-waf-action", "captcha")], Answer::Limited),
            (503, vec![], Answer::Limited),
            (404, vec![], Answer::Gone),
            (410, vec![], Answer::Gone),
            (500, vec![], Answer::Broken),
            (502, vec![], Answer::Broken),
        ];
        for (status, pairs, want) in matrix {
            let map = headers(&pairs);
            assert_eq!(answer(status, &map), want, "status {status} with {pairs:?}");
            // What a download makes of it. With no arm for the rest, a new
            // answer has to say here what becomes of the link.
            let left = settled("https://site.example/file.bin", status, &map);
            let fine = match want {
                Answer::Limited => matches!(left, Err(ResolveError::Wait { .. })),
                Answer::NotYet => matches!(left, Err(ResolveError::Network(_))),
                Answer::Gone | Answer::Broken => matches!(left, Err(ResolveError::Failed(_))),
                Answer::Check(_) | Answer::Refused | Answer::Given => left.is_ok(),
            };
            assert!(fine, "status {status} with {pairs:?} came to {left:?}");
        }
        let cases = [
            (403, vec![("cf-mitigated", "challenge")], true),
            (503, vec![("cf-mitigated", "CHALLENGE")], true),
            (403, vec![("cf-mitigated", "block")], false),
            (202, vec![("x-amzn-waf-action", "challenge")], true),
            (405, vec![("x-amzn-waf-action", "Captcha")], true),
            (429, vec![("cf-mitigated", "challenge")], false),
            (202, vec![("x-amzn-waf-action", "captcha")], false),
            (405, vec![("x-amzn-waf-action", "challenge")], false),
            (202, vec![("x-amzn-waf-action", "allow")], false),
            (200, vec![("x-amzn-waf-action", "challenge")], false),
            (200, vec![], false),
        ];
        assert_eq!(
            super::check(
                202,
                &headers(&[
                    ("cf-mitigated", "challenge"),
                    ("x-amzn-waf-action", "challenge")
                ])
            ),
            Some(super::Check::Conflicting)
        );
        for (status, pairs, want) in cases {
            assert_eq!(
                challenged(status, &headers(&pairs)),
                want,
                "status {status} with {pairs:?}"
            );
        }
    }

    #[test]
    fn a_check_page_names_its_kind() {
        let cases = [
            (
                "window._cf_chl_opt = {cvId: '3', cType: 'managed', cRay: 'abc123'};",
                Some("managed"),
            ),
            ("cType: 'non-interactive',", Some("non interactive")),
            ("cType:'interactive'", Some("interactive")),
            (
                "cType: 'precursor_interstitial',",
                Some("precursor interstitial"),
            ),
            ("<title>Just a moment...</title>", None),
        ];
        for (page, want) in cases {
            assert_eq!(challenge_kind(page).as_deref(), want, "{page}");
        }
    }
}

#[cfg(test)]
mod shield_tests {
    use reqwest::header::HeaderMap;

    use super::shield_name;

    #[test]
    fn a_check_page_names_another_shield_when_it_shows_one() {
        let mut datadome = HeaderMap::new();
        datadome.insert("x-datadome", "protected".parse().unwrap());
        assert_eq!(shield_name(&datadome, ""), Some("DataDome"));
        assert_eq!(
            shield_name(&HeaderMap::new(), "Reference #18.abc123.1700000000.abc"),
            Some("Akamai")
        );
        // A Cloudflare check carries neither, so the row keeps its name.
        assert_eq!(
            shield_name(&HeaderMap::new(), "<title>Just a moment...</title>"),
            None
        );
    }
}
