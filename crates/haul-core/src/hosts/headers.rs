//! What HTTP headers say: a file's name, type, length and range, and how long to wait.

use super::*;

/// RFC 5987's `filename*=UTF-8'<language>'<percent-encoded name>`, with the
/// language usually left empty.
pub(super) static CD_EXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)filename\*\s*=\s*UTF-8'[^']*'([^;]+)"#).unwrap());
pub(super) static CD_QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)filename\s*=\s*"([^"]+)""#).unwrap());
pub(super) static CD_PLAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)filename\s*=\s*([^";]+)"#).unwrap());

/// The file name in `Content-Disposition`, preferring the encoded form.
pub(crate) fn disposition_name(headers: &HeaderMap) -> Option<String> {
    let cd = headers.get(CONTENT_DISPOSITION)?.to_str().ok()?;
    let raw = CD_EXT
        .captures(cd)
        .or_else(|| CD_QUOTED.captures(cd))
        .or_else(|| CD_PLAIN.captures(cd))?
        .get(1)?
        .as_str()
        .trim();
    let name = percent_encoding::percent_decode_str(raw)
        .decode_utf8_lossy()
        .trim()
        .to_string();
    (!name.is_empty()).then_some(name)
}

pub(crate) fn content_type(headers: &HeaderMap) -> &str {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

/// Whether `Content-Type` is an HTML media type, case-insensitively.
pub(crate) fn is_html_type(headers: &HeaderMap) -> bool {
    let ct = content_type(headers);
    ct.to_ascii_lowercase().contains("html")
}

/// Whether `Content-Type` is `text/html`, case-insensitively.
pub(crate) fn is_text_html(headers: &HeaderMap) -> bool {
    content_type(headers)
        .to_ascii_lowercase()
        .contains("text/html")
}

/// Whether `Content-Type` is JSON, case-insensitively.
pub(crate) fn is_json_type(headers: &HeaderMap) -> bool {
    content_type(headers).to_ascii_lowercase().contains("json")
}

/// `Content-Length` as sent. Read from the header because reqwest reports a
/// HEAD response's body length, which is always zero.
pub(crate) fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Strips a leading ASCII case-insensitive `"bytes"` unit token.
fn strip_bytes_unit(v: &str) -> Option<&str> {
    let head = v.get(..5)?;
    head.eq_ignore_ascii_case("bytes").then(|| &v[5..])
}

/// `(start, total)` from `Content-Range: bytes START-END/TOTAL`.
pub(crate) fn content_range(headers: &HeaderMap) -> Option<(u64, Option<u64>)> {
    let v = headers.get(CONTENT_RANGE)?.to_str().ok()?.trim();
    let rest = strip_bytes_unit(v)?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let start = range.split_once('-')?.0.trim().parse().ok()?;
    Some((start, total.trim().parse().ok()))
}

/// The size a 416 states (`Content-Range: bytes */1234`), when it does.
pub(crate) fn unsatisfied_total(headers: &HeaderMap) -> Option<u64> {
    let v = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    strip_bytes_unit(v.trim())?
        .trim_start()
        .strip_prefix("*/")?
        .trim()
        .parse()
        .ok()
}

/// Upper bounds for bounded body reads so a redirected binary file or hostile
/// endpoint cannot OOM the process.
pub(crate) const HTML_LIMIT: usize = 4 * 1024 * 1024;
pub(crate) const JSON_LIMIT: usize = 4 * 1024 * 1024;
pub(crate) const DLC_LIMIT: usize = 4 * 1024 * 1024;
/// Upper bound on `Retry-After` waits (24 hours).
const MAX_RETRY_AFTER: u64 = 86_400;

/// Reads at most `max` bytes from `r`, slicing the final chunk cleanly.
pub(crate) async fn read_bounded(
    mut r: reqwest::Response,
    max: usize,
) -> Result<Vec<u8>, reqwest::Error> {
    let cap = content_length(r.headers())
        .and_then(|n| usize::try_from(n).ok())
        .map_or(0, |n| n.min(max));
    let mut out = Vec::with_capacity(cap);
    while out.len() < max {
        let Some(chunk) = r.chunk().await? else {
            break;
        };
        let room = max - out.len();
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    Ok(out)
}

/// Reads at most `max` bytes from `r` as UTF-8 (lossy).
pub(crate) async fn read_text_bounded(
    r: reqwest::Response,
    max: usize,
) -> Result<String, reqwest::Error> {
    let bytes = read_bounded(r, max).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Seconds from `Retry-After`: a count of seconds, or an HTTP date (RFC 9110
/// allows both forms; a host naming a date used to get the fallback wait
/// instead of the one it asked for). `default` when neither parses, capped
/// at 24h.
pub(crate) fn retry_after(headers: &HeaderMap, default: u64) -> u64 {
    let raw = headers.get(RETRY_AFTER).and_then(|v| v.to_str().ok());
    page_retry_after(raw, default)
}

/// Parse a browser-observed Retry-After with the same cap as HTTP requests.
pub fn page_retry_after(raw: Option<&str>, default: u64) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .or_else(|| raw.and_then(|v| http_date_seconds(v, std::time::SystemTime::now())))
        .unwrap_or(default)
        .min(MAX_RETRY_AFTER)
}

/// Seconds until the HTTP date `raw` names, or `None` when it is no date or
/// already past: a past date asks for no wait, and the caller falls back.
/// Only the IMF-fixdate form (`Wed, 21 Oct 2015 07:28:00 GMT`) is read — the
/// form `Retry-After` dates take; the obsolete RFC 850/asctime forms are not.
fn http_date_seconds(raw: &str, now: std::time::SystemTime) -> Option<u64> {
    let at = parse_http_date(raw.trim())?;
    let wait = at.duration_since(now).ok()?;
    Some(wait.as_secs() + u64::from(wait.subsec_nanos() != 0))
}

/// Parses an IMF-fixdate into a `SystemTime`, by calendar arithmetic (days
/// since the epoch), so no date crate is needed for one header.
fn parse_http_date(raw: &str) -> Option<std::time::SystemTime> {
    // `Wdy, DD Mon YYYY HH:MM:SS GMT` — fixed positions, weekday skipped.
    let b = raw.as_bytes();
    if !raw.is_ascii()
        || b.len() != 29
        || &raw[25..] != " GMT"
        || b[3] != b','
        || b[4] != b' '
        || b[7] != b' '
        || b[11] != b' '
        || b[16] != b' '
        || b[19] != b':'
        || b[22] != b':'
    {
        return None;
    }
    let digits = |lo: usize, hi: usize| raw[lo..hi].parse::<u32>().ok();
    let day = digits(5, 7)?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == &raw[8..11])? as u32
        + 1;
    let year = digits(12, 16)? as i64;
    let (hour, minute, second) = (digits(17, 19)?, digits(20, 22)?, digits(23, 25)?);
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let since_epoch = days
        .checked_mul(86_400)?
        .checked_add((hour * 3600 + minute * 60 + second) as i64)?;
    let epoch = std::time::SystemTime::UNIX_EPOCH;
    if since_epoch >= 0 {
        epoch.checked_add(std::time::Duration::from_secs(since_epoch as u64))
    } else {
        epoch.checked_sub(std::time::Duration::from_secs(since_epoch.unsigned_abs()))
    }
}

/// An IMF-fixdate for `at`, for tests that build a future `Retry-After`. The
/// inverse of [`parse_http_date`], by the same civil arithmetic.
#[cfg(test)]
pub(crate) fn http_date_text(at: std::time::SystemTime) -> String {
    let since = at
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (since / 86_400) as i64;
    let secs = since % 86_400;
    let (year, month, day) = civil_from_days(days);
    // 1970-01-01 was a Thursday; index 0 is Sunday.
    let weekday =
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][((days + 4).rem_euclid(7)) as usize];
    let month_name = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(month - 1) as usize];
    format!(
        "{weekday}, {day:02} {month_name} {year:04} {:02}:{:02}:{:02} GMT",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// The civil date `days` days from 1970-01-01 (the inverse of
/// [`days_from_civil`]).
#[cfg(test)]
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { y + 1 } else { y }, month, day)
}

/// Days from 1970-01-01 to `year`-`month`-`day` (Howard Hinnant's algorithm),
/// or `None` for a month/day the calendar has no such date in.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if day == 0 || day > max_day {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = ((month + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// A 429 from `host` as the wait it asks for, checked *before* Cloudflare's
/// `challenged()` so a 503 challenge still escalates to impersonation/browser.
pub(super) fn wait_429(
    r: &reqwest::Response,
    host: &str,
    otherwise: u64,
) -> Result<(), ResolveError> {
    if r.status().as_u16() == 429 {
        return wait_from(r, host, otherwise);
    }
    Ok(())
}

/// A 429 or 503 as the wait it asks for: a rate limit, not a refusal.
pub(crate) fn rate_limited(r: &reqwest::Response) -> Result<(), ResolveError> {
    wait_from(r, "", 90)
}

/// A 429 or 503 from `host` as the wait it asks for, `otherwise` seconds
/// when it names none.
pub(crate) fn wait_from(
    r: &reqwest::Response,
    host: &str,
    otherwise: u64,
) -> Result<(), ResolveError> {
    let status = r.status().as_u16();
    if matches!(status, 429 | 503) {
        let seconds = retry_after(r.headers(), otherwise);
        let host = if host.is_empty() {
            String::new()
        } else {
            format!("{host}: ")
        };
        return Err(ResolveError::Wait {
            seconds,
            message: format!("{host}{status} rate limited"),
        });
    }
    Ok(())
}

/// A 404, 410 or 5xx as a failure: gone or broken is not something a person
/// can fix in a browser.
pub(super) fn gone_or_broken(r: &reqwest::Response) -> Result<(), ResolveError> {
    let status = r.status().as_u16();
    if matches!(status, 404 | 410) || status >= 500 {
        return Err(ResolveError::Failed(format!("HTTP {status}")));
    }
    Ok(())
}

/// A host API's JSON answer. A rate limit is waited out, a server's trouble
/// is tried again, a missing file is gone, and an answer that is no JSON (a
/// gateway's error page) is the host's passing trouble too, not a dead link.
pub(super) async fn api_json<T: serde::de::DeserializeOwned>(
    r: reqwest::Response,
    host: &str,
) -> Result<T, ResolveError> {
    rate_limited(&r)?;
    let status = r.status().as_u16();
    if matches!(status, 404 | 410) {
        return Err(ResolveError::gone(format!("{host}: HTTP {status}")));
    }
    if status >= 500 {
        return Err(ResolveError::Network(format!("{host}: HTTP {status}")));
    }
    // A refusal may say why in the host's own words, which the resolver
    // reads; one that does not is a plain refusal.
    let refused = status >= 400;
    let bytes = read_bounded(r, JSON_LIMIT).await.map_err(|e| {
        if refused {
            ResolveError::Failed(format!("{host}: HTTP {status}"))
        } else {
            ResolveError::Network(format!(
                "{host}: not the answer expected ({})",
                error_text(e)
            ))
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|e| {
        if refused {
            ResolveError::Failed(format!("{host}: HTTP {status}"))
        } else {
            ResolveError::Network(format!("{host}: not the answer expected ({e})"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::parse_http_date;

    #[test]
    fn retry_after_preserves_zero_caps_delays_and_rounds_dates_up() {
        use std::time::Duration;
        let date = "Wed, 21 Oct 2015 07:28:00 GMT";
        let at = super::parse_http_date(date).unwrap();
        assert_eq!(
            super::http_date_seconds(date, at - Duration::from_millis(1001)),
            Some(2)
        );
        assert_eq!(super::http_date_seconds(date, at), Some(0));
        assert_eq!(
            super::http_date_seconds(date, at + Duration::from_secs(1)),
            None
        );
        for (raw, want) in [
            ("0", 0),
            (" 42 ", 42),
            ("90000", 86400),
            ("bogus", 90),
            ("-1", 90),
        ] {
            assert_eq!(super::page_retry_after(Some(raw), 90), want);
        }
    }

    #[test]
    fn parse_http_date_validates_calendar_days_and_ascii() {
        assert!(parse_http_date("Wed, 31 Feb 2027 00:00:00 GMT").is_none());
        assert!(parse_http_date("Wed, 29 Feb 2027 00:00:00 GMT").is_none());
        assert!(parse_http_date("Tue, 29 Feb 2028 00:00:00 GMT").is_some());
        assert!(parse_http_date("Wed, 31 Apr 2027 00:00:00 GMT").is_none());
        // 29-byte non-ASCII string must return None without panicking.
        let non_ascii = "éa, 01 Jan 2028 00:00:00 GMT";
        assert_eq!(non_ascii.len(), 29);
        assert!(parse_http_date(non_ascii).is_none());
    }
}
