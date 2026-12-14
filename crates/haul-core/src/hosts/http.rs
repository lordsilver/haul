//! The HTTP clients a resolver uses, per route, with the clearances a browser handed over.

use super::*;

/// HTTP clients for one route (direct or through the proxy). Both share a
/// cookie jar, as one browser session would.
#[derive(Clone)]
pub struct Http {
    pub client: Client,
    pub no_redirect: Client,
    pub via_proxy: bool,
    /// The User-Agent both clients send, for a page that also reports it.
    pub user_agent: String,
    /// The cookie jar both clients share.
    pub jar: Arc<reqwest::cookie::Jar>,
    pub(super) proxy: Option<String>,
    /// Browser `User-Agent` overrides by site ([`site_of`]) for sites whose
    /// check a browser passed: Cloudflare's clearance holds only with the user
    /// agent it was given to. Applied per request on the shared client pools.
    pub(super) as_browser: Arc<Mutex<HashMap<String, (String, reqwest::header::HeaderValue)>>>,
}

impl Http {
    pub fn new(proxy: Option<&str>, user_agent: &str) -> Result<Self, String> {
        Self::with(proxy, user_agent, false)
    }

    /// With `fresh`, no connection is kept for the next request, so a proxy
    /// that gives each connection another address gives each download one.
    pub fn with(proxy: Option<&str>, user_agent: &str, fresh: bool) -> Result<Self, String> {
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let (client, no_redirect) = clients(proxy, user_agent, fresh, &jar)?;
        Ok(Self {
            client,
            no_redirect,
            via_proxy: proxy.is_some(),
            user_agent: user_agent.to_string(),
            jar,
            proxy: proxy.map(str::to_string),
            as_browser: Arc::default(),
        })
    }

    /// Takes the clearance a browser with `user_agent` got past the check
    /// in front of `page`'s site (its cookies, `Set-Cookie` lines): requests
    /// to that site carry them and send that user agent from now on
    /// ([`Http::for_page`]), as Cloudflare lets the clearance through only
    /// with the user agent it was given to.
    pub fn add_clearance(&self, page: &str, cookies: &[String], user_agent: Option<&str>) {
        // Where the requests go: in stand-in mode the stand-in, which the
        // browser got the cookies from.
        let Ok(url) = url::Url::parse(&reach(page)) else {
            return;
        };
        // Record the browser's User-Agent first: cookies sent without the user
        // agent they hold with would only be turned away.
        if let Some(agent) = user_agent.filter(|a| !a.is_empty() && *a != self.user_agent) {
            match reqwest::header::HeaderValue::from_str(agent) {
                Ok(header) => {
                    crate::lock::held(&self.as_browser)
                        .insert(site_of(page), (agent.to_string(), header));
                }
                Err(e) => {
                    tracing::warn!("invalid browser user agent: {e}");
                    return;
                }
            }
        }
        for cookie in cookies {
            self.jar.add_cookie_str(cookie, &url);
        }
    }

    /// These clients for requests to `url`'s site: with the user agent of
    /// the browser whose clearance they carry there ([`Http::add_clearance`]),
    /// else as they are.
    pub fn for_page(&self, url: &str) -> Http {
        let as_browser = crate::lock::held(&self.as_browser);
        let Some((ua, header)) = (!as_browser.is_empty())
            .then(|| as_browser.get(&site_of(url)))
            .flatten()
            .cloned()
        else {
            return self.clone();
        };
        drop(as_browser);
        Http {
            client: self.client.with_user_agent(header.clone()),
            no_redirect: self.no_redirect.with_user_agent(header),
            user_agent: ua,
            ..self.clone()
        }
    }
}

/// A reqwest client whose every request goes where [`reach`] sends it: to
/// its stand-in in stand-in mode, else where it says.
#[derive(Clone, Debug, Default)]
pub struct Client {
    inner: reqwest::Client,
    user_agent: Option<reqwest::header::HeaderValue>,
}

impl Client {
    fn with_user_agent(&self, user_agent: reqwest::header::HeaderValue) -> Self {
        Self {
            inner: self.inner.clone(),
            user_agent: Some(user_agent),
        }
    }

    pub fn get(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::GET, url)
    }

    pub fn post(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, url)
    }

    pub fn head(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::HEAD, url)
    }

    pub fn request(
        &self,
        method: reqwest::Method,
        url: impl AsRef<str>,
    ) -> reqwest::RequestBuilder {
        let req = self.inner.request(method, reach(url.as_ref()).as_ref());
        match &self.user_agent {
            Some(ua) => req.header(reqwest::header::USER_AGENT, ua.clone()),
            None => req,
        }
    }
}

impl From<reqwest::Client> for Client {
    fn from(inner: reqwest::Client) -> Self {
        Self {
            inner,
            user_agent: None,
        }
    }
}

fn is_loopback_or_link_local(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(v4)) => v4.is_loopback() || v4.is_link_local() || v4.is_unspecified(),
        Some(url::Host::Ipv6(v6)) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_link_local() || v4.is_unspecified())
        }
        Some(url::Host::Domain(d)) => {
            d.eq_ignore_ascii_case("localhost") || d.to_ascii_lowercase().ends_with(".localhost")
        }
        None => false,
    }
}

/// Redirect policy that follows up to 10 redirects while refusing cross-zone
/// redirects from a public host to loopback or link-local addresses (SSRF).
fn safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let started_local = attempt
            .previous()
            .first()
            .is_some_and(is_loopback_or_link_local);
        if !started_local && is_loopback_or_link_local(attempt.url()) {
            return attempt.error("refused redirect to local address");
        }
        attempt.follow()
    })
}

/// A route's two clients, following redirects and not, on cookie jar `jar`.
pub(super) fn clients(
    proxy: Option<&str>,
    user_agent: &str,
    fresh: bool,
    jar: &Arc<reqwest::cookie::Jar>,
) -> Result<(Client, Client), String> {
    let stand_in = stand_in().is_some();
    let build = |follow: bool| {
        let mut b = reqwest::Client::builder()
            .no_proxy()
            .user_agent(user_agent)
            .cookie_provider(jar.clone())
            .connect_timeout(Duration::from_secs(if proxy.is_some() { 30 } else { 20 }))
            .read_timeout(Duration::from_secs(60));
        if !follow {
            b = b.redirect(reqwest::redirect::Policy::none());
        } else if !stand_in {
            b = b.redirect(safe_redirect_policy());
        }
        if fresh {
            b = b.pool_max_idle_per_host(0);
        }
        if stand_in {
            b = b.dns_resolver(super::stand_in::Resolver);
        }
        if let Some(p) = proxy {
            let mut p = reqwest::Proxy::all(remote_dns(p)).map_err(|e| format!("proxy: {e}"))?;
            if stand_in {
                // Stand-ins are on this computer, out of the proxy's reach.
                p = p.no_proxy(reqwest::NoProxy::from_string("localhost"));
            }
            b = b.proxy(p);
        }
        b.build().map(Client::from).map_err(|e| e.to_string())
    };
    Ok((build(true)?, build(false)?))
}

/// Resolve host names on the proxy, so DNS does not leak around it.
pub(super) fn remote_dns(proxy: &str) -> String {
    match proxy.strip_prefix("socks5://") {
        Some(rest) => format!("socks5h://{rest}"),
        None => proxy.to_string(),
    }
}

/// Session tokens resolvers reuse between calls.
#[derive(Debug, Default)]
pub struct Tokens {
    pub(crate) rapidgator: Mutex<Option<String>>,
    /// When vikingfile's `check-file` may be asked next: one lookup at a
    /// time, spaced out, since it turns a burst away with 429.
    pub(crate) vikingfile_next: tokio::sync::Mutex<Option<std::time::Instant>>,
}

/// Everything a resolver may use.
pub struct Cx<'a> {
    pub http: &'a Http,
    pub cfg: &'a Config,
    pub tokens: &'a Tokens,
    /// The route to JDownloader's key service, which a `.dlc` is decrypted
    /// through: the service's own, not that of the host the file came from.
    pub key_service: &'a Http,
}
