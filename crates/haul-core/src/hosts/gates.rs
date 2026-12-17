//! The gates sites put in front of a file, recognised from what the page
//! shows, whichever site it is on. Most blocks are the same few products used
//! on many sites, so knowing one by its own marks works on every site that
//! uses it, and the row can say what stands in the way instead of "a page".
//! Recognising a gate answers nothing by itself: one Haul has no answer for
//! goes to a person, as before; one the desktop app's browser gets past, by
//! itself or with Haul answering it there, goes to that browser.

/// A gate, by the product behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Cloudflare's Turnstile box, which a real browser usually passes on its
    /// own.
    Turnstile,
    /// Google's reCAPTCHA.
    Recaptcha,
    /// hCaptcha.
    Hcaptcha,
    /// An ALTCHA proof of work, which a client can compute.
    Altcha,
    /// Friendly Captcha's proof of work.
    FriendlyCaptcha,
    /// GeeTest's puzzle.
    Geetest,
    /// CutCaptcha's checkbox and, for a visit its service doubts, jigsaw,
    /// which the desktop app answers in its browser.
    Cutcaptcha,
    /// A press-and-hold control: sustained pointer events, not a discrete
    /// click, are what completes it.
    PressHold,
    /// A ticketed download: the page mints a job and the client polls (or
    /// subscribes) until the file is staged and its link appears.
    Ticketed,
    /// DataDome's edge check and challenge page.
    DataDome,
    /// Akamai Bot Manager's cookies and deny page.
    Akamai,
    /// Imperva's (Incapsula's) session cookies and probe script.
    Imperva,
    /// HUMAN's challenge cookies.
    Human,
}

impl Gate {
    /// Whether the desktop app's browser gets past it with nobody's help:
    /// Turnstile usually lets one through, a proof of work is the browser's
    /// to compute, and CutCaptcha's checkbox and jigsaw are answered there
    /// by Haul. A reCAPTCHA or hCaptcha checkbox or invisible widget is
    /// pressed there once (the answer polling its response field); when
    /// the widget answers with a picture puzzle instead, the walk stops
    /// pressing and the page goes to a person, as below. The other edge
    /// shields (DataDome, Akamai, Imperva, HUMAN) usually let a real
    /// browser through silently or with a press the walk can do, on the
    /// same reasoning as Turnstile; a puzzle variant will stall the walk
    /// back to a person. Another picture or puzzle needs a person.
    pub fn passes_in_browser(self) -> bool {
        matches!(
            self,
            Self::Turnstile
                | Self::Recaptcha
                | Self::Hcaptcha
                | Self::Altcha
                | Self::FriendlyCaptcha
                | Self::Cutcaptcha
                | Self::PressHold
                | Self::DataDome
                | Self::Akamai
                | Self::Imperva
                | Self::Human
        )
    }

    /// Its name, as the row says it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Turnstile => "Cloudflare Turnstile",
            Self::Recaptcha => "reCAPTCHA",
            Self::Hcaptcha => "hCaptcha",
            Self::Altcha => "an ALTCHA proof of work",
            Self::FriendlyCaptcha => "Friendly Captcha",
            Self::Geetest => "a GeeTest puzzle",
            Self::Cutcaptcha => "a CutCaptcha puzzle",
            Self::PressHold => "a press-and-hold check",
            Self::Ticketed => "a ticketed download (a job to poll)",
            Self::DataDome => "DataDome",
            Self::Akamai => "Akamai bot manager",
            Self::Imperva => "Imperva",
            Self::Human => "HUMAN challenge",
        }
    }
}

/// Each gate and the marks its widget leaves in a page: its script's
/// address, its element or the field it fills in. Lower-case.
const MARKS: &[(Gate, &[&str])] = &[
    (
        Gate::Turnstile,
        &["challenges.cloudflare.com/turnstile", "cf-turnstile"],
    ),
    (
        Gate::Recaptcha,
        &[
            "google.com/recaptcha",
            "recaptcha.net/recaptcha",
            "g-recaptcha",
            "grecaptcha",
        ],
    ),
    (
        Gate::Hcaptcha,
        &["hcaptcha.com/1/api.js", "h-captcha", "hcaptcha-response"],
    ),
    (
        Gate::Altcha,
        &["<altcha-widget", "altcha.min.js", "name=\"altcha\""],
    ),
    (Gate::FriendlyCaptcha, &["frc-captcha", "friendlycaptcha"]),
    (Gate::Geetest, &["geetest", "gt4.js", "initgeetest"]),
    // Its newer form names only its key (`data-sitekey="cc_…"`).
    (Gate::Cutcaptcha, &["cutcaptcha", "data-sitekey=\"cc_"]),
    (
        Gate::PressHold,
        &[
            "press & hold",
            "press and hold",
            "hold to confirm",
            "keep holding",
            "px-captcha",
        ],
    ),
    (
        Gate::Ticketed,
        &[
            "poll_after_ms",
            "\"status\": \"queued\"",
            "\"status\":\"queued\"",
            "job_id",
            "generating your download",
            "preparing your file",
        ],
    ),
    // "datadome" matches prose as readily as a shield, like GeeTest's bare
    // name above; markup comes first, so a page that merely talks about it
    // is still named only when its loaded code says nothing earlier.
    (
        Gate::DataDome,
        &["datadome", "captcha-delivery.com", "dd_testcookie"],
    ),
    // Akamai's bot-manager cookies: bm_sz is named in plenty of site code,
    // but a page carrying it in its markup is carrying Akamai.
    (Gate::Akamai, &["_abck", "ak_bmsc", "bm_sz"]),
    (Gate::Imperva, &["visid_incap", "incap_ses_", "reese84"]),
    // HUMAN coins its press-and-hold as px-captcha, which PressHold above
    // already claims; first marked wins, so a px-captcha page is a
    // press-and-hold whatever else it carries.
    (Gate::Human, &["_px3", "_pxvid", "_pxhd"]),
];

/// The gate `page` shows, when it shows one Haul knows. A page's own code
/// may name products it does not show (a site that can use several keeps
/// code for each), so marks in its markup, a script it loads or an element,
/// come before words in its inline code and comments: filecrypt.cc's page
/// loads CutCaptcha while its code still names reCAPTCHA (2026-11-08).
pub fn detect(page: &str) -> Option<Gate> {
    let page = page.to_ascii_lowercase();
    first_marked(&markup(&page)).or_else(|| first_marked(&page))
}

/// What a generic page tells us before a browser has rendered it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageGate {
    Known(Gate),
    /// The page mentions a provider but may have an independent download.
    Unconfirmed,
}

fn widget_visible(el: &lol_html::html_content::Element<'_, '_>) -> bool {
    !el.has_attribute("hidden")
        && !el
            .get_attribute("aria-hidden")
            .is_some_and(|s| s.eq_ignore_ascii_case("true"))
}

fn widget_source(el: &lol_html::html_content::Element<'_, '_>, domains: &[&str]) -> bool {
    if el.tag_name() != "iframe" {
        return true;
    }
    let Some(src) = el.get_attribute("src") else {
        return false;
    };
    let src = if src.starts_with("//") {
        format!("https:{src}")
    } else {
        src
    };
    url::Url::parse(&src).ok().is_some_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.host_str().is_some_and(|host| {
                domains.iter().any(|d| {
                    host == *d
                        || host
                            .strip_suffix(d)
                            .is_some_and(|prefix| prefix.ends_with('.'))
                })
            })
    })
}

/// A site-wide script, example in a comment or compatibility field alone
/// does not establish that the download needs a person. With several forms
/// the browser can establish which controls actually belong together.
pub(super) fn on_page(page: &str) -> Option<PageGate> {
    use lol_html::{HtmlRewriter, Settings, element};
    let gate = detect(page)?;
    if !matches!(gate, Gate::Recaptcha | Gate::Hcaptcha) {
        return Some(PageGate::Known(gate));
    }
    let mut forms = 0;
    let mut google = false;
    let mut hcaptcha = false;
    let settings = Settings::new()
        .append_element_content_handler(element!("form", |_| {
            forms += 1;
            Ok(())
        }))
        .append_element_content_handler(element!(
            ".g-recaptcha, iframe[src*='/recaptcha/']",
            |el| {
                google |= widget_visible(el) && widget_source(el, &["google.com", "recaptcha.net"]);
                Ok(())
            }
        ))
        .append_element_content_handler(element!(
            ".h-captcha, iframe[src*='hcaptcha.com/']",
            |el| {
                hcaptcha |= widget_visible(el) && widget_source(el, &["hcaptcha.com"]);
                Ok(())
            }
        ));
    let mut reader = HtmlRewriter::new(settings, |_: &[u8]| {});
    let parsed = reader
        .write(page.as_bytes())
        .and_then(|_| reader.end())
        .is_ok();
    Some(match (parsed && forms <= 1, google, hcaptcha) {
        (true, true, false) => PageGate::Known(Gate::Recaptcha),
        (true, false, true) => PageGate::Known(Gate::Hcaptcha),
        _ => PageGate::Unconfirmed,
    })
}

/// [`detect`] for a page Haul read itself, not in a browser: the gate only
/// when one gate alone is marked (in its markup, else anywhere in it). A
/// page that marks several is "a gate" until a browser says which it shows,
/// so a row never names the wrong one ([`marks_in`] keeps them all for the
/// log).
pub fn detect_alone(page: &str) -> Option<Gate> {
    let page = page.to_ascii_lowercase();
    let alone = |p: &str| -> Option<Option<Gate>> {
        let marked: Vec<Gate> = MARKS
            .iter()
            .filter(|(_, marks)| marks.iter().any(|m| p.contains(m)))
            .map(|(gate, _)| *gate)
            .collect();
        match marked.as_slice() {
            [] => None,
            [one] => Some(Some(*one)),
            _ => Some(None),
        }
    };
    alone(&markup(&page)).or_else(|| alone(&page)).flatten()
}

/// Each gate whose marks `page` holds, with the marks found, in order: what
/// a log shows when a page names more than one.
pub fn marks_in(page: &str) -> Vec<(Gate, Vec<&'static str>)> {
    let page = page.to_ascii_lowercase();
    MARKS
        .iter()
        .filter_map(|(gate, marks)| {
            let found: Vec<_> = marks.iter().copied().filter(|m| page.contains(m)).collect();
            (!found.is_empty()).then_some((*gate, found))
        })
        .collect()
}

/// The gate a message of Haul's names, by its [`Gate::name`].
pub fn named_in(message: &str) -> Option<Gate> {
    MARKS
        .iter()
        .map(|(gate, _)| *gate)
        .find(|gate| message.contains(gate.name()))
}

fn first_marked(page: &str) -> Option<Gate> {
    MARKS
        .iter()
        .find(|(_, marks)| marks.iter().any(|m| page.contains(m)))
        .map(|(gate, _)| *gate)
}

/// Lower-case `page` without its inline scripts' code and its comments; a
/// script's own tag, which holds its address, stays.
fn markup(page: &str) -> String {
    let mut out = String::with_capacity(page.len());
    let mut rest = page;
    loop {
        let comment = rest.find("<!--");
        let Some(at) = rest.find("<script").into_iter().chain(comment).min() else {
            break;
        };
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if comment == Some(at) {
            rest = rest.find("-->").map_or("", |i| &rest[i + 3..]);
            continue;
        }
        let open = rest.find('>').map_or(rest.len(), |i| i + 1);
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        rest = rest.find("</script").map_or("", |i| &rest[i..]);
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_pages_distinguish_widgets_from_shared_scripts_and_other_forms() {
        for page in [
            "<!-- <div class='g-recaptcha'></div> -->",
            "<div class='h-captcha' hidden></div>",
            "<div class='h-captcha' aria-hidden='true'></div>",
            "<script src='https://js.hcaptcha.com/1/api.js'></script><iframe src='https://other.example/hcaptcha.com/'></iframe>",
            "<iframe src='https://other.example/google.com/recaptcha/'></iframe>",
            "<script>if (window.grecaptcha) showDownload()</script>",
            "<script src='https://js.hcaptcha.com/1/api.js'></script>",
            "<form><div class='h-captcha'></div></form><form><button>Download</button></form>",
        ] {
            assert_eq!(on_page(page), Some(PageGate::Unconfirmed), "{page}");
        }
        assert_eq!(
            on_page(
                "<div class='h-captcha'></div><textarea name='g-recaptcha-response'></textarea>"
            ),
            Some(PageGate::Known(Gate::Hcaptcha))
        );
        assert_eq!(
            on_page("<iframe src='https://www.google.com/recaptcha/api2/anchor'></iframe>"),
            Some(PageGate::Known(Gate::Recaptcha))
        );
    }

    #[test]
    fn each_gate_is_known_by_its_own_marks() {
        let cases = [
            (
                r#"<div class="cf-turnstile" data-sitekey="x"></div>"#,
                Gate::Turnstile,
            ),
            (
                r#"<script src="https://www.google.com/recaptcha/api.js"></script>"#,
                Gate::Recaptcha,
            ),
            (r#"<div class="g-recaptcha"></div>"#, Gate::Recaptcha),
            (
                r#"<script src="https://js.hcaptcha.com/1/api.js"></script>"#,
                Gate::Hcaptcha,
            ),
            (
                r#"<altcha-widget challengeurl="/c"></altcha-widget>"#,
                Gate::Altcha,
            ),
            (
                r#"<div class="frc-captcha" data-sitekey="x"></div>"#,
                Gate::FriendlyCaptcha,
            ),
            (r#"<script>initGeetest({})</script>"#, Gate::Geetest),
            (
                r#"<script src="https://cdn.cutcaptcha.net/captcha/abc123.js"></script>"#,
                Gate::Cutcaptcha,
            ),
            (
                r#"<script>var CUTCAPTCHA_MISERY_KEY = "abc123";</script>"#,
                Gate::Cutcaptcha,
            ),
            (
                r#"<div id="px-captcha" role="button">Press &amp; Hold</div>"#,
                Gate::PressHold,
            ),
            (
                r#"{"job_id":"abc123","status":"queued","poll_after_ms":2000}"#,
                Gate::Ticketed,
            ),
            (
                r#"<script src="https://geo.captcha-delivery.com/c.js"></script>"#,
                Gate::DataDome,
            ),
            (
                r#"<script>document.cookie = "datadome=xyz; path=/";</script>"#,
                Gate::DataDome,
            ),
            (
                r#"<script>document.cookie = "_abck=xyz; path=/";</script>"#,
                Gate::Akamai,
            ),
            (r#"<meta name="bm_sz" content="xyz">"#, Gate::Akamai),
            (
                r#"<script>var s = "visid_incap_123";</script>"#,
                Gate::Imperva,
            ),
            (
                r#"<script src="https://files.example.com/reese84.js"></script>"#,
                Gate::Imperva,
            ),
            (
                r#"<script>document.cookie = "_px3=xyz; path=/";</script>"#,
                Gate::Human,
            ),
        ];
        for (page, gate) in cases {
            assert_eq!(detect(page), Some(gate), "{page}");
        }
    }

    #[test]
    fn what_a_page_loads_comes_before_what_its_code_names() {
        let page = r#"<script>if (window.grecaptcha) { grecaptcha.reset(); }</script>
            <!-- <div class="g-recaptcha"></div> -->
            <script src="https://api.cutcaptcha.net/v1/api.js"></script>
            <div id="puzzle-captcha"></div>"#;
        assert_eq!(detect(page), Some(Gate::Cutcaptcha));
        assert_eq!(
            marks_in(page),
            [
                (Gate::Recaptcha, vec!["g-recaptcha", "grecaptcha"]),
                (Gate::Cutcaptcha, vec!["cutcaptcha"]),
            ]
        );
        // Named only in code, a gate is still found.
        assert_eq!(
            detect(r#"<script>var CUTCAPTCHA_MISERY_KEY = "abc123";</script>"#),
            Some(Gate::Cutcaptcha)
        );
        // An unclosed script or comment ends the markup.
        assert_eq!(
            detect("<div class=\"g-recaptcha\"></div><script>cutcaptcha"),
            Some(Gate::Recaptcha)
        );
        assert_eq!(detect("<!-- grecaptcha"), Some(Gate::Recaptcha));
        // CutCaptcha's newer form, named by its key alone (plan PASS-05).
        assert_eq!(
            detect_alone(r#"<div class="captcha" data-sitekey="cc_abc123"></div>"#),
            Some(Gate::Cutcaptcha)
        );
        // Haul's own read names a gate only when the page marks one alone.
        assert_eq!(
            detect_alone("<div class=\"g-recaptcha\"></div><div class=\"cutcaptcha\"></div>"),
            None
        );
        assert_eq!(
            detect_alone("<div class=\"cutcaptcha\"></div><script>grecaptcha</script>"),
            Some(Gate::Cutcaptcha)
        );
    }

    /// The gates the desktop app's browser gets past with nobody asked go
    /// there: its checkbox is pressed and a puzzle it answers with stops
    /// the walk for a person. A picture or a puzzle Haul has no answer
    /// for goes to a person straight away.
    #[test]
    fn the_gates_a_browser_gets_past() {
        for gate in [
            Gate::Turnstile,
            Gate::Recaptcha,
            Gate::Hcaptcha,
            Gate::Altcha,
            Gate::FriendlyCaptcha,
            Gate::Cutcaptcha,
        ] {
            assert!(gate.passes_in_browser(), "{}", gate.name());
        }
        for gate in [Gate::Geetest, Gate::Ticketed] {
            assert!(!gate.passes_in_browser(), "{}", gate.name());
        }
        assert!(Gate::PressHold.passes_in_browser());
        // The other edge shields usually let a real browser through with
        // nobody asked, as Turnstile does.
        for gate in [Gate::DataDome, Gate::Akamai, Gate::Imperva, Gate::Human] {
            assert!(gate.passes_in_browser(), "{}", gate.name());
        }
    }

    #[test]
    fn a_px_captcha_is_a_press_and_hold_whatever_its_cookies_say() {
        // HUMAN's control is the press-and-hold PressHold already claims,
        // so px-captcha wins over HUMAN's cookies on the same page.
        let page =
            r#"<script>var p = "_px3=xyz";</script><div id="px-captcha">Press &amp; Hold</div>"#;
        assert_eq!(detect(page), Some(Gate::PressHold));
    }

    #[test]
    fn two_shields_at_once_is_not_alone() {
        // Both shields marked in the same tier (inline code, since
        // neither loads a script tag here): not alone.
        let page = r#"<script>var a = "captcha-delivery.com";</script><script>var s = "visid_incap_123";</script>"#;
        assert_eq!(detect_alone(page), None);
        // One shield alone is named.
        assert_eq!(
            detect_alone(r#"<script src="https://geo.captcha-delivery.com/c.js"></script>"#),
            Some(Gate::DataDome)
        );
    }

    #[test]
    fn a_page_without_a_gate_is_none() {
        assert_eq!(
            detect("<title>Download Example</title><a href='/file'>Download</a>"),
            None
        );
    }
}
