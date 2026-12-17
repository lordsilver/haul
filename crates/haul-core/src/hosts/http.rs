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
    pub(super) fresh: bool,
    /// Browser `User-Agent` overrides by site ([`site_of`]) for sites whose
    /// check a browser passed: Cloudflare's clearance holds only with the user
    /// agent it was given to. Applied per request on the shared client pools.
    pub(super) as_browser: Arc<Mutex<HashMap<String, (String, reqwest::header::HeaderValue)>>>,
    /// Sites (by [`site_of`]) that turned these clients' TLS handshake away
    /// with a browser check and let a browser's through: their files are
    /// asked for with a browser's handshake first ([`Http::send_file`]).
    /// An AWS WAF check never joins this set: it is scored on the page,
    /// not the handshake, so the retry answers as the first did.
    pub(super) gated: Arc<Mutex<HashSet<String>>>,
}

impl Http {
    /// Notes that `url`'s site let a browser's handshake through where it
    /// turned these clients away: its files are asked for so.
    pub(super) fn gates_on_handshake(&self, url: &str) {
        crate::lock::held(&self.gated).insert(site_of(url));
    }

    /// Sends `request`, built on [`Http::client`], for a file. A site that
    /// turns this client away with a browser check (by its TLS handshake:
    /// it holds no clearance a browser handed over) is asked again with a
    /// browser's handshake, and from then on with that first. The answer is
    /// the browser handshake's when it got past the check, else this one's.
    /// An AWS WAF answer is challenged too, so it draws the same one retry —
    /// which its page-scored check answers as before, harmlessly.
    pub async fn send_file(
        &self,
        request: reqwest::RequestBuilder,
    ) -> reqwest::Result<reqwest::Response> {
        let (client, request) = request.build_split();
        let request = request?;
        let site = site_of(request.url().as_str());
        // A browser hand-off attaches its own Cookie + User-Agent directly to
        // the request; keep it on plain reqwest just like `as_browser` so a
        // browser's clearance is never sent with primp's Chrome 158 handshake.
        let browser_handed = request.headers().contains_key(reqwest::header::COOKIE)
            && request.headers().contains_key(reqwest::header::USER_AGENT);
        let cleared = browser_handed || crate::lock::held(&self.as_browser).contains_key(&site);
        let gated = !cleared && crate::lock::held(&self.gated).contains(&site);
        if gated
            && let Some(answer) =
                super::impersonate::send(self.proxy.as_deref(), self.fresh, &request).await
        {
            return Ok(answer);
        }
        let again = request.try_clone();
        let answer = client.execute(request).await?;
        if cleared
            || gated
            || !super::generic::challenged(answer.status().as_u16(), answer.headers())
        {
            return Ok(answer);
        }
        let Some(again) = again else {
            return Ok(answer);
        };
        match super::impersonate::send(self.proxy.as_deref(), self.fresh, &again).await {
            Some(other)
                if !super::generic::challenged(other.status().as_u16(), other.headers()) =>
            {
                if !other.status().is_success() || matches!(other.status().as_u16(), 202 | 204) {
                    return Ok(other);
                }
                tracing::info!(
                    site,
                    "the site lets a browser's handshake through: files from it are asked for so"
                );
                crate::lock::held(&self.gated).insert(site);
                Ok(other)
            }
            _ => Ok(answer),
        }
    }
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
            fresh,
            as_browser: Arc::default(),
            gated: Arc::default(),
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

pub(super) fn is_loopback_or_link_local(url: &url::Url) -> bool {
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
            let d = d.trim_end_matches('.');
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
