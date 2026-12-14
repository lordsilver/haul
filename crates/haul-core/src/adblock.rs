//! Network-level ad, pop-under, and tracker blocking for Haul's browser passes.
//!
//! Two complementary layers keep ad scripts, pop-under loaders, and trackers
//! from executing in browser passes without breaking first-party host pages or
//! verification widgets:
//! 1. [`BLOCKED_URL_PATTERNS`]: top ad/pop-under/tracker URL wildcards sent
//!    straight to Chromium via `Network.setBlockedURLs` (zero CDP round-trips,
//!    works immediately even offline).
//! 2. Full EasyList + EasyPrivacy filtering backed by `brave/adblock-rust`,
//!    cached on disk as a FlatBuffers snapshot (`adblock/engine.dat`) so
//!    subsequent startups load in ~2 ms and check third-party subresources in
//!    ~140 µs. First-party host requests, same-known-host aliases, localhost,
//!    and verification providers (Cloudflare, CutCaptcha, hCaptcha, reCAPTCHA)
//!    are always preserved.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use adblock::{Engine as AdblockEngine, request::Request};

use crate::hosts;

/// Top ad, pop-under, and tracker URL patterns passed directly to Chromium's
/// `Network.setBlockedURLs` so they are dropped inside Chromium's network
/// stack with zero DevTools round-trips.
pub const BLOCKED_URL_PATTERNS: &[&str] = &[
    "*://*.googlesyndication.com/*",
    "*://*.doubleclick.net/*",
    "*://*.googleadservices.com/*",
    "*://*.adservice.google.com/*",
    "*://*.google-analytics.com/*",
    "*://*.googletagmanager.com/*",
    "*://*.popads.net/*",
    "*://*.popcash.net/*",
    "*://*.propellerads.com/*",
    "*://*.monetag.com/*",
    "*://*.exoclick.com/*",
    "*://*.exosrv.com/*",
    "*://*.juicyads.com/*",
    "*://*.adsterra.com/*",
    "*://*.highperformanceformat.com/*",
    "*://*.profitableratecpm.com/*",
    "*://*.hilltopads.net/*",
    "*://*.clickadu.com/*",
    "*://*.admaven.com/*",
    "*://*.onclickperformance.com/*",
    "*://*.trafficjunky.net/*",
    "*://*.trafficstars.com/*",
    "*://*.a-ads.com/*",
    "*://*.mgid.com/*",
    "*://*.taboola.com/*",
    "*://*.outbrain.com/*",
    "*://*.hotjar.com/*",
    "*://*.clarity.ms/*",
    "*://*.facebook.net/en_US/fbevents.js*",
];

/// Filter lists fetched into Haul's data directory and compiled into a local
/// FlatBuffers snapshot.
const FILTER_LISTS: &[&str] = &[
    "https://easylist.to/easylist/easylist.txt",
    "https://easylist.to/easylist/easyprivacy.txt",
];

/// Refresh the cached filter lists weekly.
const REFRESH_AFTER: Duration = Duration::from_secs(7 * 24 * 3600);

/// Domains that must never be blocked as third-party subresources (verification
/// widgets and their supporting static assets).
const PRESERVED_SITES: &[&str] = &[
    "cloudflare.com",
    "cloudflareinsights.com",
    "cutcaptcha.net",
    "hcaptcha.com",
    "recaptcha.net",
    "gstatic.com",
];

static ENGINE: LazyLock<RwLock<Option<Arc<AdblockEngine>>>> = LazyLock::new(|| RwLock::new(None));
static REFRESHING: AtomicBool = AtomicBool::new(false);
const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;

fn cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("adblock").join("engine.dat")
}

/// Loads any cached `adblock/engine.dat` immediately (~2 ms) and, if missing
/// or older than [`REFRESH_AFTER`], refreshes EasyList + EasyPrivacy in the
/// background without blocking startup.
pub fn spawn_init(data_dir: PathBuf) {
    if !enabled() {
        tracing::info!("ad blocking is off (HAUL_ADBLOCK=off)");
        return;
    }
    let path = cache_path(&data_dir);
    tokio::spawn(async move {
        let load_path = path.clone();
        let fresh = tokio::task::spawn_blocking(move || {
            let Ok(bytes) = std::fs::read(&load_path) else {
                return false;
            };
            let mut engine = AdblockEngine::default();
            if engine.deserialize(&bytes).is_err() {
                return false;
            }
            *crate::lock::write(&ENGINE) = Some(Arc::new(engine));
            tracing::debug!(bytes = bytes.len(), "loaded cached adblock filter engine");
            std::fs::metadata(&load_path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .is_some_and(|age| age < REFRESH_AFTER)
        })
        .await
        .unwrap_or(false);
        if fresh {
            return;
        }
        if REFRESHING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                REFRESHING.store(false, Ordering::Release);
            }
        }
        let _reset = Reset;
        if let Err(e) = refresh_lists(&path).await {
            tracing::debug!("adblock filter list refresh skipped: {e}");
        }
    });
}

async fn refresh_lists(cache: &Path) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(format!("Haul/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;
    let mut combined = String::new();
    for url in FILTER_LISTS {
        let resp = client.get(*url).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("{url}: HTTP {}", resp.status()));
        }
        let text = hosts::read_text_bounded(resp, MAX_LIST_BYTES)
            .await
            .map_err(|e| e.to_string())?;
        combined.push_str(&text);
        combined.push('\n');
    }
    if combined.trim().is_empty() {
        return Err("empty filter lists".into());
    }
    let cache_path = cache.to_path_buf();
    let (engine, bytes) = tokio::task::spawn_blocking(move || {
        // Haul only runs `check_network_request`, so skip cosmetic CSS rules
        // to cut `engine.dat` size and RAM usage significantly.
        let mut filter_set = adblock::lists::FilterSet::new(false);
        filter_set.add_filter_list(
            combined,
            adblock::lists::ParseOptions {
                rule_types: adblock::lists::RuleTypes::NetworkOnly,
                ..Default::default()
            },
        );
        let engine = AdblockEngine::new_with_filter_set(filter_set);
        let bytes = engine.serialize();
        (engine, bytes)
    })
    .await
    .map_err(|e| e.to_string())?;
    if let Some(parent) = cache_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let tmp = cache_path.with_extension("dat.tmp");
    if tokio::fs::write(&tmp, &bytes).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, &cache_path).await;
    }
    *crate::lock::write(&ENGINE) = Some(Arc::new(engine));
    tracing::info!(
        kb = bytes.len() / 1024,
        "updated adblock filter engine cache"
    );
    Ok(())
}

/// Whether passes block ads at all: `HAUL_ADBLOCK=off` turns it off, to
/// tell what blocking does to a site.
pub fn enabled() -> bool {
    std::env::var("HAUL_ADBLOCK").as_deref() != Ok("off")
}

/// Whether an ad's request is answered empty instead of failed
/// (`HAUL_ADBLOCK=quiet`), and no address is refused outright, so a page
/// checking that its ads loaded finds they did.
pub fn quiet() -> bool {
    std::env::var("HAUL_ADBLOCK").as_deref() == Ok("quiet")
}

/// Puts an engine made of `rules` (filter list lines) in effect, as a test
/// does to pass pages with blocking on.
pub fn load_rules(rules: &str) {
    *crate::lock::write(&ENGINE) = Some(Arc::new(AdblockEngine::new_with_list_text(rules)));
}

/// Whether the EasyList + EasyPrivacy engine is loaded and ready for
/// subresource filtering.
pub fn is_loaded() -> bool {
    enabled() && crate::lock::read(&ENGINE).is_some()
}

/// Maps a CDP `Network.ResourceType` string to the type name `adblock-rust`
/// expects. DevTools calls a frame's page a `Document` like the main one:
/// the caller names a frame's `Subdocument`.
fn cdp_resource_type(cdp_type: &str) -> &'static str {
    match cdp_type {
        "Script" => "script",
        "Subdocument" => "subdocument",
        "XHR" | "Fetch" => "xmlhttprequest",
        "Image" => "image",
        "Stylesheet" => "stylesheet",
        "Font" => "font",
        "Media" => "media",
        "Ping" | "Beacon" => "ping",
        "WebSocket" => "websocket",
        _ => "other",
    }
}

fn is_local_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.ends_with(".localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]"
}

/// Decides whether a non-Document subresource request from `page_url` should
/// be blocked using the loaded [`AdblockEngine`].
pub fn should_block_subresource(url: &str, page_url: &str, cdp_type: &str, method: &str) -> bool {
    let engine = crate::lock::read(&ENGINE).clone();
    let Some(engine) = engine else {
        return false;
    };
    should_block_with(&engine, url, page_url, cdp_type, method)
}

fn should_block_with(
    engine: &AdblockEngine,
    url: &str,
    page_url: &str,
    cdp_type: &str,
    method: &str,
) -> bool {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return false;
    }
    let (Ok(parsed), Ok(page_parsed)) = (url::Url::parse(url), url::Url::parse(page_url)) else {
        return false;
    };
    let (Some(req_host), Some(page_host)) = (parsed.host_str(), page_parsed.host_str()) else {
        return false;
    };
    if is_local_host(req_host) || is_local_host(page_host) {
        return false;
    }
    // First-party and same-known-host alias preservation (e.g.,
    // vik1ngf1le.online <-> vikingfile.com) so host functionality never breaks.
    let req_site = hosts::site_of(url);
    if req_site == hosts::site_of(page_url) || hosts::same_known_host(page_url, url) {
        return false;
    }
    if PRESERVED_SITES.contains(&req_site.as_str()) {
        return false;
    }
    // Preserve Google's reCAPTCHA endpoints without allowing Google ads.
    if (req_host.eq_ignore_ascii_case("www.google.com")
        || req_host.eq_ignore_ascii_case("google.com"))
        && parsed.path().starts_with("/recaptcha")
    {
        return false;
    }
    let Ok(req) = Request::new(url, page_url, cdp_resource_type(cdp_type), method) else {
        return false;
    };
    engine.check_network_request(&req).should_block()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_engine() -> AdblockEngine {
        let rules = "\
||ads.example^$third-party
@@||ads.example/allowed.js$third-party
||pop.example/loader.js$script
||site.example/download.js
||vikingfile.com/static/app.js
||challenges.cloudflare.com^
||v2.cutcaptcha.net^
";
        AdblockEngine::new_with_list_text(rules)
    }

    #[test]
    fn blocks_third_party_ads_but_preserves_first_party_aliases_local_and_captchas() {
        let engine = test_engine();
        // Third-party ad script & popup loader are blocked, while @@ allowlist exceptions are respected.
        assert!(should_block_with(
            &engine,
            "https://ads.example/banner.js",
            "https://site.example/f/abc123",
            "Script",
            "GET"
        ));
        assert!(!should_block_with(
            &engine,
            "https://ads.example/allowed.js",
            "https://site.example/f/abc123",
            "Script",
            "GET"
        ));
        assert!(should_block_with(
            &engine,
            "https://pop.example/loader.js",
            "https://site.example/f/abc123",
            "Script",
            "GET"
        ));
        // First-party scripts are preserved even if a rule would match.
        assert!(!should_block_with(
            &engine,
            "https://site.example/download.js",
            "https://site.example/f/abc123",
            "Script",
            "GET"
        ));
        // Same-known-host aliases (vik1ngf1le.online -> vikingfile.com) are preserved.
        assert!(!should_block_with(
            &engine,
            "https://vikingfile.com/static/app.js",
            "https://vik1ngf1le.online/f/abc123",
            "Script",
            "GET"
        ));
        // Local stand-in test pages are never blocked.
        assert!(!should_block_with(
            &engine,
            "https://ads.example/banner.js",
            "http://short.localhost:8080/adlayer",
            "Script",
            "GET"
        ));
        // Verification widgets (Cloudflare Turnstile, CutCaptcha, reCAPTCHA) are preserved.
        assert!(!should_block_with(
            &engine,
            "https://challenges.cloudflare.com/turnstile/v0/api.js",
            "https://vikingfile.com/f/abc123",
            "Script",
            "GET"
        ));
        assert!(!should_block_with(
            &engine,
            "https://v2.cutcaptcha.net/captcha/widget.js",
            "https://filecrypt.cc/Container/AAAAAAAA.html",
            "Script",
            "GET"
        ));
        assert!(!should_block_with(
            &engine,
            "https://www.google.com/recaptcha/api.js",
            "https://site.example/f/abc123",
            "Script",
            "GET"
        ));
    }
}
