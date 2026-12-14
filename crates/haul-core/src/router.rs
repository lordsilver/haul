//! The internet router, for a new public address: hosts limit what one
//! address may fetch (pixeldrain's 6 GB a day, waits per address), and a
//! home line usually gets a new address when the router redials.
//!
//! The router is found on the network by itself: an SSDP search for an
//! Internet Gateway Device, and a FRITZ!Box's known addresses when nothing
//! answers. Haul asks it over UPnP to redial (`ForceTermination`), which
//! needs no login where the router allows it; a FRITZ!Box that does not
//! takes its own login over TR-064. Then Haul waits for the line to be up
//! with another address. A command of the user's own covers any other
//! router.

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::LazyLock,
    time::Duration,
};

use regex::Regex;
use serde::Serialize;

/// How long a redial may take before Haul stops waiting.
const BACK_WITHIN: Duration = Duration::from_secs(120);

/// A router Haul can ask for a new address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Router {
    /// As it names itself, such as "FRITZ!Box 7530".
    pub model: String,
    /// The WAN connection service: its type and control address.
    #[serde(skip)]
    service: String,
    #[serde(skip)]
    control: String,
    /// TR-064's description, when the router has one (a FRITZ!Box does).
    #[serde(skip)]
    tr064: Option<String>,
    /// It turned a redial over UPnP away before: it needs its login.
    #[serde(skip)]
    pub upnp_refused: bool,
}

static MODEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<modelName>([^<]*)</modelName>").unwrap());
static SERVICE_TYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<serviceType>([^<]*)</serviceType>").unwrap());
static CONTROL_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<controlURL>([^<]*)</controlURL>").unwrap());
static LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^location:\s*(\S+)").unwrap());
static DIGEST_PARAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b([a-z0-9_-]+)\s*=\s*(?:"((?:[^"\\]|\\.)*)"|([^,\s]+))"#).unwrap()
});

/// Parses `<service>` blocks without ever bridging across `</service>`.
fn parse_services(xml: &str) -> Vec<(String, String)> {
    xml.split("</service>")
        .filter_map(|chunk| {
            let start = chunk.rfind("<service>")?;
            let block = &chunk[start..];
            let kind = SERVICE_TYPE.captures(block)?[1].trim().to_string();
            let control = CONTROL_URL.captures(block)?[1].trim().to_string();
            Some((kind, control))
        })
        .collect()
}

fn same_origin(base: &url::Url, target: &url::Url) -> bool {
    base.scheme() == target.scheme()
        && base.host() == target.host()
        && base.port_or_known_default() == target.port_or_known_default()
}

fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn valid_ssdp_location(place: &str, peer: IpAddr) -> bool {
    if !is_lan_ip(peer) {
        return false;
    }
    let Ok(url) = url::Url::parse(place) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(v4)) => IpAddr::V4(v4) == peer,
        Some(url::Host::Ipv6(v6)) => IpAddr::V6(v6) == peer,
        _ => false,
    }
}

/// Where a FRITZ!Box describes itself when nothing answers the search.
const FRITZ: [&str; 2] = [
    "http://fritz.box:49000/igddesc.xml",
    "http://192.168.178.1:49000/igddesc.xml",
];

/// The router on this network, when one answers; at `at` when given.
pub async fn find(http: &crate::hosts::Client, at: &str) -> Option<Router> {
    let places = if at.is_empty() {
        let mut places = search().await;
        places.extend(FRITZ.iter().map(|p| (*p).to_string()));
        places
    } else {
        vec![at.to_string()]
    };
    for place in places {
        if let Some(router) = describe(http, &place).await {
            return Some(router);
        }
    }
    None
}

/// Description addresses of the gateways that answer an SSDP search.
async fn search() -> Vec<String> {
    let Ok(socket) = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else {
        return Vec::new();
    };
    let ask = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n";
    if socket
        .send_to(ask.as_bytes(), "239.255.255.250:1900")
        .await
        .is_err()
    {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut buf = [0u8; 2048];
    let until = tokio::time::Instant::now() + Duration::from_secs(2);
    while let Ok(Ok((n, peer))) = tokio::time::timeout_at(until, socket.recv_from(&mut buf)).await {
        let answer = String::from_utf8_lossy(&buf[..n]);
        if let Some(c) = LOCATION.captures(&answer) {
            let place = c[1].to_string();
            if valid_ssdp_location(&place, peer.ip()) && !found.contains(&place) {
                found.push(place);
            }
        }
    }
    found
}

/// The router a description at `place` is, when it has a WAN connection.
async fn describe(http: &crate::hosts::Client, place: &str) -> Option<Router> {
    let r = http
        .get(place)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    let text = r.text().await.ok()?;
    let base = url::Url::parse(place).ok()?;
    let (service, control) = parse_services(&text).into_iter().find_map(|(kind, ctrl)| {
        let wan = kind.contains(":WANIPConnection:") || kind.contains(":WANPPPConnection:");
        if !wan {
            return None;
        }
        let target = base.join(&ctrl).ok()?;
        same_origin(&base, &target).then(|| (kind, target.to_string()))
    })?;
    let models: Vec<&str> = MODEL
        .captures_iter(&text)
        .filter_map(|c| c.get(1))
        .map(|m| m.as_str().trim())
        .collect();
    // The shortest name is the box's own ("FRITZ!Box 7530", not
    // "WANDevice - FRITZ!Box 7530").
    let model = models
        .iter()
        .min_by_key(|m| m.len())
        .map_or("Router", |m| m)
        .to_string();
    let tr064 = base
        .join("/tr64desc.xml")
        .ok()
        .filter(|u| same_origin(&base, u))
        .map(|u| u.to_string());
    Some(Router {
        model,
        service,
        control,
        tr064,
        upnp_refused: false,
    })
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn envelope(service: &str, action: &str) -> String {
    let service = xml_escape(service);
    format!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="{service}"/></s:Body></s:Envelope>"#
    )
}

fn field(xml: &str, name: &str) -> Option<String> {
    let start = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let end = xml[start..].find(&format!("</{name}>"))? + start;
    Some(xml[start..end].trim().to_string())
}

/// Why a redial brought no new address.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RedialError {
    /// The line came back with the address it had: this line keeps it, and
    /// redials on their own stop.
    #[error("{0}")]
    SameAddress(String),
    /// The router redials only with its login.
    #[error("{0}")]
    NeedsLogin(String),
    #[error("{0}")]
    Other(String),
}

impl From<String> for RedialError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl Router {
    async fn call(&self, http: &crate::hosts::Client, action: &str) -> Result<String, String> {
        let r = http
            .post(&self.control)
            .header("Content-Type", r#"text/xml; charset="utf-8""#)
            .header("SoapAction", format!("{}#{action}", self.service))
            .body(envelope(&self.service, action))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        if status >= 400 {
            let why = field(&text, "errorDescription").unwrap_or_else(|| format!("HTTP {status}"));
            return Err(why);
        }
        Ok(text)
    }

    /// Whether a redial needs the router's login (TR-064): a FRITZ!Box
    /// refuses the one over UPnP, as any router that turned it away before.
    pub fn needs_login(&self) -> bool {
        self.upnp_refused || self.model.contains("FRITZ!Box")
    }

    /// The address the internet sees, as the router says.
    pub async fn address(&self, http: &crate::hosts::Client) -> Option<String> {
        let text = self.call(http, "GetExternalIPAddress").await.ok()?;
        field(&text, "NewExternalIPAddress").filter(|a| !a.is_empty() && a != "0.0.0.0")
    }

    async fn connected(&self, http: &crate::hosts::Client) -> bool {
        self.call(http, "GetStatusInfo")
            .await
            .ok()
            .and_then(|t| field(&t, "NewConnectionStatus"))
            .is_some_and(|s| s == "Connected")
    }

    /// Waits for the line to be up with an address other than `before`,
    /// after something else made it redial.
    pub async fn settled(
        &self,
        http: &crate::hosts::Client,
        before: Option<String>,
    ) -> Result<String, RedialError> {
        wait_for_new(before, || async {
            (self.connected(http).await, self.address(http).await)
        })
        .await
    }

    /// Redials the line and waits for it to be up with another address:
    /// over UPnP, or, when the router refuses that, over TR-064 with
    /// `login`. Returns the new address.
    pub async fn redial(
        &self,
        http: &crate::hosts::Client,
        login: Option<(&str, &str)>,
    ) -> Result<String, RedialError> {
        let before = self.address(http).await;
        let asked = match self.call(http, "ForceTermination").await {
            Ok(_) => Ok(()),
            Err(upnp) => match (login, &self.tr064) {
                (Some((user, password)), Some(desc)) => tr064_redial(http, desc, user, password)
                    .await
                    .map_err(|e| RedialError::Other(format!("{upnp}; TR-064: {e}"))),
                _ => Err(RedialError::NeedsLogin(format!(
                    "{} refused to redial over UPnP ({upnp}); give Haul its login",
                    self.model
                ))),
            },
        };
        asked?;
        wait_for_new(before, || async {
            (self.connected(http).await, self.address(http).await)
        })
        .await
    }
}

/// Waits until the line is up with an address other than `before`.
async fn wait_for_new<F, Fut>(before: Option<String>, mut check: F) -> Result<String, RedialError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = (bool, Option<String>)>,
{
    // The line goes down first; asking at once would see the old address.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let started = tokio::time::Instant::now();
    let grace = started + Duration::from_secs(5);
    let until = started + BACK_WITHIN;
    let mut seen_down = false;
    while tokio::time::Instant::now() < until {
        match check().await {
            (true, Some(now)) => {
                if Some(&now) != before.as_ref() {
                    return Ok(now);
                }
                // Some routers take >3s to tear down PPPoE after ForceTermination;
                // wait out a short grace window if we haven't seen a disconnect yet.
                if seen_down || tokio::time::Instant::now() >= grace {
                    return Err(RedialError::SameAddress(format!(
                        "the line came back with the same address ({now}): this line keeps it"
                    )));
                }
            }
            _ => {
                seen_down = true;
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err(RedialError::Other(
        "the line did not come back within two minutes".into(),
    ))
}

/// TR-064's WAN service: PPP (DSL) when the router has it, else IP.
async fn tr064_redial(
    http: &crate::hosts::Client,
    desc: &str,
    user: &str,
    password: &str,
) -> Result<(), String> {
    let r = http
        .get(desc)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if !r.status().is_success() {
        return Err(format!("HTTP {}", r.status().as_u16()));
    }
    let text = r.text().await.map_err(|e| e.to_string())?;
    let base = url::Url::parse(desc).map_err(|e| e.to_string())?;
    let services = parse_services(&text);
    let (service, control) = services
        .iter()
        .find(|(t, _)| t.contains(":WANPPPConnection:"))
        .or_else(|| {
            services
                .iter()
                .find(|(t, _)| t.contains(":WANIPConnection:"))
        })
        .ok_or("no WAN connection service")?;
    let url = base.join(control).map_err(|e| e.to_string())?;
    if !same_origin(&base, &url) {
        return Err("refusing cross-origin TR-064 control URL".into());
    }
    let body = envelope(service, "ForceTermination");
    let send = |auth: Option<String>| {
        let mut req = http
            .post(url.clone())
            .header("Content-Type", r#"text/xml; charset="utf-8""#)
            .header("SoapAction", format!("{service}#ForceTermination"))
            .body(body.clone())
            .timeout(Duration::from_secs(10));
        if let Some(auth) = auth {
            req = req.header("Authorization", auth);
        }
        req.send()
    };
    let first = send(None).await.map_err(|e| e.without_url().to_string())?;
    let r = if first.status() == 401 {
        let challenge = first
            .headers()
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .ok_or("no login challenge")?
            .to_string();
        let req_uri = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        let auth = digest(&challenge, user, password, "POST", &req_uri)
            .ok_or("an unknown login challenge")?;
        send(Some(auth))
            .await
            .map_err(|e| e.without_url().to_string())?
    } else {
        first
    };
    match r.status().as_u16() {
        401 => Err("the router refused the login".into()),
        // Some routers answer once the line is already going down.
        s if s < 400
            || s == 500
                && r.text()
                    .await
                    .unwrap_or_default()
                    .contains("DisconnectInProgress") =>
        {
            Ok(())
        }
        s => Err(format!("HTTP {s}")),
    }
}

fn quote_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// An HTTP Digest answer (RFC 2617 / RFC 7616, MD5) to `challenge`.
fn digest(challenge: &str, user: &str, password: &str, method: &str, uri: &str) -> Option<String> {
    use md5::{Digest as _, Md5};
    let rest = challenge.trim_start();
    if !rest
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("digest "))
    {
        return None;
    }
    let params = &rest[7..];
    let part = |wanted: &str| -> Option<String> {
        DIGEST_PARAM.captures_iter(params).find_map(|c| {
            if !c[1].eq_ignore_ascii_case(wanted) {
                return None;
            }
            if let Some(quoted) = c.get(2) {
                Some(quoted.as_str().replace("\\\"", "\"").replace("\\\\", "\\"))
            } else {
                c.get(3).map(|m| m.as_str().to_string())
            }
        })
    };
    let realm = part("realm")?;
    let nonce = part("nonce")?;
    let qop = part("qop");
    let opaque = part("opaque");
    let hex = |s: String| -> String {
        Md5::digest(s.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let ha1 = hex(format!("{user}:{realm}:{password}"));
    let ha2 = hex(format!("{method}:{uri}"));
    let use_qop_auth = qop
        .as_deref()
        .is_some_and(|q| q.split(',').any(|t| t.trim().eq_ignore_ascii_case("auth")));
    let mut out = format!(
        r#"Digest username="{}", realm="{}", nonce="{}", uri="{}""#,
        quote_escape(user),
        quote_escape(&realm),
        quote_escape(&nonce),
        quote_escape(uri),
    );
    if use_qop_auth {
        let cnonce = format!("{:016x}", uuid::Uuid::new_v4().as_u128() as u64);
        let nc = "00000001";
        let response = hex(format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"));
        out.push_str(&format!(
            r#", qop=auth, nc={nc}, cnonce="{cnonce}", response="{response}", algorithm=MD5"#
        ));
    } else {
        let response = hex(format!("{ha1}:{nonce}:{ha2}"));
        out.push_str(&format!(r#", response="{response}", algorithm=MD5"#));
    }
    if let Some(opaque) = opaque {
        out.push_str(&format!(r#", opaque="{}""#, quote_escape(&opaque)));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_digest_answer_is_rfc_7616s() {
        // RFC 2617's example, with this cnonce.
        let challenge = r#"Digest realm="testrealm@host.com", qop="auth,auth-int", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41""#;
        let answer = digest(
            challenge,
            "Mufasa",
            "Circle Of Life",
            "GET",
            "/dir/index.html",
        )
        .unwrap();
        assert!(answer.contains(r#"realm="testrealm@host.com""#), "{answer}");
        assert!(answer.contains(r#"nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093""#));
        let cnonce = Regex::new(r#"cnonce="([^"]+)""#)
            .unwrap()
            .captures(&answer)
            .unwrap()[1]
            .to_string();
        use md5::{Digest as _, Md5};
        let hex = |s: &str| -> String {
            Md5::digest(s.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        let expected = hex(&format!(
            "{}:dcd98b7102dd2f0e8b11d0f600bfb0c093:00000001:{cnonce}:auth:{}",
            hex("Mufasa:testrealm@host.com:Circle Of Life"),
            hex("GET:/dir/index.html")
        ));
        assert!(answer.contains(&format!(r#"response="{expected}""#)));
        assert_eq!(digest("Basic realm=\"x\"", "u", "p", "GET", "/"), None);
    }

    #[test]
    fn soap_fields_and_descriptions() {
        assert_eq!(
            field(
                "<a><NewExternalIPAddress> 81.1.2.3 </NewExternalIPAddress></a>",
                "NewExternalIPAddress"
            )
            .as_deref(),
            Some("81.1.2.3")
        );
        assert_eq!(field("<a/>", "X"), None);
        let desc = r#"<root><device><modelName>FRITZ!Box 7530</modelName>
            <device><modelName>WANDevice - FRITZ!Box 7530</modelName>
            <service><serviceType>urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1</serviceType><controlURL>/igdupnp/control/WANCommonIFC1</controlURL></service>
            <service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>/igdupnp/control/WANIPConn1</controlURL></service>
            </device></device></root>"#;
        let found = parse_services(desc);
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].1, "/igdupnp/control/WANIPConn1");
        assert!(valid_ssdp_location(
            "http://192.168.178.1:49000/igddesc.xml",
            IpAddr::V4(Ipv4Addr::new(192, 168, 178, 1))
        ));
        assert!(!valid_ssdp_location(
            "http://127.0.0.1:8765/api/state",
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
        ));
        assert!(!valid_ssdp_location(
            "http://attacker.example/igddesc.xml",
            IpAddr::V4(Ipv4Addr::new(192, 168, 178, 1))
        ));
    }

    #[tokio::test]
    async fn a_redial_needs_another_address() {
        let same = wait_for_new(Some("1.1.1.1".into()), || async {
            (true, Some("1.1.1.1".to_string()))
        })
        .await;
        assert!(matches!(same, Err(RedialError::SameAddress(_))));
        let new = wait_for_new(Some("1.1.1.1".into()), || async {
            (true, Some("2.2.2.2".to_string()))
        })
        .await;
        assert_eq!(new.unwrap(), "2.2.2.2");
    }
}
