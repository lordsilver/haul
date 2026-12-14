use crate::error::Error;
use crate::host::{self, RealmKind};
use crate::options::Options;
use crate::session::{self, Session};
use crate::{impls, net, runtime, shape, solve, transport};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PARAMETERS: &str = "window.__CF$cv$params=";
const SCRIPT_MARK: &str = "/cdn-cgi/challenge-platform/scripts/precursor/main.js";

#[derive(Clone, Debug)]
pub struct Injection {
    pub parameters: String,
    pub script: String,
}

#[derive(Clone, Debug)]
pub struct Refresh {
    pub cookie: Option<String>,
    pub posted: Vec<String>,
    pub elapsed: Duration,
}

pub fn injection(html: &str, page_url: &str) -> Option<Injection> {
    let start = html.find(PARAMETERS)? + PARAMETERS.len();
    let rest = &html[start..];
    let mut depth = 0usize;
    let mut end = None;
    for (index, byte) in rest.bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    end = Some(index + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let parameters = rest[..end?].to_string();
    let mark = html.find(SCRIPT_MARK)?;
    let quote = html[..mark].rfind(['\'', '"'])? + 1;
    let closing = html[mark..].find(['\'', '"'])? + mark;
    let script = impls::location::resolve_url(page_url, &html[quote..closing]);
    Some(Injection { parameters, script })
}

pub fn document(injection: &Injection) -> String {
    format!(
        "<!DOCTYPE html><html><head></head><body><script>{}{};</script><script src=\"{}\"></script></body></html>",
        PARAMETERS, injection.parameters, injection.script
    )
}

pub fn refresh(options: &Options, html: &str) -> Result<Refresh, Error> {
    let injection = injection(html, &options.url)
        .ok_or_else(|| Error::Document("no precursor script in the page".into()))?;
    solve::initialise_engine(options.v8_flags.as_deref());
    let session = session::current();
    let started = Instant::now();
    let outgoing = match options.transport {
        Some(_) => None,
        None => {
            let host_name = url::Url::parse(&options.url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_string))
                .ok_or_else(|| Error::Target("no host".into()))?;
            Some(transport::start(
                vec![host_name, "challenges.cloudflare.com".into()],
                options.proxy.clone(),
                session.clone(),
                options.request_timeout,
                options.traffic.clone(),
            ))
        }
    };
    let before = clearance_cookie(&session);
    std::thread::scope(|threads| {
        let handle = std::thread::Builder::new()
            .name("cf-precursor".into())
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(threads, || {
                session::enter(session.clone());
                run(options, &injection, &outgoing, before.clone(), started)
            })
            .expect("precursor thread");
        handle
            .join()
            .unwrap_or_else(|_| Err(Error::Document("precursor thread panicked".into())))
    })
}

fn run(
    options: &Options,
    injection: &Injection,
    outgoing: &Option<transport::Outgoing>,
    before: Option<String>,
    started: Instant,
) -> Result<Refresh, Error> {
    let session = session::current();
    let isolate = &mut solve::new_isolate();
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Auto);
    isolate.set_modify_code_generation_from_strings_callback(
        impls::trusted_types::modify_code_generation,
    );
    v8::scope!(let scope, isolate);
    let bootstrap = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, bootstrap);
    impls::document::prepare_undetectable(scope);
    shape::shape();
    net::response_sender_new();
    match (&options.transport, outgoing) {
        (Some(custom), _) => {
            net::install(net::Backend::Custom(custom.clone(), session.jar.clone()))
        }
        (None, Some(outgoing)) => net::install(net::Backend::Live(outgoing.clone())),
        (None, None) => return Err(Error::Document("no network backend".into())),
    }
    let realm =
        impls::window::create_realm(scope, RealmKind::Page, &options.url, None, None, "page");
    host::set_nav_start(realm, 0.0);
    impls::scripts::load_document(scope, realm, &document(injection));
    let deadline = Instant::now() + options.wait;
    runtime::run_until(scope, deadline, || posted(&before).is_some());
    let cookie = clearance_cookie(&session).filter(|cookie| Some(cookie) != before.as_ref());
    let posted = net::sent()
        .into_iter()
        .filter(|(_, url, _)| url.contains("/precursor/") && !url.contains("main.js"))
        .map(|(method, url, status)| {
            format!(
                "{method} {url} {}",
                status
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "pending".into())
            )
        })
        .collect();
    Ok(Refresh {
        cookie,
        posted,
        elapsed: started.elapsed(),
    })
}

fn posted(before: &Option<String>) -> Option<String> {
    clearance_cookie(&session::current()).filter(|cookie| Some(cookie) != before.as_ref())
}

fn clearance_cookie(session: &Arc<Session>) -> Option<String> {
    let jar = session.jar.lock().expect("cookie jar");
    jar.cookies
        .values()
        .flatten()
        .find(|(name, _)| name == "cf_clearance")
        .map(|(_, value)| value.clone())
}

#[cfg(test)]
mod tests {
    use super::injection;

    #[test]
    fn stray_closing_brace_before_object_does_not_underflow() {
        assert!(injection("window.__CF$cv$params=};", "https://site.example/").is_none());
    }
}
