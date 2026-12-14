use crate::error::Error;
use crate::host::{self, RealmKind};
use crate::impls::interact::Navigated;
use crate::outcome::{Clearance, Exit, Fingerprint, MachineState, Outcome, Verdict};
use crate::session::{self, Session};
use crate::{
    bindings, drift, geo, identity, impls, machine, net, options::Options, runtime, shape,
    transport,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Round {
    status: u16,
    protocol: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    escalated: bool,
    failed: bool,
    unchallenged: bool,
    errors: Vec<String>,
}

enum Pending {
    Fetch,
    Carried {
        url: String,
        protocol: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
}

pub fn solve(options: &Options) -> Result<Outcome, Error> {
    let started = Instant::now();
    let target = url::Url::parse(&options.url).map_err(|error| Error::Target(error.to_string()))?;
    let host_name = target
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| Error::Target("no host".into()))?
        .to_string();
    if let Some(proxy) = &options.proxy {
        transport::check_proxy(proxy).map_err(Error::Proxy)?;
    }
    let machine = machine::load(options.machine.as_deref());
    machine::enter(machine);
    let seed = options.seed.unwrap_or_else(drift::profile_seed);
    let country = resolve_country(options)?;
    let zone = country
        .as_deref()
        .and_then(geo::time_zone)
        .map(str::to_string)
        .or_else(|| {
            machine
                .value("timeZone")
                .and_then(|zone| zone.as_str())
                .map(str::to_string)
        });
    if let Some(zone) = &zone {
        session::zone::claim(zone).map_err(Error::Machine)?;
    }
    let identity = options
        .synthetic
        .then(|| identity::synthesise(seed, options.allow_gpu_swap, zone.as_deref()))
        .flatten();
    session::enter(Session::on_machine(seed, identity, machine, zone));
    let session = session::current();
    if let Some(cancel) = &options.cancel {
        session.set_cancel(cancel.clone());
    }
    if let Some(identity) = session.identity.as_ref() {
        host::log(format!(
            "identity {} {} cores {} GB {}x{} @{}x {} {:?}",
            identity.gpu,
            identity.cores,
            identity.memory,
            identity.screen.0,
            identity.screen.1,
            identity.device_pixel_ratio,
            identity.time_zone,
            identity.languages
        ));
    }
    initialise_engine(options.v8_flags.as_deref());
    let outgoing = match options.transport {
        Some(_) => None,
        None => Some(transport::start(
            vec![host_name.clone(), "challenges.cloudflare.com".into()],
            options.proxy.clone(),
            session.clone(),
            options.request_timeout,
            options.traffic.clone(),
        )),
    };
    let mut pending = Pending::Fetch;
    let mut escalated = false;
    let mut failed = false;
    let mut errors: Vec<String> = Vec::new();
    let mut last: Option<Round> = None;
    for round in 0..options.max_rounds.max(1) {
        let done = in_thread(&session, options, &outgoing, pending, started)?;
        escalated |= done.escalated;
        failed |= done.failed;
        errors.extend(done.errors.clone());
        let challenged = challenge_page(done.status, &done.headers, &done.body);
        pending = Pending::Carried {
            url: done.url.clone(),
            protocol: done.protocol.clone(),
            headers: done.headers.clone(),
            body: done.body.clone(),
        };
        last = Some(done);
        if !challenged {
            break;
        }
        host::log(format!(
            "round {} ended on another challenge after {:.0} ms",
            round + 1,
            started.elapsed().as_secs_f64() * 1000.0
        ));
    }
    let done = last.ok_or_else(|| Error::Unsolved {
        elapsed: started.elapsed(),
        script_errors: errors.clone(),
    })?;
    let challenged = challenge_page(done.status, &done.headers, &done.body);
    let blocked = blocked_page(done.status, &done.headers, &done.body);
    let cleared = !challenged && !blocked;
    let verdict = if blocked {
        Verdict::Blocked
    } else if !cleared {
        Verdict::NotCleared
    } else if done.unchallenged {
        Verdict::Unchallenged
    } else if escalated {
        Verdict::Escalated
    } else if failed {
        Verdict::Failed
    } else if cleared {
        Verdict::Passed
    } else {
        Verdict::NotCleared
    };
    Ok(Outcome {
        status: done.status,
        protocol: done.protocol.clone(),
        location: done
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("location"))
            .map(|(_, value)| crate::impls::location::resolve_url(&done.url, value)),
        body: String::from_utf8_lossy(&done.body).into_owned(),
        cleared,
        verdict,
        fingerprint: fingerprint(),
        exit: session.exit().map(|exit| Exit {
            address: exit.address,
            colo: exit.colo,
            country: exit.country,
        }),
        elapsed: started.elapsed(),
        state: state(),
        clearance: clearance(&done.url, &host_name, &session.jar),
        script_errors: errors,
    })
}

fn in_thread(
    session: &Arc<Session>,
    options: &Options,
    outgoing: &Option<transport::Outgoing>,
    pending: Pending,
    started: Instant,
) -> Result<Round, Error> {
    std::thread::scope(|threads| {
        let handle = std::thread::Builder::new()
            .name("cf-round".into())
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(threads, || {
                session::enter(session.clone());
                round(options, outgoing, pending, started)
            })
            .expect("round thread");
        handle.join().unwrap_or_else(|_| {
            Err(Error::Unsolved {
                elapsed: started.elapsed(),
                script_errors: vec!["round thread panicked".into()],
            })
        })
    })
}

fn round(
    options: &Options,
    outgoing: &Option<transport::Outgoing>,
    pending: Pending,
    started: Instant,
) -> Result<Round, Error> {
    let session = session::current();
    let isolate = &mut new_isolate();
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
    if session.exit().is_none() {
        net::send(
            trace_request(),
            Box::new(|_scope, response| {
                if let Ok(response) = response {
                    transport::record_exit(&String::from_utf8_lossy(&response.body));
                }
            }),
        );
    }
    let deadline = Instant::now() + options.wait;
    let page = match pending {
        Pending::Carried {
            url,
            protocol,
            headers,
            body,
        } => net::Response {
            status: 0,
            headers,
            body,
            url,
            protocol,
            encoded_size: 0,
        },
        Pending::Fetch => {
            let slot: Rc<RefCell<Option<Result<net::Response, String>>>> = Default::default();
            let document = slot.clone();
            net::send_following(
                document_request(&options.url),
                Box::new(move |_scope, response| {
                    *document.borrow_mut() = Some(response);
                }),
            );
            let document_deadline = options
                .document_wait
                .map_or(deadline, |wait| deadline.min(Instant::now() + wait));
            runtime::run_until(scope, document_deadline, || slot.borrow().is_some());
            stop_if_halted(started)?;
            let response = match slot.borrow_mut().take() {
                Some(Ok(response)) => response,
                Some(Err(reason)) => return Err(Error::Document(reason)),
                None => {
                    return Err(Error::Document(format!(
                        "no response within {:.0} ms",
                        started.elapsed().as_secs_f64() * 1000.0
                    )));
                }
            };
            host::log(format!(
                "document {} {} bytes at {:.0} ms",
                response.status,
                response.body.len(),
                started.elapsed().as_secs_f64() * 1000.0
            ));
            if !challenge_page(response.status, &response.headers, &response.body) {
                return Ok(Round {
                    status: response.status,
                    protocol: response.protocol,
                    url: response.url,
                    headers: response.headers,
                    body: response.body,
                    escalated: false,
                    failed: false,
                    unchallenged: true,
                    errors: Vec::new(),
                });
            }
            response
        }
    };
    let html = String::from_utf8_lossy(&page.body).into_owned();
    let realm = impls::window::create_realm(scope, RealmKind::Page, &page.url, None, None, "page");
    host::set_nav_start(realm, 0.0);
    impls::performance::document_response(realm, &page);
    impls::scripts::load_document(scope, realm, &html);
    stop_if_halted(started)?;
    let stall = options.stall_limit;
    let mut silence = Instant::now();
    let mut seen_messages = impls::trace::message_count();
    let mut seen_pending = net::pending();
    let mut clicked = false;
    loop {
        loop {
            let until = match stall {
                Some(limit) => deadline.min(silence + limit),
                None => deadline,
            };
            if Instant::now() >= until {
                break;
            }
            let slice = until.min(Instant::now() + Duration::from_millis(4));
            let was_clicked = clicked;
            let idle = runtime::run_until(scope, slice, || {
                let messages = impls::trace::message_count();
                let pending = net::pending();
                if messages != seen_messages || pending != seen_pending {
                    seen_messages = messages;
                    seen_pending = pending;
                    silence = Instant::now();
                }
                (!was_clicked && impls::trace::has_message("interactiveBegin"))
                    || impls::interact::navigation_done().is_some()
            });
            let messages = impls::trace::message_count();
            let pending = net::pending();
            if messages != seen_messages || pending != seen_pending {
                seen_messages = messages;
                seen_pending = pending;
                silence = Instant::now();
            }
            stop_if_halted(started)?;
            if impls::interact::navigation_done().is_some()
                || (!clicked && impls::trace::has_message("interactiveBegin"))
            {
                break;
            }
            if idle {
                if let Some(limit) = stall {
                    return Err(Error::Stalled {
                        limit,
                        elapsed: started.elapsed(),
                    });
                }
                break;
            }
            if stall.is_some_and(|limit| silence.elapsed() >= limit) {
                break;
            }
        }
        stop_if_halted(started)?;
        if let Some(limit) = stall
            && silence.elapsed() >= limit
            && impls::interact::navigation_done().is_none()
        {
            return Err(Error::Stalled {
                limit,
                elapsed: started.elapsed(),
            });
        }
        if !clicked
            && impls::trace::has_message("interactiveBegin")
            && impls::interact::navigation_done().is_none()
        {
            clicked = true;
            let context = host::context_of(scope, realm);
            let scope = &mut v8::ContextScope::new(scope, context);
            impls::interact::click_prompt(scope);
            silence = Instant::now();
            seen_messages = impls::trace::message_count();
            seen_pending = net::pending();
            continue;
        }
        break;
    }
    stop_if_halted(started)?;
    log_timings(started);
    let errors = host::with(|host| host.errors.clone());
    let escalated = impls::trace::has_message("interactiveBegin");
    let failed = impls::trace::has_message("fail");
    let Some(Navigated {
        status,
        protocol,
        url,
        headers,
        body,
    }) = impls::interact::navigation_done()
    else {
        return Err(Error::Unsolved {
            elapsed: started.elapsed(),
            script_errors: errors,
        });
    };
    Ok(Round {
        status,
        protocol,
        url,
        headers,
        body,
        escalated,
        failed,
        unchallenged: false,
        errors,
    })
}

fn challenge_page(status: u16, headers: &[(String, String)], body: &[u8]) -> bool {
    let mitigated = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("cf-mitigated") && value.eq_ignore_ascii_case("challenge")
    });
    // AWS WAF answers a check with 202 (`x-amzn-waf-action: challenge`) or a
    // captcha with 405, the page carrying its SDK (`AwsWafIntegration`) to
    // run; a 403 naming the header states the same check refused. Each is a
    // page to attempt, its token ending among the clearance cookies below.
    let waf = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-amzn-waf-action")
            && ((status == 202 && value.eq_ignore_ascii_case("challenge"))
                || (status == 405 && value.eq_ignore_ascii_case("captcha"))
                || status == 403)
    });
    mitigated || waf || (matches!(status, 0 | 403 | 503) && contains(body, b"cf_chl_opt"))
}

fn blocked_page(status: u16, headers: &[(String, String)], body: &[u8]) -> bool {
    let mitigated = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("cf-mitigated") && value.eq_ignore_ascii_case("block")
    });
    let marks: [&[u8]; 3] = [
        b"Attention Required! | Cloudflare",
        b"Sorry, you have been blocked",
        b"error code: 1020",
    ];
    mitigated || (matches!(status, 403 | 503) && marks.iter().any(|mark| contains(body, mark)))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn resolve_country(options: &Options) -> Result<Option<String>, Error> {
    if let Some(country) = &options.country {
        geo::time_zone(country).ok_or_else(|| Error::Country(country.clone()))?;
        return Ok(Some(country.clone()));
    }
    if options.detect_country {
        let exit = transport::probe_exit(options.proxy.as_deref()).map_err(Error::Document)?;
        host::log(format!(
            "exit {} ({}) before solve",
            exit.country, exit.colo
        ));
        if geo::time_zone(&exit.country).is_some() {
            return Ok(Some(exit.country));
        }
    }
    Ok(None)
}

const HEAP_GRACE_BYTES: usize = 32 << 20;

pub(crate) fn heap_limit_mb() -> usize {
    std::env::var("CF_HEAP_MB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(192)
}

pub(crate) fn new_isolate() -> v8::OwnedIsolate {
    isolate_with_heap(heap_limit_mb())
}

// Without the callback V8 aborts the whole process at the limit, killing every concurrent solve.
fn isolate_with_heap(heap_mb: usize) -> v8::OwnedIsolate {
    let mut isolate =
        v8::Isolate::new(v8::CreateParams::default().heap_limits(2 << 20, heap_mb << 20));
    isolate.date_time_configuration_change_notification(v8::TimeZoneDetection::Skip);
    let handle = Box::new(isolate.thread_safe_handle());
    let data = &*handle as *const v8::IsolateHandle as *mut std::ffi::c_void;
    isolate.set_slot(handle);
    isolate.add_near_heap_limit_callback(near_heap_limit, data);
    isolate
}

unsafe extern "C" fn near_heap_limit(
    data: *mut std::ffi::c_void,
    current_heap_limit: usize,
    _initial_heap_limit: usize,
) -> usize {
    let handle = unsafe { &*(data as *const v8::IsolateHandle) };
    handle.terminate_execution();
    if let Some(session) = session::try_current() {
        session.halt(session::Halt::HeapExhausted);
    }
    current_heap_limit + HEAP_GRACE_BYTES
}

fn stop_if_halted(started: Instant) -> Result<(), Error> {
    match session::current().halted() {
        None => Ok(()),
        Some(session::Halt::HeapExhausted) => Err(Error::HeapExhausted {
            limit_mb: heap_limit_mb(),
            elapsed: started.elapsed(),
        }),
        Some(session::Halt::Cancelled) => Err(Error::Cancelled {
            elapsed: started.elapsed(),
        }),
        Some(session::Halt::NetworkStalled { host, limit }) => Err(Error::NetworkStalled {
            host,
            limit,
            elapsed: started.elapsed(),
        }),
    }
}

pub(crate) fn initialise_engine(flags: Option<&str>) {
    static READY: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    READY.get_or_init(|| {
        v8::V8::set_flags_from_string("--no-freeze-flags-after-init");
        if let Some(flags) = flags {
            v8::V8::set_flags_from_string(flags);
        }
        let platform = v8::new_default_platform(0, false).make_shared();
        let _ = runtime::PLATFORM.set(platform.clone());
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

fn trace_request() -> net::Request {
    net::Request {
        method: "GET".into(),
        url: transport::TRACE_URL.into(),
        headers: Vec::new(),
        body: None,
        context: "warmup",
        kind: "other",
        referrer: None,
    }
}

fn document_request(url: &str) -> net::Request {
    net::Request {
        method: "GET".into(),
        url: url.to_string(),
        headers: Vec::new(),
        body: None,
        context: "page",
        kind: "document",
        referrer: None,
    }
}

fn log_timings(started: Instant) {
    let total = started.elapsed().as_secs_f64() * 1000.0;
    let (waiting_network, waiting_timers) = runtime::idle_totals();
    host::log(format!(
        "main thread: waited {waiting_network:.0} ms on network or workers, {waiting_timers:.0} ms on timers only, busy {:.0} ms",
        total - waiting_network - waiting_timers
    ));
    for row in host::js_time_report().iter().take(12) {
        host::log(format!("js time {row}"));
    }
    bindings::profile_report();
}

fn clearance(url: &str, host_name: &str, jar: &Arc<Mutex<transport::Jar>>) -> Clearance {
    let profile = transport::profile();
    let request = net::Request {
        method: "GET".into(),
        url: url.to_string(),
        headers: Vec::new(),
        body: None,
        context: "page",
        kind: "document",
        referrer: None,
    };
    let locked = jar.lock().expect("cookie jar");
    // The jar holds what servers set (`Set-Cookie`); a page's own scripts
    // write theirs to `document.cookie` (the AWS WAF SDK writes its
    // `aws-waf-token` there, validated server-side) — those live on the
    // realm the page ran in, so they are merged in here, a `Set-Cookie`
    // of the same name keeping its place.
    let mut cookies = locked.cookies.get(host_name).cloned().unwrap_or_default();
    if cookies.iter().all(|(name, _)| name != "aws-waf-token")
        && let Some(token) = locked.issued_cookie("aws-waf-token")
    {
        cookies.push(("aws-waf-token".to_string(), token));
    }
    Clearance {
        url: url.to_string(),
        host: host_name.to_string(),
        cookies,
        headers: transport::headers_for(&profile, &locked, &request),
        user_agent: profile.user_agent.clone(),
        exit_address: session::current().exit().map(|exit| exit.address),
    }
}

fn state() -> MachineState {
    MachineState {
        seed: drift::seed(),
        battery: drift::battery(),
        connection: drift::connection(),
        storage_quota: drift::storage_quota(),
    }
}

fn fingerprint() -> Fingerprint {
    let profile = impls::navigator::profile();
    let gpu = identity::active_gpu().unwrap_or_else(|| "unknown".into());
    let chrome = profile
        .user_agent
        .split("Chrome/")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or("?")
        .to_string();
    Fingerprint {
        machine: machine::name(),
        platform: profile.platform.clone(),
        chrome,
        gpu,
        cores: profile.hardware_concurrency as f64,
        memory: profile.device_memory,
        screen: (profile.screen[0], profile.screen[1]),
        device_pixel_ratio: machine::window("devicePixelRatio", 1.0),
        tls: transport::TLS_PROFILE,
    }
}

#[cfg(test)]
mod tests {
    use super::{initialise_engine, isolate_with_heap, new_isolate, solve};
    use crate::error::Error;
    use crate::http::{HttpRequest, HttpResponse, Reply, Transport};
    use crate::options::Options;
    use crate::session::{self, Session};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(not(windows))]
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    struct SilentPage {
        hang_request: bool,
    }

    impl Transport for SilentPage {
        fn dispatch(&self, request: HttpRequest, reply: Reply) {
            if request.kind == "document" {
                let body = if self.hang_request {
                    b"<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt = {}; fetch('/hang');</script></body></html>".to_vec()
                } else {
                    b"<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt = {};</script></body></html>".to_vec()
                };
                reply.respond(HttpResponse::new(
                    403,
                    vec![("cf-mitigated".into(), "challenge".into())],
                    body,
                ));
            } else if self.hang_request && request.kind == "fetch" {
            } else {
                reply.fail("stand-in transport: no answer");
            }
        }
    }

    fn silent_solve(hang_request: bool, stall: Option<Duration>) -> (Result<(), Error>, Duration) {
        initialise_engine(None);
        let mut options = Options::new("https://site.example/")
            .with_transport(Arc::new(SilentPage { hang_request }))
            .with_wait(Duration::from_secs(10))
            .with_max_rounds(1);
        options.stall_limit = stall;
        let started = Instant::now();
        let result = solve(&options).map(|_| ());
        (result, started.elapsed())
    }

    #[test]
    fn a_silent_page_stalls() {
        let (result, elapsed) = silent_solve(false, Some(Duration::from_millis(300)));
        assert!(
            matches!(result, Err(Error::Stalled { .. })),
            "silent page gave {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "stall took {elapsed:?}, expected a fail-fast well under the 10s wait"
        );
    }

    #[test]
    fn a_hung_request_stalls() {
        let (result, elapsed) = silent_solve(true, Some(Duration::from_millis(300)));
        assert!(
            matches!(result, Err(Error::Stalled { .. })),
            "hung request gave {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "stall took {elapsed:?}, expected a fail-fast well under the 10s wait"
        );
    }

    /// A page whose checkbox a real press must flip: the script posts
    /// `interactiveBegin`, listens (delegated, on `document`) for `change`,
    /// and records what the press did to `window.__seen`. The solve then
    /// proves the pointer path ran the default action — `checked` flipped
    /// and a bubbling `change` reached the ancestor — by the page loading
    /// its own completion fetch only when both held.
    struct CheckboxPage;

    impl Transport for CheckboxPage {
        fn dispatch(&self, request: HttpRequest, reply: Reply) {
            if request.kind == "document" {
                let body = br#"<html><head><script>postMessage({ event: 'interactiveBegin' }, '*')</script></head><body>
<form id="verify-form"><input type="checkbox" id="verify"></form>
<script>
var box = document.getElementById("verify");
document.body.addEventListener("change", function (e) {
  if (e.target.checked && document.activeElement === box) { location.href = "/done"; }
});
setInterval(function () {}, 100000);
</script></body></html>"#;
                reply.respond(HttpResponse::new(
                    403,
                    vec![("cf-mitigated".into(), "challenge".into())],
                    body.to_vec(),
                ));
            } else if request.url.contains("/done") {
                reply.respond(HttpResponse::new(200, Vec::new(), b"ok".to_vec()));
            } else {
                reply.fail("stand-in transport: no answer");
            }
        }
    }

    /// The pointer path flips `checked`, fires a bubbling `change`, and
    /// focuses the control, so a page that completes only on all three
    /// (`/done` fetched) clears; without the default action it would stall
    /// unsolved. A regression here reads as `Unsolved`, not a pass.
    #[test]
    fn a_press_flips_the_checkbox_and_fires_change() {
        initialise_engine(None);
        let mut options = Options::new("https://site.example/")
            .with_transport(Arc::new(CheckboxPage))
            .with_wait(Duration::from_secs(10))
            .with_max_rounds(1);
        options.stall_limit = Some(Duration::from_millis(400));
        let started = Instant::now();
        let result = solve(&options);
        assert!(
            result.is_ok(),
            "checkbox press did not complete the page: {result:?} after {:?}",
            started.elapsed()
        );
    }

    /// A page whose slider handle must be dragged: the script posts
    /// `interactiveBegin`, records pointerdown/move/up coordinates into
    /// window vars, and on pointerup loads `/done` only when the drag
    /// travelled far enough (clientX from 91 to ~211) with at least five
    /// moves and aria-valuenow settled at 60 — a click-shaped press
    /// (down/up in place) must not pass. The epsilon in the check mirrors
    /// the endpoint tolerance a real slider scores against (~±3-6px).
    struct SliderPage;

    impl Transport for SliderPage {
        fn dispatch(&self, request: HttpRequest, reply: Reply) {
            if request.kind == "document" {
                let body = br#"<html><head><script>postMessage({ event: 'interactiveBegin' }, '*')</script></head><body>
<div id="slider" role="slider" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0" tabindex="0"></div>
<script>
var handle = document.getElementById("slider");
var startX = null, lastX = null, moves = 0;
handle.addEventListener("pointerdown", function (e) { startX = e.clientX; lastX = e.clientX; window.__down = e.clientX; });
handle.addEventListener("pointermove", function (e) { if (startX !== null) { moves += 1; lastX = e.clientX; window.__moves = moves; } });
handle.addEventListener("pointerup", function (e) {
  window.__up = e.clientX;
  var dx = (lastX === null ? e.clientX : lastX) - startX;
  if (startX !== null && moves >= 5 && dx >= 110 && dx <= 130 && handle.getAttribute("aria-valuenow") === "60") { location.href = "/done"; }
});
setInterval(function () {}, 100000);
</script></body></html>"#;
                reply.respond(HttpResponse::new(
                    403,
                    vec![("cf-mitigated".into(), "challenge".into())],
                    body.to_vec(),
                ));
            } else if request.url.contains("/done") {
                reply.respond(HttpResponse::new(200, Vec::new(), b"ok".to_vec()));
            } else {
                reply.fail("stand-in transport: no answer");
            }
        }
    }

    /// An AWS WAF check page: 202 `x-amzn-waf-action: challenge`, its
    /// SDK-shaped script computing a checksum with `crypto.subtle.digest`
    /// and writing the token to `document.cookie` before reloading. The
    /// reload answers 200 only with that cookie on the wire, so the page
    /// clears both by the token being sent and by the solve returning it
    /// among the clearance cookies — a token dropped at either seam reads
    /// as a second challenge, not a pass. The digest call through the
    /// reload also proves the SDK's checksum surface runs here
    /// (`crypto.subtle.digest`, `getRandomValues`, `TextEncoder`).
    struct AwsWafPage;

    impl Transport for AwsWafPage {
        fn dispatch(&self, request: HttpRequest, reply: Reply) {
            if request.kind == "document" {
                let cookie = request
                    .headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                    .map(|(_, value)| value.clone())
                    .unwrap_or_default();
                if cookie
                    .split(';')
                    .any(|pair| pair.trim().starts_with("aws-waf-token=solver-waf-token"))
                {
                    reply.respond(HttpResponse::new(200, Vec::new(), b"ok".to_vec()));
                } else {
                    let body = br#"<html><head><script>
new TextEncoder().encode("x");
crypto.subtle.digest("SHA-256", new TextEncoder().encode("payload")).then(function (digest) {
  var bytes = new Uint8Array(digest);
  var sum = "";
  for (var i = 0; i < bytes.length; i++) { sum += ("0" + bytes[i].toString(16)).slice(-2); }
  document.cookie = "aws-waf-token=solver-waf-token-" + sum + "; Path=/; Max-Age=300";
  location.reload();
});
</script></head><body></body></html>"#;
                    reply.respond(HttpResponse::new(
                        202,
                        vec![
                            ("x-amzn-waf-action".into(), "challenge".into()),
                            ("content-type".into(), "text/html; charset=UTF-8".into()),
                        ],
                        body.to_vec(),
                    ));
                }
            } else {
                reply.fail("stand-in transport: no answer");
            }
        }
    }

    /// The drag primitive moves the pointer while held (candidate rank 5,
    /// since no checkbox/button is on this page) and the page completes on
    /// a trajectory with enough moves and the right endpoint; without the
    /// drag it would stall unsolved. A regression reads as `Unsolved` (or a
    /// stalled solve), not a pass.
    #[test]
    fn a_slider_handle_is_dragged_not_clicked() {
        initialise_engine(None);
        let mut options = Options::new("https://site.example/")
            .with_transport(Arc::new(SliderPage))
            .with_wait(Duration::from_secs(10))
            .with_max_rounds(1);
        options.stall_limit = Some(Duration::from_millis(2_000));
        let started = Instant::now();
        let result = solve(&options);
        assert!(
            result.is_ok(),
            "slider drag did not complete the page: {result:?} after {:?}",
            started.elapsed()
        );
    }

    /// A page showing an image grid (rc-imageselect tiles, a "select all"
    /// caption) beside a checkbox: the grid cannot be answered blind, so
    /// the solver must press nothing — and end promptly (Unsolved via the
    /// short stall limit) without fetching /done, even though the checkbox
    /// would complete the page if pressed. The transport records any /done
    /// fetch, which the page only makes from its change handler, so a press
    /// is observable from outside the realm.
    struct GridPage {
        done: Arc<AtomicBool>,
    }

    impl Transport for GridPage {
        fn dispatch(&self, request: HttpRequest, reply: Reply) {
            if request.kind == "document" {
                let tiles = (0..9)
                    .map(|i| {
                        format!(
                            r#"<div class="rc-imageselect-tile"><img src="/tile-{i}.png"></div>"#
                        )
                    })
                    .collect::<String>();
                let body = format!(
                    r#"<html><head><script>postMessage({{ event: 'interactiveBegin' }}, '*')</script></head><body>
<div class="rc-imageselect" id="grid">Select all images with traffic lights</div>
{tiles}
<form id="verify-form"><input type="checkbox" id="verify"></form>
<script>
document.body.addEventListener("change", function (e) {{ if (e.target.checked) {{ location.href = "/done"; }} }});
setInterval(function () {{}}, 100000);
</script></body></html>"#
                );
                reply.respond(HttpResponse::new(
                    403,
                    vec![("cf-mitigated".into(), "challenge".into())],
                    body.into_bytes(),
                ));
            } else if request.url.contains("/done") {
                self.done.store(true, Ordering::SeqCst);
                reply.respond(HttpResponse::new(200, Vec::new(), b"ok".to_vec()));
            } else {
                reply.fail("stand-in transport: no answer");
            }
        }
    }

    /// A grid puzzle ends the round without pressing: nothing is clicked,
    /// /done is never fetched, and the solve stops fast (the small stall
    /// limit) instead of burning the full wait. `Stalled` (silence) and
    /// `Unsolved` (round end) both mean "ended without pressing" here — the
    /// loop's stall check can trip before its unsolved exit when the limit
    /// is small — so accept either, but never Ok and never a /done fetch.
    /// Pressing the checkbox here would fetch /done and clear — the
    /// assertions fail loudly if it does.
    #[test]
    fn a_grid_puzzle_is_left_untouched() {
        initialise_engine(None);
        let done = Arc::new(AtomicBool::new(false));
        let page = GridPage {
            done: done.clone(),
        };
        let mut options = Options::new("https://site.example/")
            .with_transport(Arc::new(page))
            .with_wait(Duration::from_secs(10))
            .with_max_rounds(1);
        options.stall_limit = Some(Duration::from_millis(400));
        let started = Instant::now();
        let result = solve(&options);
        let elapsed = started.elapsed();
        assert!(
            matches!(
                result,
                Err(Error::Unsolved { .. }) | Err(Error::Stalled { .. })
            ),
            "grid page gave {result:?}, expected the round to end without pressing"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "grid solve took {elapsed:?}, expected a prompt end well under the 10s wait"
        );
        assert!(
            !done.load(Ordering::SeqCst),
            "the checkbox was pressed on a grid page (/done fetched)"
        );
    }

    #[test]
    fn an_aws_waf_challenge_clears_and_its_token_is_returned() {
        initialise_engine(None);
        let options = Options::new("https://site.example/")
            .with_transport(Arc::new(AwsWafPage))
            .with_wait(Duration::from_secs(10))
            .with_max_rounds(1);
        let outcome = solve(&options).expect("the AWS WAF page did not clear");
        assert!(outcome.cleared, "not cleared: {:?}", outcome.verdict);
        let token = outcome
            .clearance
            .cookies
            .iter()
            .find(|(name, _)| name == "aws-waf-token")
            .map(|(_, value)| value.clone())
            .expect("clearance cookies carry no aws-waf-token");
        assert!(
            token.starts_with("solver-waf-token-") && token.len() > "solver-waf-token-".len(),
            "unexpected token {token}"
        );
    }

    #[test]
    fn without_a_stall_limit_a_silent_page_is_unsolved_err() {
        let (result, elapsed) = silent_solve(false, None);
        assert!(
            matches!(result, Err(Error::Unsolved { .. })),
            "no stall limit gave {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "idle page without stall limit took {elapsed:?}, expected immediate exit"
        );
    }

    #[cfg(not(windows))]
    const PROBE: &str = "[Intl.DateTimeFormat().resolvedOptions().timeZone, new Date(Date.UTC(2026, 0, 15)).getTimezoneOffset(), new Date(Date.UTC(2026, 6, 15)).toString(), new Date(Date.UTC(2026, 0, 15, 12)).toLocaleTimeString('en-GB', { hour: '2-digit' })].join('|')";

    #[cfg(not(windows))]
    fn observe(zone: &'static str, barrier: Arc<Barrier>) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            session::enter(Session::on_machine(
                1,
                None,
                crate::machine::default_machine(),
                Some(zone.into()),
            ));
            let isolate = &mut new_isolate();
            v8::scope!(let scope, isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            let mut seen = Vec::new();
            for _ in 0..50 {
                barrier.wait();
                let source = v8::String::new(scope, PROBE).expect("source");
                let script = v8::Script::compile(scope, source, None).expect("compile");
                seen.push(script.run(scope).expect("run").to_rust_string_lossy(scope));
            }
            seen
        })
    }

    #[test]
    fn heap_limit_stops_only_its_own_session() {
        initialise_engine(None);
        let runaway = std::thread::spawn(|| {
            session::enter(Session::new(7, None));
            let isolate = &mut isolate_with_heap(16);
            v8::scope!(let scope, isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            let source = v8::String::new(
                scope,
                "const kept = []; for (;;) kept.push(new Array(4096).fill(kept.length));",
            )
            .expect("source");
            let script = v8::Script::compile(scope, source, None).expect("compile");
            (script.run(scope).is_none(), session::current_halted())
        });
        let (stopped, flagged) = runaway.join().expect("runaway thread");
        assert!(stopped, "runaway script kept running");
        assert!(flagged, "session not marked heap exhausted");
        std::thread::spawn(|| {
            session::enter(Session::new(8, None));
            let isolate = &mut new_isolate();
            v8::scope!(let scope, isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            let source = v8::String::new(scope, "6 * 7").expect("source");
            let script = v8::Script::compile(scope, source, None).expect("compile");
            assert_eq!(
                script.run(scope).expect("run").to_rust_string_lossy(scope),
                "42"
            );
            assert!(!session::current_halted());
        })
        .join()
        .expect("healthy thread");
    }

    #[cfg(not(windows))]
    #[test]
    fn concurrent_sessions_keep_their_own_time_zone() {
        initialise_engine(None);
        assert!(
            session::zone::per_thread(),
            "test binary must link with the createDefault wrap"
        );
        let zones = [
            "Europe/Tallinn",
            "Europe/Berlin",
            "Europe/Lisbon",
            "America/New_York",
        ];
        let barrier = Arc::new(Barrier::new(zones.len()));
        let handles: Vec<_> = zones
            .iter()
            .map(|zone| observe(zone, barrier.clone()))
            .collect();
        let expected = [
            (
                "Europe/Tallinn",
                "-120",
                "GMT+0300 (Eastern European Summer Time)",
                "14",
            ),
            (
                "Europe/Berlin",
                "-60",
                "GMT+0200 (Central European Summer Time)",
                "13",
            ),
            (
                "Europe/Lisbon",
                "0",
                "GMT+0100 (Western European Summer Time)",
                "12",
            ),
            (
                "America/New_York",
                "300",
                "GMT-0400 (Eastern Daylight Time)",
                "07",
            ),
        ];
        for (handle, (zone, offset, summer, hour)) in handles.into_iter().zip(expected) {
            for line in handle.join().expect("thread") {
                let parts: Vec<&str> = line.split('|').collect();
                assert_eq!(parts[0], zone, "{line}");
                assert_eq!(parts[1], offset, "{line}");
                assert!(parts[2].ends_with(summer), "{line}");
                assert_eq!(parts[3], hour, "{line}");
            }
        }
    }
}
